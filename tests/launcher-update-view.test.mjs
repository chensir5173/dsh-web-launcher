// tests/launcher-update-view.test.mjs — CR-12 启动器更新横幅/侧栏/详情/进度结果纯映射与源码边界测试（node:test）。
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  formatLauncherUpdatePackageSize,
  launcherUpdatePlatformLabel,
  resolveLauncherUpdateBannerView,
  resolveLauncherUpdateDetailView,
  resolveLauncherUpdateProgressView,
  resolveLauncherUpdateResultState,
  resolveLauncherUpdateSidebarView,
} from '../web/src/lib/launcherUpdateView.ts';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const readSource = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

function makeSnapshot(overrides = {}) {
  return {
    schemaVersion: 1,
    instanceId: 'inst-1',
    currentVersion: '0.3.1',
    platform: 'macos-arm64',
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
    version: '0.4.0',
    tag: 'v0.4.0',
    publishedAt: '2026-12-20T00:00:00Z',
    notes: '## 更新内容\n- 修复若干问题',
    package: { file: 'dsh-web-launcher-0.4.0-macos-arm64.zip', size: 19 * 1024 * 1024, sha256: 'ab'.repeat(32) },
    releasePageUrl: 'https://github.com/ChenSir5173/dsh-web-launcher/releases/tag/v0.4.0',
    missingPlatformReason: null,
    ignored: false,
    canStart: true,
    ...overrides,
  };
}

function makeProgress(overrides = {}) {
  return {
    transactionId: 'tx-1',
    version: '0.4.0',
    phase: 'downloading',
    detail: '正在下载更新包…',
    completed: 12 * 1024 * 1024,
    total: 19 * 1024 * 1024,
    cancellable: true,
    ...overrides,
  };
}

function makeResult(overrides = {}) {
  return {
    transactionId: 'tx-1',
    version: '0.4.0',
    outcome: 'failed',
    phase: 'rollback-replace',
    message: '替换安装文件失败',
    at: '2026-12-25T00:00:00Z',
    ...overrides,
  };
}

function readySnapshot(candidateOverrides = {}, snapshotOverrides = {}) {
  return makeSnapshot({ candidate: makeCandidate(candidateOverrides), ...snapshotOverrides });
}

// ---------------- 版本与平台展示 ----------------

test('平台标签与安装包大小按确认稿格式化，缺失不编造', () => {
  assert.equal(launcherUpdatePlatformLabel('macos-arm64'), 'macOS（Apple 芯片 / arm64）');
  assert.equal(launcherUpdatePlatformLabel('macos-x64'), 'macOS（Intel / x64）');
  assert.equal(launcherUpdatePlatformLabel('windows-x64'), 'Windows（x64）');
  assert.equal(launcherUpdatePlatformLabel('linux-x64'), 'linux-x64');
  assert.equal(launcherUpdatePlatformLabel(''), '当前平台');
  assert.equal(formatLauncherUpdatePackageSize(19 * 1024 * 1024), '19.0 MB');
  assert.equal(formatLauncherUpdatePackageSize(1536), '0.0 MB');
  assert.equal(formatLauncherUpdatePackageSize(null), null);
  assert.equal(formatLauncherUpdatePackageSize(0), null);
  assert.equal(formatLauncherUpdatePackageSize(-1), null);
});

// ---------------- 全页横幅（只看不开始） ----------------

test('横幅：有未忽略且可执行候选时出现，只提供稍后/查看更新，不直接开始', () => {
  const view = resolveLauncherUpdateBannerView(readySnapshot(), null);
  assert.ok(view);
  assert.equal(view.version, '0.4.0');
  assert.equal(view.versionText, 'v0.4.0');
  assert.equal(view.title, '启动器有新版本');
  assert.equal(view.chip, '正式版');
  assert.deepEqual(view.actions, { postpone: '稍后', view: '查看更新' });
  assert.equal(view.ariaLabel, '发现启动器新版本');
});

test('横幅：无快照/无候选/已忽略/不可开始/活动进度时不出现', () => {
  assert.equal(resolveLauncherUpdateBannerView(null, null), null);
  assert.equal(resolveLauncherUpdateBannerView(makeSnapshot(), null), null);
  assert.equal(resolveLauncherUpdateBannerView(readySnapshot({ ignored: true }), null), null);
  assert.equal(resolveLauncherUpdateBannerView(readySnapshot({ canStart: false }), null), null);
  assert.equal(
    resolveLauncherUpdateBannerView(readySnapshot({}, { progress: makeProgress() }), null),
    null,
  );
});

