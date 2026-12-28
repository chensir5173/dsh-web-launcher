// tests/window-state.test.mjs — 窗口关闭前端纯模型测试（node:test，直接导入 TS，零依赖）。
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  EXIT_RETENTION_TEXT,
  HOST_TOKEN_GLOBAL,
  HOST_TOKEN_HEADER,
  acceptWindowSnapshot,
  exitRetentionCopy,
  hasHostBridge,
  hostTokenHeaders,
  initialClosePromptDraft,
  initialWindowBridgeState,
  openClosePromptDraft,
  readHostToken,
  setClosePromptRemember,
  settleClosePrompt,
  settleExitGuard,
  syncClosePromptDraft,
} from '../web/src/lib/windowBridge.ts';
import { DEFAULT_CONFIG } from '../web/src/lib/defaults.ts';

const OP = (id, extra = {}) => ({
  id,
  kind: 'upgrade',
  title: `升级 ${id}`,
  detail: '正在安装更新',
  status: 'running',
  ...extra,
});

const GUARD = (id, operations = [OP('op-1')]) => ({ id, operations });

function makeSnapshot(overrides = {}) {
  return {
    visibility: 'visible',
    closePrompt: null,
    exitGuard: null,
    effectiveConfig: { ...DEFAULT_CONFIG },
    dsh: { state: 'running', url: 'http://127.0.0.1:4001/' },
    ...overrides,
  };
}

const PROMPT = (id) => makeSnapshot({ closePrompt: { id } });
const GUARD_STATE = (id, operations) => makeSnapshot({ exitGuard: GUARD(id, operations) });

test('defaults: closeWindowAction 缺省 ask，keepDshOnExit 缺省 false', () => {
  assert.equal(DEFAULT_CONFIG.closeWindowAction, 'ask');
  assert.equal(DEFAULT_CONFIG.keepDshOnExit, false);
});

test('token: 只有注入的非空字符串才被认作宿主凭据', () => {
  assert.equal(readHostToken({}), null);
  assert.equal(readHostToken(null), null);
  assert.equal(readHostToken('not-an-object'), null);
  assert.equal(readHostToken({ __LAUNCHER_HOST_TOKEN__: '' }), null);
  assert.equal(readHostToken({ __LAUNCHER_HOST_TOKEN__: '   ' }), null);
  assert.equal(readHostToken({ __LAUNCHER_HOST_TOKEN__: 42 }), null);
  assert.equal(readHostToken({ __LAUNCHER_HOST_TOKEN__: {} }), null);
  assert.equal(readHostToken({ __LAUNCHER_HOST_TOKEN__: '  abc123  ' }), 'abc123');
  assert.equal(readHostToken({ [HOST_TOKEN_GLOBAL]: 'deadbeef' }), 'deadbeef');
  assert.equal(readHostToken(), null, 'Node 里没有注入 token，应视为无宿主桥');
  assert.equal(hasHostBridge({}), false);
  assert.equal(hasHostBridge({ __LAUNCHER_HOST_TOKEN__: 'x' }), true);
});

test('token header: 仅 X-Launcher-Host-Token 一个头，无凭据则空对象', () => {
  assert.equal(HOST_TOKEN_HEADER, 'X-Launcher-Host-Token');
  assert.deepEqual(hostTokenHeaders('abc123'), { 'X-Launcher-Host-Token': 'abc123' });
  assert.deepEqual(hostTokenHeaders('  abc123 '), { 'X-Launcher-Host-Token': 'abc123' });
  assert.deepEqual(hostTokenHeaders(null), {});
  assert.deepEqual(hostTokenHeaders(''), {});
  assert.deepEqual(hostTokenHeaders('   '), {});
  assert.deepEqual(hostTokenHeaders(undefined), {});
  assert.deepEqual(Object.keys(hostTokenHeaders('t')), [HOST_TOKEN_HEADER]);
});

test('去重：同 prompt id 的重复快照不递增 promptEpoch（不重复展示）', () => {
  let s = initialWindowBridgeState();
  assert.equal(s.snapshot, null);
  assert.equal(s.promptEpoch, 0);
  assert.deepEqual(s.retiredPromptIds, []);

  const first = PROMPT('p1');
  s = acceptWindowSnapshot(s, first);
  assert.equal(s.snapshot, first);
  assert.equal(s.snapshot.closePrompt.id, 'p1');
  assert.equal(s.promptEpoch, 1);

  // 同一 id 再来两次（含 dsh 实况变化的新对象）仍是一个 prompt、不新开。
  s = acceptWindowSnapshot(s, PROMPT('p1'));
  assert.equal(s.promptEpoch, 1);
  const changed = makeSnapshot({
    closePrompt: { id: 'p1' },
    dsh: { state: 'stopped', url: null },
  });
  s = acceptWindowSnapshot(s, changed);
  assert.equal(s.promptEpoch, 1);
  assert.equal(s.snapshot.closePrompt.id, 'p1');
  assert.deepEqual(s.snapshot.dsh, { state: 'stopped', url: null });
  assert.deepEqual(s.retiredPromptIds, []);
});

