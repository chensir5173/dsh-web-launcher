// tests/launcher-update-settings.test.mjs — CR-11 设置自动检查开关与「启动器更新」卡纯映射/接线测试（node:test）。
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  AUTO_CHECK_LAUNCHER_UPDATES_DEFAULT,
  LAUNCHER_UPDATE_CHECK_ERROR_FALLBACK,
  LAUNCHER_UPDATE_OPEN_DETAIL_EVENT,
  LAUNCHER_UPDATE_RELEASES_URL,
  autoCheckLauncherUpdatesDefault,
  autoCheckLauncherUpdatesFromConfig,
  autoCheckLauncherUpdatesPatch,
  deriveLauncherUpdateCardView,
  formatLauncherUpdateCheckTime,
  formatLauncherUpdatePublishedDate,
  formatLauncherUpdateVersion,
  toggleAutoCheckLauncherUpdates,
  toggleAutoCheckLauncherUpdatesForm,
} from '../web/src/lib/launcherUpdateForm.ts'
import { DEFAULT_CONFIG } from '../web/src/lib/defaults.ts'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const readSource = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8')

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
  }
}

function makeCandidate(overrides = {}) {
  return {
    version: '0.4.0',
    tag: 'v0.4.0',
    publishedAt: '2026-12-24T09:00:00Z',
    notes: 'release notes',
    package: { file: 'dsh-web-launcher-0.4.0-macos-arm64.zip', size: 1024, sha256: 'ab'.repeat(32) },
    releasePageUrl: 'https://github.com/chensir5173/dsh-web-launcher/releases/tag/v0.4.0',
    missingPlatformReason: null,
    ignored: false,
    canStart: true,
    ...overrides,
  }
}

function makeCheck(overrides = {}) {
  return {
    inProgress: false,
    trigger: 'automatic',
    lastCheckedAt: '2026-12-25T09:18:00Z',
    outcome: { kind: 'up-to-date', latestVersion: null },
    manualFailure: null,
    ...overrides,
  }
}

// 固定成本地时间构造，避免测试依赖运行环境时区。
const NOW = new Date(2026, 11, 25, 17, 30, 0)
const LOCAL_SAME_DAY = new Date(2026, 11, 25, 9, 18, 0).toISOString()
const LOCAL_OTHER_DAY = new Date(2026, 11, 23, 1, 14, 0).toISOString()
const LOCAL_PUBLISHED = new Date(2026, 11, 24, 9, 0, 0).toISOString()

// ---------- 设置开关：默认 / 推导 / 草稿 patch / 重置 ----------

test('autoCheckLauncherUpdates 默认值与 DEFAULT_CONFIG 一致且只有明确 false 才关闭', () => {
  assert.equal(AUTO_CHECK_LAUNCHER_UPDATES_DEFAULT, true)
  assert.equal(DEFAULT_CONFIG.autoCheckLauncherUpdates, true)
  assert.equal(autoCheckLauncherUpdatesDefault(), true)
  assert.equal(autoCheckLauncherUpdatesFromConfig(null), true)
  assert.equal(autoCheckLauncherUpdatesFromConfig(undefined), true)
  assert.equal(autoCheckLauncherUpdatesFromConfig({ autoCheckLauncherUpdates: true }), true)
  assert.equal(autoCheckLauncherUpdatesFromConfig({ autoCheckLauncherUpdates: false }), false)
  // 旧配置缺字段（非布尔）仍按默认开启
  assert.equal(autoCheckLauncherUpdatesFromConfig({}), true)
})