test('横幅：稍后只隐藏当前实例同版本，换版本重新出现；忽略后消失', () => {
  assert.equal(resolveLauncherUpdateBannerView(readySnapshot(), '0.4.0'), null);
  assert.ok(resolveLauncherUpdateBannerView(readySnapshot(), '0.1.0'));
  assert.ok(resolveLauncherUpdateBannerView(readySnapshot(), null));
  assert.equal(resolveLauncherUpdateBannerView(readySnapshot({ ignored: true }), null), null);
});

// ---------------- 侧栏标记（稍后后仍保留） ----------------

test('侧栏标记：稍后仍保留，只有忽略/不可执行才消失', () => {
  const visible = resolveLauncherUpdateSidebarView(readySnapshot(), '0.4.0');
  assert.ok(visible);
  assert.equal(visible.currentVersionText, 'v0.3.1');
  assert.equal(visible.markerVisible, true);
  assert.equal(visible.updateVersionText, 'v0.4.0');
  assert.equal(visible.markerLabel, '可更新至 v0.4.0');
  const noPostpone = resolveLauncherUpdateSidebarView(readySnapshot(), null);
  assert.equal(noPostpone.markerVisible, true);
  const ignored = resolveLauncherUpdateSidebarView(readySnapshot({ ignored: true }), null);
  assert.equal(ignored.markerVisible, false);
  assert.equal(ignored.markerLabel, null);
  const blocked = resolveLauncherUpdateSidebarView(readySnapshot({ canStart: false }), null);
  assert.equal(blocked.markerVisible, false);
  const busy = resolveLauncherUpdateSidebarView(readySnapshot({}, { progress: makeProgress() }), null);
  assert.equal(busy.markerVisible, false);
  assert.equal(resolveLauncherUpdateSidebarView(null, null), null);
});

// ---------------- 详情 5 状态 ----------------

test('详情 ready：5 态之一，立即更新可用、忽略/稍后可用、提示 dsh 保持运行', () => {
  const view = resolveLauncherUpdateDetailView(readySnapshot(), { dshState: 'running' });
  assert.ok(view);
  assert.equal(view.state, 'ready');
  assert.equal(view.title, '发现启动器新版本');
  assert.equal(view.subtitle, 'DSH Web Launcher v0.4.0 · 正式版');
  assert.equal(view.currentVersionText, 'v0.3.1');
  assert.equal(view.latestVersionText, 'v0.4.0');
  assert.equal(view.platformLabel, 'macOS（Apple 芯片 / arm64）');
  assert.equal(view.packageSizeText, '19.0 MB');
  assert.equal(view.publishedAtText, '2026-12-20 发布');
  assert.equal(view.alert, null);
  assert.equal(view.handoff.tone, 'ready');
  assert.equal(view.handoff.title, '更新期间 dsh 保持运行');
  assert.equal(view.actions.ignore.visible, true);
  assert.equal(view.actions.ignore.disabled, false);
  assert.equal(view.actions.postpone.visible, true);
  assert.equal(view.actions.start.disabled, false);
  assert.equal(view.actions.start.loading, false);
  assert.equal(view.actions.openRelease.visible, false);
});

test('详情 no-dsh：dsh 已停止/出错时展示无运行中 dsh 提示', () => {
  const stopped = resolveLauncherUpdateDetailView(readySnapshot(), { dshState: 'stopped' });
  assert.ok(stopped);
  assert.equal(stopped.state, 'no-dsh');
  assert.equal(stopped.handoff.tone, 'no-dsh');
  assert.equal(stopped.handoff.title, '当前没有运行中的 dsh');
  assert.equal(stopped.actions.start.disabled, false);
  const errored = resolveLauncherUpdateDetailView(readySnapshot(), { dshState: 'error' });
  assert.equal(errored.state, 'no-dsh');
});

