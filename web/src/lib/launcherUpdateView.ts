/**
 * 启动器更新的纯视图映射（CR-12）。
 *
 * 所有界面状态只从服务端快照（candidate / blockedReason / progress / result / platform / currentVersion）
 * 映射得到；这里没有计时器、没有本地进度推进、没有客户端伪造的成功、回滚或取消状态。
 * 该模块不依赖 React 或浏览器环境，可直接在 Node 测试中导入。
 */
import type {
  LauncherUpdateCandidateView,
  LauncherUpdateProgressView,
  LauncherUpdateResultView,
  LauncherUpdateSnapshot,
} from './types.ts'
import {
  formatLauncherUpdatePublishedDate,
  formatLauncherUpdateVersion,
} from './launcherUpdateForm.ts'
import { shouldShowLauncherUpdateBanner } from './launcherUpdateClient.ts'
import { normalizeSafeExternalUrl } from './releaseNotes.ts'

/** 更新详情 5 态（design.md §3.3 与确认稿 update-detail.html）。 */
export type LauncherUpdateDetailState =
  | 'ready'
  | 'no-dsh'
  | 'blocked-op'
  | 'blocked-dsh'
  | 'missing-pkg'

/** dsh 的本地运行态仅用于区分 ready / no-dsh 的提示；阻止原因只读服务端 blockedReason。 */
export type LauncherUpdateDshState = 'running' | 'stopped' | 'starting' | 'stopping' | 'error' | 'unknown'

/** 与 LauncherUpdateContext.pendingAction 对齐；只影响按钮可用性，不生成状态。 */
export type LauncherUpdatePendingAction = 'check' | 'ignore' | 'start' | null

/** 更新进度 2 个进行中态 + 5 个设计结果态（另含服务端取消/其它失败的通用结果）。 */
export type LauncherUpdateProgressState = 'downloading' | 'verifying'
export type LauncherUpdateDesignResultState =
  | 'fallback'
  | 'rollback-replace'
  | 'rollback-start'
  | 'aborted'
  | 'success'
export type LauncherUpdateResultState = LauncherUpdateDesignResultState | 'cancelled' | 'failed'
export type LauncherUpdateProgressResultState = LauncherUpdateProgressState | LauncherUpdateResultState

export type LauncherUpdateMarkTone = 'progress' | 'ok' | 'warn' | 'err'
export type LauncherUpdateMarkIcon = 'download' | 'check' | 'alert-triangle'

export type LauncherUpdateFooterButtonKind = 'close' | 'later' | 'retry' | 'logs' | 'done' | 'busy'

export interface LauncherUpdateHandoffNoteView {
  tone: 'ready' | 'no-dsh'
  icon: 'server' | 'info-circle' | 'link'
  title: string
  text: string
}

export interface LauncherUpdateDetailAlertView {
  kind: 'blocked-op' | 'blocked-dsh' | 'missing-pkg'
  title: string
  /** 服务端原因原样透传（blockedReason.message / missingPlatformReason）；没有则 null，不编造。 */
  message: string | null
  /** 固定说明文案（不替代服务端原因）。 */
  note: string
}

export interface LauncherUpdateDetailActionsView {
  ignore: { label: string; visible: boolean; disabled: boolean }
  postpone: { label: string; visible: boolean; disabled: boolean }
  start: { label: string; visible: boolean; disabled: boolean; loading: boolean }
  openRelease: { label: string; visible: boolean; disabled: boolean; url: string | null }
}

export interface LauncherUpdateDetailView {
  state: LauncherUpdateDetailState
  /** 原始候选版本与展示文本。 */
  version: string
  title: string
  subtitle: string
  currentVersionText: string
  latestVersionText: string
  publishedAt: string | null
  publishedAtText: string | null
  platformLabel: string
  packageSizeText: string | null
  notes: string
  notesSource: string
  alert: LauncherUpdateDetailAlertView | null
  handoff: LauncherUpdateHandoffNoteView | null
  actions: LauncherUpdateDetailActionsView
  /** 详情对话框可被 Esc/「稍后」关闭。 */
  dismissable: boolean
}

