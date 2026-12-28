import type {
  CommandPreview,
  Config,
  HealthResponse,
  LocalIpsResponse,
  LogLine,
  LogsResponse,
  LauncherUpdateSnapshot,
  OpenMode,
  OpenUrlResponse,
  PluginExportDocument,
  PluginInstallBatchResponse,
  PluginInstallItem,
  PluginMutationResponse,
  PluginBatchUpgradeResponse,
  PluginRegistryVersionsResponse,
  PluginRemoveResponse,
  PluginsResponse,
  PluginUpdatesResponse,
  PluginUpgradeResponse,
  PluginVersionsResponse,
  Status,
  UpgradeAcceptedResponse,
  UpgradeStatus,
  VersionsResponse,
  WindowState,
} from './types'
import { hostTokenHeaders } from './windowBridge.ts'
import { normalizeSafeExternalUrl } from './releaseNotes.ts'

/** 默认 API 基础路径（同源；开发环境由 Vite 代理 /api → http://127.0.0.1:17800） */
export const API_BASE = '/api'

/** 后端返回非 2xx 或无法连接时抛出的错误 */
export class ApiError extends Error {
  readonly status: number
  readonly body: unknown

  constructor(status: number, message: string, body?: unknown) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.body = body
  }
}

function extractErrorMessage(status: number, statusText: string, body: unknown, rawText: string): string {
  if (body !== null && typeof body === 'object' && 'error' in body) {
    const error = (body as { error?: unknown }).error
    if (typeof error === 'string' && error.trim() !== '') return error
  }
  const text = rawText.trim()
  if (text !== '') return text
  return `请求失败（HTTP ${status}${statusText ? ` ${statusText}` : ''}）`
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers)
  if (init.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json')
  }

  let res: Response
  try {
    res = await fetch(`${API_BASE}${path}`, { ...init, headers })
  } catch (cause) {
    const detail = cause instanceof Error ? cause.message : String(cause)
    throw new ApiError(0, `无法连接到启动器服务：${detail}`, cause)
  }

  if (!res.ok) {
    let rawText = ''
    let body: unknown
    try {
      rawText = await res.text()
      if (rawText !== '') {
        try {
          body = JSON.parse(rawText)
        } catch {
          // 错误体不是 JSON，保留原文
        }
      }
    } catch {
      // 读取错误体失败时退回状态码文案
    }
    throw new ApiError(res.status, extractErrorMessage(res.status, res.statusText, body, rawText), body)
  }

  if (res.status === 204) return undefined as T
  const text = await res.text()
  if (text === '') return undefined as T
  return JSON.parse(text) as T
}

/**
 * 宿主桥控制端点（窗口状态、关闭回应、退出守卫）的请求头。
 * 普通浏览器/DSH WebUI 没有注入凭据：调用方直接收到 401 ApiError，绝不发出网络请求。
 */
function requireHostHeaders(action: string): Record<string, string> {
  const headers = hostTokenHeaders()
  if (Object.keys(headers).length === 0) {
    throw new ApiError(401, `无法${action}：当前页面没有宿主凭据`)
  }
  return headers
}

// ---------- 健康 / 进程控制 ----------

export function getHealth(): Promise<HealthResponse> {
  return request<HealthResponse>('/health')
}

export function getStatus(): Promise<Status> {
  return request<Status>('/status')
}

/** 启动 dsh；已运行返回 409 ApiError */
export function start(): Promise<Status> {
  return request<Status>('/start', { method: 'POST' })
}

export function stop(): Promise<Status> {
  return request<Status>('/stop', { method: 'POST' })
}

/** 重启 dsh（先停后启） */
export function restart(): Promise<Status> {
  return request<Status>('/restart', { method: 'POST' })
}

// ---------- 配置 ----------

export function getConfig(): Promise<Config> {
  return request<Config>('/config')
}

/** 保存完整配置并写盘；运行中修改需重启才生效 */
export function putConfig(config: Config): Promise<Config> {
  return request<Config>('/config', { method: 'PUT', body: JSON.stringify(config) })
}