test('详情 blocked-op：服务端阻止原因原样展示，立即更新禁用且不排队', () => {
  const message = '正在升级 @deepseek-ai/dsh 至 0.1.8，请稍后再试。';
  const snapshot = readySnapshot({}, { blockedReason: { kind: 'blocked-op', message } });
  const view = resolveLauncherUpdateDetailView(snapshot, { dshState: 'running' });
  assert.ok(view);
  assert.equal(view.state, 'blocked-op');
  assert.equal(view.alert.kind, 'blocked-op');
  assert.equal(view.alert.message, message);
  assert.match(view.alert.title, /现在不能更新/);
  assert.equal(view.actions.start.disabled, true);
  assert.equal(view.actions.start.loading, false);
  assert.equal(view.actions.ignore.visible, false);
  assert.equal(view.actions.postpone.visible, true);
  assert.equal(view.actions.openRelease.visible, false);
});

test('详情 blocked-dsh：kind 决定状态，展示服务端原因，按钮禁用', () => {
  const message = 'dsh 正在启动，请等待状态稳定。';
  const snapshot = readySnapshot({}, { blockedReason: { kind: 'blocked-dsh', message } });
  const view = resolveLauncherUpdateDetailView(snapshot, { dshState: 'starting' });
  assert.ok(view);
  assert.equal(view.state, 'blocked-dsh');
  assert.equal(view.alert.kind, 'blocked-dsh');
  assert.equal(view.alert.message, message);
  assert.match(view.alert.title, /dsh 正在启动或停止/);
  assert.equal(view.actions.start.disabled, true);
  assert.equal(view.actions.ignore.visible, false);
});

test('详情 missing-pkg：缺包优先于阻止原因，发布页外链仅安全 URL 可用', () => {
  const missing = readySnapshot({
    package: null,
    missingPlatformReason: 'GitHub Release v0.4.0 未包含 macos-arm64 安装包',
  });
  const view = resolveLauncherUpdateDetailView(missing, { dshState: 'running' });
  assert.ok(view);
  assert.equal(view.state, 'missing-pkg');
  assert.equal(view.alert.kind, 'missing-pkg');
  assert.equal(view.alert.message, 'GitHub Release v0.4.0 未包含 macos-arm64 安装包');
  assert.match(view.alert.title, /暂未提供当前平台的安装包/);
  assert.equal(view.packageSizeText, null);
  assert.equal(view.actions.start.disabled, true);
  assert.equal(view.actions.ignore.visible, true);
  assert.equal(view.actions.openRelease.visible, true);
  assert.equal(view.actions.openRelease.disabled, false);
  assert.equal(view.actions.openRelease.url, 'https://github.com/ChenSir5173/dsh-web-launcher/releases/tag/v0.4.0');

  const withBlocked = readySnapshot(
    { package: null },
    { blockedReason: { kind: 'blocked-op', message: '升级进行中' } },
  );
  assert.equal(resolveLauncherUpdateDetailView(withBlocked, { dshState: 'running' }).state, 'missing-pkg');

  const unsafe = readySnapshot({ package: null, releasePageUrl: 'javascript:alert(1)' });
  const unsafeView = resolveLauncherUpdateDetailView(unsafe, { dshState: 'running' });
  assert.equal(unsafeView.actions.openRelease.url, null);
  assert.equal(unsafeView.actions.openRelease.disabled, true);
});

test('详情：无候选/已忽略/无快照/进度中返回 null，不显示假详情', () => {
  assert.equal(resolveLauncherUpdateDetailView(null), null);
  assert.equal(resolveLauncherUpdateDetailView(makeSnapshot(), { dshState: 'running' }), null);
  assert.equal(resolveLauncherUpdateDetailView(readySnapshot({ ignored: true }), { dshState: 'running' }), null);
  assert.equal(
    resolveLauncherUpdateDetailView(readySnapshot({}, { progress: makeProgress() }), { dshState: 'running' }),
    null,
  );
});

test('详情 canStart=false 且无 blockedReason：通用禁用，不编造原因；pending 时禁用全部动作', () => {
  const view = resolveLauncherUpdateDetailView(readySnapshot({ canStart: false }), { dshState: 'running' });
  assert.equal(view.state, 'blocked-op');
  assert.equal(view.alert.message, null);
  assert.equal(view.actions.start.disabled, true);
  const pendingView = resolveLauncherUpdateDetailView(readySnapshot(), {
    dshState: 'running',
    pendingAction: 'start',
  });
  assert.equal(pendingView.actions.start.disabled, true);
  assert.equal(pendingView.actions.start.loading, true);
  assert.equal(pendingView.actions.ignore.disabled, true);
  assert.equal(pendingView.dismissable, true);
});

