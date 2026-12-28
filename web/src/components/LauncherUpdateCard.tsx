import type { MouseEvent } from 'react'
import { useLauncherUpdate } from '../state/LauncherUpdateContext'
import { openExternalLink } from '../lib/api'
import {
  LAUNCHER_UPDATE_OPEN_DETAIL_EVENT,
  deriveLauncherUpdateCardView,
} from '../lib/launcherUpdateForm'
import type { LauncherUpdateCardMarkIcon } from '../lib/launcherUpdateForm'
import { Icon } from './Icon'
import '../styles/launcher-update-card.css'

const ALERT_TRIANGLE_PATHS = [
  'M12 9v4',
  'M10.363 3.591l-8.106 13.534a1.914 1.914 0 0 0 1.636 2.871h16.214a1.914 1.914 0 0 0 1.636 -2.87l-8.106 -13.536a1.914 1.914 0 0 0 -3.274 0',
  'M12 16h.01',
]

/**
 * web/public/icons.svg 暂未包含 alert-triangle；这里按设计稿的 Tabler 符号内联同一路径，
 * 不改公共 sprite，避免影响其它页面。
 */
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

function CardGlyph({ name, className }: { name: LauncherUpdateCardMarkIcon | 'clock'; className?: string }) {
  if (name === 'alert-triangle') return <AlertTriangleGlyph className={className} />
  return <Icon name={name} className={className} />
}

function AutoCheckSwitch({ checked, known }: { checked: boolean; known: boolean }) {
  return (
    <button
      type="button"
      className={'switch sm' + (checked ? ' on' : '')}
      role="switch"
      aria-checked={checked}
      aria-label="自动检查更新"
      disabled
      title={
        known
          ? '自动检查更新由「启动设置」中的开关修改，保存后生效'
          : '正在读取自动检查更新设置'
      }
    />
  )
}

export function LauncherUpdateCard() {
  const { snapshot, error, loading, refreshing, pendingAction, checkNow, refresh } =
    useLauncherUpdate()
  const view = deriveLauncherUpdateCardView({
    snapshot,
    error,
    loading,
    refreshing,
    pendingAction,
  })

  const handleCheck = () => {
    if (view.actions.check.disabled) return
    void checkNow()
  }

  const handleRetry = () => {
    if (view.actions.retry.disabled) return
    if (view.actions.retry.mode === 'refresh') {
      void refresh()
      return
    }
    void checkNow()
  }

  const handleViewUpdate = () => {
    if (view.actions.viewUpdate.disabled) return
    if (typeof window === 'undefined') return
    window.dispatchEvent(new CustomEvent(LAUNCHER_UPDATE_OPEN_DETAIL_EVENT))
  }

  const handleOpenReleases = (event: MouseEvent<HTMLAnchorElement>) => {
    // 只把设计稿固定的发布页地址交给现有外链通道，不采用任何远端文本指定的 URL。
    event.preventDefault()
    void openExternalLink(view.actions.openReleases.href).catch(() => undefined)
  }

  const checkButton = view.actions.check.visible ? (
    <button
      type="button"
      className="btn sm"
      onClick={handleCheck}
      disabled={view.actions.check.disabled}
    >
      <Icon name="refresh" className={view.actions.check.loading ? 'ic spin' : 'ic'} />
      {view.actions.check.label}
    </button>
  ) : null

  const viewUpdateButton = view.actions.viewUpdate.visible ? (
    <button
      type="button"
      className="btn primary sm"
      onClick={handleViewUpdate}
      disabled={view.actions.viewUpdate.disabled}
    >
      {view.actions.viewUpdate.label}
    </button>
  ) : null

  const retryButton = view.actions.retry.visible ? (
    <button
      type="button"
      className="btn primary sm"
      onClick={handleRetry}
      disabled={view.actions.retry.disabled}
    >
      <Icon name="refresh" className={view.actions.retry.loading ? 'ic spin' : 'ic'} />
      {view.actions.retry.label}
    </button>
  ) : null

  const openReleasesLink = view.actions.openReleases.visible ? (
    <a
      className="btn sm"
      href={view.actions.openReleases.href}
      target="_blank"
      rel="noopener noreferrer"
      onClick={handleOpenReleases}
    >
      打开发布页
    </a>
  ) : null

  const metaIcon = view.meta.tone === 'err' ? 'alert-triangle' : 'clock'

  return (
    <section className="card launch-card" aria-label="启动器更新" aria-busy={view.loading || undefined}>
      <div className={'launch-variant lv-' + view.variant + (view.loading ? ' is-loading' : '')}>
        <div className="launch-row">
          <span className="launch-mark">
            <CardGlyph
              name={view.markIcon}
              className={'ic' + (view.loading && view.markIcon === 'refresh' ? ' spin' : '')}
            />
          </span>
          <div className="launch-copy">
            <div className="launch-title">
              {view.title}
              <span className={'badge ' + view.badgeTone}>
                <span className="sdot"></span>
                {view.badgeText}
              </span>
            </div>
            {view.variant === 'available' || view.variant === 'auto-off' ? (
              <div className="launch-sub">
                当前 <code>{view.sub.currentVersion ?? '—'}</code>
                <span className="arr" aria-hidden="true">
                  →
                </span>
                最新正式版 <code>{view.sub.latestVersion ?? '—'}</code>
                {view.sub.publishedDate !== null && (
                  <>
                    <span className="sep" aria-hidden="true">
                      ·
                    </span>
                    {view.sub.publishedDate} 发布
                  </>
                )}
              </div>
            ) : view.variant === 'latest' && !view.loading ? (
              <div className="launch-sub">
                当前 <code>{view.sub.currentVersion ?? '—'}</code>
                <span className="sep" aria-hidden="true">
                  ·
                </span>
                未发现需要更新的正式版本
              </div>
            ) : (
              <div className="launch-sub">{view.sub.text}</div>
            )}
          </div>
          <div className="launch-actions">
            {view.variant === 'check-error' ? (
              <>
                {openReleasesLink}
                {retryButton}
              </>
            ) : (
              <>
                {checkButton}
                {viewUpdateButton}
              </>
            )}
          </div>
        </div>
        <div className="launch-meta">
          <span className={'lm-left' + (view.meta.tone === 'err' ? ' err' : '')}>
            <CardGlyph name={metaIcon} className="ic" />
            <span className="lm-text">{view.meta.text}</span>
          </span>
          <span className="lm-right">
            <span>自动检查更新</span>
            <AutoCheckSwitch checked={view.autoCheckEnabled} known={view.autoCheckKnown} />
          </span>
        </div>
      </div>
    </section>
  )
}