// ---------- 宿主窗口桥（仅注入凭据的主 WebView 可用） ----------

/** 关闭提示的回应动作；与后端 CloseAction 对齐（JSON 小写）。 */
export type CloseResponseAction = 'cancel' | 'minimize' | 'quit'

export type CloseResponseResult =
  | { ok: true; outcome: 'cancelled' }
  | { ok: true; outcome: 'minimized'; remembered: boolean }
  | { ok: true; outcome: 'finalizing' }
  | { ok: true; outcome: 'guardPending'; guardId: string }

export interface ExitResponseResult {
  ok: true
  outcome: 'cancelled' | 'finalizing'
}

export interface ShowWindowResponse {
  ok: true
}

/**
 * GET /api/window/state：权威窗口快照（可见性、待回应提示/守卫、有效配置与 dsh 实况）。
 * 只在存在宿主凭据时请求；无凭据不回落到匿名请求。
 */
export async function windowState(): Promise<WindowState> {
  const headers = requireHostHeaders('读取窗口状态')
  return request<WindowState>('/window/state', { headers, cache: 'no-store' })
}

/** POST /api/window/close-response：回应当前关闭提示；陈旧/重放 id 由后端以 409 拒绝。 */
export async function closeResponse(
  promptId: string,
  action: CloseResponseAction,
  remember = false,
): Promise<CloseResponseResult> {
  const headers = requireHostHeaders('回应关闭提示')
  return request<CloseResponseResult>('/window/close-response', {
    method: 'POST',
    headers,
    body: JSON.stringify({ promptId, action, remember }),
  })
}

/** POST /api/window/exit-response：确认或取消退出守卫；陈旧/重放 id 由后端以 409 拒绝。 */
export async function exitResponse(guardId: string, confirm: boolean): Promise<ExitResponseResult> {
  const headers = requireHostHeaders('回应退出守卫')
  return request<ExitResponseResult>('/window/exit-response', {
    method: 'POST',
    headers,
    body: JSON.stringify({ guardId, confirm }),
  })
}

/** POST /api/window/show：唤醒并前置已有主窗口；按契约无需宿主凭据，也不得携带凭据。 */
export async function showWindow(): Promise<ShowWindowResponse> {
  return request<ShowWindowResponse>('/window/show', { method: 'POST' })
}

/** 按当前配置生成 dsh 命令行预览（不执行） */
export function getCommandPreview(): Promise<CommandPreview> {
  return request<CommandPreview>('/command-preview')
}

// ---------- 本机 IP ----------

/** 枚举当前系统可用的网卡 IP（自动检测，用于 --host 下拉框） */
export function getLocalIps(): Promise<LocalIpsResponse> {
  return request<LocalIpsResponse>('/local-ips')
}

// ---------- 日志 ----------

export interface GetLogsParams {
  /** 只返回 seq 大于 after 的日志 */
  after?: number
  /** 最多返回条数 */
  limit?: number
}

export function getLogs(params: GetLogsParams = {}): Promise<LogsResponse> {
  const search = new URLSearchParams()
  if (params.after !== undefined) search.set('after', String(params.after))
  if (params.limit !== undefined) search.set('limit', String(params.limit))
  const qs = search.toString()
  return request<LogsResponse>(`/logs${qs ? `?${qs}` : ''}`)
}

/** 清空后端内存日志缓冲（不影响正在运行的进程） */
export function clearLogs(): Promise<void> {
  return request<void>('/logs/clear', { method: 'POST' })
}

// ---------- 版本 / 升级 ----------

/** 列出可用版本与 dist-tags（后端缓存 60s；refresh=true 强制刷新） */
export function getVersions(refresh = false): Promise<VersionsResponse> {
  return request<VersionsResponse>(`/versions${refresh ? '?refresh=1' : ''}`)
}

/** 触发升级（POST /api/upgrade，202）；进行中返回 409 ApiError */
export function startUpgrade(version: string, restart?: boolean): Promise<UpgradeAcceptedResponse> {
  const payload: { version: string; restart?: boolean } = { version }
  if (restart !== undefined) payload.restart = restart
  return request<UpgradeAcceptedResponse>('/upgrade', { method: 'POST', body: JSON.stringify(payload) })
}

