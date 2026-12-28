import type { LauncherUpdateSnapshot } from './types.ts'

/** 发往后端的启动器更新请求种类；refresh 是公开只读的 GET，其余需要宿主凭据。 */
export type LauncherUpdateRequestKind = 'refresh' | 'check' | 'ignore' | 'start'

/** 用户动作型请求；SSE 提醒与手动重试都只触发 refresh。 */
export type LauncherUpdateActionKind = Exclude<LauncherUpdateRequestKind, 'refresh'>

export interface LauncherUpdatePending {
  token: number
  kind: LauncherUpdateRequestKind
}

/** 客户端只保存服务端快照/真实错误；绝不本地模拟下载、安装或回滚。 */
export interface LauncherUpdateClientState {
  snapshot: LauncherUpdateSnapshot | null
  error: string | null
  /** 最近发出的请求代号；任何更早的响应/错误都被丢弃。 */
  latestToken: number
  pending: LauncherUpdatePending | null
}

export type LauncherUpdateClientAction =
  | { type: 'begin'; token: number; kind: LauncherUpdateRequestKind }
  | { type: 'resolve'; token: number; snapshot: LauncherUpdateSnapshot }
  | { type: 'reject'; token: number; message: string }
  | { type: 'clear-error' }

export function initialLauncherUpdateClientState(): LauncherUpdateClientState {
  return { snapshot: null, error: null, latestToken: 0, pending: null }
}

export function launcherUpdateClientReducer(
  state: LauncherUpdateClientState,
  action: LauncherUpdateClientAction,
): LauncherUpdateClientState {
  switch (action.type) {
    case 'begin':
      if (action.token <= state.latestToken) return state
      return {
        ...state,
        latestToken: action.token,
        pending: { token: action.token, kind: action.kind },
        error: null,
      }
    case 'resolve':
      if (state.pending?.token !== action.token || state.latestToken !== action.token) return state
      return { ...state, snapshot: action.snapshot, pending: null, error: null }
    case 'reject':
      if (state.pending?.token !== action.token || state.latestToken !== action.token) return state
      return { ...state, pending: null, error: action.message }
    case 'clear-error':
      if (state.error === null) return state
      return { ...state, error: null }
  }
}

/** 仅当前请求的 pending 是动作型时才返回，供界面禁用重复按钮/显示在途。 */
export function pendingLauncherUpdateAction(state: LauncherUpdateClientState): LauncherUpdateActionKind | null {
  const kind = state.pending?.kind
  return kind === 'check' || kind === 'ignore' || kind === 'start' ? kind : null
}

// ---------- “稍后”：只记在当前 WebView 的 sessionStorage，不写磁盘忽略 ----------

export const LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX = 'dsh-launcher.launcher-update.snooze:'

/** 浏览器 Storage 的最小结构（测试可注入内存实现）。 */
export interface LauncherUpdateSnoozeStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

function defaultSnoozeStorage(): LauncherUpdateSnoozeStorage | null {
  try {
    return typeof sessionStorage === 'undefined' ? null : sessionStorage
  } catch {
    return null
  }
}

/** 以本实例的 instanceId 隔离：重启后 instanceId 变化，不继承上一次的稍后。 */
export function launcherUpdateSnoozeKey(instanceId: string): string {
  return LAUNCHER_UPDATE_SNOOZE_KEY_PREFIX + encodeURIComponent(instanceId)
}

export function readPostponedVersion(
  instanceId: string,
  storage: LauncherUpdateSnoozeStorage | null = defaultSnoozeStorage(),
): string | null {
  if (instanceId === '' || storage === null) return null
  try {
    const value = storage.getItem(launcherUpdateSnoozeKey(instanceId))
    return value !== null && value !== '' ? value : null
  } catch {
    return null
  }
}

export function rememberPostponedVersion(
  instanceId: string,
  version: string,
  storage: LauncherUpdateSnoozeStorage | null = defaultSnoozeStorage(),
): boolean {
  if (instanceId === '' || version === '' || storage === null) return false
  try {
    storage.setItem(launcherUpdateSnoozeKey(instanceId), version)
    return true
  } catch {
    return false
  }
}

export function clearPostponedVersion(
  instanceId: string,
  storage: LauncherUpdateSnoozeStorage | null = defaultSnoozeStorage(),
): boolean {
  if (instanceId === '' || storage === null) return false
  try {
    storage.removeItem(launcherUpdateSnoozeKey(instanceId))
    return true
  } catch {
    return false
  }
}

/**
 * 横幅只应在存在未忽略且可执行的候选、并且当前版本没有被“稍后”隐藏时出现。
 * 稍后不写忽略集合、不关自动检查、不移除侧栏标记；手动检查成功后由调用方清掉本键。
 */
export function shouldShowLauncherUpdateBanner(
  snapshot: LauncherUpdateSnapshot | null,
  postponedVersion: string | null,
): boolean {
  if (snapshot === null) return false
  const candidate = snapshot.candidate
  if (candidate === null || candidate.ignored || !candidate.canStart) return false
  return candidate.version !== postponedVersion
}
