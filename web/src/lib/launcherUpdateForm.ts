import type { Config, LauncherUpdateSnapshot } from './types.ts'
import type { LauncherUpdateActionKind } from './launcherUpdateClient.ts'

/** 启动器自动检查更新设置的默认值（与后端及 DEFAULT_CONFIG 一致）。 */
export const AUTO_CHECK_LAUNCHER_UPDATES_DEFAULT = true

/** 点击「查看更新」后通知 CR-12 详情层打开更新详情（只派发事件，不直接引用详情模块）。 */
export const LAUNCHER_UPDATE_OPEN_DETAIL_EVENT = 'dsh:launcher-update-open-detail'

/** 打开发布页使用的固定仓库地址，不采用任何来自远端文本的链接。 */
export const LAUNCHER_UPDATE_RELEASES_URL = 'https://github.com/chensir5173/dsh-web-launcher/releases'

/** 手动检查没有给出具体原因时卡片展示的兜底说明。 */
export const LAUNCHER_UPDATE_CHECK_ERROR_FALLBACK = '未能连接 GitHub Releases 获取更新清单，请检查网络后重试。'

export interface AutoCheckSettingsForm {
  autoCheckLauncherUpdates: boolean
}

/** 恢复默认值时自动检查启动器更新默认开启。 */
export function autoCheckLauncherUpdatesDefault(): boolean {
  return AUTO_CHECK_LAUNCHER_UPDATES_DEFAULT
}

/** 从已保存配置推导表单草稿值：只有明确的 false 才关闭，旧配置缺字段按默认 true。 */
export function autoCheckLauncherUpdatesFromConfig(
  cfg: Pick<Config, 'autoCheckLauncherUpdates'> | null | undefined,
): boolean {
  return cfg?.autoCheckLauncherUpdates !== false
}

/** 生成设置页草稿的 patch：只改草稿里的自动检查开关，不触发保存。 */
export function autoCheckLauncherUpdatesPatch(enabled: boolean): AutoCheckSettingsForm {
  return { autoCheckLauncherUpdates: enabled }
}

/** 开关取反（纯函数）。 */
export function toggleAutoCheckLauncherUpdates(enabled: boolean): boolean {
  return !enabled
}

/** 在不改动其它字段的前提下切换草稿里的自动检查开关，返回新对象。 */
export function toggleAutoCheckLauncherUpdatesForm<T extends AutoCheckSettingsForm>(form: T): T {
  return {
    ...form,
    autoCheckLauncherUpdates: toggleAutoCheckLauncherUpdates(form.autoCheckLauncherUpdates),
  }
}

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

/** 展示版本号：统一带 v 前缀，空值显示占位符。 */
export function formatLauncherUpdateVersion(version: string | null | undefined): string {
  const trimmed = (version ?? '').trim()
  if (trimmed === '') return '—'
  if (trimmed.startsWith('v') || trimmed.startsWith('V')) return 'v' + trimmed.slice(1)
  return 'v' + trimmed
}

