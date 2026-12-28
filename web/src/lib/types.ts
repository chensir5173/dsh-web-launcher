/**
 * DSH Web Launcher 后端 HTTP API 契约类型定义。
 * 契约来源：0-AI-WorkSpace/plan/dsh-web-launcher/plan.md
 */

/** 窗口打开方式：app = 内嵌 WebView2 桌面窗口（无窗口模式回退 Edge/Chrome --app），browser = 默认浏览器 */
export type WindowMode = 'app' | 'browser'

/** 主窗口收到普通关闭请求时的行为：ask = 每次询问，minimize = 隐藏到托盘，quit = 退出启动器 */
export type CloseWindowAction = 'ask' | 'minimize' | 'quit'

/** POST /api/open 显式指定的打开方式：browser = 系统默认浏览器，webview = 内嵌 WebView2 桌面窗口 */
export type OpenMode = 'browser' | 'webview'

/** 启动器配置（%APPDATA%/dsh-web-launcher/config.json） */
export interface Config {
  /** dsh --profile 参数 */
  profile: string
  /** dsh 可执行文件路径；null = 自动解析 */
  dshPath: string | null
  /** --host；null = 不传（dsh 默认 127.0.0.1） */
  host: string | null
  /** --port；null = 不传；0 = 随机端口 */
  port: number | null
  /** --no-open（默认 true，由启动器负责打开） */
  noOpen: boolean
  /** --public-url */
  publicUrl: string | null
  /** 每个元素对应一个 --trusted-host <authority> */
  trustedHosts: string[]
  /** --tls-cert */
  tlsCert: string | null
  /** --tls-key（必须与 tlsCert 成对） */
  tlsKey: string | null
  /** 原样追加到 dsh 命令末尾的额外参数 */
  extraArgs: string[]
  /** serve 启动后自动启动 dsh */
  autoStart: boolean
  /** 启动时打开窗口 */
  openWindowOnLaunch: boolean
  windowMode: WindowMode
  /** 主窗口收到普通关闭请求时的行为（默认 ask） */
  closeWindowAction: CloseWindowAction
  /** 退出启动器时是否保留运行中的 dsh（默认 false） */
  keepDshOnExit: boolean
  /** 启动器是否自动检查自身更新（默认 true；关闭后仍可手动检查） */
  autoCheckLauncherUpdates: boolean
  /** 日志环形缓冲容量（默认 5000） */
  logBufferSize: number
}

/** dsh 进程状态 */
export type ProcessState = 'stopped' | 'starting' | 'running' | 'stopping' | 'error'

/** 升级阶段 */
export type UpgradePhase = 'idle' | 'running' | 'done' | 'error'

/** 升级状态 */
export interface UpgradeStatus {
  running: boolean
  target: string | null
  phase: UpgradePhase
  message: string | null
  /** ISO8601 时间；未结束为 null */
  finishedAt: string | null
}

/** GET /api/status 等返回的完整运行状态 */
export interface Status {
  state: ProcessState
  pid: number | null
  url: string | null
  /** ISO8601 时间；未运行为 null */
  startedAt: string | null
  exitCode: number | null
  error: string | null
  version: string | null
  profile: string
  config: Config
  upgrading: boolean
  upgrade: UpgradeStatus
  apiPort: number
}

/** 主窗口可见性；hiddenToTray = 隐藏到托盘，unavailable = 主窗口当前不可用 */
export type WindowVisibility = 'visible' | 'hiddenToTray' | 'unavailable'

/** 受保护操作类别（与后端 OperationKind 的 serde 值一致） */
export type GuardOperationKind = 'upgrade' | 'plugin-write'

/** 进行中的受保护操作状态；终态即从登记表移除，所以活动条目只有 running */
export type GuardOperationStatus = 'running'

/** 退出守卫里的一项活动操作 */
export interface GuardOperation {
  id: string
  kind: GuardOperationKind
  title: string
  detail: string
  /** 只有可计量的升级等操作才有进度；否则缺省不返回 */
  completed?: number
  total?: number
  status: GuardOperationStatus
}