export function getUpgradeStatus(): Promise<UpgradeStatus> {
  return request<UpgradeStatus>('/upgrade/status')
}

// ---------- 启动器自更新（只影响启动器本体，与上面的 DSH 升级无关） ----------

/**
 * GET /api/launcher-update：唯一权威更新快照（公开只读）。
 * SSE 的 launcher-update 事件只是提醒，收到后必须重新取这份全量快照；
 * 本调用不会发起检查、下载或安装，也不在客户端推演进度。
 */
export function getLauncherUpdate(): Promise<LauncherUpdateSnapshot> {
  return request<LauncherUpdateSnapshot>('/launcher-update', { cache: 'no-store' })
}

/** 手动检查启动器更新；与自动检查开关无关。无宿主凭据时在发请求前拒绝。 */
export async function checkLauncherUpdate(): Promise<LauncherUpdateSnapshot> {
  const headers = requireHostHeaders('检查启动器更新')
  return request<LauncherUpdateSnapshot>('/launcher-update/check', {
    method: 'POST',
    headers,
    body: '{}',
  })
}

/** 忽略一个精确版本（跨重启生效）；手动重新检查到同版本时由服务端解除。 */
export async function ignoreLauncherUpdate(version: string): Promise<LauncherUpdateSnapshot> {
  const headers = requireHostHeaders('忽略启动器更新')
  return request<LauncherUpdateSnapshot>('/launcher-update/ignore', {
    method: 'POST',
    headers,
    body: JSON.stringify({ version }),
  })
}

/** 开始下载安装；version 与可选的 transactionId 由服务端做最新性校验与幂等。 */
export async function startLauncherUpdate(
  version: string,
  transactionId?: string,
): Promise<LauncherUpdateSnapshot> {
  const headers = requireHostHeaders('更新启动器')
  const payload: { version: string; transactionId?: string } = { version }
  if (transactionId !== undefined) payload.transactionId = transactionId
  return request<LauncherUpdateSnapshot>('/launcher-update/start', {
    method: 'POST',
    headers,
    body: JSON.stringify(payload),
  })
}

// ---------- 打开 URL ----------

/** 让后端打开当前 DSH Web URL；不传 mode 沿用配置，传 mode 则显式指定浏览器/桌面 WebView；无 URL 时返回 409 ApiError */
export function openUrl(mode?: OpenMode): Promise<OpenUrlResponse> {
  const init: RequestInit = { method: 'POST' }
  if (mode !== undefined) init.body = JSON.stringify({ mode })
  return request<OpenUrlResponse>('/open', init)
}

export interface OpenExternalResponse {
  ok: true
}

/**
 * 仅由用户点击发布说明里的链接后调用：前端先校验成公网 HTTP(S) 地址，
 * 再带宿主凭据把该地址交给后端，由系统浏览器打开。无宿主凭据时在发起请求前失败；
 * 这里不接受说明文本指定的其他动作、主机或校验选项。
 */
export async function openExternalLink(url: string): Promise<OpenExternalResponse> {
  const normalized = normalizeSafeExternalUrl(url)
  if (normalized === null) {
    throw new ApiError(400, '外部链接不是可打开的公网 HTTP(S) 地址')
  }
  const headers = requireHostHeaders('打开外部链接')
  return request<OpenExternalResponse>('/open-external', {
    method: 'POST',
    headers,
    body: JSON.stringify({ url: normalized }),
  })
}

// ---------- 第三方插件管理 ----------

/** 列出当前 profile 的第三方插件；profile/清单异常时后端仍返回 200，error 给出原因 */
export function getPlugins(): Promise<PluginsResponse> {
  return request<PluginsResponse>('/plugins')
}

/** 查询指定第三方插件的可用版本与 dist-tags（仅允许当前清单中的插件名） */
export function getPluginVersions(name: string): Promise<PluginVersionsResponse> {
  return request<PluginVersionsResponse>(`/plugins/versions?name=${encodeURIComponent(name)}`)
}