test('autoCheck 草稿 patch 与切换是纯函数，不修改其它字段也不保存', () => {
  const form = { profile: 'web', keepDshOnExit: false, autoCheckLauncherUpdates: true }
  const off = toggleAutoCheckLauncherUpdatesForm(form)
  assert.equal(off.autoCheckLauncherUpdates, false)
  assert.equal(off.profile, 'web')
  assert.equal(off.keepDshOnExit, false)
  assert.equal(form.autoCheckLauncherUpdates, true, '原对象不被修改')
  assert.equal(toggleAutoCheckLauncherUpdates(true), false)
  assert.equal(toggleAutoCheckLauncherUpdates(false), true)
  assert.deepEqual(autoCheckLauncherUpdatesPatch(false), { autoCheckLauncherUpdates: false })
  assert.deepEqual(autoCheckLauncherUpdatesPatch(true), { autoCheckLauncherUpdates: true })
  // 恢复默认：把草稿改回开启，其它 UI 字段不丢
  const reset = { ...form, autoCheckLauncherUpdates: autoCheckLauncherUpdatesPatch(autoCheckLauncherUpdatesDefault()).autoCheckLauncherUpdates }
  assert.equal(reset.autoCheckLauncherUpdates, true)
})

// ---------- 卡状态纯映射：四种状态 ----------