test('去重：同 guard id 的进度更新可见，但 guardEpoch 不变', () => {
  let s = acceptWindowSnapshot(
    initialWindowBridgeState(),
    GUARD_STATE('g1', [OP('op-1', { completed: 1, total: 10 })]),
  );
  assert.equal(s.guardEpoch, 1);
  assert.equal(s.snapshot.exitGuard.id, 'g1');

  s = acceptWindowSnapshot(s, GUARD_STATE('g1', [OP('op-1', { completed: 5, total: 10 })]));
  assert.equal(s.guardEpoch, 1);
  assert.equal(s.snapshot.exitGuard.operations[0].completed, 5);
  assert.deepEqual(s.retiredGuardIds, []);
});

test('旧 id：被新 prompt 取代的旧快照整份忽略，不能复现旧弹框', () => {
  let s = acceptWindowSnapshot(initialWindowBridgeState(), PROMPT('p1'));
  s = acceptWindowSnapshot(s, PROMPT('p2'));
  assert.equal(s.snapshot.closePrompt.id, 'p2');
  assert.equal(s.promptEpoch, 2);
  assert.deepEqual(s.retiredPromptIds, ['p1']);

  const stale = makeSnapshot({ closePrompt: { id: 'p1' }, visibility: 'hiddenToTray' });
  const after = acceptWindowSnapshot(s, stale);
  assert.equal(after, s, '带旧 id 的快照应原样返回当前状态');
  assert.equal(after.snapshot.closePrompt.id, 'p2');
  assert.equal(after.snapshot.visibility, 'visible', '旧快照里的其它字段也不能覆盖');
});

test('旧 id：prompt 消失后，迟到的同 id 快照不会让弹框复活', () => {
  let s = acceptWindowSnapshot(initialWindowBridgeState(), PROMPT('p1'));
  s = acceptWindowSnapshot(s, makeSnapshot());
  assert.equal(s.snapshot.closePrompt, null);
  assert.equal(s.promptEpoch, 1);
  assert.deepEqual(s.retiredPromptIds, ['p1']);

  const late = acceptWindowSnapshot(s, PROMPT('p1'));
  assert.equal(late, s);
  assert.equal(late.snapshot.closePrompt, null);
  assert.equal(late.promptEpoch, 1);
});

test('旧 id：被新 guard id 取代或消失的 guard 快照被忽略', () => {
  let s = acceptWindowSnapshot(initialWindowBridgeState(), GUARD_STATE('g1'));
  s = acceptWindowSnapshot(s, GUARD_STATE('g2'));
  assert.equal(s.guardEpoch, 2);
  assert.equal(s.snapshot.exitGuard.id, 'g2');
  assert.deepEqual(s.retiredGuardIds, ['g1']);
  assert.equal(acceptWindowSnapshot(s, GUARD_STATE('g1')), s);

  s = acceptWindowSnapshot(s, makeSnapshot());
  assert.equal(s.snapshot.exitGuard, null);
  assert.deepEqual(s.retiredGuardIds, ['g1', 'g2']);
  assert.equal(acceptWindowSnapshot(s, GUARD_STATE('g1')), s);
  assert.equal(acceptWindowSnapshot(s, GUARD_STATE('g2')), s);
});