// ---------------- 进度 2 态 ----------------

test('进度 downloading：百分比只由 completed/total 计算，缺字节时不给假数字', () => {
  const snapshot = readySnapshot({}, { progress: makeProgress() });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.ok(view);
  assert.equal(view.kind, 'progress');
  assert.equal(view.state, 'downloading');
  assert.equal(view.title, '正在下载更新');
  assert.equal(view.progress.percent, 63);
  assert.equal(view.progress.trackValueNow, 63);
  assert.equal(view.progress.byteMeta, '12.0 / 19.0 MB');
  assert.equal(view.progress.steps[0].status, 'active');
  assert.equal(view.progress.steps[0].icon, 'spin');
  assert.equal(view.result, null);
  assert.equal(view.footer.dismissable, false);
  assert.equal(view.footer.buttons[0].kind, 'busy');
  assert.equal(view.footer.buttons[0].disabled, true);

  const unknown = resolveLauncherUpdateProgressView(
    readySnapshot({}, { progress: makeProgress({ completed: null, total: null }) }),
  );
  assert.equal(unknown.progress.percent, null);
  assert.equal(unknown.progress.trackValueNow, null);
  assert.equal(unknown.progress.byteMeta, null);
  assert.equal(unknown.progress.trackValueText, '正在下载更新包…');

  const phaseUnknown = resolveLauncherUpdateProgressView(readySnapshot({}, { progress: makeProgress({ phase: 'starting' }) }));
  assert.equal(phaseUnknown.state, 'downloading');
  const duringVerifyPhaseOther = resolveLauncherUpdateProgressView(
    readySnapshot({}, { progress: makeProgress({ phase: 'replacing' }) }),
  );
  assert.equal(duringVerifyPhaseOther.state, 'downloading');
});

test('进度 verifying：只读服务端 phase，不显示假取消按钮', () => {
  const snapshot = readySnapshot({}, { progress: makeProgress({ phase: 'verifying' }) });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.ok(view);
  assert.equal(view.state, 'verifying');
  assert.equal(view.title, '正在校验并准备交接');
  assert.equal(view.progress.percent, 100);
  assert.equal(view.progress.percentAriaLabel, '正在校验');
  assert.equal(view.progress.fillTone, 'done');
  assert.equal(view.progress.steps[0].status, 'done');
  assert.equal(view.progress.steps[1].status, 'active');
  assert.equal(view.progress.steps[1].icon, 'spin');
  assert.equal(view.footer.dismissable, false);
  assert.equal(view.footer.buttons.length, 1);
  assert.equal(view.footer.buttons[0].kind, 'busy');
  assert.ok(!view.footer.buttons.some((b) => /取消/.test(b.label)));
});

test('进度：progress.phase 出现 rollback/success 字样也不得映射为回滚或成功结果', () => {
  for (const phase of ['rollback-replace', 'rollback-start', 'success', 'fallback', 'aborted']) {
    const view = resolveLauncherUpdateProgressView(readySnapshot({}, { progress: makeProgress({ phase }) }));
    assert.equal(view.kind, 'progress');
    assert.equal(view.state, 'downloading');
    assert.equal(view.result, null);
  }
});

test('进度/结果：无 progress 无 result 时返回 null，不显示空弹框', () => {
  assert.equal(resolveLauncherUpdateProgressView(null), null);
  assert.equal(resolveLauncherUpdateProgressView(readySnapshot()), null);
});

// ---------------- 结果 5 态 + 通用取消/失败 ----------------

test('结果 success：已更新到新版，提供完成按钮，无假恢复按钮', () => {
  const snapshot = readySnapshot({}, {
    result: makeResult({ outcome: 'success', phase: 'success', message: '更新完成' }),
  });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.ok(view);
  assert.equal(view.kind, 'result');
  assert.equal(view.state, 'success');
  assert.equal(view.mark.tone, 'ok');
  assert.equal(view.mark.icon, 'check');
  assert.equal(view.title, '启动器已更新到 v0.4.0');
  assert.equal(view.result.rows.length, 3);
  assert.deepEqual(view.footer.buttons.map((b) => b.kind), ['done']);
  assert.equal(view.footer.dismissable, true);
  assert.equal(resolveLauncherUpdateResultState(makeResult({ outcome: 'success', phase: 'finished' })), 'success');
});

