// tests/launcher-update-client.test.mjs — CR-14 启动器更新前端真实订阅与对账纯模型/接线测试（node:test）。
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { DEFAULT_CONFIG } from '../web/src/lib/defaults.ts';
import {
  LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX,
  clearPostponedVersion,
  initialLauncherUpdateClientState,
  launcherUpdateClientReducer,
  launcherUpdateSnoozeKey,
  pendingLauncherUpdateAction,
  readPostponedVersion,
  rememberPostponedVersion,
  shouldShowLauncherUpdateBanner,
} from '../web/src/lib/launcherUpdateClient.ts';
import {
  ApiError,
  checkLauncherUpdate,
  connectEvents,
  getLauncherUpdate,
  ignoreLauncherUpdate,
  startLauncherUpdate,
} from '../web/src/lib/api.ts';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const readSource = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

function makeSnapshot(overrides = {}) {
  return {
    schemaVersion: 1,
    instanceId: 'inst-1',
    currentVersion: '0.1.7',
    platform: 'macos',
    autoCheckEnabled: true,
    check: {
      inProgress: false,
      trigger: null,
      lastCheckedAt: null,
      outcome: null,
      manualFailure: null,
    },
    candidate: null,
    blockedReason: null,
    progress: null,
    result: null,
    warning: null,
    ...overrides,
  };
}

function makeCandidate(overrides = {}) {
  return {
    version: '0.2.0',
    tag: 'v0.2.0',
    publishedAt: '2026-12-25T00:00:00Z',
    notes: 'release notes',
    package: { file: 'launcher.zip', size: 1024, sha256: 'ab'.repeat(32) },
    releasePageUrl: 'https://example.com/releases/v0.2.0',
    missingPlatformReason: null,
    ignored: false,
    canStart: true,
    ...overrides,
  };
}

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem(key) {
      return map.has(key) ? map.get(key) : null;
    },
    setItem(key, value) {
      map.set(key, String(value));
    },
    removeItem(key) {
      map.delete(key);
    },
    size() {
      return map.size;
    },
  };
}

function throwingStorage() {
  return {
    getItem() {
      throw new Error('storage blocked');
    },
    setItem() {
      throw new Error('storage blocked');
    },
    removeItem() {
      throw new Error('storage blocked');
    },
  };
}

function installFetchMock(handler) {
  const calls = [];
  const original = globalThis.fetch;
  globalThis.fetch = async (url, init = {}) => {
    const headers = new Headers(init.headers);
    calls.push({
      url: String(url),
      method: init.method ?? 'GET',
      headers,
      body: init.body,
      cache: init.cache,
    });
    return handler(String(url), init);
  };
  return {
    calls,
    restore() {
      globalThis.fetch = original;
    },
  };
}

function jsonResponse(body, status = 200, statusText = 'OK') {
  return new Response(JSON.stringify(body), {
    status,
    statusText,
    headers: { 'Content-Type': 'application/json' },
  });
}

function installEventSourceMock() {
  const original = globalThis.EventSource;
  const sources = [];
  class MockEventSource {
    constructor(url) {
      this.url = url;
      this.listeners = new Map();
      this.closed = false;
      sources.push(this);
    }
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, new Set());
      this.listeners.get(type).add(fn);
    }
    removeEventListener(type, fn) {
      this.listeners.get(type)?.delete(fn);
    }
    close() {
      this.closed = true;
    }
    emit(type, data, raw = false) {
      const event = raw ? data : { data: data === undefined ? '' : JSON.stringify(data) };
      for (const fn of [...(this.listeners.get(type) ?? [])]) fn(event);
    }
    listenerCount(type) {
      return this.listeners.get(type)?.size ?? 0;
    }
  }
  globalThis.EventSource = MockEventSource;
  return {
    sources,
    restore() {
      if (original === undefined) delete globalThis.EventSource;
      else globalThis.EventSource = original;
    },
  };
}

// ---------- 默认配置与类型 ----------

test('defaults/types: autoCheckLauncherUpdates 默认 true，SSE 事件映射只带空提醒', () => {
  assert.equal(DEFAULT_CONFIG.autoCheckLauncherUpdates, true);
  const types = readSource('web/src/lib/types.ts');
  assert.match(types, /autoCheckLauncherUpdates: boolean/);
  assert.match(types, /'launcher-update': Record<string, never>/);
  const defaults = readSource('web/src/lib/defaults.ts');
  assert.match(defaults, /autoCheckLauncherUpdates: true/);
});

