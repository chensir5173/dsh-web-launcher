import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import type { MouseEvent as ReactMouseEvent } from 'react'
import { createPortal } from 'react-dom'
import { Icon } from './Icon'
import type {
  GuardOperation,
  GuardOperationKind,
  WindowDshState,
} from '../lib/types'
import { exitRetentionCopy, type ExitRetentionCopy } from '../lib/windowBridge'

export interface ExitGuardDialogProps {
  /** 本次待确认退出的一次性 guard id；由宿主快照给出。 */
  guardId: string
  /** 当前仍在活动登记表中的操作实时列表；数量和每一项数据都来自这里。 */
  operations: readonly GuardOperation[]
  /** 当前有效配置里的退出保留策略，只读；只决定 dsh 去留，不保留启动器操作。 */
  keepDshOnExit: boolean
  /** dsh 此刻的真实状态与就绪 URL；未就绪时不能承诺后台继续运行。 */
  dsh: Pick<WindowDshState, 'state' | 'url'>
  /**
   * 提交对当前守卫的回应：true = 仍要退出，false = 取消。
   * 由宿主挂载方注入（仅有限定主页面可用）；组件自身不请求 API、不读取全局凭据。
   * 成功时由快照清除守卫后卸载；失败时抛出错误即可保留弹框并允许重试。
   */
  onRespond: (guardId: string, confirm: boolean) => Promise<unknown>
}

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([disabled]):not([type="hidden"])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(',')

function focusableWithin(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (element) => element.getClientRects().length > 0 && element.getAttribute('aria-hidden') !== 'true',
  )
}

function responseErrorDetail(error: unknown): string {
  if (error instanceof Error && error.message.trim().length > 0) return error.message.trim()
  if (typeof error === 'string' && error.trim().length > 0) return error.trim()
  return '请重试。'
}

/** 只给纯逻辑文案加重点，不改写其内容；找不到重点时原样显示。 */
function RetentionPolicyText({ copy }: { copy: ExitRetentionCopy }) {
  const emphasis =
    copy.kind === 'retained'
      ? 'dsh 将继续在后台运行'
      : copy.kind === 'stopped'
        ? 'dsh 将随启动器停止'
        : '当前没有可保留的运行中 dsh'
  const start = copy.text.indexOf(emphasis)
  if (start < 0) return <>{copy.text}</>
  const end = start + emphasis.length
  return (
    <>
      {copy.text.slice(0, start)}
      <b>{copy.text.slice(start, end)}</b>
      {copy.text.slice(end)}
    </>
  )
}

interface OperationKindView {
  icon: string
  label: string
  calm: boolean
}

const OPERATION_KIND_VIEW: Record<GuardOperationKind, OperationKindView> = {
  upgrade: { icon: 'upload', label: '升级中', calm: false },
  'plugin-write': { icon: 'refresh', label: '进行中', calm: true },
}

function operationKindView(kind: GuardOperationKind): OperationKindView {
  return OPERATION_KIND_VIEW[kind] ?? OPERATION_KIND_VIEW['plugin-write']
}

/**
 * 活动记录的可选进度：两个数都合法时显示 completed/total；
 * 只有其中一项时也不丢弃它。0 是合法进度，不能被当成缺省值。
 */
function progressText(operation: GuardOperation): string | null {
  const rawCompleted = operation.completed
  const rawTotal = operation.total
  const completed =
    typeof rawCompleted === 'number' && Number.isFinite(rawCompleted) && rawCompleted >= 0
      ? rawCompleted
      : null
  const total =
    typeof rawTotal === 'number' && Number.isFinite(rawTotal) && rawTotal >= 0
      ? rawTotal
      : null
  if (completed !== null && total !== null) return `${completed}/${total}`
  if (completed !== null) return `已完成 ${completed}`
  if (total !== null) return `共 ${total}`
  return null
}