export interface LauncherUpdateBannerView {
  version: string
  versionText: string
  title: string
  chip: string
  subtitle: string
  ariaLabel: string
  actions: { postpone: string; view: string }
}

export interface LauncherUpdateSidebarView {
  currentVersionText: string
  /** 启动器更新标记（.lt）；「稍后」不隐藏它，只有忽略或不可执行候选才隐藏。 */
  markerVisible: boolean
  updateVersionText: string | null
  markerLabel: string | null
}

export interface LauncherUpdateProgressStepView {
  label: string
  status: 'active' | 'done' | 'pending'
  sub: string | null
  icon: 'spin' | 'check' | null
  stepNumber: string | null
}

export interface LauncherUpdateCopyView {
  before: string
  emphasis: string
  after: string
}

export interface LauncherUpdateResultRowView {
  tone: 'ok' | 'warn'
  icon: 'check' | 'alert-triangle'
  label: string
  value: string
  valueStyle: 'mono' | 'txt'
}

export interface LauncherUpdateResultBoxView {
  icon: 'folder' | 'server'
  label: string
  value: string
  tag: string
  tagIcon: 'check'
}

export interface LauncherUpdateFooterButtonView {
  kind: LauncherUpdateFooterButtonKind
  label: string
  primary: boolean
  disabled: boolean
  loading: boolean
  /** 禁用时原样展示服务端阻止原因；无则 null。 */
  disabledReason: string | null
}

export interface LauncherUpdateProgressSectionView {
  label: string
  /** 百分比只由 progress.completed/total 计算（verifying 由服务端 phase 决定 100）；未知则 null，不显示假数字。 */
  percent: number | null
  percentAriaLabel: string | null
  trackLabel: string
  trackValueNow: number | null
  trackValueText: string | null
  fillTone: 'default' | 'done'
  byteMeta: string | null
  detailText: string | null
  steps: LauncherUpdateProgressStepView[]
  handoff: LauncherUpdateHandoffNoteView
}

export interface LauncherUpdateResultSectionView {
  copy: LauncherUpdateCopyView
  /** 服务端 result.message 原样文本；与固定文案重复时可作为补充说明展示。 */
  serverDetail: string | null
  box: LauncherUpdateResultBoxView | null
  rows: LauncherUpdateResultRowView[]
  note: string | null
}

export interface LauncherUpdateProgressResultView {
  kind: 'progress' | 'result'
  state: LauncherUpdateProgressResultState
  transactionId: string
  version: string
  versionText: string
  currentVersionText: string
  mark: { tone: LauncherUpdateMarkTone; icon: LauncherUpdateMarkIcon }
  title: string
  subtitle: string
  progress: LauncherUpdateProgressSectionView | null
  result: LauncherUpdateResultSectionView | null
  footer: {
    busyNote: string | null
    buttons: LauncherUpdateFooterButtonView[]
    dismissable: boolean
  }
}

const PLATFORM_LABELS: Record<string, string> = {
  'macos-arm64': 'macOS（Apple 芯片 / arm64）',
  'macos-x64': 'macOS（Intel / x64）',
  'windows-x64': 'Windows（x64）',
}

const BYTES_PER_MB = 1024 * 1024

/** 平台标识只在已知时用确认稿名称；未知或缺失按服务端原值展示（不猜测）。 */
export function launcherUpdatePlatformLabel(platform: string | null | undefined): string {
  const raw = (platform ?? '').trim()
  if (raw === '') return '当前平台'
  return PLATFORM_LABELS[raw] ?? raw
}

/** 安装包字节数格式化为一位小数的 MB；缺失/非法返回 null。 */
export function formatLauncherUpdatePackageSize(bytes: number | null | undefined): string | null {
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes <= 0) return null
  return (bytes / BYTES_PER_MB).toFixed(1) + ' MB'
}

function rawText(value: string | null | undefined): string | null {
  if (typeof value !== 'string') return null
  return value.trim() === '' ? null : value
}

function bytesToMb(bytes: number): string {
  return (bytes / BYTES_PER_MB).toFixed(1)
}