test('settings: SettingsPage 保存配置时保留 autoCheckLauncherUpdates，不丢字段', () => {
  const page = readSource('web/src/pages/SettingsPage.tsx');
  assert.match(page, /autoCheckLauncherUpdates: boolean/);
  assert.match(page, /autoCheckLauncherUpdates: cfg\.autoCheckLauncherUpdates !== false/);
  assert.match(page, /autoCheckLauncherUpdates: form\.autoCheckLauncherUpdates/);
});

// ---------- 请求代号 / 旧响应丢弃 ----------

test('reducer: begin 只接受更大的请求代号，同号或更小号不改状态', () => {
  let state = initialLauncherUpdateClientState();
  assert.deepEqual(state, { snapshot: null, error: null, latestToken: 0, pending: null });
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 1, kind: 'refresh' });
  assert.equal(state.latestToken, 1);
  assert.deepEqual(state.pending, { token: 1, kind: 'refresh' });
  assert.equal(pendingLauncherUpdateAction(state), null, '后台刷新不算用户动作');
  const same = launcherUpdateClientReducer(state, { type: 'begin', token: 1, kind: 'check' });
  assert.equal(same, state);
  const older = launcherUpdateClientReducer(state, { type: 'begin', token: 0, kind: 'start' });
  assert.equal(older, state);
});

test('reducer: begin 新请求会清掉旧错误，pending 反映当前请求种类', () => {
  let state = launcherUpdateClientReducer(initialLauncherUpdateClientState(), {
    type: 'begin',
    token: 1,
    kind: 'refresh',
  });
  state = launcherUpdateClientReducer(state, { type: 'reject', token: 1, message: '网络断了' });
  assert.equal(state.error, '网络断了');
  assert.equal(state.pending, null);

  state = launcherUpdateClientReducer(state, { type: 'begin', token: 2, kind: 'check' });
  assert.equal(state.error, null);
  assert.equal(pendingLauncherUpdateAction(state), 'check');
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 3, kind: 'ignore' });
  assert.equal(pendingLauncherUpdateAction(state), 'ignore');
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 4, kind: 'start' });
  assert.equal(pendingLauncherUpdateAction(state), 'start');
  state = launcherUpdateClientReducer(state, { type: 'resolve', token: 4, snapshot: makeSnapshot() });
  assert.equal(pendingLauncherUpdateAction(state), null);
});

test('reducer: 旧代号/非当前代号的 resolve 与 reject 一律丢弃，不能覆盖新快照', () => {
  let state = initialLauncherUpdateClientState();
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 1, kind: 'refresh' });
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 2, kind: 'refresh' });
  const newer = makeSnapshot({ currentVersion: '0.2.0' });
  state = launcherUpdateClientReducer(state, { type: 'resolve', token: 2, snapshot: newer });
  assert.equal(state.snapshot, newer);
  assert.equal(state.pending, null);

  const older = makeSnapshot({ currentVersion: '0.0.1' });
  let next = launcherUpdateClientReducer(state, { type: 'resolve', token: 1, snapshot: older });
  assert.equal(next, state, '迟到的旧成功响应不得覆盖新快照');
  next = launcherUpdateClientReducer(state, { type: 'reject', token: 1, message: '旧请求失败' });
  assert.equal(next, state, '迟到的旧失败不得写入错误');

  // 已 resolve 后 pending 为 null，再次到达的同代号响应也不生效。
  next = launcherUpdateClientReducer(state, { type: 'resolve', token: 2, snapshot: older });
  assert.equal(next, state);
});

test('reducer: 乱序完成时只认当前请求代号（先发 1 后发 2，1 最后回来被丢）', () => {
  let state = initialLauncherUpdateClientState();
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 1, kind: 'refresh' });
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 2, kind: 'check' });
  const oldSnapshot = makeSnapshot({ warning: 'old' });
  state = launcherUpdateClientReducer(state, { type: 'resolve', token: 1, snapshot: oldSnapshot });
  assert.equal(state.snapshot, null);
  const fresh = makeSnapshot({ warning: null });
  state = launcherUpdateClientReducer(state, { type: 'resolve', token: 2, snapshot: fresh });
  assert.equal(state.snapshot, fresh);
});

