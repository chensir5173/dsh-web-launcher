import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import * as api from '../lib/api'
import type {
  CloseResponseAction,
  CloseResponseResult,
  ExitResponseResult,
  ShowWindowResponse,
} from '../lib/api'
import type {
  Config,
  HealthResponse,
  LogLine,
  LogStream,
  OpenMode,
  OpenUrlResponse,
  Status,
  UpgradeStatus,
  VersionsResponse,
  WindowState,
} from '../lib/types'
import { errorMessage } from '../lib/utils'
import {
  acceptWindowSnapshot,
  hasHostBridge,
  initialWindowBridgeState,
  settleClosePrompt,
  settleExitGuard,
  type WindowBridgeState,
} from '../lib/windowBridge'

export type ToastKind = 'success' | 'error' | 'info'

export interface ToastItem {
  id: number
  kind: ToastKind
  message: string
}

export type LogFilter = 'all' | LogStream

export interface LauncherContextValue {
  status: Status | null
  config: Config | null
  health: HealthResponse | null
  /** 页面是否注入了宿主凭据；无凭据的普通浏览器不请求 window/state，也不展示原生弹框 */
  hostBridgeAvailable: boolean
  /** 经 id 去重采纳的宿主窗口快照；无凭据或首次对账完成前为 null */
  windowState: WindowState | null
  /** 仅在首次展示一个新 closePrompt id 时递增 */
  closePromptEpoch: number
  /** 仅在首次展示一个新 exitGuard id 时递增 */
  exitGuardEpoch: number
  versions: VersionsResponse | null
  versionsLoading: boolean
  versionsError: string | null
  upgrade: UpgradeStatus
  connected: boolean
  connectionLost: boolean
  /** 仅递增的信号：加载/SSE launcher-update/重连/配置保存后让更新快照对账。 */
  launcherUpdateSignal: number
  initialLoading: boolean
  initialError: string | null
  logs: LogLine[]
  logTotal: number
  logFilter: LogFilter
  logDrawerOpen: boolean
  logAutoScroll: boolean
  logScrollSignal: number
  toasts: ToastItem[]
  refreshAll: () => Promise<void>
  refreshWindowState: () => Promise<void>
  refreshStatus: () => Promise<void>
  refreshUpgradeStatus: () => Promise<void>
  refreshVersions: (force?: boolean) => Promise<void>
  startService: () => Promise<boolean>
  stopService: () => Promise<boolean>
  restartService: () => Promise<boolean>
  openWebUi: (mode?: OpenMode) => Promise<OpenUrlResponse | null>
  showWindow: () => Promise<ShowWindowResponse>
  saveConfig: (next: Config) => Promise<Config>
  respondClosePrompt: (action: CloseResponseAction, remember?: boolean) => Promise<CloseResponseResult>
  respondExitGuard: (confirm: boolean) => Promise<ExitResponseResult>
  startUpgrade: (version: string, restart: boolean) => Promise<boolean>
  clearLogs: () => Promise<void>
  pushToast: (kind: ToastKind, message: string) => void
  dismissToast: (id: number) => void
  openLogs: (filter?: LogFilter) => void
  closeLogs: () => void
  toggleLogs: () => void
  setLogFilter: (filter: LogFilter) => void
  setLogAutoScroll: (value: boolean) => void
  requestLogScrollBottom: () => void
}

const DEFAULT_LOG_CAP = 5000
const LOG_FLUSH_MS = 60
const DRAWER_STORAGE_KEY = 'dsh-launcher.logDrawer'

const IDLE_UPGRADE: UpgradeStatus = {
  running: false,
  target: null,
  phase: 'idle',
  message: null,
  finishedAt: null,
}

function sameConfig(a: Config | null, b: Config): boolean {
  return a !== null && JSON.stringify(a) === JSON.stringify(b)
}

const LauncherContext = createContext<LauncherContextValue | null>(null)

function readDrawerOpen(): boolean {
  try {
    return window.localStorage.getItem(DRAWER_STORAGE_KEY) === '1'
  } catch {
    return false
  }
}