function computedPercent(progress: LauncherUpdateProgressView): number | null {
  const completed = progress.completed
  const total = progress.total
  if (typeof completed !== 'number' || typeof total !== 'number') return null
  if (!Number.isFinite(completed) || !Number.isFinite(total) || total <= 0) return null
  const ratio = Math.min(1, Math.max(0, completed / total))
  return Math.round(ratio * 100)
}

function currentVersionText(snapshot: LauncherUpdateSnapshot): string {
  return formatLauncherUpdateVersion(snapshot.currentVersion)
}

function missingAlert(
  candidate: LauncherUpdateCandidateView,
  platformLabel: string,
  latestVersionText: string,
): LauncherUpdateDetailAlertView {
  const tag = candidate.tag.trim() !== '' ? candidate.tag.trim() : latestVersionText
  return {
    kind: 'missing-pkg',
    title: '此版本暂未提供当前平台的安装包',
    message: rawText(candidate.missingPlatformReason),
    note:
      '当前平台为 ' +
      platformLabel +
      '，GitHub Release 的 ' +
      tag +
      ' 中没有匹配当前平台的更新包。自动更新已停用；你仍可前往发布页选择其他安装包。',
  }
}

function blockedAlert(
  state: 'blocked-op' | 'blocked-dsh',
  reasonKind: string,
  reasonMessage: string,
): LauncherUpdateDetailAlertView {
  if (state === 'blocked-dsh') {
    return {
      kind: 'blocked-dsh',
      title: '现在不能更新：dsh 正在启动或停止',
      message: rawText(reasonMessage),
      note: '请等待 dsh 进入「运行中」或「已停止」状态后再试。更新不会打断这次状态切换，也不会自动等待并排队。',
    }
  }
  return {
    kind: 'blocked-op',
    title: reasonKind === 'blocked-op' ? '现在不能更新：升级或插件写入操作正在进行' : '现在不能更新',
    message: rawText(reasonMessage),
    note: '启动器更新不会打断这次操作，也不会自动排队；请在它完成后再回来点「立即更新」。',
  }
}

export interface LauncherUpdateDetailOptions {
  dshState?: LauncherUpdateDshState
  pendingAction?: LauncherUpdatePendingAction
}

/**
 * 详情弹框映射：5 态按服务端快照决定，优先级与后端 start_install 校验一致：
 * 忽略/无候选 → 缺包 → 服务端阻止原因 → canStart=false → dsh 已停止 → 可开始。
 * 活动更新（snapshot.progress）期间返回 null，避免在进度中再次出现「立即更新」。
 */