test('reducer: 失败保留上一份成功快照，只写真实错误且不产生新 start', () => {
  let state = initialLauncherUpdateClientState();
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 1, kind: 'refresh' });
  const good = makeSnapshot();
  state = launcherUpdateClientReducer(state, { type: 'resolve', token: 1, snapshot: good });
  state = launcherUpdateClientReducer(state, { type: 'begin', token: 2, kind: 'start' });
  state = launcherUpdateClientReducer(state, { type: 'reject', token: 2, message: '下载失败：连接被重置' });
  assert.equal(state.snapshot, good, '失败不得抹掉上一份快照或伪造进度');
  assert.equal(state.error, '下载失败：连接被重置');
  assert.equal(state.pending, null);
  assert.equal(pendingLauncherUpdateAction(state), null, '失败不会本地自动变成新的 start');

  const cleared = launcherUpdateClientReducer(state, { type: 'clear-error' });
  assert.equal(cleared.error, null);
  assert.equal(cleared.snapshot, good);
  assert.equal(launcherUpdateClientReducer(cleared, { type: 'clear-error' }), cleared);
});

// ---------- “稍后”与横幅显示 ----------

test('snooze: 键按 instanceId 编码隔离，不同实例互不继承', () => {
  assert.equal(LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX, 'dsh-launcher.launcher-update.snooze:');
  assert.equal(launcherUpdateSnoozeKey('inst-1'), LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX + 'inst-1');
  assert.equal(launcherUpdateSnoozeKey('a/b:c'), LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX + 'a%2Fb%3Ac');

  const storage = memoryStorage();
  assert.equal(readPostponedVersion('inst-1', storage), null);
  assert.equal(rememberPostponedVersion('inst-1', '0.2.0', storage), true);
  assert.equal(readPostponedVersion('inst-1', storage), '0.2.0');
  assert.equal(readPostponedVersion('inst-2', storage), null, '新实例不继承稍后版本');
  assert.equal(rememberPostponedVersion('inst-2', '0.2.0', storage), true);
  assert.equal(rememberPostponedVersion('inst-1', '0.3.0', storage), true);
  assert.equal(readPostponedVersion('inst-1', storage), '0.3.0');
  assert.equal(clearPostponedVersion('inst-1', storage), true);
  assert.equal(readPostponedVersion('inst-1', storage), null);
  assert.equal(readPostponedVersion('inst-2', storage), '0.2.0', '清除只影响指定实例');
  assert.equal(storage.size(), 1);
});

test('snooze: 空 instanceId/版本、空 storage 与异常 storage 安全降级且不写入', () => {
  const storage = memoryStorage();
  assert.equal(readPostponedVersion('', storage), null);
  assert.equal(rememberPostponedVersion('', '0.2.0', storage), false);
  assert.equal(clearPostponedVersion('', storage), false);
  assert.equal(rememberPostponedVersion('inst-1', '', storage), false);
  assert.equal(storage.size(), 0);

  assert.equal(readPostponedVersion('inst-1', null), null);
  assert.equal(rememberPostponedVersion('inst-1', '0.2.0', null), false);
  assert.equal(clearPostponedVersion('inst-1', null), false);

  const broken = throwingStorage();
  assert.equal(readPostponedVersion('inst-1', broken), null);
  assert.equal(rememberPostponedVersion('inst-1', '0.2.0', broken), false);
  assert.equal(clearPostponedVersion('inst-1', broken), false);
});

test('snooze: 存储空字符串视为无记录', () => {
  const key = launcherUpdateSnoozeKey('inst-1');
  const storage = memoryStorage({ [key]: '' });
  assert.equal(readPostponedVersion('inst-1', storage), null);
});