test('结果 fallback：只给关闭按钮（不伪造打开下载文件夹），位置只展示服务端 message', () => {
  const snapshot = readySnapshot({}, {
    result: makeResult({ outcome: 'success', phase: 'fallback', message: '/Users/me/Downloads/dsh-web-launcher-0.4.0.zip' }),
  });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.equal(view.state, 'fallback');
  assert.equal(view.mark.tone, 'warn');
  assert.equal(view.mark.icon, 'alert-triangle');
  assert.equal(view.title, '已下载新版本，无法自动替换');
  assert.equal(view.result.box.label, '更新包与校验清单的位置');
  assert.equal(view.result.box.value, '/Users/me/Downloads/dsh-web-launcher-0.4.0.zip');
  assert.equal(view.result.box.tag, '已校验');
  assert.deepEqual(view.footer.buttons.map((b) => b.kind), ['close']);
  assert.ok(!view.footer.buttons.some((b) => /下载文件夹/.test(b.label)));
  const noMessage = resolveLauncherUpdateProgressView(
    readySnapshot({}, { result: makeResult({ outcome: 'success', phase: 'fallback', message: '' }) }),
  );
  assert.equal(noMessage.result.box, null);
});

test('结果 rollback-replace：仅 failed+rollback-replace 才显示已回滚并保留当前版本', () => {
  const snapshot = readySnapshot({}, { result: makeResult({ outcome: 'failed', phase: 'rollback-replace' }) });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.equal(view.state, 'rollback-replace');
  assert.equal(view.mark.tone, 'err');
  assert.equal(view.title, '替换失败，已保留当前版本');
  assert.equal(view.result.rows[0].value, '写入失败，已回到上一版');
  assert.match(view.result.note, /可能原因/);
  assert.deepEqual(view.footer.buttons.map((b) => b.kind), ['logs', 'close']);
  assert.equal(view.footer.buttons[1].primary, true);
  assert.match(view.footer.buttons[1].label, /继续使用 v0\.3\.1/);
  assert.equal(
    resolveLauncherUpdateResultState(makeResult({ outcome: 'failed', phase: 'rollback-replace' })),
    'rollback-replace',
  );
  assert.notEqual(
    resolveLauncherUpdateResultState(makeResult({ outcome: 'failed', phase: 'replacing' })),
    'rollback-replace',
  );
  assert.notEqual(
    resolveLauncherUpdateResultState(makeResult({ outcome: 'success', phase: 'rollback-replace' })),
    'rollback-replace',
  );
});

test('结果 rollback-start：健康检查失败并自动回滚，dsh 保持运行', () => {
  const snapshot = readySnapshot({}, {
    result: makeResult({ outcome: 'failed', phase: 'rollback-start', message: '本地 API 无响应' }),
  });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.equal(view.state, 'rollback-start');
  assert.equal(view.mark.tone, 'err');
  assert.equal(view.title, '新版本未能启动，已自动回滚');
  assert.equal(view.result.rows[0].value, '未通过：本地 API 无响应');
  assert.equal(view.result.rows[2].value, '保持运行，已重新接管');
  assert.deepEqual(view.footer.buttons.map((b) => b.kind), ['logs', 'close']);
  assert.match(view.footer.buttons[0].label, /诊断日志/);
});

test('结果 aborted：重试按钮由快照候选/阻止原因决定可用性，禁用时原样展示服务端原因', () => {
  const aborted = makeResult({ outcome: 'failed', phase: 'aborted', message: 'handoff 失败' });
  const readyView = resolveLauncherUpdateProgressView(readySnapshot({}, { result: aborted }));
  assert.equal(readyView.state, 'aborted');
  assert.equal(readyView.title, '更新已中止，dsh 继续运行');
  assert.equal(readyView.result.box.tag, '未替换');
  assert.deepEqual(readyView.footer.buttons.map((b) => b.kind), ['later', 'retry']);
  assert.equal(readyView.footer.buttons[1].disabled, false);
  assert.equal(readyView.footer.buttons[1].disabledReason, null);

  const message = '升级或插件写入操作正在进行';
  const blockedView = resolveLauncherUpdateProgressView(
    readySnapshot({}, { result: aborted, blockedReason: { kind: 'blocked-op', message } }),
  );
  assert.equal(blockedView.state, 'aborted');
  assert.equal(blockedView.footer.buttons[1].disabled, true);
  assert.equal(blockedView.footer.buttons[1].disabledReason, message);

  const ignoredView = resolveLauncherUpdateProgressView(
    readySnapshot({ ignored: true }, { result: aborted }),
  );
  assert.equal(ignoredView.footer.buttons[1].disabled, true);
  assert.equal(ignoredView.footer.buttons[1].disabledReason, '当前候选暂不可开始更新，请稍后重新检查。');
});