export function resolveLauncherUpdateDetailView(
  snapshot: LauncherUpdateSnapshot | null,
  options: LauncherUpdateDetailOptions = {},
): LauncherUpdateDetailView | null {
  if (snapshot === null) return null
  const candidate = snapshot.candidate
  if (candidate === null || candidate.ignored) return null
  if (snapshot.progress !== null) return null
  const dshState = options.dshState ?? 'unknown'
  const pendingAction = options.pendingAction ?? null
  const platformLabel = launcherUpdatePlatformLabel(snapshot.platform)
  const latestVersionText = formatLauncherUpdateVersion(candidate.version)
  const currentText = currentVersionText(snapshot)
  const packageSizeText = formatLauncherUpdatePackageSize(candidate.package?.size)

  let state: LauncherUpdateDetailState
  let alert: LauncherUpdateDetailAlertView | null = null
  if (candidate.package === null) {
    state = 'missing-pkg'
    alert = missingAlert(candidate, platformLabel, latestVersionText)
  } else if (snapshot.blockedReason !== null) {
    state = snapshot.blockedReason.kind === 'blocked-dsh' ? 'blocked-dsh' : 'blocked-op'
    alert = blockedAlert(state, snapshot.blockedReason.kind, snapshot.blockedReason.message)
  } else if (!candidate.canStart) {
    state = 'blocked-op'
    alert = {
      kind: 'blocked-op',
      title: '现在不能更新',
      message: null,
      note: '当前候选暂不可开始更新，请稍后重新检查。',
    }
  } else if (dshState === 'stopped' || dshState === 'error') {
    state = 'no-dsh'
  } else {
    state = 'ready'
  }

  const startable = state === 'ready' || state === 'no-dsh'
  const pending = pendingAction !== null
  const publishedAt = formatLauncherUpdatePublishedDate(candidate.publishedAt)
  const releaseUrl = normalizeSafeExternalUrl(candidate.releasePageUrl ?? '')

  const handoff: LauncherUpdateHandoffNoteView | null =
    state === 'ready'
      ? {
          tone: 'ready',
          icon: 'server',
          title: '更新期间 dsh 保持运行',
          text: '下载、校验到替换期间不会停止 dsh，完成后由新版启动器接管。这是更新流程的保护，不改变你「退出时停止 dsh」的日常设置；若无法准备好交接，将中止更新且不会停止 dsh。',
        }
      : state === 'no-dsh'
        ? {
            tone: 'no-dsh',
            icon: 'info-circle',
            title: '当前没有运行中的 dsh',
            text: '本次更新只替换启动器本体，不会自动启动、停止或升级 dsh；你已经保存的启动与关闭设置保持不变。',
          }
        : null

  return {
    state,
    version: candidate.version,
    title: '发现启动器新版本',
    subtitle: 'DSH Web Launcher ' + latestVersionText + ' · 正式版',
    currentVersionText: currentText,
    latestVersionText,
    publishedAt,
    publishedAtText: publishedAt === null ? null : publishedAt + ' 发布',
    platformLabel,
    packageSizeText,
    notes: candidate.notes,
    notesSource: '来自 GitHub Release 已发布正文',
    alert,
    handoff,
    actions: {
      ignore: {
        label: '忽略此版本',
        visible: state === 'ready' || state === 'no-dsh' || state === 'missing-pkg',
        disabled: pending,
      },
      postpone: { label: '稍后', visible: true, disabled: false },
      start: {
        label: '立即更新',
        visible: true,
        disabled: !startable || pending,
        loading: pendingAction === 'start',
      },
      openRelease: {
        label: '打开发布页',
        visible: state === 'missing-pkg',
        disabled: releaseUrl === null || pending,
        url: releaseUrl,
      },
    },
    dismissable: true,
  }
}

/**
 * 全页横幅：只提供「查看更新」与「稍后」，不直接开始更新。
 * 可见性与 LauncherUpdateContext.bannerVisible 使用同一判定；活动更新（progress）期间不显示横幅。
 * 「稍后」只按当前实例的同版本隐藏；换版本后重新出现。
 */
export function resolveLauncherUpdateBannerView(
  snapshot: LauncherUpdateSnapshot | null,
  postponedVersion: string | null,
): LauncherUpdateBannerView | null {
  if (snapshot === null || snapshot.candidate === null) return null
  if (snapshot.progress !== null) return null
  if (!shouldShowLauncherUpdateBanner(snapshot, postponedVersion)) return null
  const candidate = snapshot.candidate
  return {
    version: candidate.version,
    versionText: formatLauncherUpdateVersion(candidate.version),
    title: '启动器有新版本',
    chip: '正式版',
    subtitle: '支持一键更新并重启，保留全部配置；此流程不会升级正在使用的 DSH 版本。',
    ariaLabel: '发现启动器新版本',
    actions: { postpone: '稍后', view: '查看更新' },
  }
}

/**
 * 侧栏标记：未忽略且可开始的候选存在时显示；「稍后」只隐藏横幅，不隐藏这里（postponedVersion 不参与判定）。
 * 快照尚无 currentVersion（加载中/失败）时返回 null，不伪造版本号。
 */
export function resolveLauncherUpdateSidebarView(
  snapshot: LauncherUpdateSnapshot | null,
  _postponedVersion: string | null = null,
): LauncherUpdateSidebarView | null {
  if (snapshot === null) return null
  const candidate = snapshot.candidate
  const eligible =
    candidate !== null && !candidate.ignored && candidate.canStart && snapshot.progress === null
  if (!eligible || candidate === null) {
    return {
      currentVersionText: currentVersionText(snapshot),
      markerVisible: false,
      updateVersionText: null,
      markerLabel: null,
    }
  }
  const updateVersionText = formatLauncherUpdateVersion(candidate.version)
  return {
    currentVersionText: currentVersionText(snapshot),
    markerVisible: true,
    updateVersionText,
    markerLabel: '可更新至 ' + updateVersionText,
  }
}