/** 把 Release 发布时间格式化为 YYYY-MM-DD；非法/缺失返回 null（不猜测日期）。 */
export function formatLauncherUpdatePublishedDate(publishedAt: string | null | undefined): string | null {
  const raw = (publishedAt ?? '').trim()
  if (raw === '') return null
  const date = new Date(raw)
  if (Number.isNaN(date.getTime())) return null
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`
}

/** 按确认稿格式化上次检查时间：当天显示「今天 HH:mm」，其它日期显示「M月D日 HH:mm」。 */
export function formatLauncherUpdateCheckTime(
  lastCheckedAt: string | null | undefined,
  now: Date | number = new Date(),
): string {
  if (lastCheckedAt === null || lastCheckedAt === undefined || lastCheckedAt.trim() === '') return '尚未检查'
  const date = new Date(lastCheckedAt)
  if (Number.isNaN(date.getTime())) return '尚未检查'
  const ref = now instanceof Date ? now : new Date(now)
  const time = `${pad2(date.getHours())}:${pad2(date.getMinutes())}`
  const validRef = !Number.isNaN(ref.getTime())
  if (
    validRef &&
    date.getFullYear() === ref.getFullYear() &&
    date.getMonth() === ref.getMonth() &&
    date.getDate() === ref.getDate()
  ) {
    return `今天 ${time}`
  }
  return `${date.getMonth() + 1}月${date.getDate()}日 ${time}`
}

export type LauncherUpdateCardVariant = 'available' | 'auto-off' | 'latest' | 'check-error'
export type LauncherUpdateCardBadgeTone = 'info' | 'ok' | 'err' | 'neutral'
export type LauncherUpdateCardMarkIcon = 'refresh' | 'check' | 'alert-triangle'
export type LauncherUpdateRetryMode = 'check' | 'refresh'

export interface LauncherUpdateCardInput {
  snapshot: LauncherUpdateSnapshot | null
  error: string | null
  /** hook 的初始加载标记；无快照且无错误时同样视为加载中。 */
  loading?: boolean
  refreshing?: boolean
  pendingAction?: LauncherUpdateActionKind | null
  /** 仅用于可复现地格式化「今天 / M月D日」检查时间。 */
  now?: Date | number
}

export interface LauncherUpdateCardSubView {
  currentVersion: string | null
  latestVersion: string | null
  publishedDate: string | null
  text: string
  failureMessage: string | null
}

export interface LauncherUpdateCardCheckAction {
  visible: boolean
  label: string
  disabled: boolean
  loading: boolean
}

export interface LauncherUpdateCardViewUpdateAction {
  visible: boolean
  label: string
  disabled: boolean
  loading: boolean
}

export interface LauncherUpdateCardOpenReleasesAction {
  visible: boolean
  href: string
}

export interface LauncherUpdateCardRetryAction {
  visible: boolean
  label: string
  disabled: boolean
  loading: boolean
  mode: LauncherUpdateRetryMode
}

export interface LauncherUpdateCardActionsView {
  check: LauncherUpdateCardCheckAction
  viewUpdate: LauncherUpdateCardViewUpdateAction
  openReleases: LauncherUpdateCardOpenReleasesAction
  retry: LauncherUpdateCardRetryAction
}

export interface LauncherUpdateCardMetaView {
  label: string
  time: string
  detail: string
  text: string
  tone: 'normal' | 'err'
}

export interface LauncherUpdateCardView {
  variant: LauncherUpdateCardVariant
  loading: boolean
  title: string
  badgeText: string
  badgeTone: LauncherUpdateCardBadgeTone
  markIcon: LauncherUpdateCardMarkIcon
  sub: LauncherUpdateCardSubView
  actions: LauncherUpdateCardActionsView
  meta: LauncherUpdateCardMetaView
  autoCheckEnabled: boolean
  autoCheckKnown: boolean
  candidateVersion: string | null
  errorMessage: string | null
}

const CARD_VARIANT_COPY: Record<
  LauncherUpdateCardVariant,
  { badgeText: string; badgeTone: LauncherUpdateCardBadgeTone; markIcon: LauncherUpdateCardMarkIcon }
> = {
  available: { badgeText: '发现新版本', badgeTone: 'info', markIcon: 'refresh' },
  'auto-off': { badgeText: '发现新版本', badgeTone: 'info', markIcon: 'refresh' },
  latest: { badgeText: '已是最新', badgeTone: 'ok', markIcon: 'check' },
  'check-error': { badgeText: '检查失败', badgeTone: 'err', markIcon: 'alert-triangle' },
}

function normalizeMessage(value: string | null | undefined): string | null {
  const trimmed = (value ?? '').trim()
  return trimmed === '' ? null : trimmed
}

/**
 * 仅从服务端快照 + hook 状态推导「启动器更新」卡的呈现。
 * 不自建客户端模拟状态：空快照 + 无错误是加载态；任何真实 error 或 manualFailure 进入可重试的 check-error；
 * 可执行候选按 autoCheckEnabled 区分 available / auto-off；其余（含已忽略候选、自动失败）统一为 latest。
 */
export function deriveLauncherUpdateCardView(input: LauncherUpdateCardInput): LauncherUpdateCardView {
  const snapshot = input.snapshot
  const pendingAction = input.pendingAction ?? null
  const refreshing = input.refreshing === true
  const hookError = pendingAction === null ? normalizeMessage(input.error) : null
  const check = snapshot?.check ?? null
  const outcome = check?.outcome ?? null
  const manualOutcomeFailure =
    outcome !== null &&
    (outcome.kind === 'failed' || outcome.kind === 'uncomparable') &&
    check?.trigger === 'manual'
  const rawManualFailure = normalizeMessage(check?.manualFailure)
  const serverManualFailure =
    rawManualFailure ??
    (manualOutcomeFailure
      ? normalizeMessage(outcome.message) ?? LAUNCHER_UPDATE_CHECK_ERROR_FALLBACK
      : null)
  const failureMessage = hookError ?? serverManualFailure
  const loadingState = input.loading === true || (snapshot === null && failureMessage === null)
  const candidate = snapshot?.candidate ?? null
  const actionableCandidate = candidate !== null && !candidate.ignored ? candidate : null
  const autoCheckKnown = snapshot !== null
  const autoCheckEnabled = snapshot?.autoCheckEnabled ?? AUTO_CHECK_LAUNCHER_UPDATES_DEFAULT

  let variant: LauncherUpdateCardVariant
  if (failureMessage !== null) {
    variant = 'check-error'
  } else if (loadingState) {
    // 加载中只是瞬时占位，不宣称已是最新；组件由 loading 字段渲染占位内容。
    variant = 'latest'
  } else if (actionableCandidate !== null) {
    variant = autoCheckEnabled ? 'available' : 'auto-off'
  } else {
    variant = 'latest'
  }

  const copy = loadingState
    ? { badgeText: '加载中', badgeTone: 'neutral' as const, markIcon: 'refresh' as const }
    : CARD_VARIANT_COPY[variant]

  const currentVersion = snapshot !== null ? formatLauncherUpdateVersion(snapshot.currentVersion) : null
  const latestVersion = actionableCandidate !== null ? formatLauncherUpdateVersion(actionableCandidate.version) : null
  const publishedDate =
    actionableCandidate !== null ? formatLauncherUpdatePublishedDate(actionableCandidate.publishedAt) : null

  let subText: string
  if (variant === 'available' || variant === 'auto-off') {
    const datePart = publishedDate !== null ? ` · ${publishedDate} 发布` : ''
    subText = `当前 ${currentVersion ?? '—'} → 最新正式版 ${latestVersion ?? '—'}${datePart}`
  } else if (variant === 'latest' && loadingState) {
    subText = '正在读取启动器更新状态…'
  } else if (variant === 'latest') {
    subText = '未发现需要更新的正式版本'
  } else {
    subText = failureMessage ?? LAUNCHER_UPDATE_CHECK_ERROR_FALLBACK
  }

  const sub: LauncherUpdateCardSubView = {
    currentVersion,
    latestVersion,
    publishedDate,
    text: subText,
    failureMessage: variant === 'check-error' ? subText : null,
  }

  const checkedAt = snapshot?.check.lastCheckedAt ?? null
  const checkTime = formatLauncherUpdateCheckTime(checkedAt, input.now ?? new Date())
  const hasCheckedTime = checkTime !== '尚未检查'
  const metaLabel = variant === 'auto-off' ? '上次手动检查' : '上次检查'
  let metaDetail: string
  if (variant === 'available') {
    metaDetail = `已获取 ${latestVersion ?? '—'} 的更新清单`
  } else if (variant === 'auto-off') {
    metaDetail = '自动检查已关闭'
  } else if (variant === 'latest') {
    metaDetail = loadingState
      ? '正在读取启动器更新状态…'
      : hasCheckedTime
        ? '已与 GitHub 最新正式版核对'
        : '尚未完成检查，点击「检查更新」核对最新正式版'
  } else {
    metaDetail = '网络请求失败，当前启动器与 dsh 不受影响'
  }
  const meta: LauncherUpdateCardMetaView = {
    label: metaLabel,
    time: checkTime,
    detail: metaDetail,
    text: `${metaLabel}：${checkTime} · ${metaDetail}`,
    tone: variant === 'check-error' ? 'err' : 'normal',
  }

  const serverCheckInProgress = snapshot?.check.inProgress === true
  const checkLoading = pendingAction === 'check' || serverCheckInProgress || loadingState
  const checkDisabled = checkLoading || pendingAction !== null || refreshing
  const checkAction: LauncherUpdateCardCheckAction = {
    visible: variant !== 'check-error',
    label: checkLoading ? '检查中…' : '检查更新',
    disabled: checkDisabled,
    loading: checkLoading,
  }

  const viewUpdateAction: LauncherUpdateCardViewUpdateAction = {
    visible: variant === 'available' || variant === 'auto-off',
    label: '查看更新',
    disabled: pendingAction !== null || loadingState,
    loading: false,
  }

  const openReleasesAction: LauncherUpdateCardOpenReleasesAction = {
    visible: variant === 'check-error',
    href: LAUNCHER_UPDATE_RELEASES_URL,
  }

  const retryAction: LauncherUpdateCardRetryAction = {
    visible: variant === 'check-error',
    label: checkLoading ? '检查中…' : '重试检查',
    disabled: checkLoading || pendingAction !== null || refreshing,
    loading: checkLoading,
    mode: snapshot === null ? 'refresh' : 'check',
  }

  return {
    variant,
    loading: loadingState,
    title: '启动器更新',
    badgeText: copy.badgeText,
    badgeTone: copy.badgeTone,
    markIcon: copy.markIcon,
    sub,
    actions: {
      check: checkAction,
      viewUpdate: viewUpdateAction,
      openReleases: openReleasesAction,
      retry: retryAction,
    },
    meta,
    autoCheckEnabled,
    autoCheckKnown,
    candidateVersion: candidate?.version ?? null,
    errorMessage: variant === 'check-error' ? subText : null,
  }
}
