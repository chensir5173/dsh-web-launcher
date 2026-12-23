/**
 * DSH Web Launcher 后端 HTTP API 契约类型定义。
 * 契约来源：0-AI-WorkSpace/plan/dsh-web-launcher/plan.md
 */

/** 窗口打开方式：app = 内嵌 WebView2 桌面窗口（无窗口模式回退 Edge/Chrome --app），browser = 默认浏览器 */
export type WindowMode = 'app' | 'browser'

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

/** SSE 事件名到载荷类型的映射 */
export interface SseEventMap {
  status: Status
  log: LogLine
  upgrade: UpgradeStatus
}

export type SseEventName = keyof SseEventMap
