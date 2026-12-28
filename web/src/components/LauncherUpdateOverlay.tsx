import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import type { MouseEvent as ReactMouseEvent } from 'react'
import { createPortal } from 'react-dom'
import { useLauncher } from '../state/LauncherContext'
import { useLauncherUpdate } from '../state/LauncherUpdateContext'
import { openExternalLink } from '../lib/api'
import {
  resolveLauncherUpdateBannerView,
  resolveLauncherUpdateDetailView,
  resolveLauncherUpdateProgressView,
  type LauncherUpdateDetailView,
  type LauncherUpdateFooterButtonView,
  type LauncherUpdateHandoffNoteView,
  type LauncherUpdateProgressResultView,
  type LauncherUpdateProgressSectionView,
  type LauncherUpdateResultSectionView,
} from '../lib/launcherUpdateView'
import { Icon } from './Icon'
import { ReleaseNotes } from './ReleaseNotes'
import '../styles/launcher-update-overlay.css'

const ALERT_TRIANGLE_PATHS = [
  'M12 9v4',
  'M10.363 3.591l-8.106 13.534a1.914 1.914 0 0 0 1.636 2.871h16.214a1.914 1.914 0 0 0 1.636 -2.87l-8.106 -13.536a1.914 1.914 0 0 0 -3.274 0',
  'M12 16h.01',
]

/** web/public/icons.svg 未包含 alert-triangle；按确认稿的 Tabler 路径内联，不改公共 sprite。 */
function AlertTriangleGlyph({ className }: { className?: string }) {
  return (
    <svg
      className={className ?? 'ic'}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      {ALERT_TRIANGLE_PATHS.map((d) => (
        <path key={d} d={d} />
      ))}
    </svg>
  )
}

