import type { LogStream, ProcessState, UpgradePhase, WindowMode } from './types'

/** 进程状态中文文案 */
export const PROCESS_STATE_LABELS: Record<ProcessState, string> = {
  stopped: '已停止',
  starting: '启动中',
  running: '运行中',
  stopping: '停止中',
  error: '出错',
}

/** 升级阶段中文文案 */
export const UPGRADE_PHASE_LABELS: Record<UpgradePhase, string> = {
  idle: '空闲',
  running: '升级中',
  done: '已完成',
  error: '失败',
}

/** 日志流中文文案 */
export const LOG_STREAM_LABELS: Record<LogStream, string> = {
  stdout: '输出',
  stderr: '错误',
  system: '系统',
  upgrade: '升级',
}

/** 窗口打开方式中文文案 */
export const WINDOW_MODE_LABELS: Record<WindowMode, string> = {
  app: '内嵌桌面窗口',
  browser: '默认浏览器',
}

const EMPTY_TEXT = '—'

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

function toDate(value: string | number | Date | null | undefined): Date | null {
  if (value === null || value === undefined || value === '') return null
  const d = value instanceof Date ? value : new Date(value)
  return Number.isNaN(d.getTime()) ? null : d
}

/** 格式化为本地时间 YYYY-MM-DD HH:mm:ss；空值或非法时间返回 fallback */
export function formatDateTime(
  value: string | number | Date | null | undefined,
  fallback = EMPTY_TEXT,
): string {
  const d = toDate(value)
  if (d === null) return fallback
  const date = `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`
  const time = `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`
  return `${date} ${time}`
}

/** 格式化为本地时间 HH:mm:ss（用于日志行显示） */
export function formatClock(
  value: string | number | Date | null | undefined,
  fallback = EMPTY_TEXT,
): string {
  const d = toDate(value)
  if (d === null) return fallback
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`
}

/** 进程状态中文文案；未知值原样返回 */
export function processStateLabel(state: string): string {
  return PROCESS_STATE_LABELS[state as ProcessState] ?? state
}

/** 升级阶段中文文案；未知值原样返回 */
export function upgradePhaseLabel(phase: string): string {
  return UPGRADE_PHASE_LABELS[phase as UpgradePhase] ?? phase
}

/** 日志流中文文案；未知值原样返回 */
export function logStreamLabel(stream: string): string {
  return LOG_STREAM_LABELS[stream as LogStream] ?? stream
}

/** 窗口打开方式中文文案；未知值原样返回 */
export function windowModeLabel(mode: string): string {
  return WINDOW_MODE_LABELS[mode as WindowMode] ?? mode
}

/** 格式化运行时长：HH:mm:ss（超过一天显示「N天 HH:mm:ss」） */
export function formatUptime(
  startedAt: string | null | undefined,
  now: number | Date = Date.now(),
): string {
  const start = toDate(startedAt)
  if (start === null) return EMPTY_TEXT
  const endMs = now instanceof Date ? now.getTime() : now
  let totalSeconds = Math.max(0, Math.floor((endMs - start.getTime()) / 1000))
  const days = Math.floor(totalSeconds / 86400)
  totalSeconds -= days * 86400
  const hours = Math.floor(totalSeconds / 3600)
  const minutes = Math.floor((totalSeconds % 3600) / 60)
  const seconds = totalSeconds % 60
  const clock = `${pad2(hours)}:${pad2(minutes)}:${pad2(seconds)}`
  return days > 0 ? `${days}天 ${clock}` : clock
}

/** 退出码中文说明；null/undefined 返回占位符 */
export function formatExitCode(exitCode: number | null | undefined): string {
  if (exitCode === null || exitCode === undefined) return EMPTY_TEXT
  return exitCode === 0 ? '0（正常退出）' : `${exitCode}（异常退出）`
}