test('结果 cancelled/failed：通用关闭视图，不谎报回滚或成功', () => {
  const cancelled = resolveLauncherUpdateProgressView(
    readySnapshot({}, { result: makeResult({ outcome: 'cancelled', phase: 'cancelled', message: '用户取消' }) }),
  );
  assert.equal(cancelled.state, 'cancelled');
  assert.equal(cancelled.title, '更新已取消');
  assert.deepEqual(cancelled.footer.buttons.map((b) => b.kind), ['close']);

  const failed = resolveLauncherUpdateProgressView(
    readySnapshot({}, { result: makeResult({ outcome: 'failed', phase: 'preparing', message: '准备交接失败' }) }),
  );
  assert.equal(failed.state, 'failed');
  assert.equal(failed.title, '更新未完成');
  assert.equal(failed.result.copy.before, '准备交接失败');
  assert.deepEqual(failed.footer.buttons.map((b) => b.kind), ['close']);
  assert.equal(
    resolveLauncherUpdateResultState(makeResult({ outcome: 'failed', phase: 'aborted' })),
    'aborted',
  );
  assert.equal(
    resolveLauncherUpdateResultState(makeResult({ outcome: 'success', phase: 'aborted' })),
    'failed',
  );
});

test('结果优先于进度：事务结束时 result 存在且 progress 残留时只展示结果', () => {
  const snapshot = readySnapshot({}, {
    progress: makeProgress({ phase: 'downloading' }),
    result: makeResult({ outcome: 'success', phase: 'success' }),
  });
  const view = resolveLauncherUpdateProgressView(snapshot);
  assert.equal(view.kind, 'result');
  assert.equal(view.state, 'success');
  assert.equal(view.progress, null);
});

// ---------------- 源码静态边界 ----------------