test('重连覆盖：新 GET 完整取代旧 visibility/config/dsh 并展示新 id', () => {
  let s = acceptWindowSnapshot(
    initialWindowBridgeState(),
    makeSnapshot({
      closePrompt: { id: 'p1' },
      visibility: 'visible',
      effectiveConfig: { ...DEFAULT_CONFIG, keepDshOnExit: true },
      dsh: { state: 'starting', url: null },
    }),
  );
  assert.equal(s.promptEpoch, 1);

  const reconnected = makeSnapshot({
    visibility: 'hiddenToTray',
    closePrompt: null,
    exitGuard: GUARD('g1', [OP('up-1', { completed: 3, total: 7 })]),
    effectiveConfig: { ...DEFAULT_CONFIG, closeWindowAction: 'minimize', keepDshOnExit: false },
    dsh: { state: 'stopped', url: null },
  });
  s = acceptWindowSnapshot(s, reconnected);
  assert.equal(s.snapshot, reconnected);
  assert.equal(s.snapshot.visibility, 'hiddenToTray');
  assert.equal(s.snapshot.effectiveConfig.closeWindowAction, 'minimize');
  assert.equal(s.snapshot.effectiveConfig.keepDshOnExit, false);
  assert.deepEqual(s.snapshot.dsh, { state: 'stopped', url: null });
  assert.equal(s.snapshot.closePrompt, null);
  assert.equal(s.snapshot.exitGuard.id, 'g1');
  assert.equal(s.promptEpoch, 1);
  assert.equal(s.guardEpoch, 1);
  assert.deepEqual(s.retiredPromptIds, ['p1']);

  // 重连再次拿到同一 guard id：不重复展示，但新进度要覆盖。
  const sameGuard = makeSnapshot({
    ...reconnected,
    exitGuard: GUARD('g1', [OP('up-1', { completed: 6, total: 7 })]),
  });
  s = acceptWindowSnapshot(s, sameGuard);
  assert.equal(s.guardEpoch, 1);
  assert.equal(s.snapshot.exitGuard.operations[0].completed, 6);

  // 下一次重连变成新 prompt id：旧 guard 退役，新 prompt 递增展示。
  s = acceptWindowSnapshot(s, PROMPT('p2'));
  assert.equal(s.promptEpoch, 2);
  assert.equal(s.guardEpoch, 1);
  assert.deepEqual(s.retiredGuardIds, ['g1']);
  assert.equal(s.snapshot.closePrompt.id, 'p2');
  assert.equal(s.snapshot.exitGuard, null);
});

test('settle prompt: 成功响应后立即隐藏并记录旧 id，迟到快照不再展示', () => {
  const before = acceptWindowSnapshot(initialWindowBridgeState(), PROMPT('p1'));
  const settled = settleClosePrompt(before, 'p1');
  assert.equal(settled.snapshot.closePrompt, null);
  assert.equal(settled.promptEpoch, 1);
  assert.deepEqual(settled.retiredPromptIds, ['p1']);
  assert.equal(before.snapshot.closePrompt.id, 'p1', '不得修改旧状态');
  assert.deepEqual(before.retiredPromptIds, []);
  assert.equal(settleClosePrompt(settled, 'p1'), settled, '重复 settle 幂等');
  assert.equal(acceptWindowSnapshot(settled, PROMPT('p1')), settled);

  // 成功退出关闭询问后出现退出守卫：重新开始显示一个 guard。
  const guarded = acceptWindowSnapshot(settled, GUARD_STATE('g1'));
  assert.equal(guarded.guardEpoch, 1);
  assert.equal(guarded.promptEpoch, 1);
  assert.equal(guarded.snapshot.exitGuard.id, 'g1');
});

test('settle guard: 确认或取消成功后的旧 id 不再显示，重复 settle 幂等', () => {
  const before = acceptWindowSnapshot(initialWindowBridgeState(), GUARD_STATE('g1'));
  const settled = settleExitGuard(before, 'g1');
  assert.equal(settled.snapshot.exitGuard, null);
  assert.equal(settled.guardEpoch, 1);
  assert.deepEqual(settled.retiredGuardIds, ['g1']);
  assert.equal(before.snapshot.exitGuard.id, 'g1', '不得修改旧状态');
  assert.equal(settleExitGuard(settled, 'g1'), settled);
  assert.equal(acceptWindowSnapshot(settled, GUARD_STATE('g1')), settled);
  assert.equal(settled.snapshot.exitGuard, null);
});

test('exitRetentionCopy: keep=true + Running + 非空 URL 才承诺继续在后台运行', () => {
  const c = exitRetentionCopy(true, { state: 'running', url: 'http://127.0.0.1:4001/' });
  assert.equal(c.kind, 'retained');
  assert.equal(c.retained, true);
  assert.equal(c.text, EXIT_RETENTION_TEXT.retained);
  assert.match(c.text, /继续在后台运行/);
});

