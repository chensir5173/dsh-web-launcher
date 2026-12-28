import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import type { MouseEvent as ReactMouseEvent } from 'react'
import { createPortal } from 'react-dom'
import { Icon } from './Icon'
import type { CloseResponseAction } from '../lib/api'
import type { WindowDshState } from '../lib/types'
import {
  exitRetentionCopy,
  openClosePromptDraft,
  setClosePromptRemember,
  type ClosePromptDraft,
  type ExitRetentionCopy,
} from '../lib/windowBridge'

export interface ClosePromptDialogProps {
  /** 本次关闭请求的一次性 prompt id；由宿主快照给出。 */
  promptId: string
  /** 当前有效配置里的退出保留策略，只读。 */
  keepDshOnExit: boolean
  /** dsh 此刻的真实状态与就绪 URL；未就绪时不能承诺后台继续运行。 */
  dsh: Pick<WindowDshState, 'state' | 'url'>
  /**
   * 提交对当前 prompt 的回应。由宿主挂载方注入（有宿主凭据时才可用）；
   * 组件自身不请求 API、不读取全局凭据。失败时抛出错误即可保留弹框并允许重试。
   */
  onRespond: (
    promptId: string,
    action: CloseResponseAction,
    remember: boolean,
  ) => Promise<unknown>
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

function ClosePromptDialogContent({
  promptId,
  keepDshOnExit,
  dsh,
  onRespond,
}: ClosePromptDialogProps) {
  const [draft, setDraft] = useState<ClosePromptDraft>(() => openClosePromptDraft(promptId))
  const [pendingAction, setPendingAction] = useState<CloseResponseAction | null>(null)
  const [error, setError] = useState<string | null>(null)
  const dialogRef = useRef<HTMLElement>(null)
  const cancelRef = useRef<HTMLButtonElement>(null)
  const inFlightRef = useRef(false)
  const aliveRef = useRef(true)

  const pending = pendingAction !== null
  const retention = exitRetentionCopy(keepDshOnExit, dsh)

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
    async (action: CloseResponseAction, remember: boolean) => {
      // 同步 ref 先占位：同一次渲染里的双击/连按在 state 生效前也只能发一次。
      if (inFlightRef.current) return
      inFlightRef.current = true
      setPendingAction(action)
      setError(null)
      try {
        // 成功时不解锁、不卸载：由宿主快照清除 prompt 后卸载，期间重复点击一律无效。
        await onRespond(promptId, action, action === 'cancel' ? false : remember)
      } catch (cause) {
        inFlightRef.current = false
        if (!aliveRef.current) return
        setPendingAction(null)
        setError(responseErrorDetail(cause))
      }
    },
    [onRespond, promptId],
  )

  // 提交期按钮被禁用，把焦点留在对话框本身，避免焦点掉回背景页面。
  useEffect(() => {
    if (pending) dialogRef.current?.focus({ preventScroll: true })
  }, [pending])

  // 请求失败后把焦点送回默认的「取消」；不抢成功卸载或在途提交时的焦点。
  useEffect(() => {
    if (error !== null) cancelRef.current?.focus({ preventScroll: true })
  }, [error])

  // Esc 取消与 Tab 焦点圈；Esc 在提交期由 submit 的同步占位忽略，不会重复发送。
  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        void submit('cancel', false)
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
    if (event.target === event.currentTarget) void submit('cancel', false)
  }

  const dialog = (
    <div className="dialog-scrim" role="presentation" onClick={handleScrimClick}>
      <section
        ref={dialogRef}
        className="dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="close-title"
        aria-describedby="close-desc"
        aria-busy={pending}
        tabIndex={-1}
      >
        <div className="dlg-head">
          <div className="dlg-mark" aria-hidden="true">
            <img src="/brand-icon.png" alt="" />
          </div>
          <div className="dlg-heading">
            <h2 id="close-title">关闭 DSH Web Launcher？</h2>
            <p id="close-desc">请选择主窗口接下来如何处理，以及是否记住这次选择。</p>
          </div>
        </div>

        <div className="choice-list" role="group" aria-label="关闭主窗口后的动作">
          <button
            type="button"
            className="choice primary"
            data-action="minimize"
            disabled={pending}
            onClick={() => void submit('minimize', draft.remember)}
          >
            <span className="choice-ic" aria-hidden="true">
              <Icon name="download" />
            </span>
            <span className="choice-txt">
              <span className="choice-title">最小化到托盘</span>
              <span className="choice-desc">
                隐藏主窗口并保留托盘图标，后台服务与 dsh 继续运行。
              </span>
            </span>
            <Icon name="chevron-down" className="ic go" />
          </button>
          <button
            type="button"
            className="choice quit"
            data-action="quit"
            disabled={pending}
            onClick={() => void submit('quit', draft.remember)}
          >
            <span className="choice-ic" aria-hidden="true">
              <Icon name="power" />
            </span>
            <span className="choice-txt">
              <span className="choice-title">退出启动器</span>
              <span className="choice-desc">结束启动器进程并关闭主窗口，托盘图标同时移除。</span>
            </span>
            <Icon name="chevron-down" className="ic go" />
          </button>
        </div>

        <div
          className={retention.retained ? 'exit-policy keep' : 'exit-policy'}
          role="note"
          aria-label="退出时的 dsh 策略（只读，由设置决定）"
        >
          <Icon name={retention.retained ? 'player-play' : 'lock'} />
          <div className="exit-policy-copy">
            <span className="exit-policy-main">
              <RetentionPolicyText copy={retention} />
            </span>
            <span className="exit-policy-sub">
              当前设置 · 可在「启动设置 → 窗口与退出」中修改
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

        <div className="remember">
          <label className="check">
            <input
              type="checkbox"
              name="remember-close-action"
              checked={draft.remember}
              disabled={pending}
              onChange={(event) => {
                if (inFlightRef.current) return
                const next = event.target.checked
                setDraft((current) => setClosePromptRemember(current, next))
              }}
            />
            <span className="box" aria-hidden="true">
              <Icon name="check" />
            </span>
            <span className="check-text">
              <b>不再询问</b>
              <span>记住本次选择，之后点击关闭按钮直接执行</span>
            </span>
          </label>
        </div>

        <div className="dlg-foot">
          <button
            ref={cancelRef}
            type="button"
            className="dlg-btn"
            data-action="cancel"
            disabled={pending}
            onClick={() => void submit('cancel', false)}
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
 * 应用内关闭弹框。纯数据驱动：仅当宿主桥可用且存在 closePrompt 时由挂载方渲染；
 * 每次打开或 promptId 改变都会重新挂载内部状态，因此「不再询问」总是从未勾选开始。
 */
export function ClosePromptDialog(props: ClosePromptDialogProps) {
  return <ClosePromptDialogContent key={props.promptId} {...props} />
}