test('banner: 仅未忽略且可执行、并且版本未被“稍后”的候选才显示', () => {
  assert.equal(shouldShowLauncherUpdateBanner(null, null), false);
  assert.equal(shouldShowLauncherUpdateBanner(makeSnapshot(), null), false);
  const withCandidate = (overrides) =>
    makeSnapshot({ candidate: makeCandidate(overrides) });
  assert.equal(shouldShowLauncherUpdateBanner(withCandidate({}), null), true);
  assert.equal(shouldShowLauncherUpdateBanner(withCandidate({ ignored: true }), null), false);
  assert.equal(shouldShowLauncherUpdateBanner(withCandidate({ canStart: false }), null), false);
  assert.equal(
    shouldShowLauncherUpdateBanner(withCandidate({ ignored: true, canStart: true }), null),
    false,
  );
  assert.equal(shouldShowLauncherUpdateBanner(withCandidate({}), '0.2.0'), false);
  assert.equal(shouldShowLauncherUpdateBanner(withCandidate({}), '0.1.9'), true);
  // blockedReason 只阻止安装，不禁用横幅/详情查看；稍后仍只隐藏横幅。
  const blocked = makeSnapshot({
    candidate: makeCandidate(),
    blockedReason: { kind: 'blocked-op', message: '有操作进行中' },
  });
  assert.equal(shouldShowLauncherUpdateBanner(blocked, null), true);
});

// ---------- API 契约与宿主凭据 ----------

test('api: GET /api/launcher-update 公开只读，不要求宿主凭据且带 cache no-store', async () => {
  const previousToken = globalThis.__LAUNCHER_HOST_TOKEN__;
  delete globalThis.__LAUNCHER_HOST_TOKEN__;
  const snap = makeSnapshot();
  const mock = installFetchMock(() => jsonResponse(snap));
  try {
    const result = await getLauncherUpdate();
    assert.deepEqual(result, snap);
    assert.equal(mock.calls.length, 1);
    assert.equal(mock.calls[0].url, '/api/launcher-update');
    assert.equal(mock.calls[0].method, 'GET');
    assert.equal(mock.calls[0].cache, 'no-store');
    assert.equal(mock.calls[0].body, undefined);
    assert.equal(mock.calls[0].headers.has('X-Launcher-Host-Token'), false);
  } finally {
    mock.restore();
    if (previousToken === undefined) delete globalThis.__LAUNCHER_HOST_TOKEN__;
    else globalThis.__LAUNCHER_HOST_TOKEN__ = previousToken;
  }
});

test('api: check/ignore/start 无宿主凭据时不发请求，以 401 ApiError 拒绝', async () => {
  const previousToken = globalThis.__LAUNCHER_HOST_TOKEN__;
  delete globalThis.__LAUNCHER_HOST_TOKEN__;
  const mock = installFetchMock(() => {
    throw new Error('不应发出网络请求');
  });
  try {
    const cases = [
      [() => checkLauncherUpdate(), '检查启动器更新'],
      [() => ignoreLauncherUpdate('0.2.0'), '忽略启动器更新'],
      [() => startLauncherUpdate('0.2.0'), '更新启动器'],
    ];
    for (const [call, label] of cases) {
      await assert.rejects(call, (err) => {
        assert.ok(err instanceof ApiError);
        assert.equal(err.status, 401);
        assert.match(err.message, new RegExp(`无法${label}：当前页面没有宿主凭据`));
        return true;
      });
    }
    assert.equal(mock.calls.length, 0);
  } finally {
    mock.restore();
    if (previousToken === undefined) delete globalThis.__LAUNCHER_HOST_TOKEN__;
    else globalThis.__LAUNCHER_HOST_TOKEN__ = previousToken;
  }
});

test('api: 写动作只带唯一宿主头，发送精确路径、方法与载荷（transactionId 仅显式传时出现）', async () => {
  const previousToken = globalThis.__LAUNCHER_HOST_TOKEN__;
  globalThis.__LAUNCHER_HOST_TOKEN__ = '  secret-token  ';
  const snap = makeSnapshot();
  const mock = installFetchMock(() => jsonResponse(snap));
  try {
    assert.deepEqual(await checkLauncherUpdate(), snap);
    assert.deepEqual(await ignoreLauncherUpdate('0.2.0'), snap);
    assert.deepEqual(await startLauncherUpdate('0.2.0'), snap);
    assert.deepEqual(await startLauncherUpdate('0.2.0', 'tx-1'), snap);
    assert.equal(mock.calls.length, 4);
    const [checkCall, ignoreCall, startCall, txCall] = mock.calls;
    assert.equal(checkCall.url, '/api/launcher-update/check');
    assert.equal(checkCall.method, 'POST');
    assert.equal(checkCall.body, '{}');
    assert.equal(ignoreCall.url, '/api/launcher-update/ignore');
    assert.equal(ignoreCall.method, 'POST');
    assert.equal(ignoreCall.body, JSON.stringify({ version: '0.2.0' }));
    assert.equal(startCall.url, '/api/launcher-update/start');
    assert.equal(startCall.method, 'POST');
    assert.equal(startCall.body, JSON.stringify({ version: '0.2.0' }));
    assert.equal(txCall.body, JSON.stringify({ version: '0.2.0', transactionId: 'tx-1' }));
    for (const call of mock.calls) {
      assert.equal(call.headers.get('X-Launcher-Host-Token'), 'secret-token');
      assert.equal(call.headers.get('Content-Type'), 'application/json');
      assert.deepEqual(
        [...call.headers.keys()].filter((name) => name.toLowerCase().includes('token')),
        ['x-launcher-host-token'],
      );
    }
  } finally {
    mock.restore();
    if (previousToken === undefined) delete globalThis.__LAUNCHER_HOST_TOKEN__;
    else globalThis.__LAUNCHER_HOST_TOKEN__ = previousToken;
  }
});

