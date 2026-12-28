import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import * as api from '../lib/api'
import type { LauncherUpdateSnapshot } from '../lib/types'
import { errorMessage } from '../lib/utils'
import {
  clearPostponedVersion,
  initialLauncherUpdateClientState,
  launcherUpdateClientReducer,
  pendingLauncherUpdateAction,
  readPostponedVersion,
  rememberPostponedVersion,
  shouldShowLauncherUpdateBanner,
  type LauncherUpdateActionKind,
  type LauncherUpdateRequestKind,
} from '../lib/launcherUpdateClient'
import { useLauncher } from './LauncherContext'

export interface LauncherUpdateContextValue {
  /** 最近一次成功 GET / 动作响应得到的全量快照；更新展示的唯一权威。 */
  snapshot: LauncherUpdateSnapshot | null
  /** 最近一次请求的真实错误；失败不会本地生成新快照或自动开始安装。 */
  error: string | null
  /** 尚无快照且没有错误。 */
  loading: boolean
  /** 正在后台刷新（GET）或在显式重试。 */
  refreshing: boolean
  /** 用户动作在途；按钮据此禁用，重连/事件刷新不是动作。 */
  pendingAction: LauncherUpdateActionKind | null
  /** 当前实例被“稍后”的版本（仅 sessionStorage，不写磁盘忽略）。 */
  postponedVersion: string | null
  /** 横幅/侧栏提示是否应出现；不表示可立即安装（blockedReason 另见快照）。 */
  bannerVisible: boolean
  connected: boolean
  connectionLost: boolean
  refresh: () => Promise<void>
  checkNow: () => Promise<void>
  ignoreCandidate: (version: string) => Promise<void>
  startUpdate: (version: string, transactionId?: string) => Promise<void>
  postponeBanner: () => void
  clearError: () => void
}

const LauncherUpdateContext = createContext<LauncherUpdateContextValue | null>(null)

const DEFAULT_REFRESH_ERROR = '无法读取启动器更新状态，请重试'
const DEFAULT_CHECK_ERROR = '检查启动器更新失败，请重试'
const DEFAULT_IGNORE_ERROR = '忽略启动器更新失败，请重试'
const DEFAULT_START_ERROR = '开始启动器更新失败，请重试'