/** 守卫无法呈现确认时的诊断原因（随 exitGuard 返回） */
export interface ExitBlockReason {
  code: 'blockedNoUi'
  message: string
}

/** GET /api/window/state 与 SSE window-state 中的退出守卫（无则 null） */
export interface ExitGuard {
  id: string
  /** 守卫进入时快照到的活动操作实时视图（正按 id 更新/移除） */
  operations: GuardOperation[]
  blockedReason?: ExitBlockReason
}

/** GET /api/window/state 与 SSE window-state 中的待处理关闭询问（无则 null） */
export interface ClosePrompt {
  id: string
}

/** 窗口快照里与 dsh 去留有关的实况 */
export interface WindowDshState {
  state: ProcessState
  /** dsh 已就绪 URL；null = 未运行或尚未取得 URL，此时不能保留 */
  url: string | null
}

/**
 * GET /api/window/state 与 SSE `window-state` 事件的完整载荷。
 * 只有注入宿主凭据的主页面会请求它；字段按 camelCase 与后端对齐。
 */
export interface WindowState {
  visibility: WindowVisibility
  closePrompt: ClosePrompt | null
  exitGuard: ExitGuard | null
  /** 当前生效配置（用于只读的去留提示） */
  effectiveConfig: Config
  /** dsh 实际去留实况（不能仅凭 keepDshOnExit 推断） */
  dsh: WindowDshState
}

/** 日志流来源 */
export type LogStream = 'stdout' | 'stderr' | 'system' | 'upgrade'

/** 单行日志；ts 为 RFC3339 UTC */
export interface LogLine {
  seq: number
  ts: string
  stream: LogStream
  text: string
}

/** GET /api/logs 响应 */
export interface LogsResponse {
  lines: LogLine[]
  nextSeq: number
  total: number
}

/** GET /api/command-preview 响应 */
export interface CommandPreview {
  program: string
  args: string[]
  commandLine: string
}

/** GET /api/versions 响应 */
export interface VersionsResponse {
  /** 当前已安装版本；未知为 null */
  current: string | null
  /** dist-tags，例如 latest / next */
  tags: Record<string, string>
  versions: string[]
  error?: string
}

/** GET /api/health 响应 */
export interface HealthResponse {
  ok: boolean
  version: string
  configPath: string
}

/** 本机网卡 IP 地址（GET /api/local-ips） */
export interface LocalIp {
  address: string
  interface: string
  family: 'ipv4' | 'ipv6'
  recommended: boolean
}

/** GET /api/local-ips 响应 */
export interface LocalIpsResponse {
  ips: LocalIp[]
  recommended: string | null
  error?: string
}

/** POST /api/open 响应 */
export interface OpenUrlResponse {
  ok: boolean
  /** webview = 内嵌 WebView2 桌面窗口；app = Edge/Chrome --app；browser = 默认浏览器；none = 未能打开 */
  mode: 'webview' | 'app' | 'browser' | 'none'
  url: string
}

/** POST /api/upgrade 响应（202） */
export interface UpgradeAcceptedResponse {
  accepted: boolean
}

/** 后端错误响应体 */
export interface ApiErrorBody {
  error: string
}

/** 第三方插件来源：registry = npm registry（唯一可升级）；local = 本地路径；git = Git 仓库；url = 远程 URL */
export type PluginSource = 'registry' | 'local' | 'git' | 'url'

/** 第三方插件信息（GET /api/plugins 列表项；官方 @deepseek-ai/* 包不在清单内） */
export interface PluginInfo {
  name: string
  /** 已安装版本；未安装或读取失败为 null */
  version: string | null
  /** package.json 中的依赖规格（版本范围 / 路径 / Git / URL） */
  spec: string
  /** 是否出现在 dsh.profile.bundles 中（关闭不等于卸载） */
  enabled: boolean
  source: PluginSource
  /** 仅 npm registry 来源为 true */
  upgradable: boolean
}