test('api: 断网保留真实网络错误文案，非 2xx 暴露服务端 error；真实 WebError 不被吞成假快照', async () => {
  const previousToken = globalThis.__LAUNCHER_HOST_TOKEN__;
  globalThis.__LAUNCHER_HOST_TOKEN__ = 'token-1';
  const networkMock = installFetchMock(async () => {
    throw new TypeError('fetch failed: ECONNREFUSED');
  });
  try {
    await assert.rejects(getLauncherUpdate(), (err) => {
      assert.ok(err instanceof ApiError);
      assert.equal(err.status, 0);
      assert.match(err.message, /无法连接到启动器服务/);
      assert.match(err.message, /ECONNREFUSED/);
      return true;
    });
  } finally {
    networkMock.restore();
  }

  const conflictMock = installFetchMock(() =>
    jsonResponse({ code: 'candidate_stale', error: '候选版本已经变化，请刷新后重试' }, 409, 'Conflict'),
  );
  try {
    await assert.rejects(checkLauncherUpdate(), (err) => {
      assert.ok(err instanceof ApiError);
      assert.equal(err.status, 409);
      assert.equal(err.message, '候选版本已经变化，请刷新后重试');
      assert.deepEqual(err.body, { code: 'candidate_stale', error: '候选版本已经变化，请刷新后重试' });
      return true;
    });
  } finally {
    conflictMock.restore();
    if (previousToken === undefined) delete globalThis.__LAUNCHER_HOST_TOKEN__;
    else globalThis.__LAUNCHER_HOST_TOKEN__ = previousToken;
  }
});

// ---------- SSE 订阅与重连 ----------

test('sse: launcher-update 事件仅触发提醒回调，不解析载荷、不触发其他事件或请求', () => {
  const es = installEventSourceMock();
  const fetchMock = installFetchMock(() => {
    throw new Error('launcher-update 事件本身不应发起 fetch');
  });
  try {
    const counts = { open: 0, status: 0, log: 0, upgrade: 0, update: 0, error: 0 };
    const conn = connectEvents({
      onOpen: () => {
        counts.open += 1;
      },
      onStatus: () => {
        counts.status += 1;
      },
      onLog: () => {
        counts.log += 1;
      },
      onUpgrade: () => {
        counts.upgrade += 1;
      },
      onLauncherUpdate: () => {
        counts.update += 1;
      },
      onError: () => {
        counts.error += 1;
      },
    });
    assert.equal(es.sources.length, 1);
    assert.equal(es.sources[0].url, '/api/events');
    assert.equal(es.sources[0].listenerCount('launcher-update'), 1);

    es.sources[0].emit('launcher-update', {});
    assert.equal(counts.update, 1);
    assert.equal(counts.status, 0);
    assert.equal(counts.log, 0);
    assert.equal(counts.upgrade, 0);
    assert.equal(counts.open, 0);
    assert.equal(fetchMock.calls.length, 0);

    // 即使 data 不是合法 JSON，也忽略载荷只提醒，不抛错。
    es.sources[0].emit('launcher-update', { data: '{not-json' }, true);
    assert.equal(counts.update, 2);
    assert.equal(fetchMock.calls.length, 0);

    // 缺少 onLauncherUpdate 回调时同样安全。
    const noop = connectEvents({});
    es.sources[1].emit('launcher-update', {});
    noop.unsubscribe();

    conn.unsubscribe();
    assert.equal(es.sources[0].listenerCount('launcher-update'), 0);
    assert.equal(es.sources[0].closed, true);
    es.sources[0].emit('launcher-update', {});
    assert.equal(counts.update, 2, '关闭后不再回调');
  } finally {
    fetchMock.restore();
    es.restore();
  }
});

