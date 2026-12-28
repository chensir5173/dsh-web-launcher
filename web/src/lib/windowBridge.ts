/**
 * 窗口关闭行为的前端纯逻辑：宿主凭据探测、window-state 快照按 id 去重、
 * dsh 去留文案与「不再询问」草稿。不访问 DOM / fetch / React，可直接在 Node 测试。
 */
import type { WindowDshState, WindowState } from './types'

/** 与 src/hosttoken.rs 对齐：宿主只把凭据注入主 WebView 文档。 */
export const HOST_TOKEN_GLOBAL = '__LAUNCHER_HOST_TOKEN__'
export const HOST_TOKEN_HEADER = 'X-Launcher-Host-Token'

interface HostTokenHolder {
  __LAUNCHER_HOST_TOKEN__?: unknown
}

/**
 * 读取宿主注入的凭据。只有非空字符串才算数（trim 后）；缺失或别的类型 → null。
 * 普通浏览器没有这个全局，因而不会请求窗口状态，也不展示原生责任弹框。
 */
export function readHostToken(source: unknown = globalThis): string | null {
  if (source === null || typeof source !== 'object') return null
  const raw = (source as HostTokenHolder).__LAUNCHER_HOST_TOKEN__
  if (typeof raw !== 'string') return null
  const token = raw.trim()
  return token.length > 0 ? token : null
}

/** 是否有可用的宿主桥（存在注入的非空凭据）。 */
export function hasHostBridge(source: unknown = globalThis): boolean {
  return readHostToken(source) !== null
}

/**
 * 有宿主凭据才返回请求头；无凭据返回空对象。
 * 绝不用空串或占位 token 去调用 /api/window/* 控制端点。
 */
export function hostTokenHeaders(token: string | null = readHostToken()): Record<string, string> {
  if (typeof token !== 'string') return {}
  const trimmed = token.trim()
  return trimmed.length > 0 ? { [HOST_TOKEN_HEADER]: trimmed } : {}
}

/**
 * window-state reducer 的状态。
 * `snapshot` 是最近采纳的宿主视图；其中 closePrompt / exitGuard 一定是当前应展示的 id，
 * 被成功回应过的、被新 id 取代的旧 id 已过滤，不会再出现在 snapshot 中。
 */
export interface WindowBridgeState {
  snapshot: WindowState | null
  /** 曾展示过、现在不应再显示的 id（被成功回应或被新 id 取代） */
  retiredPromptIds: string[]
  retiredGuardIds: string[]
  /** 仅在开始展示一个新 prompt id 时递增；同 id 的重复快照 / reconnect 不变 */
  promptEpoch: number
  guardEpoch: number
}

export function initialWindowBridgeState(): WindowBridgeState {
  return {
    snapshot: null,
    retiredPromptIds: [],
    retiredGuardIds: [],
    promptEpoch: 0,
    guardEpoch: 0,
  }
}

/**
 * 采纳一份来自 GET /api/window/state 或 window-state SSE 的完整快照。
 * - 同一个 prompt/guard id 再次出现只更新快照内容（例如操作进度、配置、dsh 实况），
 *   不递增 epoch：调用方据此知道不要把弹框当作新弹框重新打开、不要重置本地草稿。
 * - 快照里消失的当前 id 记入 retired；迟到的、仍带着 retired id 的旧快照整份忽略。
 * - 新 id 总是覆盖旧 id 并递增对应 epoch。
 * 首次加载与每次重连重新 GET 后，直接把它交给本函数即可完成覆盖对账。
 */
export function acceptWindowSnapshot(state: WindowBridgeState, incoming: WindowState): WindowBridgeState {
  const nextPrompt = incoming.closePrompt
  const nextGuard = incoming.exitGuard

  // 迟到旧快照：带着已退役的 id，整份忽略，不能把旧弹框重新打开或覆盖新提示。
  if (nextPrompt !== null && state.retiredPromptIds.includes(nextPrompt.id)) return state
  if (nextGuard !== null && state.retiredGuardIds.includes(nextGuard.id)) return state

  const currentPromptId = state.snapshot?.closePrompt?.id ?? null
  const currentGuardId = state.snapshot?.exitGuard?.id ?? null
  const nextPromptId = nextPrompt?.id ?? null
  const nextGuardId = nextGuard?.id ?? null

  const retiredPromptIds = [...state.retiredPromptIds]
  if (currentPromptId !== null && currentPromptId !== nextPromptId && !retiredPromptIds.includes(currentPromptId)) {
    retiredPromptIds.push(currentPromptId)
  }
  const retiredGuardIds = [...state.retiredGuardIds]
  if (currentGuardId !== null && currentGuardId !== nextGuardId && !retiredGuardIds.includes(currentGuardId)) {
    retiredGuardIds.push(currentGuardId)
  }

  const promptChanged = nextPromptId !== null && nextPromptId !== currentPromptId
  const guardChanged = nextGuardId !== null && nextGuardId !== currentGuardId

  return {
    snapshot: incoming,
    retiredPromptIds,
    retiredGuardIds,
    promptEpoch: state.promptEpoch + (promptChanged ? 1 : 0),
    guardEpoch: state.guardEpoch + (guardChanged ? 1 : 0),
  }
}