/** 批量启用或关闭插件（后端一次写盘；关闭不等于卸载） */
export function setPluginsEnabled(names: string[], enabled: boolean): Promise<PluginMutationResponse> {
  const action = enabled ? 'enable' : 'disable'
  return request<PluginMutationResponse>(`/plugins/${action}`, {
    method: 'POST',
    body: JSON.stringify({ names }),
  })
}

/** 批量删除插件（后端调用 dsh plugin remove，一条命令移除多个包） */
export function removePlugins(names: string[]): Promise<PluginRemoveResponse> {
  return request<PluginRemoveResponse>('/plugins/remove', {
    method: 'POST',
    body: JSON.stringify({ names }),
  })
}

/** 升级/降级/重装指定插件；version 省略或为空时由后端解析 latest */
export function upgradePlugin(name: string, version?: string): Promise<PluginUpgradeResponse> {
  const payload: { name: string; version?: string } = { name }
  const target = version?.trim()
  if (target) payload.version = target
  return request<PluginUpgradeResponse>('/plugins/upgrade', {
    method: 'POST',
    body: JSON.stringify(payload),
  })
}

/** 检查当前 profile 中所有 npm 插件的可升级状态（后端并发查询 npm） */
export function getPluginUpdates(): Promise<PluginUpdatesResponse> {
  return request<PluginUpdatesResponse>('/plugins/updates')
}

/** 批量升级所选插件；后端跳过无需升级/非 npm 来源项，并在一次重启内完成所有升级 */
export function upgradePlugins(names: string[]): Promise<PluginBatchUpgradeResponse> {
  return request<PluginBatchUpgradeResponse>('/plugins/upgrade-batch', {
    method: 'POST',
    body: JSON.stringify({ names }),
  })
}

// ---------- 插件导出 / 导入（跨主机迁移） ----------

/** 导出当前 profile 的第三方插件清单（仅生成文档，不修改任何状态） */
export function exportPlugins(): Promise<PluginExportDocument> {
  return request<PluginExportDocument>('/plugins/export')
}

/** 查询指定包名在 npm registry 的可用版本（供导入清单选择目标版本；失败仍返回 200 并带 error） */
export function getPluginRegistryVersions(name: string): Promise<PluginRegistryVersionsResponse> {
  return request<PluginRegistryVersionsResponse>(
    `/plugins/registry-versions?name=${encodeURIComponent(name)}`,
  )
}

/** 批量安装/更新插件（部分失败仍返回 200，逐项看 results；非 registry 项不带 version） */
export function installPlugins(items: PluginInstallItem[]): Promise<PluginInstallBatchResponse> {
  return request<PluginInstallBatchResponse>('/plugins/install-batch', {
    method: 'POST',
    body: JSON.stringify({ items }),
  })
}

// ---------- SSE 事件流 ----------

export interface EventHandlers {
  /** 事件 status：连接建立时立即推送一次，之后状态变化时推送 */
  onStatus?: (status: Status) => void
  /** 事件 log：新的日志行 */
  onLog?: (line: LogLine) => void
  /** 事件 upgrade：升级状态变化 */
  onUpgrade?: (status: UpgradeStatus) => void
  /** 事件 window-state：仅作提醒，收到后仍应以 GET /api/window/state 快照对账 */
  onWindowState?: (state: WindowState) => void
  /** 事件 launcher-update：仅作变化提醒，收到后重新 GET /api/launcher-update */
  onLauncherUpdate?: () => void
  /** SSE 连接建立 / 重连成功 */
  onOpen?: () => void
  /** SSE 连接断开或出错（自动重连时也会触发） */
  onError?: (event: Event) => void
}

export interface ConnectEventsOptions {
  /** 后端基础地址，默认 ''（同源；开发环境走 Vite 代理） */
  baseUrl?: string
  /** 是否自动重连，默认 true */
  reconnect?: boolean
  /** 初始重连延迟（毫秒），默认 1000；失败后指数退避 */
  retryDelayMs?: number
  /** 最大重连延迟（毫秒），默认 15000 */
  maxRetryDelayMs?: number
}