test('sse: onOpen 在首次与重连成功时回调，供加载/重连重新 GET 更新快照', () => {
  const es = installEventSourceMock();
  try {
    let opened = 0;
    const conn = connectEvents({ onOpen: () => { opened += 1; } });
    es.sources[0].emit('open');
    assert.equal(opened, 1);
    conn.unsubscribe();
  } finally {
    es.restore();
  }
});

test('sse: 出错回调 onError，按指数退避重新建连并封顶；onOpen 复位退避', () => {
  const es = installEventSourceMock();
  const originalSetTimeout = globalThis.setTimeout;
  const originalClearTimeout = globalThis.clearTimeout;
  const timers = [];
  globalThis.setTimeout = (fn, delay) => {
    timers.push({ fn, delay, cleared: false });
    return timers.length;
  };
  globalThis.clearTimeout = (id) => {
    if (timers[id - 1]) timers[id - 1].cleared = true;
  };
  try {
    let opened = 0;
    let errors = 0;
    const conn = connectEvents(
      {
        onOpen: () => {
          opened += 1;
        },
        onError: () => {
          errors += 1;
        },
      },
      { retryDelayMs: 500, maxRetryDelayMs: 1500 },
    );
    const first = es.sources[0];
    first.emit('error');
    assert.equal(errors, 1);
    assert.equal(first.closed, true);
    assert.equal(es.sources.length, 1, '重连必须经退避定时器，不能立即重开');
    assert.equal(timers.length, 1);
    assert.equal(timers[0].delay, 500);

    timers[0].fn();
    assert.equal(es.sources.length, 2);
    es.sources[1].emit('open');
    assert.equal(opened, 1);

    es.sources[1].emit('error');
    assert.equal(timers.length, 2);
    assert.equal(timers[1].delay, 500, '重连成功后退避复位为初始值');
    timers[1].fn();
    es.sources[2].emit('error');
    assert.equal(timers.length, 3);
    assert.equal(timers[2].delay, 1000);
    timers[2].fn();
    es.sources[3].emit('error');
    assert.equal(timers.length, 4);
    assert.equal(timers[3].delay, 1500);
    timers[3].fn();
    es.sources[4].emit('error');
    assert.equal(timers.length, 5);
    assert.equal(timers[4].delay, 1500, '退避延迟封顶');

    conn.unsubscribe();
    assert.equal(timers[4].cleared, true, '停止监听要清理挂起的重连定时器');
    assert.equal(es.sources[4].closed, true);
    assert.equal(es.sources.length, 5, '取消后不应再重连');
  } finally {
    globalThis.setTimeout = originalSetTimeout;
    globalThis.clearTimeout = originalClearTimeout;
    es.restore();
  }
});

test('sse: 关闭自动重连时出错只回调一次并关闭当前连接', () => {
  const es = installEventSourceMock();
  try {
    let errors = 0;
    const conn = connectEvents(
      {
        onError: () => {
          errors += 1;
        },
      },
      { reconnect: false },
    );
    es.sources[0].emit('error');
    assert.equal(errors, 1);
    assert.equal(es.sources[0].closed, true);
    assert.equal(es.sources.length, 1);
    conn.unsubscribe();
  } finally {
    es.restore();
  }
});

// ---------- 接线静态边界 ----------

test('接线: 更新 context 依赖 launcherUpdateSignal 触发 GET，加载/重连/事件/保存共用同一对账入口', () => {
  const context = readSource('web/src/state/LauncherUpdateContext.tsx');
  assert.match(context, /const { launcherUpdateSignal, connected, connectionLost } = useLauncher()/);
  assert.match(context, /api\.getLauncherUpdate\(\)/);
  assert.match(context, /useEffect\(\(\) => \{\s*void reconcile\(\)\s*\}, \[launcherUpdateSignal, reconcile\]\)/);
  assert.match(context, /connectionLost/);
  assert.match(context, /clearError/);
  assert.match(context, /refresh,/);
});