test('exitRetentionCopy: keep=true 但未就绪明示无可保留，不承诺后台继续运行', () => {
  const cases = [
    { state: 'running', url: null },
    { state: 'running', url: '' },
    { state: 'running', url: '   ' },
    { state: 'starting', url: 'http://127.0.0.1:4001/' },
    { state: 'stopped', url: 'http://127.0.0.1:4001/' },
    { state: 'stopping', url: 'http://127.0.0.1:4001/' },
    { state: 'error', url: 'http://127.0.0.1:4001/' },
  ];
  for (const dsh of cases) {
    const c = exitRetentionCopy(true, dsh);
    assert.equal(c.kind, 'not-ready', JSON.stringify(dsh));
    assert.equal(c.retained, false, JSON.stringify(dsh));
    assert.equal(c.text, EXIT_RETENTION_TEXT.notReady);
    assert.match(c.text, /没有可保留的运行中 dsh/);
    assert.doesNotMatch(c.text, /继续在后台运行/);
  }
});

test('exitRetentionCopy: keep=false 时无论 dsh 状态都随启动器停止', () => {
  for (const state of ['stopped', 'starting', 'running', 'stopping', 'error']) {
    for (const url of [null, '', 'http://127.0.0.1:4001/']) {
      const c = exitRetentionCopy(false, { state, url });
      assert.equal(c.kind, 'stopped', state + ' ' + url);
      assert.equal(c.retained, false);
      assert.equal(c.text, EXIT_RETENTION_TEXT.stopped);
      assert.match(c.text, /随启动器停止/);
      assert.doesNotMatch(c.text, /继续在后台运行/);
    }
  }
});

test('exitRetentionCopy: 只有 keep=true/running/non-blank URL 一个组合 retained=true', () => {
  for (const keep of [false, true]) {
    for (const state of ['stopped', 'starting', 'running', 'stopping', 'error']) {
      for (const url of [null, '', '   ', 'http://127.0.0.1:4001/']) {
        const c = exitRetentionCopy(keep, { state, url });
        const expected = keep && state === 'running' && typeof url === 'string' && url.trim().length > 0;
        assert.equal(c.retained, expected, `${keep}/${state}/${url}`);
        if (expected) assert.equal(c.kind, 'retained');
        else assert.notEqual(c.kind, 'retained');
      }
    }
  }
});

test('remember: promptId 变化时重置为未勾选，同 id 保持草稿', () => {
  let draft = openClosePromptDraft('p1');
  assert.deepEqual(draft, { promptId: 'p1', remember: false });
  draft = setClosePromptRemember(draft, true);
  assert.equal(draft.remember, true);
  assert.equal(syncClosePromptDraft(draft, 'p1'), draft, '同 id 不重置也不新建对象');
  assert.deepEqual(syncClosePromptDraft(draft, 'p2'), { promptId: 'p2', remember: false });
  assert.deepEqual(syncClosePromptDraft(draft, null), { promptId: null, remember: false });
});

test('remember: 关闭后重新打开（即便同一 prompt id）从未勾选开始', () => {
  let draft = setClosePromptRemember(openClosePromptDraft('p1'), true);
  draft = syncClosePromptDraft(draft, null);
  assert.equal(draft.remember, false);
  draft = syncClosePromptDraft(draft, 'p1');
  assert.deepEqual(draft, { promptId: 'p1', remember: false });
  assert.deepEqual(openClosePromptDraft('p1'), { promptId: 'p1', remember: false });
});

test('remember: 未打开时不可勾选；状态更新不修改原对象', () => {
  const closed = initialClosePromptDraft();
  assert.deepEqual(closed, { promptId: null, remember: false });
  assert.equal(setClosePromptRemember(closed, true), closed);
  const unchecked = openClosePromptDraft('p1');
  const checked = setClosePromptRemember(unchecked, true);
  assert.equal(checked.remember, true);
  assert.equal(unchecked.remember, false, '不得修改原草稿');
  assert.equal(setClosePromptRemember(checked, true), checked, '同值不改对象');
  assert.deepEqual(setClosePromptRemember(checked, false), { promptId: 'p1', remember: false });
});

test('reducer 不修改传入的快照或旧状态', () => {
  const oldSnapshot = PROMPT('p1');
  const oldCopy = structuredClone(oldSnapshot);
  const state = acceptWindowSnapshot(initialWindowBridgeState(), oldSnapshot);
  const next = PROMPT('p2');
  const nextCopy = structuredClone(next);
  const after = acceptWindowSnapshot(state, next);
  settleClosePrompt(after, 'p2');
  assert.deepEqual(oldSnapshot, oldCopy);
  assert.deepEqual(next, nextCopy);
  assert.deepEqual(state.retiredPromptIds, []);
  assert.deepEqual(after.retiredPromptIds, ['p1']);
  assert.equal(state.snapshot.closePrompt.id, 'p1');
  assert.equal(after.snapshot.closePrompt.id, 'p2');
});