function detailFooterButton(
  kind: LauncherUpdateFooterButtonKind,
  label: string,
  primary: boolean,
  disabled = false,
  loading = false,
  disabledReason: string | null = null,
): LauncherUpdateFooterButtonView {
  return { kind, label, primary, disabled, loading, disabledReason }
}

function progressMark(): { tone: LauncherUpdateMarkTone; icon: LauncherUpdateMarkIcon } {
  return { tone: 'progress', icon: 'download' }
}

function buildProgressView(
  snapshot: LauncherUpdateSnapshot,
  progress: LauncherUpdateProgressView,
): LauncherUpdateProgressResultView {
  const phase = progress.phase.trim()
  const state: LauncherUpdateProgressState = phase === 'verifying' ? 'verifying' : 'downloading'
  const version = progress.version
  const versionText = formatLauncherUpdateVersion(version)
  const currentText = currentVersionText(snapshot)
  const platformLabel = launcherUpdatePlatformLabel(snapshot.platform)
  const sizeBytes =
    snapshot.candidate?.package?.size ?? (progress.total !== null ? progress.total : null)
  const sizeText = formatLauncherUpdatePackageSize(sizeBytes)
  const detailRaw = rawText(progress.detail)

  if (state === 'verifying') {
    const bytesMeta = sizeText === null ? null : sizeText + ' · 下载完成'
    return {
      kind: 'progress',
      state,
      transactionId: progress.transactionId,
      version,
      versionText,
      currentVersionText: currentText,
      mark: progressMark(),
      title: '正在校验并准备交接',
      subtitle: '更新包已下载完成；校验通过并准备好交接后，才会替换当前启动器 ' + currentText + '。',
      progress: {
        label: '更新包已下载完成',
        percent: 100,
        percentAriaLabel: '正在校验',
        trackLabel: '下载更新包',
        trackValueNow: 100,
        trackValueText: null,
        fillTone: 'done',
        byteMeta: bytesMeta,
        detailText: detailRaw ?? '正在校验并核对更新清单…',
        steps: [
          { label: '下载更新包', status: 'done', sub: '已完成', icon: 'check', stepNumber: null },
          {
            label: '校验 SHA-256 与文件大小',
            status: 'active',
            sub: '校验中',
            icon: 'spin',
            stepNumber: null,
          },
          {
            label: '准备 dsh 交接并替换启动器',
            status: 'pending',
            sub: null,
            icon: null,
            stepNumber: '3',
          },
        ],
        handoff: {
          tone: 'ready',
          icon: 'link',
          title: '正在准备 dsh 交接',
          text: '校验失败或无法准备交接时，本次更新会直接中止，不替换当前启动器，也不会停止 dsh。',
        },
      },
      result: null,
      footer: {
        busyNote: '请保持启动器打开，更新完成后会自动重启。',
        buttons: [detailFooterButton('busy', '更新进行中', true, true)],
        dismissable: false,
      },
    }
  }

  const completed = progress.completed
  const total = progress.total
  let byteMeta: string | null = null
  if (
    typeof completed === 'number' &&
    typeof total === 'number' &&
    Number.isFinite(completed) &&
    Number.isFinite(total) &&
    total > 0
  ) {
    byteMeta = bytesToMb(Math.min(completed, total)) + ' / ' + bytesToMb(total) + ' MB'
  } else if (typeof total === 'number' && Number.isFinite(total) && total > 0) {
    byteMeta = bytesToMb(total) + ' MB'
  }
  const percent = computedPercent(progress)
  const subtitleParts = ['DSH Web Launcher ' + versionText, platformLabel]
  if (sizeText !== null) subtitleParts.push('安装包 ' + sizeText)
  return {
    kind: 'progress',
    state,
    transactionId: progress.transactionId,
    version,
    versionText,
    currentVersionText: currentText,
    mark: progressMark(),
    title: '正在下载更新',
    subtitle: subtitleParts.join(' · '),
    progress: {
      label: '下载更新包',
      percent,
      percentAriaLabel: null,
      trackLabel: '下载更新包',
      trackValueNow: percent,
      trackValueText: percent === null ? (detailRaw ?? '进行中') : null,
      fillTone: 'default',
      byteMeta,
      detailText: detailRaw,
      steps: [
        { label: '下载更新包', status: 'active', sub: '进行中', icon: 'spin', stepNumber: null },
        { label: '校验 SHA-256 与文件大小', status: 'pending', sub: null, icon: null, stepNumber: '2' },
        { label: '替换启动器并交接 dsh', status: 'pending', sub: null, icon: null, stepNumber: '3' },
      ],
      handoff: {
        tone: 'ready',
        icon: 'server',
        title: 'dsh 保持运行',
        text: '下载与校验不会停止正在运行的 dsh；更新完成后由新版启动器接管，配置保持原样。',
      },
    },
    result: null,
    footer: {
      busyNote: '请保持启动器打开，更新完成后会自动重启。',
      buttons: [detailFooterButton('busy', '更新进行中', true, true)],
      dismissable: false,
    },
  }
}