export function LauncherProvider({ children }: { children: ReactNode }) {
  const [hostBridgeAvailable] = useState<boolean>(() => hasHostBridge())
  const [status, setStatus] = useState<Status | null>(null)
  const [config, setConfig] = useState<Config | null>(null)
  const [health, setHealth] = useState<HealthResponse | null>(null)
  const [versions, setVersions] = useState<VersionsResponse | null>(null)
  const [versionsLoading, setVersionsLoading] = useState(true)
  const [versionsError, setVersionsError] = useState<string | null>(null)
  const [upgrade, setUpgrade] = useState<UpgradeStatus>(IDLE_UPGRADE)
  const [connected, setConnected] = useState(false)
  const [connectionLost, setConnectionLost] = useState(false)
  const [launcherUpdateSignal, setLauncherUpdateSignal] = useState(0)
  const [initialLoading, setInitialLoading] = useState(true)
  const [initialError, setInitialError] = useState<string | null>(null)
  const [logs, setLogs] = useState<LogLine[]>([])
  const [logTotal, setLogTotal] = useState(0)
  const [logFilter, setLogFilter] = useState<LogFilter>('all')
  const [logDrawerOpen, setLogDrawerOpen] = useState<boolean>(readDrawerOpen)
  const [logAutoScroll, setLogAutoScroll] = useState(true)
  const [logScrollSignal, setLogScrollSignal] = useState(0)
  const [toasts, setToasts] = useState<ToastItem[]>([])
  const [windowBridge, setWindowBridge] = useState<WindowBridgeState>(() => initialWindowBridgeState())

  // ---- refs（用于稳定回调与高频日志缓冲） ----
  const statusRef = useRef<Status | null>(null)
  const configRef = useRef<Config | null>(null)
  const upgradeRef = useRef<UpgradeStatus>(IDLE_UPGRADE)
  const logsRef = useRef<LogLine[]>([])
  const seqSetRef = useRef<Set<number>>(new Set())
  const lastSeqRef = useRef(0)
  const pendingRef = useRef<LogLine[]>([])
  const flushTimerRef = useRef<number | null>(null)
  const logsInitializedRef = useRef(false)
  const maxLinesRef = useRef(DEFAULT_LOG_CAP)
  const toastTimersRef = useRef<Map<number, number>>(new Map())
  const toastIdRef = useRef(0)
  const applyUpgradeRef = useRef<(next: UpgradeStatus, announce: boolean) => void>(() => {})
  const adoptStatusRef = useRef<(st: Status, announce?: boolean) => void>(() => {})
  const windowBridgeRef = useRef<WindowBridgeState>(windowBridge)
  const windowRevisionRef = useRef(0)
  const reconcileInFlightRef = useRef<Promise<void> | null>(null)
  const reconcileQueuedRef = useRef(false)

  // ---- toast ----
  const dismissToast = useCallback((id: number) => {
    const timer = toastTimersRef.current.get(id)
    if (timer !== undefined) {
      window.clearTimeout(timer)
      toastTimersRef.current.delete(id)
    }
    setToasts((prev) => prev.filter((t) => t.id !== id))
  }, [])

  const pushToast = useCallback((kind: ToastKind, message: string) => {
    const id = ++toastIdRef.current
    setToasts((prev) => [...prev.slice(-3), { id, kind, message }])
    const ms = kind === 'error' ? 4500 : 2800
    const timer = window.setTimeout(() => {
      toastTimersRef.current.delete(id)
      setToasts((prev) => prev.filter((t) => t.id !== id))
    }, ms)
    toastTimersRef.current.set(id, timer)
  }, [])

  useEffect(() => {
    const timers = toastTimersRef.current
    return () => {
      timers.forEach((t) => window.clearTimeout(t))
      timers.clear()
    }
  }, [])

  // ---- versions ----
  const refreshVersions = useCallback(async (force = false) => {
    setVersionsLoading(true)
    try {
      const res = await api.getVersions(force)
      setVersions(res)
      setVersionsError(res.error ? res.error : null)
    } catch (err) {
      setVersionsError(errorMessage(err, '版本列表加载失败'))
    } finally {
      setVersionsLoading(false)
    }
  }, [])

  // ---- upgrade 状态迁移 ----
  const applyUpgrade = useCallback(
    (next: UpgradeStatus, announce: boolean) => {
      const prev = upgradeRef.current
      upgradeRef.current = next
      setUpgrade(next)
      if (!announce) return
      if (prev.running && !next.running) {
        if (next.phase === 'done') {
          pushToast('success', next.message ?? '升级完成' + (next.target ? '：' + next.target : ''))
          void refreshVersions(false)
          void api
            .getStatus()
            .then((st) => adoptStatusRef.current(st, false))
            .catch(() => {})
        } else if (next.phase === 'error') {
          pushToast('error', next.message ?? '升级失败')
          void refreshVersions(false)
        }
      }
    },
    [pushToast, refreshVersions],
  )

  useEffect(() => {
    applyUpgradeRef.current = applyUpgrade
  }, [applyUpgrade])

  // ---- 有效配置采纳（status 与 window-state 共用，保持 config / status.config 同源） ----
  const adoptEffectiveConfig = useCallback((next: Config) => {
    if (!sameConfig(configRef.current, next)) {
      configRef.current = next
      setConfig(next)
    }
    const prevStatus = statusRef.current
    if (prevStatus !== null && !sameConfig(prevStatus.config, next)) {
      const updated: Status = { ...prevStatus, config: next }
      statusRef.current = updated
      setStatus(updated)
    }
  }, [])

  // ---- status 采纳 ----
  const adoptStatus = useCallback((st: Status, announce = true) => {
    statusRef.current = st
    setStatus(st)
    if (st.config) adoptEffectiveConfig(st.config)
    if (st.upgrade) applyUpgradeRef.current(st.upgrade, announce)
  }, [adoptEffectiveConfig])

  useEffect(() => {
    adoptStatusRef.current = adoptStatus
  }, [adoptStatus])

  // ---- 宿主窗口桥：按 id 去重、线性化回应与 GET 对账 ----
  const acceptWindowState = useCallback(
    (incoming: WindowState) => {
      if (!hostBridgeAvailable) return
      const prev = windowBridgeRef.current
      const next = acceptWindowSnapshot(prev, incoming)
      // 带已退役旧 id 的迟到快照：整份忽略，也不采纳其中的有效配置/实况。
      if (next === prev) return
      windowRevisionRef.current += 1
      windowBridgeRef.current = next
      setWindowBridge(next)
      if (next.snapshot !== null) adoptEffectiveConfig(next.snapshot.effectiveConfig)
    },
    [adoptEffectiveConfig, hostBridgeAvailable],
  )

  const retireClosePrompt = useCallback((promptId: string) => {
    const prev = windowBridgeRef.current
    const next = settleClosePrompt(prev, promptId)
    if (next === prev) return
    windowRevisionRef.current += 1
    windowBridgeRef.current = next
    setWindowBridge(next)
  }, [])

  const retireExitGuard = useCallback((guardId: string) => {
    const prev = windowBridgeRef.current
    const next = settleExitGuard(prev, guardId)
    if (next === prev) return
    windowRevisionRef.current += 1
    windowBridgeRef.current = next
    setWindowBridge(next)
  }, [])

  /**
   * 串行化 GET /api/window/state：并发触发合并为一次追加对账，避免乱序响应互相覆盖。
   * 任一新快照/成功结算都会推进 revision；早于它的在途 GET 响应直接丢弃，不能把旧状态写回。
   */
  const reconcileWindowState = useCallback(async (): Promise<void> => {
    if (!hostBridgeAvailable) return
    const inFlight = reconcileInFlightRef.current
    if (inFlight !== null) {
      reconcileQueuedRef.current = true
      await inFlight
      return
    }
    const run = (async () => {
      try {
        do {
          reconcileQueuedRef.current = false
          if (!hostBridgeAvailable) break
          const revision = windowRevisionRef.current
          try {
            const incoming = await api.windowState()
            if (windowRevisionRef.current === revision) acceptWindowState(incoming)
          } catch {
            // 对账失败保留最近一次快照；下次重连、页面可见或操作后重试。
          }
        } while (reconcileQueuedRef.current && hostBridgeAvailable)
      } finally {
        reconcileInFlightRef.current = null
      }
    })()
    reconcileInFlightRef.current = run
    await run
  }, [acceptWindowState, hostBridgeAvailable])

  const respondClosePrompt = useCallback(
    async (action: CloseResponseAction, remember = false): Promise<CloseResponseResult> => {
      if (!hostBridgeAvailable) {
        throw new api.ApiError(401, '无法回应关闭提示：当前页面没有宿主凭据')
      }
      const promptId = windowBridgeRef.current.snapshot?.closePrompt?.id
      if (!promptId) throw new api.ApiError(409, '当前没有待回应的关闭提示')
      try {
        const result = await api.closeResponse(promptId, action, remember)
        retireClosePrompt(promptId)
        void reconcileWindowState()
        return result
      } catch (err) {
        // 409 仅表示这个 id 已过期/被消费：立即退役并重新对账，绝不能再用它重放。
        if (err instanceof api.ApiError && err.status === 409) {
          retireClosePrompt(promptId)
          void reconcileWindowState()
        }
        throw err
      }
    },
    [hostBridgeAvailable, reconcileWindowState, retireClosePrompt],
  )

  const respondExitGuard = useCallback(
    async (confirm: boolean): Promise<ExitResponseResult> => {
      if (!hostBridgeAvailable) {
        throw new api.ApiError(401, '无法回应退出守卫：当前页面没有宿主凭据')
      }
      const guardId = windowBridgeRef.current.snapshot?.exitGuard?.id
      if (!guardId) throw new api.ApiError(409, '当前没有待确认的退出守卫')
      try {
        const result = await api.exitResponse(guardId, confirm)
        retireExitGuard(guardId)
        void reconcileWindowState()
        return result
      } catch (err) {
        if (err instanceof api.ApiError && err.status === 409) {
          retireExitGuard(guardId)
          void reconcileWindowState()
        }
        throw err
      }
    },
    [hostBridgeAvailable, reconcileWindowState, retireExitGuard],
  )

  const showWindow = useCallback((): Promise<ShowWindowResponse> => api.showWindow(), [])

  // ---- 日志容量随配置变化 ----
  useEffect(() => {
    const n = config?.logBufferSize
    maxLinesRef.current =
      typeof n === 'number' && n > 0 ? Math.max(DEFAULT_LOG_CAP, Math.min(n, 1_000_000)) : DEFAULT_LOG_CAP
    const prev = logsRef.current
    if (prev.length > maxLinesRef.current) {
      const next = prev.slice(prev.length - maxLinesRef.current)
      const keep = new Set<number>()
      for (const line of next) keep.add(line.seq)
      seqSetRef.current = keep
      logsRef.current = next
      setLogs(next)
      setLogTotal((t) => Math.min(t, next.length))
    }
  }, [config?.logBufferSize])

  // ---- 日志：缓冲 + 节流 flush ----
  const flushPending = useCallback(() => {
    flushTimerRef.current = null
    const incoming = pendingRef.current
    if (incoming.length === 0) return
    pendingRef.current = []
    const merged = logsRef.current.concat(incoming).sort((a, b) => a.seq - b.seq)
    const max = maxLinesRef.current
    let next = merged
    if (merged.length > max) {
      const drop = merged.length - max
      next = merged.slice(drop)
      for (let i = 0; i < drop; i++) seqSetRef.current.delete(merged[i].seq)
    }
    logsRef.current = next
    setLogs(next)
  }, [])

  const scheduleLogFlush = useCallback(() => {
    if (flushTimerRef.current !== null) return
    flushTimerRef.current = window.setTimeout(flushPending, LOG_FLUSH_MS)
  }, [flushPending])

  const appendLogs = useCallback(
    (lines: LogLine[], updateTotal = true) => {
      let added = 0
      for (const line of lines) {
        if (!line || typeof line.seq !== 'number') continue
        if (seqSetRef.current.has(line.seq)) continue
        seqSetRef.current.add(line.seq)
        pendingRef.current.push(line)
        if (line.seq > lastSeqRef.current) lastSeqRef.current = line.seq
        added += 1
      }
      if (added > 0) {
        if (updateTotal) setLogTotal((t) => Math.min(maxLinesRef.current, t + added))
        scheduleLogFlush()
      }
      return added
    },
    [scheduleLogFlush],
  )

  const loadLogsFull = useCallback(async () => {
    const res = await api.getLogs()
    if (flushTimerRef.current !== null) {
      window.clearTimeout(flushTimerRef.current)
      flushTimerRef.current = null
    }
    const lines = (res.lines ?? []).filter(Boolean).slice().sort((a, b) => a.seq - b.seq)
    const pending = pendingRef.current
    pendingRef.current = []
    const map = new Map<number, LogLine>()
    for (const l of lines) map.set(l.seq, l)
    for (const l of pending) map.set(l.seq, l)
    let merged = Array.from(map.values()).sort((a, b) => a.seq - b.seq)
    const max = maxLinesRef.current
    if (merged.length > max) merged = merged.slice(merged.length - max)
    const keep = new Set<number>()
    for (const l of merged) keep.add(l.seq)
    seqSetRef.current = keep
    logsRef.current = merged
    let maxSeq = typeof res.nextSeq === 'number' ? res.nextSeq : 0
    for (const l of merged) if (l.seq > maxSeq) maxSeq = l.seq
    if (maxSeq > lastSeqRef.current) lastSeqRef.current = maxSeq
    logsInitializedRef.current = true
    setLogs(merged)
    const pendingExtra = pending.filter((l) => !map.has(l.seq)).length
    setLogTotal(Math.min(max, Math.max(res.total ?? merged.length, merged.length) + pendingExtra))
  }, [])

  const syncLogsAfter = useCallback(async () => {
    if (!logsInitializedRef.current) {
      await loadLogsFull()
      return
    }
    const after = lastSeqRef.current
    const res = await api.getLogs({ after })
    if (res.lines && res.lines.length > 0) appendLogs(res.lines, false)
    if (typeof res.nextSeq === 'number' && res.nextSeq > lastSeqRef.current) lastSeqRef.current = res.nextSeq
    if (typeof res.total === 'number') {
      setLogTotal((prev) => Math.min(maxLinesRef.current, Math.max(res.total, prev)))
    }
  }, [appendLogs, loadLogsFull])

  const clearLogs = useCallback(async () => {
    try {
      await api.clearLogs()
      if (flushTimerRef.current !== null) {
        window.clearTimeout(flushTimerRef.current)
        flushTimerRef.current = null
      }
      pendingRef.current = []
      seqSetRef.current = new Set()
      logsRef.current = []
      setLogs([])
      setLogTotal(0)
      pushToast('success', '日志已清空')
    } catch (err) {
      pushToast('error', errorMessage(err))
    }
  }, [pushToast])

  // ---- 初始加载 / 刷新 ----
  const loadInitial = useCallback(async () => {
    setInitialLoading(true)
    // 日志与版本列表可能较慢（npm view 有超时），不阻塞首屏
    void loadLogsFull().catch(() => {})
    void refreshVersions(false)
    const [stR, cfgR, healthR] = await Promise.allSettled([api.getStatus(), api.getConfig(), api.getHealth()])
    if (stR.status === 'fulfilled') {
      setInitialError(null)
      adoptStatusRef.current(stR.value, false)
    } else {
      setInitialError(errorMessage(stR.reason, '无法连接到启动器服务'))
    }
    if (cfgR.status === 'fulfilled') {
      configRef.current = cfgR.value
      setConfig(cfgR.value)
    }
    if (healthR.status === 'fulfilled') setHealth(healthR.value)
    setInitialLoading(false)
  }, [loadLogsFull, refreshVersions])

  // ---- 服务操作 ----
  const refreshStatus = useCallback(async () => {
    try {
      const st = await api.getStatus()
      adoptStatusRef.current(st, true)
    } catch {
      // 静默失败：SSE / 其它操作会继续更新状态
    }
  }, [])

  const refreshUpgradeStatus = useCallback(async () => {
    try {
      const u = await api.getUpgradeStatus()
      applyUpgradeRef.current(u, true)
    } catch {
      // 静默失败
    }
  }, [])

  const startService = useCallback(async (): Promise<boolean> => {
    try {
      const st = await api.start()
      adoptStatusRef.current(st, true)
      if (st.state === 'error' && st.error) pushToast('error', st.error)
      return true
    } catch (err) {
      pushToast('error', errorMessage(err))
      return false
    }
  }, [pushToast])

  const stopService = useCallback(async (): Promise<boolean> => {
    try {
      const st = await api.stop()
      adoptStatusRef.current(st, true)
      return true
    } catch (err) {
      pushToast('error', errorMessage(err))
      return false
    }
  }, [pushToast])

  const restartService = useCallback(async (): Promise<boolean> => {
    try {
      const st = await api.restart()
      adoptStatusRef.current(st, true)
      if (st.state === 'error' && st.error) pushToast('error', st.error)
      return true
    } catch (err) {
      pushToast('error', errorMessage(err))
      return false
    }
  }, [pushToast])

  const openWebUi = useCallback(async (mode?: OpenMode): Promise<OpenUrlResponse | null> => {
    try {
      const res = await api.openUrl(mode)
      if (!res.ok || res.mode === 'none') {
        pushToast(
          'error',
          mode === 'webview'
            ? '无法打开 Web UI：未能创建桌面 WebView 窗口，请复制链接手动打开'
            : mode === 'browser'
              ? '无法打开 Web UI：无法调用系统默认浏览器，请复制链接手动打开'
              : '无法打开 Web UI：未能创建桌面窗口，请复制链接手动打开',
        )
        return res
      }
      pushToast(
        'success',
        res.mode === 'webview'
          ? '已在内嵌桌面窗口打开 Web UI'
          : res.mode === 'app'
            ? '已在应用窗口打开 Web UI'
            : '已在默认浏览器打开 Web UI',
      )
      return res
    } catch (err) {
      pushToast('error', errorMessage(err))
      return null
    }
  }, [pushToast])

  const saveConfig = useCallback(async (next: Config): Promise<Config> => {
    const saved = await api.putConfig(next)
    configRef.current = saved
    setConfig(saved)
    const prev = statusRef.current
    if (prev) {
      const updated = { ...prev, config: saved }
      statusRef.current = updated
      setStatus(updated)
    }
    // autoCheckLauncherUpdates 等配置保存成功后，让更新快照重新对账；不碰 DSH 升级状态。
    setLauncherUpdateSignal((value) => value + 1)
    return saved
  }, [])

  const startUpgradeFlow = useCallback(
    async (version: string, restart: boolean): Promise<boolean> => {
      try {
        const res = await api.startUpgrade(version, restart)
        if (!res || !res.accepted) {
          pushToast('error', '后端未接受升级请求')
          return false
        }
        pushToast('info', '已开始升级到 ' + version)
        try {
          const u = await api.getUpgradeStatus()
          applyUpgradeRef.current(u, true)
        } catch {
          // 等待 SSE 推送
        }
        return true
      } catch (err) {
        pushToast('error', errorMessage(err))
        return false
      }
    },
    [pushToast],
  )

  // ---- 日志抽屉 ----
  const persistDrawer = useCallback((open: boolean) => {
    try {
      window.localStorage.setItem(DRAWER_STORAGE_KEY, open ? '1' : '0')
    } catch {
      // 忽略存储失败
    }
  }, [])

  const openLogs = useCallback(
    (filter?: LogFilter) => {
      if (filter !== undefined) setLogFilter(filter)
      setLogDrawerOpen(true)
      persistDrawer(true)
      setLogScrollSignal((n) => n + 1)
    },
    [persistDrawer],
  )

  const closeLogs = useCallback(() => {
    setLogDrawerOpen(false)
    persistDrawer(false)
  }, [persistDrawer])

  const toggleLogs = useCallback(() => {
    const next = !logDrawerOpen
    setLogDrawerOpen(next)
    persistDrawer(next)
    if (next) setLogScrollSignal((n) => n + 1)
  }, [logDrawerOpen, persistDrawer])

  const requestLogScrollBottom = useCallback(() => {
    setLogScrollSignal((n) => n + 1)
  }, [])

  useEffect(() => {
    if (logDrawerOpen) setLogScrollSignal((n) => n + 1)
  }, [logDrawerOpen])

  // ---- 宿主桥初始加载与页面恢复可见时对账（无凭据绝不发请求） ----
  useEffect(() => {
    if (!hostBridgeAvailable) return
    void reconcileWindowState()
    const handleVisibilityChange = () => {
      if (document.visibilityState === 'visible') void reconcileWindowState()
    }
    document.addEventListener('visibilitychange', handleVisibilityChange)
    return () => document.removeEventListener('visibilitychange', handleVisibilityChange)
  }, [hostBridgeAvailable, reconcileWindowState])

  // ---- 启动引导 + SSE 订阅 ----
  useEffect(() => {
    let cancelled = false
    let conn: { unsubscribe: () => void } | null = null

    const start = async () => {
      await loadInitial()
      if (cancelled) return
      conn = api.connectEvents({
        onStatus: (st) => adoptStatusRef.current(st, true),
        onLog: (line) => {
          appendLogs([line])
        },
        onUpgrade: (u) => applyUpgradeRef.current(u, true),
        // launcher-update 只是变化提醒，不携带可应用的状态；只递增信号触发 GET。
        onLauncherUpdate: () => setLauncherUpdateSignal((value) => value + 1),
        // window-state 只是提醒；真正的初始/重连恢复都走 GET /api/window/state 对账。
        onWindowState: hostBridgeAvailable ? acceptWindowState : undefined,
        onOpen: () => {
          setConnected(true)
          setConnectionLost(false)
          // 重连/首次 SSE 建立后同取最新启动器更新快照（不会触发检查或安装）。
          setLauncherUpdateSignal((value) => value + 1)
          void reconcileWindowState()
          void (async () => {
            try {
              const st = await api.getStatus()
              adoptStatusRef.current(st, true)
            } catch {
              // 忽略单次补拉失败
            }
            try {
              await syncLogsAfter()
            } catch {
              // 忽略单次补拉失败
            }
          })()
        },
        onError: () => {
          setConnected(false)
          setConnectionLost(true)
        },
      })
    }
    void start()

    return () => {
      cancelled = true
      if (conn) conn.unsubscribe()
    }
  }, [hostBridgeAvailable, acceptWindowState, loadInitial, appendLogs, reconcileWindowState, syncLogsAfter])

  const value: LauncherContextValue = {
    status,
    config,
    health,
    hostBridgeAvailable,
    windowState: windowBridge.snapshot,
    closePromptEpoch: windowBridge.promptEpoch,
    exitGuardEpoch: windowBridge.guardEpoch,
    versions,
    versionsLoading,
    versionsError,
    upgrade,
    connected,
    connectionLost,
    launcherUpdateSignal,
    initialLoading,
    initialError,
    logs,
    logTotal,
    logFilter,
    logDrawerOpen,
    logAutoScroll,
    logScrollSignal,
    toasts,
    refreshAll: loadInitial,
    refreshWindowState: reconcileWindowState,
    refreshStatus,
    refreshUpgradeStatus,
    refreshVersions,
    startService,
    stopService,
    restartService,
    openWebUi,
    showWindow,
    saveConfig,
    respondClosePrompt,
    respondExitGuard,
    startUpgrade: startUpgradeFlow,
    clearLogs,
    pushToast,
    dismissToast,
    openLogs,
    closeLogs,
    toggleLogs,
    setLogFilter,
    setLogAutoScroll,
    requestLogScrollBottom,
  }

  return <LauncherContext.Provider value={value}>{children}</LauncherContext.Provider>
}

export function useLauncher(): LauncherContextValue {
  const ctx = useContext(LauncherContext)
  if (!ctx) throw new Error('useLauncher 必须在 LauncherProvider 内使用')
  return ctx
}