export function LauncherUpdateProvider({ children }: { children: ReactNode }) {
  // 独立于 DSH 升级状态：本 Provider 不读取、不修改 upgrade。
  const { launcherUpdateSignal, connected, connectionLost } = useLauncher()
  const [state, dispatch] = useReducer(launcherUpdateClientReducer, initialLauncherUpdateClientState())
  const [snoozeRevision, setSnoozeRevision] = useState(0)

  const aliveRef = useRef(true)
  const queueRef = useRef<Promise<void>>(Promise.resolve())
  const tokenRef = useRef(0)
  const activeActionRef = useRef<{ token: number; kind: LauncherUpdateActionKind } | null>(null)
  const refreshTokenRef = useRef<number | null>(null)
  const reconcileScheduledRef = useRef(false)
  const reconcileQueuedRef = useRef(false)
  const refreshPromiseRef = useRef<Promise<void> | null>(null)
  const reconcileRef = useRef<() => Promise<void>>(() => Promise.resolve())

  useEffect(() => {
    aliveRef.current = true
    return () => {
      aliveRef.current = false
    }
  }, [])

  // 全部请求串行，避免两个 GET/动作同时在途；请求代号另外负责丢弃过期响应。
  const enqueueTask = useCallback((task: () => Promise<void>): Promise<void> => {
    const run = queueRef.current.then(task)
    queueRef.current = run.then(
      () => undefined,
      () => undefined,
    )
    return run
  }, [])

  // 后台对账：加载、SSE 提醒、重连成功和配置保存后都走这一条 GET。
  // 若用户动作在途，则排队到动作结束；同一时刻只保留一个 GET。
  const startRefresh = useCallback((): Promise<void> => {
    const token = ++tokenRef.current
    refreshTokenRef.current = token
    reconcileScheduledRef.current = true
    dispatch({ type: 'begin', token, kind: 'refresh' })
    const run = enqueueTask(async () => {
      if (!aliveRef.current || tokenRef.current !== token) return
      try {
        const next = await api.getLauncherUpdate()
        if (aliveRef.current && tokenRef.current === token) {
          dispatch({ type: 'resolve', token, snapshot: next })
        }
      } catch (err) {
        if (aliveRef.current && tokenRef.current === token) {
          dispatch({ type: 'reject', token, message: errorMessage(err, DEFAULT_REFRESH_ERROR) })
        }
      }
    })
    refreshPromiseRef.current = run
    void run.then(() => {
      if (refreshTokenRef.current !== token) return
      refreshTokenRef.current = null
      reconcileScheduledRef.current = false
      refreshPromiseRef.current = null
      if (aliveRef.current && activeActionRef.current === null && reconcileQueuedRef.current) {
        reconcileQueuedRef.current = false
        void reconcileRef.current()
      }
    })
    return run
  }, [enqueueTask])

  const reconcile = useCallback((): Promise<void> => {
    if (!aliveRef.current) return Promise.resolve()
    if (activeActionRef.current !== null) {
      reconcileQueuedRef.current = true
      return Promise.resolve()
    }
    if (reconcileScheduledRef.current) {
      reconcileQueuedRef.current = true
      return refreshPromiseRef.current ?? Promise.resolve()
    }
    return startRefresh()
  }, [startRefresh])

  useEffect(() => {
    reconcileRef.current = reconcile
  }, [reconcile])

  const runAction = useCallback(
    async (
      kind: LauncherUpdateActionKind,
      call: () => Promise<LauncherUpdateSnapshot>,
      fallback: string,
      onSuccess?: (snapshot: LauncherUpdateSnapshot) => void,
    ): Promise<void> => {
      if (!aliveRef.current) return
      const token = ++tokenRef.current
      activeActionRef.current = { token, kind }
      dispatch({ type: 'begin', token, kind })
      let shouldRefresh = false
      await enqueueTask(async () => {
        if (!aliveRef.current || tokenRef.current !== token) return
        try {
          const next = await call()
          if (aliveRef.current && tokenRef.current === token) {
            dispatch({ type: 'resolve', token, snapshot: next })
            onSuccess?.(next)
            shouldRefresh = true
          }
        } catch (err) {
          if (aliveRef.current && tokenRef.current === token) {
            dispatch({ type: 'reject', token, message: errorMessage(err, fallback) })
            // 真实错误必须留给用户看并显式重试；不让排队的背景对账立即把它盖掉。
            reconcileQueuedRef.current = false
          }
        }
      })
      if (activeActionRef.current?.token === token) activeActionRef.current = null
      if (aliveRef.current && activeActionRef.current === null) {
        if (shouldRefresh) reconcileQueuedRef.current = true
        if (reconcileQueuedRef.current) {
          reconcileQueuedRef.current = false
          void reconcileRef.current()
        }
      }
    },
    [enqueueTask],
  )

  // 加载、SSE launcher-update 提醒、重连 onOpen 和配置保存成功都只递增此信号。
  useEffect(() => {
    void reconcile()
  }, [launcherUpdateSignal, reconcile])

  const handleCheckSuccess = useCallback((snapshot: LauncherUpdateSnapshot) => {
    // 手动检查成功：同版本被重新展示，解除仅属于本 WebView 的“稍后”。
    clearPostponedVersion(snapshot.instanceId)
    setSnoozeRevision((value) => value + 1)
  }, [])

  const refresh = useCallback((): Promise<void> => reconcile(), [reconcile])

  const checkNow = useCallback((): Promise<void> => {
    return runAction(
      'check',
      () => api.checkLauncherUpdate(),
      DEFAULT_CHECK_ERROR,
      handleCheckSuccess,
    )
  }, [runAction, handleCheckSuccess])

  const ignoreCandidate = useCallback((version: string): Promise<void> => {
    return runAction('ignore', () => api.ignoreLauncherUpdate(version), DEFAULT_IGNORE_ERROR)
  }, [runAction])

  const startUpdate = useCallback((version: string, transactionId?: string): Promise<void> => {
    return runAction(
      'start',
      () => api.startLauncherUpdate(version, transactionId),
      DEFAULT_START_ERROR,
    )
  }, [runAction])

  const postponeBanner = useCallback(() => {
    const snapshot = state.snapshot
    const candidate = snapshot?.candidate ?? null
    if (snapshot === null || candidate === null || candidate.ignored || !candidate.canStart) return
    rememberPostponedVersion(snapshot.instanceId, candidate.version)
    setSnoozeRevision((value) => value + 1)
  }, [state.snapshot])

  const clearError = useCallback(() => dispatch({ type: 'clear-error' }), [])

  const postponedVersion = useMemo(
    () => (state.snapshot === null ? null : readPostponedVersion(state.snapshot.instanceId)),
    [state.snapshot, snoozeRevision],
  )
  const bannerVisible = shouldShowLauncherUpdateBanner(state.snapshot, postponedVersion)
  const pendingAction = pendingLauncherUpdateAction(state)
  const loading = state.snapshot === null && state.error === null
  const refreshing = state.pending?.kind === 'refresh'

  const value: LauncherUpdateContextValue = {
    snapshot: state.snapshot,
    error: state.error,
    loading,
    refreshing,
    pendingAction,
    postponedVersion,
    bannerVisible,
    connected,
    connectionLost,
    refresh,
    checkNow,
    ignoreCandidate,
    startUpdate,
    postponeBanner,
    clearError,
  }

  return <LauncherUpdateContext.Provider value={value}>{children}</LauncherUpdateContext.Provider>
}

export function useLauncherUpdate(): LauncherUpdateContextValue {
  const context = useContext(LauncherUpdateContext)
  if (!context) throw new Error('useLauncherUpdate 必须在 LauncherUpdateProvider 内使用')
  return context
}

// 让未使用类型导入只在类型层引用，避免 verbatimModuleSyntax 下的值导入。
export type LauncherUpdateRefreshKind = Extract<LauncherUpdateRequestKind, 'refresh'>