/** GET /api/plugins 响应；profile 不存在或清单损坏时 plugins 为空且 error 给出原因 */
export interface PluginsResponse {
  profile: string
  profileDir: string
  plugins: PluginInfo[]
  error?: string | null
}

/** GET /api/plugins/versions 响应 */
export interface PluginVersionsResponse {
  name: string
  /** 当前已安装版本；未知为 null */
  current: string | null
  latest: string | null
  tags: Record<string, string>
  versions: string[]
  error?: string | null
}

/** POST /api/plugins/enable | /disable 响应 */
export interface PluginMutationResponse {
  changed: string[]
  unchanged: string[]
  restarted: boolean
  warning: string | null
  plugins: PluginInfo[]
}

/** POST /api/plugins/remove 响应 */
export interface PluginRemoveResponse {
  removed: string[]
  restarted: boolean
  warning: string | null
  plugins: PluginInfo[]
}

/** POST /api/plugins/upgrade 响应 */
export interface PluginUpgradeResponse {
  name: string
  /** 变更前版本；未知为 null */
  from: string | null
  /** 变更后的目标版本 */
  version: string
  restarted: boolean
  warning: string | null
  plugins: PluginInfo[]
}

/** 插件导出文档中的单个插件（GET /api/plugins/export） */
export interface PluginExportItem {
  name: string
  /** package.json 中的依赖规格（版本范围 / 路径 / Git / URL） */
  spec: string
  /** 导出时的已安装版本；未知为 null */
  version: string | null
  /** 导出时是否在 profile 中启用 */
  enabled: boolean
  source: PluginSource
}

/** GET /api/plugins/export 响应：可下载为 JSON 并在其他主机导入的插件清单文档 */
export interface PluginExportDocument {
  format: 'dsh-web-launcher.plugins'
  version: 1
  /** 导出时间（ISO8601） */
  exportedAt: string
  /** 启动器版本 */
  launcherVersion: string
  /** 导出时的 profile */
  profile: string
  plugins: PluginExportItem[]
}

/** GET /api/plugins/registry-versions 响应（查询失败仍为 200，并通过 error 返回中文原因） */
export interface PluginRegistryVersionsResponse {
  name: string
  /** 当前已安装版本；未知为 null */
  current: string | null
  /** npm latest 标签版本；缺失为 null */
  latest: string | null
  tags: Record<string, string>
  /** 可用版本，已按降序排列 */
  versions: string[]
  error: string | null
}

/** 批量安装/更新的单个目标（version 仅 registry 来源需要） */
export interface PluginInstallItem {
  name: string
  source: PluginSource
  spec: string
  /** 仅 registry 来源携带：目标版本 */
  version?: string
}

/** POST /api/plugins/install-batch 请求体 */
export interface PluginInstallBatchRequest {
  items: PluginInstallItem[]
}

/** 批量安装/更新中单项处理结果的动作 */
export type PluginInstallStatus = 'installed' | 'updated' | 'skipped' | 'failed'

/** 批量安装/更新中单个插件的处理结果 */
export interface PluginInstallResult {
  name: string
  action: PluginInstallStatus
  /** 变更前版本；未安装或未知为 null */
  from: string | null
  /** 安装/更新后的版本；失败时可能为 null */
  version: string | null
  message: string | null
}

/** POST /api/plugins/install-batch 响应；部分失败仍是 200，逐项看 results */
export interface PluginInstallBatchResponse {
  results: PluginInstallResult[]
  restarted: boolean
  warning: string | null
  plugins: PluginInfo[]
}

/** GET /api/plugins/updates 的单项：仅 npm 来源的插件会返回 */
export interface PluginUpdateInfo {
  name: string
  /** 已安装版本；未知为 null */
  current: string | null
  /** npm latest；查询失败时为 null */
  latest: string | null
  /** 仅当 latest 严格高于 current 时为 true */
  updateAvailable: boolean
  /** 检查该插件更新失败时的原因 */
  error?: string | null
}