/**
 * 关闭响应成功后调用：响应过的 prompt id 不再展示，迟到的同 id 快照无效。
 * 失败（4xx/5xx/网络错误）时不要调用，保留弹框以便重试。
 */
export function settleClosePrompt(state: WindowBridgeState, promptId: string): WindowBridgeState {
  if (state.retiredPromptIds.includes(promptId)) return state
  const retiredPromptIds = [...state.retiredPromptIds, promptId]
  const snapshot =
    state.snapshot !== null && state.snapshot.closePrompt?.id === promptId
      ? { ...state.snapshot, closePrompt: null }
      : state.snapshot
  return { ...state, snapshot, retiredPromptIds }
}

/** 退出守卫确认/取消成功后调用：语义与 settleClosePrompt 相同。 */
export function settleExitGuard(state: WindowBridgeState, guardId: string): WindowBridgeState {
  if (state.retiredGuardIds.includes(guardId)) return state
  const retiredGuardIds = [...state.retiredGuardIds, guardId]
  const snapshot =
    state.snapshot !== null && state.snapshot.exitGuard?.id === guardId
      ? { ...state.snapshot, exitGuard: null }
      : state.snapshot
  return { ...state, snapshot, retiredGuardIds }
}

/** 退出后 dsh 去留文案分支；只有 `retained` 才允许承诺后台继续运行。 */
export type ExitRetentionKind = 'retained' | 'not-ready' | 'stopped'

export interface ExitRetentionCopy {
  kind: ExitRetentionKind
  /** 只有 true 时才能说 dsh 会继续在后台运行 */
  retained: boolean
  /** 给用户看的只读说明 */
  text: string
}

export const EXIT_RETENTION_TEXT = {
  retained: '退出启动器后，dsh 将继续在后台运行。',
  notReady: '当前没有可保留的运行中 dsh；退出启动器后不会留下后台 dsh。',
  stopped: '退出启动器时，dsh 将随启动器停止。',
} as const

/**
 * 三分支文案：
 * - keep=false → 随启动器停止（无论 dsh 当前状态）；
 * - keep=true 且 state=running 且 URL 非空 → 才可承诺保留；
 * - keep=true 其余情况（未就绪/无 URL/未运行）→ 明示当前无可保留。
 */
export function exitRetentionCopy(
  keepDshOnExit: boolean,
  dsh: Pick<WindowDshState, 'state' | 'url'>,
): ExitRetentionCopy {
  if (!keepDshOnExit) {
    return { kind: 'stopped', retained: false, text: EXIT_RETENTION_TEXT.stopped }
  }
  const ready = dsh.state === 'running' && typeof dsh.url === 'string' && dsh.url.trim().length > 0
  if (ready) {
    return { kind: 'retained', retained: true, text: EXIT_RETENTION_TEXT.retained }
  }
  return { kind: 'not-ready', retained: false, text: EXIT_RETENTION_TEXT.notReady }
}

/** ClosePromptDialog 的本地草稿：promptId 改变或重新打开时，remember 重置为 false。 */
export interface ClosePromptDraft {
  promptId: string | null
  remember: boolean
}

/** 新打开（或关闭后重新打开）时使用：强制从未勾选开始。 */
export function openClosePromptDraft(promptId: string): ClosePromptDraft {
  return { promptId, remember: false }
}

/** 无 prompt 的初始草稿。 */
export function initialClosePromptDraft(): ClosePromptDraft {
  return { promptId: null, remember: false }
}

/**
 * 用当前 prompt id 对齐草稿：同一个 id → 返回原对象（保留用户勾选）；
 * 换了 id 或关闭（null）→ 重置为未勾选。
 * 每次重新打开弹框仍需调用 openClosePromptDraft（或先 sync 到 null），
 * 以免同一 id 的再次打开沿用上一次的 remember。
 */
export function syncClosePromptDraft(draft: ClosePromptDraft, promptId: string | null): ClosePromptDraft {
  if (draft.promptId === promptId) return draft
  return { promptId, remember: false }
}

/** 切换「不再询问」；没有打开中的 prompt 时不改动。 */
export function setClosePromptRemember(draft: ClosePromptDraft, remember: boolean): ClosePromptDraft {
  if (draft.promptId === null || draft.remember === remember) return draft
  return { promptId: draft.promptId, remember }
}