test('源码边界：Overlay 不本地推进、不写 innerHTML、不伪造取消/恢复按钮', () => {
  const overlay = readSource('web/src/components/LauncherUpdateOverlay.tsx');
  assert.ok(!/setInterval\(/.test(overlay), '不得用 setInterval 本地推进进度');
  assert.ok(!/setTimeout\(/.test(overlay), '不得用 setTimeout 本地推进或自动关闭');
  assert.ok(!/dangerouslySetInnerHTML/.test(overlay), '不得使用 dangerouslySetInnerHTML');
  assert.ok(!/window\.open\(/.test(overlay), '外链走受控 openExternalLink');
  assert.ok(!/取消更新|恢复上一版|恢复旧版/.test(overlay), '不提供假取消/恢复按钮');
});

test('源码边界：横幅只负责查看/稍后，startUpdate 仅由详情与重试按钮调用', () => {
  const overlay = readSource('web/src/components/LauncherUpdateOverlay.tsx');
  const bannerStart = overlay.indexOf('export function LauncherUpdateBanner');
  const overlayStart = overlay.indexOf('export function LauncherUpdateOverlay');
  assert.ok(bannerStart >= 0 && overlayStart > bannerStart);
  const bannerSrc = overlay.slice(bannerStart, overlayStart);
  assert.ok(!/startUpdate/.test(bannerSrc), '横幅不得直接调用 startUpdate');
  assert.ok(/onOpenDetail/.test(bannerSrc), '横幅打开详情');
  assert.ok(/postponeBanner/.test(bannerSrc), '横幅稍后调用 postponeBanner');
  const calls = overlay.match(/void startUpdate\(candidate\.version\)/g) ?? [];
  assert.equal(calls.length, 2, '仅详情立即更新与 aborted 重试调用 startUpdate');
  assert.ok(/openExternalLink\(action\.url\)/.test(overlay), '缺包外链走显式点击 + 受控打开');
});

test('源码边界：弹框可访问性（role=dialog/aria-modal/Esc/Tab 焦点圈）', () => {
  const overlay = readSource('web/src/components/LauncherUpdateOverlay.tsx');
  assert.ok(/role="dialog"/.test(overlay));
  assert.ok(/aria-modal="true"/.test(overlay));
  assert.ok(/aria-labelledby=/.test(overlay));
  assert.ok(/event\.key === 'Escape'/.test(overlay));
  assert.ok(/event\.key !== 'Tab'/.test(overlay));
  assert.ok(/focusableWithin\(/.test(overlay));
  assert.ok(/disabled=\{button\.disabled\}/.test(overlay));
  assert.ok(!/aria-hidden="true"[^>]*disabled/.test(overlay));
});

test('源码边界：App 挂载横幅/overlay 且不改 Provider 结构与关闭弹框', () => {
  const app = readSource('web/src/App.tsx');
  assert.match(app, /<LauncherUpdateProvider>\s*<AppContent \/>\s*<\/LauncherUpdateProvider>/);
  const mainStart = app.indexOf('<main');
  const mainEnd = app.indexOf('</main>');
  assert.ok(mainStart > 0 && mainEnd > mainStart);
  const mainSrc = app.slice(mainStart, mainEnd);
  const bannerPos = mainSrc.indexOf('<LauncherUpdateBanner');
  const pagePos = mainSrc.search(/<(OverviewPage|SettingsPage|PluginsPage|UpgradePage)/);
  assert.ok(bannerPos > 0 && pagePos > 0 && bannerPos < pagePos, '横幅位于主内容顶部（页面主体之前）');
  assert.ok(mainSrc.includes('<LogDock />'), '保留 LogDock');
  assert.ok(app.includes('<ClosePromptDialog'), '保留 ClosePromptDialog');
  assert.ok(app.includes('<ExitGuardDialog'), '保留 ExitGuardDialog');
  assert.ok(app.includes('<LauncherUpdateOverlay'));
  assert.ok(app.includes('detailOpen={launcherUpdateDetailOpen}'));
  assert.ok(app.includes('onOpenLauncherUpdateDetail={openLauncherUpdateDetail}'));
  assert.ok(app.includes('LAUNCHER_UPDATE_OPEN_DETAIL_EVENT'));
  assert.ok(app.includes('suspended={activeExitGuard !== null || activeClosePrompt !== null}'));
});

test('源码边界：Shell 侧栏保留 dsh 升级标记并新增启动器标记，Sidebar 区间无日志字样', () => {
  const shell = readSource('web/src/components/Shell.tsx');
  const start = shell.indexOf('export function Sidebar');
  const end = shell.indexOf('export function StatusBar');
  assert.ok(start >= 0 && end > start);
  const sidebar = shell.slice(start, end);
  assert.ok(/launch-foot/.test(sidebar));
  assert.ok(/resolveLauncherUpdateSidebarView\(snapshot, postponedVersion\)/.test(sidebar));
  assert.ok(/onOpenLauncherUpdateDetail/.test(sidebar));
  assert.ok(/className="upd"/.test(sidebar), '保留 dsh 升级按钮');
  assert.ok(!/日志|LogDock|LogBar|LogPanel|toggleLogs/.test(sidebar), 'Sidebar 区间不得出现日志字样');
  assert.ok(/useLauncherUpdate\(/.test(shell));
});

test('源码边界：样式含 scrim 层级、触达区、窄宽与减少动态媒体查询，组件 import CSS', () => {
  const css = readSource('web/src/styles/launcher-update-overlay.css');
  assert.ok(/\.lud-scrim\{[^}]*position:fixed[^}]*z-index:210/.test(css));
  assert.ok(/@media \(max-width:720px\)/.test(css));
  assert.ok(/@media \(pointer:coarse\)/.test(css));
  assert.ok(/@media \(prefers-reduced-motion:reduce\)/.test(css));
  assert.ok(/\.lud-dlg-btn\{[^}]*height:34px/.test(css));
  assert.ok(/\.lud-dlg-btn:disabled\{[^}]*color:#6B7C93/.test(css), '禁用态保持可读对比度');
  const overlay = readSource('web/src/components/LauncherUpdateOverlay.tsx');
  assert.ok(overlay.includes("import '../styles/launcher-update-overlay.css'"));
  const main = readSource('web/src/main.tsx');
  assert.ok(!/launcher-update-overlay\.css/.test(main), 'main.tsx 不直接引入 overlay 样式');
});