/** GET /api/plugins/updates 响应 */
export interface PluginUpdatesResponse {
  plugins: PluginUpdateInfo[]
}

export type PluginBatchUpgradeStatus = 'upgraded' | 'skipped' | 'failed'

/** 批量升级中单个插件的处理结果 */
export interface PluginBatchUpgradeResult {
  name: string
  status: PluginBatchUpgradeStatus
  /** 升级前版本；未知为 null */
  from: string | null
  /** 升级后的版本；skipped 时为检测到的最新版本（若有） */
  version: string | null
  message?: string | null
}

/** POST /api/plugins/upgrade-batch 响应；部分失败仍是 200，逐项看 results */
export interface PluginBatchUpgradeResponse {
  results: PluginBatchUpgradeResult[]
  restarted: boolean
  warning: string | null
  plugins: PluginInfo[]
}

// ---------- 启动器自更新（GET /api/launcher-update 全量快照） ----------

/** 更新清单中的一个平台包；file 与 sha256 都来自已确认的正式 Release。 */
export interface LauncherUpdatePackage {
  file: string
  size: number
  sha256: string
}

/** 最近一次检查结果；字段名与后端的 camelCase 序列化一致。 */
export type LauncherUpdateCheckOutcome =
  | { kind: 'up-to-date'; latestVersion: string | null }
  | { kind: 'available'; version: string }
  | { kind: 'failed'; message: string }
  | { kind: 'uncomparable'; message: string }

export type LauncherUpdateCheckTrigger = 'automatic' | 'manual'

export interface LauncherUpdateCheckView {
  inProgress: boolean
  trigger: LauncherUpdateCheckTrigger | null
  lastCheckedAt: string | null
  outcome: LauncherUpdateCheckOutcome | null
  /** 仅本次进程内手动检查失败时出现；自动检查失败只进 outcome。 */
  manualFailure: string | null
}

export interface LauncherUpdateCandidateView {
  version: string
  tag: string
  publishedAt: string
  notes: string
  package: LauncherUpdatePackage | null
  releasePageUrl: string | null
  missingPlatformReason: string | null
  ignored: boolean
  canStart: boolean
}

/** 统一状态阻止更新的原因；kind 是稳定机器标识（如 blocked-op、blocked-dsh）。 */
export interface LauncherUpdateBlockedReason {
  kind: string
  message: string
}

/** 进行中的更新事务进度；phase 由后端事务定义，前端只展示不推演。 */
export interface LauncherUpdateProgressView {
  transactionId: string
  version: string
  phase: string
  detail: string
  completed: number | null
  total: number | null
  cancellable: boolean
}

export type LauncherUpdateInstallOutcome = 'success' | 'failed' | 'cancelled'

export interface LauncherUpdateResultView {
  transactionId: string
  version: string
  outcome: LauncherUpdateInstallOutcome
  phase: string
  message: string
  at: string
}

/** GET /api/launcher-update 与动作端点返回的权威全量快照。 */
export interface LauncherUpdateSnapshot {
  schemaVersion: number
  instanceId: string
  currentVersion: string
  platform: string
  autoCheckEnabled: boolean
  check: LauncherUpdateCheckView
  candidate: LauncherUpdateCandidateView | null
  blockedReason: LauncherUpdateBlockedReason | null
  progress: LauncherUpdateProgressView | null
  result: LauncherUpdateResultView | null
  warning: string | null
}

/** SSE 事件名到载荷类型的映射；launcher-update 只携带空对象提醒，须重新 GET。 */
export interface SseEventMap {
  status: Status
  log: LogLine
  upgrade: UpgradeStatus
  'window-state': WindowState
  'launcher-update': Record<string, never>
}

export type SseEventName = keyof SseEventMap