function errorText(cause: unknown, fallback: string): string {
  if (cause instanceof Error && cause.message.trim() !== '') return cause.message.trim()
  if (typeof cause === 'string' && cause.trim() !== '') return cause.trim()
  return fallback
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

function HandoffNote({ note }: { note: LauncherUpdateHandoffNoteView }) {
  return (
    <div className={'lud-handoff-note' + (note.tone === 'no-dsh' ? ' is-neutral' : '')}>
      <Icon name={note.icon} />
      <div className="lud-handoff-copy">
        <b>{note.title}</b>
        <p>{note.text}</p>
      </div>
    </div>
  )
}

/** 全页更新横幅：只负责「查看更新」与「稍后」，绝不直接触发 startUpdate。 */
export function LauncherUpdateBanner({ onOpenDetail }: { onOpenDetail: () => void }) {
  const { snapshot, postponedVersion, postponeBanner } = useLauncherUpdate()
  const view = resolveLauncherUpdateBannerView(snapshot, postponedVersion)
  if (view === null) return null
  return (
    <section className="lud-banner" role="status" aria-label={view.ariaLabel}>
      <span className="lud-ub-mark" aria-hidden="true">
        <Icon name="download" />
      </span>
      <div className="lud-ub-copy">
        <div className="lud-ub-title">
          {view.title}
          <code>{view.versionText}</code>
          <span className="lud-ub-chip">{view.chip}</span>
        </div>
        <div className="lud-ub-sub">{view.subtitle}</div>
      </div>
      <div className="lud-ub-actions">
        <button type="button" className="lud-btn sm" onClick={postponeBanner}>
          {view.actions.postpone}
        </button>
        <button type="button" className="lud-btn sm primary" onClick={onOpenDetail}>
          {view.actions.view}
        </button>
      </div>
    </section>
  )
}

function DetailDialog({
  view,
  error,
  pending,
  dialogRef,
  onScrimClick,
  onIgnore,
  onPostpone,
  onStart,
  onOpenRelease,
  onOpenExternal,
}: {
  view: LauncherUpdateDetailView
  error: string | null
  pending: boolean
  dialogRef: React.RefObject<HTMLElement | null>
  onScrimClick: (event: ReactMouseEvent<HTMLDivElement>) => void
  onIgnore: () => void
  onPostpone: () => void
  onStart: () => void
  onOpenRelease: () => void
  onOpenExternal: (url: string) => Promise<unknown>
}) {
  const { alert, actions, handoff } = view
  return (
    <div className="lud-scrim" role="presentation" onClick={onScrimClick}>
      <section
        ref={dialogRef}
        className="lud-dialog lud-detail"
        role="dialog"
        aria-modal="true"
        aria-labelledby="lud-detail-title"
        aria-describedby="lud-detail-desc"
        aria-busy={pending}
        data-state={view.state}
        tabIndex={-1}
      >
        <header className="lud-dlg-head">
          <span className="lud-dlg-mark lud-app" aria-hidden="true">
            <img src="/brand-icon.png" alt="" />
          </span>
          <div className="lud-dlg-heading">
            <h2 id="lud-detail-title">{view.title}</h2>
            <p id="lud-detail-desc">{view.subtitle}</p>
          </div>
        </header>
        <div className="lud-ver-strip">
          <span className="lud-ver-from">
            <span className="lud-k">当前</span>
            {view.currentVersionText}
          </span>
          <Icon name="chevron-down" className="lud-ver-arrow" />
          <span className="lud-ver-to">
            <span className="lud-k">最新正式版</span>
            <b>{view.latestVersionText}</b>
            <span className="lud-new">NEW</span>
          </span>
        </div>
        <div className="lud-release-facts">
          {view.publishedAtText !== null && (
            <span className="lud-rf">
              <Icon name="clock" />
              {view.publishedAtText}
            </span>
          )}
          <span className="lud-rf">
            <Icon name="download" />
            你的平台 <b>{view.platformLabel}</b>
            {view.packageSizeText !== null ? ' · 安装包 ' + view.packageSizeText : ''}
          </span>
        </div>
        <div className="lud-notes">
          <div className="lud-notes-label">
            <span>更新内容</span>
            <span className="lud-notes-source">{view.notesSource}</span>
          </div>
          <ReleaseNotes
            markdown={view.notes}
            onOpenExternal={onOpenExternal}
            className="lud-release-notes"
          />
        </div>
        {alert !== null && (
          <div className="lud-flow-alert" role="group" aria-label={alert.title}>
            <AlertTriangleGlyph className="lud-flow-ico" />
            <div className="lud-flow-copy">
              <b>{alert.title}</b>
              {alert.message !== null && <p className="lud-flow-msg">{alert.message}</p>}
              <p>{alert.note}</p>
            </div>
          </div>
        )}
        {handoff !== null && <HandoffNote note={handoff} />}
        {error !== null && (
          <p className="lud-inline-error" role="alert">
            {error}
          </p>
        )}
        <footer className="lud-dlg-foot">
          {actions.ignore.visible && (
            <button
              type="button"
              className="lud-dlg-btn ghost"
              disabled={actions.ignore.disabled}
              onClick={onIgnore}
            >
              {actions.ignore.label}
            </button>
          )}
          <div className="lud-dlg-actions">
            {actions.postpone.visible && (
              <button
                type="button"
                className="lud-dlg-btn"
                disabled={actions.postpone.disabled}
                onClick={onPostpone}
              >
                {actions.postpone.label}
              </button>
            )}
            {actions.start.visible && (
              <button
                type="button"
                className="lud-dlg-btn primary"
                disabled={actions.start.disabled}
                aria-busy={actions.start.loading}
                onClick={onStart}
              >
                {actions.start.loading && <span className="spin" aria-hidden="true" />}
                {actions.start.label}
              </button>
            )}
            {actions.openRelease.visible && (
              <button
                type="button"
                className="lud-dlg-btn primary"
                disabled={actions.openRelease.disabled}
                onClick={onOpenRelease}
              >
                {actions.openRelease.label}
              </button>
            )}
          </div>
        </footer>
      </section>
    </div>
  )
}

function ProgressSection({ section }: { section: LauncherUpdateProgressSectionView }) {
  const indeterminate = section.percent === null
  const width = (section.percent ?? 0) + '%'
  return (
    <div className="lud-progress-view">
      <div className="lud-pg-lead">
        <span className="lud-pg-label">{section.label}</span>
        {section.percent !== null && (
          <span className="lud-pg-percent" aria-label={section.percentAriaLabel ?? undefined}>
            {section.percent}
            <small>%</small>
          </span>
        )}
      </div>
      <div
        className={'lud-progress-track' + (indeterminate ? ' is-indeterminate' : '')}
        role="progressbar"
        aria-label={section.trackLabel}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={section.trackValueNow ?? undefined}
        aria-valuetext={section.trackValueNow === null ? (section.trackValueText ?? undefined) : undefined}
      >
        <div
          className={'lud-progress-fill' + (section.fillTone === 'done' ? ' p100' : '')}
          style={{ width }}
        />
      </div>
      {(section.byteMeta !== null || section.detailText !== null) && (
        <div className="lud-pg-meta">
          {section.byteMeta !== null && <span className="lud-mono">{section.byteMeta}</span>}
          {section.detailText !== null && <span className="lud-eta">{section.detailText}</span>}
        </div>
      )}
      <div className="lud-pg-steps">
        {section.steps.map((step) => (
          <div key={step.label} className={'lud-pg-step is-' + step.status}>
            <span className="lud-pg-ico" aria-hidden="true">
              {step.icon === 'spin' ? (
                <span className="spin" />
              ) : step.icon === 'check' ? (
                <Icon name="check" />
              ) : (
                step.stepNumber
              )}
            </span>
            <span className="lud-step-t">{step.label}</span>
            {step.sub !== null && <span className="lud-pg-sub">{step.sub}</span>}
          </div>
        ))}
      </div>
      <HandoffNote note={section.handoff} />
    </div>
  )
}

function ResultSection({
  result,
  error,
}: {
  result: LauncherUpdateResultSectionView
  error: string | null
}) {
  return (
    <div className="lud-result-view">
      <div className="lud-result-body">
        <p className="lud-result-copy">
          {result.copy.before}
          {result.copy.emphasis !== '' && <b>{result.copy.emphasis}</b>}
          {result.copy.after}
        </p>
        {result.serverDetail !== null && (
          <p className="lud-result-detail">{result.serverDetail}</p>
        )}
        {result.box !== null && (
          <div className="lud-result-box">
            <div className="lud-rb-left">
              <Icon name={result.box.icon} className="lud-rb-ic" />
              <div className="lud-rb-copy">
                <div className="lud-rb-k">{result.box.label}</div>
                <div className="lud-rb-v">{result.box.value}</div>
              </div>
            </div>
            <span className="lud-rb-tag">
              <Icon name={result.box.tagIcon} />
              {result.box.tag}
            </span>
          </div>
        )}
        {result.rows.length > 0 && (
          <div className="lud-result-list">
            {result.rows.map((row) => (
              <div key={row.label} className={'lud-result-row is-' + row.tone}>
                {row.icon === 'alert-triangle' ? (
                  <AlertTriangleGlyph className="lud-rr-ic" />
                ) : (
                  <Icon name="check" className="lud-rr-ic" />
                )}
                <span>{row.label}</span>
                <span className={'lud-rr-val' + (row.valueStyle === 'txt' ? ' is-txt' : '')}>
                  {row.value}
                </span>
              </div>
            ))}
          </div>
        )}
        {result.note !== null && <p className="lud-result-note">{result.note}</p>}
        {error !== null && (
          <p className="lud-inline-error" role="alert">
            {error}
          </p>
        )}
      </div>
    </div>
  )
}

function ProgressDialog({
  view,
  error,
  pending,
  dialogRef,
  onScrimClick,
  onFooterButton,
}: {
  view: LauncherUpdateProgressResultView
  error: string | null
  pending: boolean
  dialogRef: React.RefObject<HTMLElement | null>
  onScrimClick: (event: ReactMouseEvent<HTMLDivElement>) => void
  onFooterButton: (button: LauncherUpdateFooterButtonView) => void
}) {
  const reason =
    view.footer.buttons.find((button) => button.disabledReason !== null)?.disabledReason ?? null
  return (
    <div className="lud-scrim" role="presentation" onClick={onScrimClick}>
      <section
        ref={dialogRef}
        className="lud-dialog lud-progress"
        role="dialog"
        aria-modal="true"
        aria-labelledby="lud-progress-title"
        aria-describedby="lud-progress-desc"
        aria-busy={pending}
        data-state={view.state}
        data-kind={view.kind}
        tabIndex={-1}
      >
        <header className="lud-dlg-head">
          <span className={'lud-dlg-mark is-' + view.mark.tone} aria-hidden="true">
            {view.mark.icon === 'alert-triangle' ? (
              <AlertTriangleGlyph className="ic" />
            ) : (
              <Icon name={view.mark.icon} className="ic" />
            )}
          </span>
          <div className="lud-dlg-heading">
            <h2 id="lud-progress-title">{view.title}</h2>
            <p id="lud-progress-desc">{view.subtitle}</p>
          </div>
        </header>
        {view.progress !== null && (
          <div className="lud-progress-section">
            <ProgressSection section={view.progress} />
          </div>
        )}
        {view.result !== null && <ResultSection result={view.result} error={error} />}
        {reason !== null && (
          <p className="lud-footer-reason" role="status">
            {reason}
          </p>
        )}
        <footer className="lud-dlg-foot">
          {view.footer.busyNote !== null && (
            <span className="lud-result-note">{view.footer.busyNote}</span>
          )}
          <div className="lud-dlg-actions">
            {view.footer.buttons.map((button) => (
              <button
                key={button.kind + ':' + button.label}
                type="button"
                className={'lud-dlg-btn' + (button.primary ? ' primary' : '')}
                disabled={button.disabled}
                aria-busy={button.loading ? true : undefined}
                onClick={() => onFooterButton(button)}
              >
                {button.kind === 'busy' && <span className="spin" aria-hidden="true" />}
                {button.label}
              </button>
            ))}
          </div>
        </footer>
      </section>
    </div>
  )
}

export interface LauncherUpdateOverlayProps {
  detailOpen: boolean
  onCloseDetail: () => void
  /** ClosePrompt/ExitGuard 弹框活动期间让出焦点圈，避免两个 modal 争夺键盘焦点。 */
  suspended?: boolean
}

/**
 * 详情与进度/结果弹框。状态只由服务端快照经 launcherUpdateView 映射得到：
 * 不本地推进进度、不伪造回滚/成功/取消，也不提供假的取消或恢复按钮。
 */
export function LauncherUpdateOverlay({
  detailOpen,
  onCloseDetail,
  suspended = false,
}: LauncherUpdateOverlayProps) {
  const { status, openLogs } = useLauncher()
  const {
    snapshot,
    error,
    pendingAction,
    ignoreCandidate,
    startUpdate,
    postponeBanner,
    clearError,
  } = useLauncherUpdate()
  const [externalError, setExternalError] = useState<string | null>(null)
  const [dismissedResultId, setDismissedResultId] = useState<string | null>(null)
  const dialogRef = useRef<HTMLElement>(null)
  const dismissRef = useRef<(() => void) | null>(null)
  const previousFocusRef = useRef<HTMLElement | null>(null)
  const wasVisibleRef = useRef(false)

  const dshState = status === null ? 'unknown' : status.state
  const rawDetailView = resolveLauncherUpdateDetailView(snapshot, { dshState, pendingAction })
  const rawProgressView = resolveLauncherUpdateProgressView(snapshot, { pendingAction })
  const activeProgressView =
    suspended || rawProgressView === null
      ? null
      : rawProgressView.kind === 'result' && rawProgressView.transactionId === dismissedResultId
        ? null
        : rawProgressView
  const activeDetailView =
    !suspended && activeProgressView === null && detailOpen ? rawDetailView : null
  const visible = activeDetailView !== null || activeProgressView !== null
  const visibleKey =
    activeDetailView !== null
      ? 'detail:' + activeDetailView.version + ':' + activeDetailView.state
      : activeProgressView !== null
        ? 'progress:' + activeProgressView.kind + ':' + activeProgressView.state + ':' + activeProgressView.transactionId
        : 'hidden'

  // 详情在忽略/开始更新/候选变化后自然失效：及时把 App 的打开状态同步回 false，避免之后复现。
  useEffect(() => {
    if (!detailOpen || snapshot === null) return
    if (rawDetailView === null) onCloseDetail()
  }, [detailOpen, snapshot, rawDetailView, onCloseDetail])

  const closeDetail = useCallback(() => {
    setExternalError(null)
    clearError()
    onCloseDetail()
  }, [clearError, onCloseDetail])

  const dismissResult = useCallback(() => {
    if (rawProgressView === null || rawProgressView.kind !== 'result') return
    setDismissedResultId(rawProgressView.transactionId)
    setExternalError(null)
    clearError()
  }, [rawProgressView, clearError])

  const dismissable =
    activeDetailView !== null
      ? activeDetailView.dismissable
      : activeProgressView !== null &&
        activeProgressView.kind === 'result' &&
        activeProgressView.footer.dismissable
  dismissRef.current = dismissable
    ? activeDetailView !== null
      ? closeDetail
      : dismissResult
    : null

  // 打开时记住触发元素并把焦点收进弹框；卸载/关闭时尽量还给触发元素。
  useLayoutEffect(() => {
    if (visible) {
      if (!wasVisibleRef.current) {
        previousFocusRef.current =
          document.activeElement instanceof HTMLElement ? document.activeElement : null
      }
      // 同一弹框内的状态变化不抢焦；弹框本身或已失效的焦点才拉回弹框。
      const dialog = dialogRef.current
      if (dialog !== null && !dialog.contains(document.activeElement)) {
        dialog.focus({ preventScroll: true })
      }
      wasVisibleRef.current = true
    } else if (wasVisibleRef.current) {
      wasVisibleRef.current = false
      const previous = previousFocusRef.current
      previousFocusRef.current = null
      if (previous !== null && previous !== document.body && previous.isConnected) {
        previous.focus({ preventScroll: true })
      }
    }
  }, [visible, visibleKey])

  // 详情关闭时清掉一次性的外链失败提示；新一轮弹框不继承旧错误文案。
  useEffect(() => {
    setExternalError(null)
  }, [visibleKey])

  // Esc 关闭（仅可关闭的详情/结果）+ Tab 焦点圈；进行中的更新不可 Esc/遮罩关闭，但焦点圈仍生效。
  useEffect(() => {
    if (!visible) return
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopPropagation()
        dismissRef.current?.()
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
  }, [visible])

  const handleScrimClick = (event: ReactMouseEvent<HTMLDivElement>) => {
    if (event.target === event.currentTarget) dismissRef.current?.()
  }

  const openExternal = useCallback(async (url: string): Promise<unknown> => {
    return openExternalLink(url)
  }, [])

  const handleIgnore = () => {
    if (activeDetailView === null || activeDetailView.actions.ignore.disabled) return
    const candidate = snapshot?.candidate ?? null
    if (candidate === null) return
    setExternalError(null)
    clearError()
    void ignoreCandidate(candidate.version)
  }

  const handleDetailPostpone = () => {
    postponeBanner()
    closeDetail()
  }

  const handleStart = () => {
    if (activeDetailView === null || activeDetailView.actions.start.disabled) return
    const candidate = snapshot?.candidate ?? null
    if (candidate === null) return
    setExternalError(null)
    clearError()
    void startUpdate(candidate.version)
  }

  const handleOpenRelease = () => {
    if (activeDetailView === null) return
    const action = activeDetailView.actions.openRelease
    if (action.disabled || action.url === null) return
    setExternalError(null)
    void openExternalLink(action.url).catch((cause: unknown) => {
      setExternalError('无法打开外部链接：' + errorText(cause, '请重试。'))
    })
  }

  const handleFooterButton = (button: LauncherUpdateFooterButtonView) => {
    if (button.disabled) return
    if (rawProgressView === null) return
    switch (button.kind) {
      case 'busy':
        return
      case 'close':
      case 'done':
        dismissResult()
        return
      case 'later':
        postponeBanner()
        dismissResult()
        return
      case 'logs':
        openLogs()
        dismissResult()
        return
      case 'retry': {
        const candidate = snapshot?.candidate ?? null
        if (candidate === null) return
        setExternalError(null)
        clearError()
        void startUpdate(candidate.version)
        return
      }
      default:
        return
    }
  }

  if (!visible) return null

  const dialogError = error ?? externalError
  const pending = pendingAction !== null

  return createPortal(
    activeDetailView !== null ? (
      <DetailDialog
        view={activeDetailView}
        error={dialogError}
        pending={pending}
        dialogRef={dialogRef}
        onScrimClick={handleScrimClick}
        onIgnore={handleIgnore}
        onPostpone={handleDetailPostpone}
        onStart={handleStart}
        onOpenRelease={handleOpenRelease}
        onOpenExternal={openExternal}
      />
    ) : activeProgressView !== null ? (
      <ProgressDialog
        view={activeProgressView}
        error={dialogError}
        pending={pending}
        dialogRef={dialogRef}
        onScrimClick={handleScrimClick}
        onFooterButton={handleFooterButton}
      />
    ) : null,
    document.body,
  )
}