test('卡状态 available：自动检查开启且存在未忽略候选', () => {
  const snapshot = makeSnapshot({
    autoCheckEnabled: true,
    check: makeCheck({
      trigger: 'automatic',
      outcome: { kind: 'available', version: '0.4.0' },
      lastCheckedAt: '2026-12-25T09:18:00Z',
    }),
    candidate: makeCandidate(),
    ...{},
  })
  const view = deriveLauncherUpdateCardView({ snapshot, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'available')
  assert.equal(view.badgeText, '发现新版本')
  assert.equal(view.badgeTone, 'info')
  assert.equal(view.markIcon, 'refresh')
  assert.equal(view.sub.currentVersion, 'v0.3.1')
  assert.equal(view.sub.latestVersion, 'v0.4.0')
  assert.equal(view.sub.publishedDate, '2026-12-24')
  assert.equal(view.meta.label, '上次检查')
  assert.equal(view.meta.detail, '已获取 v0.4.0 的更新清单')
  assert.equal(view.actions.check.visible, true)
  assert.equal(view.actions.viewUpdate.visible, true)
  assert.equal(view.actions.openReleases.visible, false)
  assert.equal(view.actions.retry.visible, false)
  assert.equal(view.autoCheckEnabled, true)
})

test('卡状态 auto-off：自动检查关闭但手动发现候选', () => {
  const snapshot = makeSnapshot({
    autoCheckEnabled: false,
    check: makeCheck({ trigger: 'manual', outcome: { kind: 'available', version: '0.4.0' } }),
    candidate: makeCandidate(),
  })
  const view = deriveLauncherUpdateCardView({ snapshot, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'auto-off')
  assert.equal(view.badgeText, '发现新版本')
  assert.equal(view.meta.label, '上次手动检查')
  assert.equal(view.meta.detail, '自动检查已关闭')
  assert.equal(view.autoCheckEnabled, false)
  assert.equal(view.actions.check.visible, true)
  assert.equal(view.actions.viewUpdate.visible, true)
})

test('卡状态 latest：无更高版本 / 已忽略候选 / 无候选', () => {
  const upToDate = makeSnapshot({ check: makeCheck({ outcome: { kind: 'up-to-date', latestVersion: '0.3.1' } }) })
  const view = deriveLauncherUpdateCardView({ snapshot: upToDate, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'latest')
  assert.equal(view.badgeText, '已是最新')
  assert.equal(view.badgeTone, 'ok')
  assert.equal(view.markIcon, 'check')
  assert.equal(view.meta.detail, '已与 GitHub 最新正式版核对')
  assert.equal(view.actions.check.visible, true)
  assert.equal(view.actions.check.disabled, false)
  assert.equal(view.actions.viewUpdate.visible, false)
  assert.equal(view.actions.openReleases.visible, false)

  // 已忽略的候选不是可执行候选：不展示发现新版本
  const ignored = makeSnapshot({ candidate: makeCandidate({ ignored: true, canStart: false }) })
  const ignoredView = deriveLauncherUpdateCardView({ snapshot: ignored, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(ignoredView.variant, 'latest')
  assert.equal(ignoredView.actions.viewUpdate.visible, false)
})

test('卡状态 check-error：手动检查失败（manualFailure / outcome / hook error）与重试入口', () => {
  const manualSnapshot = makeSnapshot({
    autoCheckEnabled: true,
    check: makeCheck({
      trigger: 'manual',
      outcome: { kind: 'failed', message: 'GitHub API rate limited' },
      manualFailure: 'GitHub API rate limited',
    }),
    candidate: null,
  })
  const view = deriveLauncherUpdateCardView({ snapshot: manualSnapshot, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'check-error')
  assert.equal(view.badgeText, '检查失败')
  assert.equal(view.badgeTone, 'err')
  assert.equal(view.markIcon, 'alert-triangle')
  assert.equal(view.sub.failureMessage, 'GitHub API rate limited')
  assert.equal(view.meta.tone, 'err')
  assert.equal(view.meta.detail, '网络请求失败，当前启动器与 dsh 不受影响')
  assert.equal(view.actions.check.visible, false)
  assert.equal(view.actions.viewUpdate.visible, false)
  assert.equal(view.actions.openReleases.visible, true)
  assert.equal(view.actions.openReleases.href, LAUNCHER_UPDATE_RELEASES_URL)
  assert.equal(view.actions.retry.visible, true)
  assert.equal(view.actions.retry.label, '重试检查')
  assert.equal(view.actions.retry.disabled, false)
  assert.equal(view.actions.retry.mode, 'check')

  // 手动检查请求在客户端被拒绝时，hook error 同样进入可重试失败态
  const hookErrorView = deriveLauncherUpdateCardView({
    snapshot: manualSnapshot,
    error: '检查启动器更新失败，请重试',
    loading: false,
    refreshing: false,
    pendingAction: null,
    now: NOW,
  })
  assert.equal(hookErrorView.variant, 'check-error')
  assert.equal(hookErrorView.sub.failureMessage, '检查启动器更新失败，请重试')
  assert.equal(hookErrorView.errorMessage, '检查启动器更新失败，请重试')

  // 兜底失败文案：无具体错误时仍展示可重试失败，不伪造新版本
  const fallbackView = deriveLauncherUpdateCardView({
    snapshot: makeSnapshot({ check: makeCheck({ trigger: 'manual', outcome: { kind: 'uncomparable', message: '' }, manualFailure: null }) }),
    error: null, loading: false, refreshing: false, pendingAction: null, now: NOW,
  })
  assert.equal(fallbackView.variant, 'check-error')
  assert.equal(fallbackView.sub.failureMessage, LAUNCHER_UPDATE_CHECK_ERROR_FALLBACK)
  assert.equal(view.candidateVersion, null)
})

test('自动检查失败不进入 check-error，保留旧候选展示', () => {
  const snapshot = makeSnapshot({
    autoCheckEnabled: true,
    check: makeCheck({
      trigger: 'automatic',
      outcome: { kind: 'failed', message: 'network down' },
      manualFailure: null,
    }),
    candidate: makeCandidate(),
  })
  const view = deriveLauncherUpdateCardView({ snapshot, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'available')
  assert.equal(view.actions.check.visible, true)
  assert.equal(view.sub.latestVersion, 'v0.4.0')

  const noCandidate = makeSnapshot({
    autoCheckEnabled: true,
    check: makeCheck({ trigger: 'automatic', outcome: { kind: 'failed', message: 'network down' } }),
    candidate: null,
  })
  const noCandidateView = deriveLauncherUpdateCardView({ snapshot: noCandidate, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(noCandidateView.variant, 'latest')
})

// ---------- 检查中（pendingAction）/ 加载 / 刷新态 ----------

test('检查中 pendingAction=check 时按钮禁用并显示加载态，不改变现有变体', () => {
  const snapshot = makeSnapshot({ candidate: makeCandidate() })
  const view = deriveLauncherUpdateCardView({ snapshot, error: null, loading: false, refreshing: false, pendingAction: 'check', now: NOW })
  assert.equal(view.variant, 'available')
  assert.equal(view.actions.check.loading, true)
  assert.equal(view.actions.check.disabled, true)
  assert.equal(view.actions.check.label, '检查中…')
  assert.equal(view.actions.viewUpdate.disabled, true)
})

test('检查中（服务端 check.inProgress）与其它动作态也禁用检查按钮', () => {
  const inProgress = makeSnapshot({ candidate: makeCandidate(), check: makeCheck({ inProgress: true, trigger: 'manual' }) })
  const view = deriveLauncherUpdateCardView({ snapshot: inProgress, error: null, loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.actions.check.loading, true)
  assert.equal(view.actions.check.disabled, true)
  const busy = makeSnapshot({ candidate: makeCandidate() })
  const ignoreView = deriveLauncherUpdateCardView({ snapshot: busy, error: null, loading: false, refreshing: false, pendingAction: 'ignore', now: NOW })
  assert.equal(ignoreView.actions.check.disabled, true)
  assert.equal(ignoreView.actions.viewUpdate.disabled, true)
})

test('加载中（无快照无错误）显示加载占位，不误报已是最新', () => {
  const view = deriveLauncherUpdateCardView({ snapshot: null, error: null, loading: true, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.loading, true)
  assert.equal(view.badgeText, '加载中')
  assert.equal(view.badgeTone, 'neutral')
  assert.equal(view.actions.check.disabled, true)
  assert.equal(view.actions.viewUpdate.visible, false)
  assert.equal(view.actions.retry.visible, false)
})

test('无快照但有错误时进入 check-error 并使用 refresh 重试', () => {
  const view = deriveLauncherUpdateCardView({ snapshot: null, error: '无法读取启动器更新状态，请重试', loading: false, refreshing: false, pendingAction: null, now: NOW })
  assert.equal(view.variant, 'check-error')
  assert.equal(view.sub.failureMessage, '无法读取启动器更新状态，请重试')
  assert.equal(view.actions.retry.visible, true)
  assert.equal(view.actions.retry.mode, 'refresh')
})

// ---------- 时间与版本格式化纯函数 ----------

test('检查时间与版本格式化符合确认稿文案', () => {
  assert.equal(formatLauncherUpdateCheckTime(LOCAL_SAME_DAY, NOW), '今天 09:18')
  assert.equal(formatLauncherUpdateCheckTime(LOCAL_OTHER_DAY, NOW), '12月23日 01:14')
  assert.equal(formatLauncherUpdateCheckTime(null, NOW), '尚未检查')
  assert.equal(formatLauncherUpdateCheckTime('not-a-date', NOW), '尚未检查')
  assert.equal(formatLauncherUpdateVersion('0.4.0'), 'v0.4.0')
  assert.equal(formatLauncherUpdateVersion('v0.4.0'), 'v0.4.0')
  assert.equal(formatLauncherUpdateVersion(''), '—')
  assert.equal(formatLauncherUpdatePublishedDate(LOCAL_PUBLISHED), '2026-12-24')
  assert.equal(formatLauncherUpdatePublishedDate('bad'), null)
})

// ---------- 源码静态约束 ----------

test('LauncherUpdateCard 使用 hook、CSS 导入与纯映射，不新建本地状态机或定时器', () => {
  const card = readSource('web/src/components/LauncherUpdateCard.tsx')
  assert.match(card, /import '..\/styles\/launcher-update-card\.css'/)
  assert.match(card, /useLauncherUpdate\(\)/)
  assert.match(card, /deriveLauncherUpdateCardView\(/)
  assert.match(card, /checkNow\(\)/)
  assert.match(card, /refresh\(\)/)
  assert.match(card, /LAUNCHER_UPDATE_OPEN_DETAIL_EVENT/)
  assert.match(card, /openExternalLink\(/)
  assert.doesNotMatch(card, /setInterval|setTimeout/)
  assert.doesNotMatch(card, /useState|useReducer|useEffect/)
  assert.doesNotMatch(card, /startUpdate|ignoreCandidate|postponeBanner/)
  assert.doesNotMatch(card, /data-state/)
})

test('UpgradePage 保持 DSH facts/版本列表/升级逻辑，只在 head 与 facts 间插入启动器更新卡', () => {
  const upgrade = readSource('web/src/pages/UpgradePage.tsx')
  const headIdx = upgrade.indexOf('<h1>版本与升级</h1>')
  const cardIdx = upgrade.indexOf('<LauncherUpdateCard />')
  const factsIdx = upgrade.indexOf('<section className="facts" aria-label="版本事实">')
  assert.ok(headIdx >= 0 && cardIdx > headIdx && factsIdx > cardIdx, 'LauncherUpdateCard 位于 head 后、facts 前')
  assert.match(upgrade, /import \{ LauncherUpdateCard \} from '\.\.\/components\/LauncherUpdateCard'/)
  // DSH 升级逻辑保持独立、未调用启动器更新动作
  assert.match(upgrade, /startUpgrade\(selected, autoRestart\)/)
  assert.match(upgrade, /refreshVersions\(true\)/)
  assert.doesNotMatch(upgrade, /setInterval|setTimeout/)
  assert.doesNotMatch(upgrade, /useLauncherUpdate|startLauncherUpdate|checkLauncherUpdate\(/)
})

test('SettingsPage 把自动检查开关接入既有草稿—保存/重置流程，不新增立即保存捷径', () => {
  const settings = readSource('web/src/pages/SettingsPage.tsx')
  assert.match(settings, /autoCheckLauncherUpdates: cfg\.autoCheckLauncherUpdates !== false/)
  assert.match(settings, /autoCheckLauncherUpdatesPatch\(/)
  assert.match(settings, /autoCheckLauncherUpdatesDefault\(\)/)
  assert.match(settings, /label="自动检查启动器更新"/)
  assert.match(settings, /autoCheckLauncherUpdates: form\.autoCheckLauncherUpdates/)
  assert.match(settings, /await saveConfig\(toConfig\(f\)\)/)
  // 开关只 patch 草稿；页面不直接调用配置或更新动作 API
  assert.doesNotMatch(settings, /checkLauncherUpdate|ignoreLauncherUpdate|startLauncherUpdate/)
  // 没有引入 setInterval 自动检查或本地定时推进
  assert.doesNotMatch(settings, /setInterval|setTimeout/)
  // 开关位于既有「启动器更新」小节与 form 内
  assert.match(settings, /<b>自动检查启动器更新<\/b>/)
})

test('样式按确认稿实现 launch-card，24px 触达与窄屏不溢出', () => {
  const css = readSource('web/src/styles/launcher-update-card.css')
  assert.match(css, /\.launch-card\{/)
  assert.match(css, /\.launch-card \.launch-row\{/)
  assert.match(css, /\.launch-card \.btn\.sm\{height:28px/)
  assert.match(css, /\.launch-card \.switch\.sm\{width:36px;height:24px\}/)
  assert.match(css, /\.launch-card \.lm-left\.err\{color:#A93B2F\}/)
  assert.match(css, /@media \(max-width:1120px\)/)
  assert.match(css, /@media \(max-width:760px\)/)
  assert.doesNotMatch(css, /html\[data-state/)
  // 规则限定在 .launch-card 作用域，避免污染其它页面
  const unscoped = css.split('\n').filter((line) => /^[.#a-z@]/.test(line.trim()) && !line.includes('.launch-card') && !line.trim().startsWith('/*') && !line.trim().startsWith('@media'))
  assert.deepEqual(unscoped, [])
})

test('事件约定与固定发布页地址不被远端文本指定', () => {
  assert.equal(LAUNCHER_UPDATE_OPEN_DETAIL_EVENT, 'dsh:launcher-update-open-detail')
  assert.equal(LAUNCHER_UPDATE_RELEASES_URL, 'https://github.com/chensir5173/dsh-web-launcher/releases')
  const view = deriveLauncherUpdateCardView({
    snapshot: makeSnapshot({ check: makeCheck({ trigger: 'manual', outcome: { kind: 'failed', message: 'x' }, manualFailure: 'x' }) }),
    error: null, loading: false, refreshing: false, pendingAction: null, now: NOW,
  })
  assert.equal(view.actions.openReleases.href, 'https://github.com/chensir5173/dsh-web-launcher/releases')
})