export interface EventConnection {
  /** 停止监听并关闭连接；可重复调用 */
  unsubscribe: () => void
}

function parseEventData<T>(event: MessageEvent): T | null {
  try {
    return JSON.parse(String(event.data)) as T
  } catch (cause) {
    console.error('[api] 无法解析 SSE 事件数据', cause)
    return null
  }
}

/**
 * 订阅 /api/events SSE 事件流。
 * - 连接建立即收到一次 status 事件
 * - 断线后按指数退避自动重连，重连成功后延迟复位
 * - 返回 { unsubscribe } 用于停止监听并关闭连接
 */
export function connectEvents(
  handlers: EventHandlers,
  options: ConnectEventsOptions = {},
): EventConnection {
  const baseUrl = (options.baseUrl ?? '').replace(/\/+$/, '')
  const reconnectEnabled = options.reconnect ?? true
  const initialRetryDelay = Math.max(100, options.retryDelayMs ?? 1000)
  const maxRetryDelay = Math.max(initialRetryDelay, options.maxRetryDelayMs ?? 15000)

  let source: EventSource | null = null
  let retryTimer: ReturnType<typeof setTimeout> | null = null
  let retryDelay = initialRetryDelay
  let closed = false

  const handleOpen = () => {
    retryDelay = initialRetryDelay
    handlers.onOpen?.()
  }

  const handleStatus = (event: Event) => {
    const data = parseEventData<Status>(event as MessageEvent)
    if (data !== null) handlers.onStatus?.(data)
  }

  const handleLog = (event: Event) => {
    const data = parseEventData<LogLine>(event as MessageEvent)
    if (data !== null) handlers.onLog?.(data)
  }

  const handleUpgrade = (event: Event) => {
    const data = parseEventData<UpgradeStatus>(event as MessageEvent)
    if (data !== null) handlers.onUpgrade?.(data)
  }

  const handleWindowState = (event: Event) => {
    const data = parseEventData<WindowState>(event as MessageEvent)
    if (data !== null) handlers.onWindowState?.(data)
  }

  const handleLauncherUpdate = () => {
    handlers.onLauncherUpdate?.()
  }

  const closeSource = () => {
    if (source === null) return
    source.removeEventListener('open', handleOpen)
    source.removeEventListener('status', handleStatus)
    source.removeEventListener('log', handleLog)
    source.removeEventListener('upgrade', handleUpgrade)
    source.removeEventListener('window-state', handleWindowState)
    source.removeEventListener('launcher-update', handleLauncherUpdate)
    source.removeEventListener('error', handleError)
    source.close()
    source = null
  }

  const scheduleReconnect = () => {
    if (closed || !reconnectEnabled || retryTimer !== null) return
    const delay = retryDelay
    retryDelay = Math.min(retryDelay * 2, maxRetryDelay)
    retryTimer = setTimeout(() => {
      retryTimer = null
      if (!closed) open()
    }, delay)
  }

  const handleError = (event: Event) => {
    handlers.onError?.(event)
    if (closed) return
    if (!reconnectEnabled) {
      closeSource()
      return
    }
    // 关闭 EventSource 原生重连，改由指数退避统一调度
    closeSource()
    scheduleReconnect()
  }

  function open() {
    if (closed) return
    const es = new EventSource(`${baseUrl}${API_BASE}/events`)
    source = es
    es.addEventListener('open', handleOpen)
    es.addEventListener('status', handleStatus)
    es.addEventListener('log', handleLog)
    es.addEventListener('upgrade', handleUpgrade)
    es.addEventListener('window-state', handleWindowState)
    es.addEventListener('launcher-update', handleLauncherUpdate)
    es.addEventListener('error', handleError)
  }

  open()

  return {
    unsubscribe() {
      if (closed) return
      closed = true
      if (retryTimer !== null) {
        clearTimeout(retryTimer)
        retryTimer = null
      }
      closeSource()
    },
  }
}