function ExitGuardDialogContent({
  guardId,
  operations,
  keepDshOnExit,
  dsh,
  onRespond,
}: ExitGuardDialogProps) {
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const dialogRef = useRef<HTMLElement>(null)
  const cancelRef = useRef<HTMLButtonElement>(null)
  const inFlightRef = useRef(false)
  const aliveRef = useRef(true)

  const retention = exitRetentionCopy(keepDshOnExit, dsh)
  const hasOperations = operations.length > 0

  useEffect(() => {
    aliveRef.current = true
    return () => {
      aliveRef.current = false
    }
  }, [])

  // 打开时把焦点放到「取消」，卸载时尽量还给触发前的元素。
  useLayoutEffect(() => {
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null
    cancelRef.current?.focus({ preventScroll: true })
    return () => {
      if (previous !== null && previous !== document.body && previous.isConnected) {
        previous.focus({ preventScroll: true })
      }
    }
  }, [])

  const submit = useCallback(
    async (confirm: boolean) => {
      // 同步 ref 先占位：同一次渲染里的双击/连按在 state 生效前也只能发一次。
      if (inFlightRef.current) return
      inFlightRef.current = true
      setPending(true)
      setError(null)
      try {
        // 成功时不解锁、不卸载：由宿主快照清除守卫后卸载，期间重复操作一律无效。
        await onRespond(guardId, confirm)
      } catch (cause) {
        inFlightRef.current = false
        if (!aliveRef.current) return
        setPending(false)
        setError(responseErrorDetail(cause))
      }
    },
    [onRespond, guardId],
  )

  // 提交期按钮被禁用，把焦点留在对话框本身，避免焦点掉回背景页面。
  useEffect(() => {
    if (pending) dialogRef.current?.focus({ preventScroll: true })
  }, [pending])

  // 失败后回到默认的安全选项「取消」，不把焦点留在危险的「仍要退出」上。
  useEffect(() => {
    if (!pending && error !== null) cancelRef.current?.focus({ preventScroll: true })
  }, [pending, error])

  // Esc 等同取消；Tab 焦点圈。提交期的重复按键由 inFlightRef 同步忽略。
  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        void submit(false)
        return
      }
      if (event.key !== 'Tab') return
      const dialog = dialogRef.current
      if (dialog === null) return
      const focusable = focusableWithin(dialog)
      if (focusable.length === 0) {
        event.preventDefault()
        dialog.focus({ preventScroll: true })
        return
      }
      const first = focusable[0]
      const last = focusable[focusable.length - 1]
      const active = document.activeElement
      if (active === dialog || !dialog.contains(active)) {
        event.preventDefault()
        ;(event.shiftKey ? last : first).focus({ preventScroll: true })
        return
      }
      if (event.shiftKey && active === first) {
        event.preventDefault()
        last.focus({ preventScroll: true })
      } else if (!event.shiftKey && active === last) {
        event.preventDefault()
        first.focus({ preventScroll: true })
      }
    }
    document.addEventListener('keydown', handleKeyDown, true)
    return () => document.removeEventListener('keydown', handleKeyDown, true)
  }, [submit])

  const handleScrimClick = (event: ReactMouseEvent<HTMLDivElement>) => {
    if (event.target === event.currentTarget) void submit(false)
  }

  const dialog = (
    <div className="dialog-scrim" role="presentation" onClick={handleScrimClick}>
      <section
        ref={dialogRef}
        className="dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="guard-title"
        aria-describedby="guard-desc"
        aria-busy={pending}
        tabIndex={-1}
      >
        <div className="dlg-head">
          <div className="dlg-mark warn" aria-hidden="true">
            <Icon name="alert-triangle" />
          </div>
          <div className="dlg-heading">
            <h2 id="guard-title">
              {hasOperations ? '操作仍在进行，要退出吗？' : '操作已结束，要退出吗？'}
            </h2>
            <p id="guard-desc">
              {hasOperations
                ? '检测到以下操作尚未完成，退出启动器前请再确认一次。'
                : '本次退出确认仍然有效，守卫不会自动确认；请明确选择取消或仍要退出。'}
            </p>
          </div>
        </div>

        <div className="guard-ops" role="group" aria-label="进行中的操作">
          <div className="guard-ops-head">
            <span className="guard-ops-title">
              <i className="live-dot" aria-hidden="true" />
              进行中的操作
            </span>
            <span className="guard-ops-count" aria-live="polite">
              {operations.length} 项
            </span>
          </div>
          {hasOperations ? (
            operations.map((operation) => {
              const view = operationKindView(operation.kind)
              const progress = progressText(operation)
              return (
                <div
                  key={operation.id}
                  className="op-row"
                  data-operation-id={operation.id}
                  data-operation-kind={operation.kind}
                >
                  <span className={view.calm ? 'op-ic calm' : 'op-ic'} aria-hidden="true">
                    <Icon name={view.icon} />
                  </span>
                  <div className="op-txt">
                    <div className="op-title">{operation.title}</div>
                    <div className="op-desc">{operation.detail}</div>
                  </div>
                  <span className="op-state">
                    <i className="spinner" aria-hidden="true" />
                    {view.label}
                    {progress !== null && (
                      <span className="op-progress" aria-label={`进度：${progress}`}>
                        {progress}
                      </span>
                    )}
                  </span>
                </div>
              )
            })
          ) : (
            <div className="op-row">
              <span className="op-ic calm" aria-hidden="true">
                <Icon name="check" />
              </span>
              <div className="op-txt">
                <div className="op-title">列出的操作已全部结束</div>
                <div className="op-desc">弹框不会自动关闭或自动退出，请明确选择取消或仍要退出。</div>
              </div>
            </div>
          )}
        </div>

        <div
          className={retention.retained ? 'exit-impact keep' : 'exit-impact'}
          role="note"
          aria-label="退出对进行中操作与 dsh 的影响"
        >
          <Icon name="alert-triangle" />
          <div className="exit-impact-copy">
            <span className="exit-impact-main">
              {hasOperations
                ? '退出会中断以上升级或插件操作，之后需要重新发起。'
                : '当前没有仍在进行的升级或插件操作；本次退出确认仍然有效。'}
              <RetentionPolicyText copy={retention} />
            </span>
            <span className="exit-impact-sub">
              退出保留设置只决定 dsh 去留；升级与插件操作由启动器执行，不会被保留或继续在后台运行。
            </span>
          </div>
        </div>

        {error !== null && (
          <div className="dlg-error" role="alert">
            <Icon name="info-circle" />
            <div>
              <div className="dlg-error-title">操作未完成，请重试。</div>
              <div className="dlg-error-detail">{error}</div>
            </div>
          </div>
        )}

        <div className="dlg-foot">
          <button
            type="button"
            className="dlg-btn danger-ghost"
            data-action="force-quit"
            disabled={pending}
            onClick={() => void submit(true)}
          >
            仍要退出
          </button>
          <button
            ref={cancelRef}
            type="button"
            className="dlg-btn primary"
            data-action="cancel"
            disabled={pending}
            onClick={() => void submit(false)}
          >
            取消 <kbd aria-hidden="true">Esc</kbd>
          </button>
        </div>
      </section>
    </div>
  )

  return createPortal(dialog, document.body)
}

/**
 * 退出操作守卫弹框。纯 props 数据驱动：仅当宿主桥可用且存在 exitGuard 时由挂载方渲染；
 * 每次出现新的 guardId 都重新挂载内部状态，列表随活动记录更新但守卫不会自动取消。
 */
export function ExitGuardDialog(props: ExitGuardDialogProps) {
  return <ExitGuardDialogContent key={props.guardId} {...props} />
}