/**
 * 结果状态只由事务记录（result.outcome / result.phase）判定：
 * - 回滚结果必须同时有 failed outcome 与 rollback-* phase；progress.phase 绝不参与判定。
 * - 未知组合按通用失败展示，不谎报成功或已回滚。
 */
export function resolveLauncherUpdateResultState(
  result: LauncherUpdateResultView,
): LauncherUpdateResultState {
  const outcome = result.outcome
  const phase = result.phase.trim()
  if (outcome === 'cancelled' || phase === 'cancelled') return 'cancelled'
  if (phase === 'fallback') return 'fallback'
  if (phase === 'rollback-replace' && outcome === 'failed') return 'rollback-replace'
  if (phase === 'rollback-start' && outcome === 'failed') return 'rollback-start'
  if (phase === 'aborted' && outcome !== 'success') return 'aborted'
  if (outcome === 'success') {
    if (phase === 'rollback-replace' || phase === 'rollback-start' || phase === 'aborted') {
      return 'failed'
    }
    return 'success'
  }
  return 'failed'
}

function buildResultView(
  snapshot: LauncherUpdateSnapshot,
  result: LauncherUpdateResultView,
  pendingAction: LauncherUpdatePendingAction,
): LauncherUpdateProgressResultView {
  const state = resolveLauncherUpdateResultState(result)
  const currentText = currentVersionText(snapshot)
  const version =
    result.version.trim() !== '' ? result.version : (snapshot.candidate?.version ?? snapshot.currentVersion)
  const versionText = formatLauncherUpdateVersion(version)
  const serverMessage = rawText(result.message)
  const pending = pendingAction !== null
  const candidate = snapshot.candidate
  const blockedMessage = rawText(snapshot.blockedReason?.message ?? null)
  const retryable =
    candidate !== null &&
    !candidate.ignored &&
    candidate.canStart &&
    candidate.package !== null &&
    snapshot.blockedReason === null &&
    snapshot.progress === null
  const retryDisabled = !retryable || pending
  const retryDisabledReason = retryable ? null : (blockedMessage ?? '当前候选暂不可开始更新，请稍后重新检查。')
  const previousKnown =
    snapshot.currentVersion.trim() !== '' && snapshot.currentVersion.trim() !== version.trim()
      ? '上一版 ' + currentText
      : '上一版'

  let mark: { tone: LauncherUpdateMarkTone; icon: LauncherUpdateMarkIcon }
  let title: string
  let subtitle: string
  let copy: LauncherUpdateCopyView
  let box: LauncherUpdateResultBoxView | null = null
  let rows: LauncherUpdateResultRowView[] = []
  let note: string | null = null
  let serverDetail: string | null = serverMessage
  let buttons: LauncherUpdateFooterButtonView[]

  switch (state) {
    case 'fallback': {
      mark = { tone: 'warn', icon: 'alert-triangle' }
      title = '已下载新版本，无法自动替换'
      subtitle = '当前安装位置不可写，本次未请求管理员权限。'
      copy = {
        before:
          '当前启动器的安装目录不可写，无法在原地替换升级。为避免请求管理员权限，本次只把新包下载并校验到下载目录；',
        emphasis: '当前 ' + currentText + ' 与正在运行的 dsh 均未受影响。',
        after: '',
      }
      serverDetail = null
      box =
        serverMessage === null
          ? null
          : {
              icon: 'folder',
              label: '更新包与校验清单的位置',
              value: serverMessage,
              tag: '已校验',
              tagIcon: 'check',
            }
      note = '请打开下载文件夹手动安装或替换。若准备手动替换，请先按你的设置正常退出启动器；dsh 是否随退出停止仍由「退出时保留 dsh」决定。'
      buttons = [detailFooterButton('close', '关闭', false)]
      break
    }
    case 'rollback-replace': {
      mark = { tone: 'err', icon: 'alert-triangle' }
      title = '替换失败，已保留当前版本'
      subtitle = '替换安装文件时出错，' + previousKnown + ' ' + currentText + ' 已被保留。'
      copy = {
        before:
          '替换安装文件时失败，新版未安装完成。' +
          previousKnown +
          ' ' +
          currentText +
          ' 已被保留并可继续使用，',
        emphasis: '正在运行的 dsh 没有被停止或重启。',
        after: '',
      }
      rows = [
        { tone: 'warn', icon: 'alert-triangle', label: '替换结果', value: '写入失败，已回到上一版', valueStyle: 'mono' },
        { tone: 'ok', icon: 'check', label: '当前启动器', value: currentText + ' · 可继续使用', valueStyle: 'mono' },
        { tone: 'ok', icon: 'check', label: 'dsh 服务', value: '保持运行，未重启', valueStyle: 'txt' },
      ]
      note = '可能原因：启动器文件被占用，或安装目录写入失败。排除后可在「版本与升级」中重新发起更新，失败详情已写入运行日志。'
      buttons = [
        detailFooterButton('logs', '查看运行日志', false),
        detailFooterButton('close', '继续使用 ' + currentText, true),
      ]
      break
    }
    case 'rollback-start': {
      mark = { tone: 'err', icon: 'alert-triangle' }
      title = '新版本未能启动，已自动回滚'
      subtitle = versionText + ' 首次启动未通过健康检查，已自动恢复并重新启动 ' + currentText + '。'
      copy = {
        before:
          '新版 ' +
          versionText +
          ' 首次启动时未在限定时间内通过健康检查（启动器版本与本地 API 响应）。系统已自动恢复并重新启动' +
          previousKnown +
          ' ' +
          currentText +
          '，',
        emphasis: 'dsh 保持运行并由恢复后的启动器接管。',
        after: '',
      }
      rows = [
        {
          tone: 'warn',
          icon: 'alert-triangle',
          label: '首次启动健康检查',
          value: '未通过：' + (serverMessage ?? '本地 API 无响应'),
          valueStyle: 'txt',
        },
        { tone: 'ok', icon: 'check', label: '自动回滚', value: '已恢复 ' + currentText + ' 并重启', valueStyle: 'mono' },
        { tone: 'ok', icon: 'check', label: 'dsh 服务', value: '保持运行，已重新接管', valueStyle: 'txt' },
      ]
      serverDetail = null
      note = '诊断信息已写入运行日志。自动回滚只覆盖启动阶段；若新版成功启动后再遇到运行异常，需要手动恢复保留的上一版。'
      buttons = [
        detailFooterButton('logs', '查看诊断日志', false),
        detailFooterButton('close', '继续使用 ' + currentText, true),
      ]
      break
    }
    case 'aborted': {
      mark = { tone: 'warn', icon: 'alert-triangle' }
      title = '更新已中止，dsh 继续运行'
      subtitle = '无法准备好 dsh 的交接，更新已在替换启动器之前停止。'
      copy = {
        before: '启动器未能为运行中的 dsh 准备好可验证的交接，因此本次更新在替换 ' + currentText + ' 之前停止。',
        emphasis: '当前启动器与 dsh 均未被改动。',
        after: '',
      }
      box = {
        icon: 'server',
        label: '当前状态',
        value: '启动器 ' + currentText + ' · dsh 保持运行',
        tag: '未替换',
        tagIcon: 'check',
      }
      note = 'dsh 没有被停止或重启，启动与关闭设置也没有改动。请稍后重试；若问题持续，可查看运行日志中的交接准备错误。'
      buttons = [
        detailFooterButton('later', '稍后', false),
        detailFooterButton('retry', '重试更新', true, retryDisabled, false, retryDisabledReason),
      ]
      break
    }
    case 'success': {
      mark = { tone: 'ok', icon: 'check' }
      title = '启动器已更新到 ' + versionText
      subtitle = '新版已启动并接管正在运行的 dsh，配置与设置全部保留。'
      copy = {
        before: '新版启动器 ' + versionText + ' 已启动并完成接管。',
        emphasis: '正在运行的 dsh 未被重启，配置和启动设置全部保留。',
        after: '',
      }
      rows = [
        { tone: 'ok', icon: 'check', label: '启动器', value: versionText + ' · 已启动', valueStyle: 'mono' },
        { tone: 'ok', icon: 'check', label: 'dsh 服务', value: '保持运行，由新版启动器接管', valueStyle: 'txt' },
        { tone: 'ok', icon: 'check', label: '配置', value: '全部保留', valueStyle: 'txt' },
      ]
      note =
        snapshot.currentVersion.trim() !== '' && snapshot.currentVersion.trim() !== version.trim()
          ? '上一版 ' + currentText + ' 已保留用于回退。如果新版启动成功后在运行中出现问题，可以手动恢复上一版。'
          : '上一版已保留用于回退。如果新版启动成功后在运行中出现问题，可以手动恢复上一版。'
      serverDetail = null
      buttons = [detailFooterButton('done', '完成', true)]
      break
    }
    case 'cancelled': {
      mark = { tone: 'warn', icon: 'alert-triangle' }
      title = '更新已取消'
      subtitle = serverMessage ?? '更新已取消。'
      copy = {
        before: serverMessage ?? '启动器更新已取消，当前启动器保持原样。',
        emphasis: '',
        after: '',
      }
      serverDetail = null
      note = null
      buttons = [detailFooterButton('close', '关闭', false)]
      break
    }
    default: {
      mark = { tone: 'err', icon: 'alert-triangle' }
      title = '更新未完成'
      subtitle = serverMessage ?? '启动器更新未能完成，当前版本保持不变。'
      copy = {
        before: serverMessage ?? '启动器更新未能完成，当前启动器保持原样，可稍后重试。',
        emphasis: '',
        after: '',
      }
      serverDetail = null
      note = null
      buttons = [detailFooterButton('close', '关闭', false)]
      break
    }
  }

  return {
    kind: 'result',
    state,
    transactionId: result.transactionId,
    version,
    versionText,
    currentVersionText: currentText,
    mark,
    title,
    subtitle,
    progress: null,
    result: { copy, serverDetail, box, rows, note },
    footer: {
      busyNote: null,
      buttons,
      dismissable: true,
    },
  }
}

export interface LauncherUpdateProgressOptions {
  pendingAction?: LauncherUpdatePendingAction
}

/**
 * 进度/结果视图：只读 snapshot.result 与 snapshot.progress；两者都没有则返回 null（不显示假状态）。
 * 结果优先于进度（服务端在活动安装期间只给 progress，在事务结束后清 progress 给 result）。
 */
export function resolveLauncherUpdateProgressView(
  snapshot: LauncherUpdateSnapshot | null,
  options: LauncherUpdateProgressOptions = {},
): LauncherUpdateProgressResultView | null {
  if (snapshot === null) return null
  const pendingAction = options.pendingAction ?? null
  if (snapshot.result !== null) return buildResultView(snapshot, snapshot.result, pendingAction)
  if (snapshot.progress !== null) return buildProgressView(snapshot, snapshot.progress)
  return null
}