test('接线: 更新 context 不本地定时推进下载/安装/回滚，不自动 start，不改 DSH 升级状态', () => {
  const context = readSource('web/src/state/LauncherUpdateContext.tsx');
  assert.equal(/setInterval\s*\(/.test(context), false);
  assert.equal(/setTimeout\s*\(/.test(context), false);
  assert.equal(context.includes('localStorage'), false);
  assert.equal(context.includes('api.startUpgrade'), false);
  assert.equal(context.includes('startUpgrade'), false);
  assert.equal(context.includes('useLauncher().upgrade'), false);
  // startLauncherUpdate 只在显式用户动作 startUpdate 中出现一次，不在任何错误处理/effect 中自动调用。
  assert.equal(context.split('api.startLauncherUpdate').length - 1, 1);
  assert.equal(/startUpdate\s*\(/.test(context), false, 'Provider 内部不自动调用 startUpdate');
  const catchBlocks = context.match(/catch\s*(?:\([^)]*\))?\s*\{/g) ?? [];
  assert.ok(catchBlocks.length >= 1);
  for (const match of context.matchAll(/catch\s*(?:\([^)]*\))?\s*\{[\s\S]*?\n\s*\}/g)) {
    assert.equal(match[0].includes('startLauncherUpdate'), false, '失败分支不得自动发起新 start');
    assert.equal(match[0].includes('setInterval'), false);
  }
  // 只有显式动作和重试才调用动作型 API，清错误不会发请求。
  assert.match(context, /const checkNow = useCallback/);
  assert.match(context, /const ignoreCandidate = useCallback/);
  assert.match(context, /const startUpdate = useCallback/);
});

test('接线: LauncherContext 在保存配置、launcher-update 事件与 SSE open/重连后递增对账信号', () => {
  const launcher = readSource('web/src/state/LauncherContext.tsx');
  assert.match(launcher, /launcherUpdateSignal: number/);
  assert.match(launcher, /const \[launcherUpdateSignal, setLauncherUpdateSignal\] = useState\(0\)/);
  assert.match(launcher, /onLauncherUpdate: \(\) => setLauncherUpdateSignal\(\(value\) => value \+ 1\)/);
  assert.match(launcher, /onOpen: \(\) => \{[\s\S]*?setLauncherUpdateSignal\(\(value\) => value \+ 1\)/);
  const saveStart = launcher.indexOf('const saveConfig = useCallback');
  assert.ok(saveStart > 0);
  const saveEnd = launcher.indexOf('const startUpgradeFlow', saveStart);
  const saveBlock = launcher.slice(saveStart, saveEnd);
  const putIndex = saveBlock.indexOf('api.putConfig(next)');
  const signalIndex = saveBlock.indexOf('setLauncherUpdateSignal');
  assert.ok(putIndex >= 0);
 assert.ok(signalIndex > putIndex, '配置保存成功后才递增更新刷新信号');
  assert.match(launcher, /const value: LauncherContextValue = \{[\s\S]*?launcherUpdateSignal,[\s\S]*?\}/);
});

test('接线: App 在 LauncherProvider 内挂独立 LauncherUpdateProvider，且 api 源码只提醒不对事件拉取', () => {
  const app = readSource('web/src/App.tsx');
  assert.match(app, /<LauncherUpdateProvider>\s*<AppContent \/>\s*<\/LauncherUpdateProvider>/);
  const main = readSource('web/src/main.tsx');
  assert.match(main, /<LauncherProvider>[\s\S]*?<App \/>[\s\S]*?<\/LauncherProvider>/);

  const apiSource = readSource('web/src/lib/api.ts');
  assert.match(apiSource, /es\.addEventListener\('launcher-update', handleLauncherUpdate\)/);
  assert.match(apiSource, /const handleLauncherUpdate = \(\) => \{\s*handlers\.onLauncherUpdate\?\.\(\)\s*\}/);
  assert.match(apiSource, /es\.addEventListener\('open', handleOpen\)/);
  assert.match(apiSource, /handlers\.onOpen\?\.\(\)/);
  assert.match(apiSource, /source\.removeEventListener\('launcher-update', handleLauncherUpdate\)/);
});
