import { useCallback, useEffect, useState } from 'react'
import { useLauncher } from './state/LauncherContext'
import { LauncherUpdateProvider } from './state/LauncherUpdateContext'
import { PAGE_META, hashForPage, pageFromHash, type PageKey } from './lib/navigation'
import { OverviewPage } from './pages/OverviewPage'
import { SettingsPage } from './pages/SettingsPage'
import { PluginsPage } from './pages/PluginsPage'
import { UpgradePage } from './pages/UpgradePage'
import { LogDock } from './components/LogDock'
import { ClosePromptDialog } from './components/ClosePromptDialog'
import { ExitGuardDialog } from './components/ExitGuardDialog'
import { LoadError, PageSkeleton, Sidebar, StatusBar, Toasts } from './components/Shell'
import { LauncherUpdateBanner, LauncherUpdateOverlay } from './components/LauncherUpdateOverlay'
import type { CloseResponseAction } from './lib/api'
import { LAUNCHER_UPDATE_OPEN_DETAIL_EVENT } from './lib/launcherUpdateForm'
import { Icon } from './components/Icon'

/** 更新状态独立于 DSH 升级：Provider 挂在 LauncherProvider 之内，不改动原本页面状态。 */
export function App() {
  return (
    <LauncherUpdateProvider>
      <AppContent />
    </LauncherUpdateProvider>
  )
}

function AppContent() {
  const {
    status,
    health,
    connectionLost,
    initialLoading,
    initialError,
    refreshAll,
    hostBridgeAvailable,
    windowState,
    respondClosePrompt,
    respondExitGuard,
  } = useLauncher()
  const [page, setPage] = useState<PageKey>(() => pageFromHash(window.location.hash))
  const [launcherUpdateDetailOpen, setLauncherUpdateDetailOpen] = useState(false)
  const openLauncherUpdateDetail = useCallback(() => setLauncherUpdateDetailOpen(true), [])
  const closeLauncherUpdateDetail = useCallback(() => setLauncherUpdateDetailOpen(false), [])

  // 版本与升级页（CR-11/CR-13）通过全局事件请求打开详情，App 仍是唯一 overlay 宿主。
  useEffect(() => {
    const onOpenDetail = () => setLauncherUpdateDetailOpen(true)
    window.addEventListener(LAUNCHER_UPDATE_OPEN_DETAIL_EVENT, onOpenDetail)
    return () => window.removeEventListener(LAUNCHER_UPDATE_OPEN_DETAIL_EVENT, onOpenDetail)
  }, [])

  useEffect(() => {
    const sync = () => setPage(pageFromHash(window.location.hash))
    window.addEventListener('hashchange', sync)
    const normalized = pageFromHash(window.location.hash)
    if (window.location.hash !== hashForPage(normalized)) {
      window.history.replaceState(null, '', hashForPage(normalized))
    }
    sync()
    return () => window.removeEventListener('hashchange', sync)
  }, [])

  const meta = PAGE_META[page]
  useEffect(() => {
    const suffix = health?.version ? ' · DSH Web Launcher v' + health.version : ' · DSH Web Launcher'
    document.title = meta.title + suffix
  }, [meta.title, health?.version])

  const navigate = useCallback((next: PageKey) => {
    const hash = hashForPage(next)
    if (window.location.hash === hash) {
      setPage(next)
      return
    }
    window.location.hash = hash
  }, [])

  // 宿主状态对两类提示互斥（ClosePrompt → GuardPending）；若快照异常同时带两者，
  // 优先退出守卫，避免同时挂载两个焦点圈把键盘焦点锁撕成两半。
  const bridgeState = hostBridgeAvailable ? windowState : null
  const activeClosePrompt = bridgeState?.closePrompt ?? null
  const activeExitGuard = bridgeState?.exitGuard ?? null

  const respondToClosePrompt = useCallback(
    async (promptId: string, action: CloseResponseAction, remember: boolean) => {
      if (activeClosePrompt?.id !== promptId) {
        throw new Error('这个关闭提示已经失效，请等待窗口状态刷新。')
      }
      return respondClosePrompt(action, remember)
    },
    [activeClosePrompt?.id, respondClosePrompt],
  )

  const respondToExitGuard = useCallback(
    async (guardId: string, confirm: boolean) => {
      if (activeExitGuard?.id !== guardId) {
        throw new Error('这个退出确认已经失效，请等待窗口状态刷新。')
      }
      return respondExitGuard(confirm)
    },
    [activeExitGuard?.id, respondExitGuard],
  )

  const hasData = status !== null
  const showSkeleton = !hasData && initialLoading
  const showError = !hasData && !initialLoading

  return (
    <div className="app">
      <header className="titlebar">
        <div className="brand">
          <img className="brand-mark" src="/brand-icon.png" alt="" aria-hidden="true" />
          DSH Web Launcher
          {health?.version && (
            <span className="brand-version" title={'启动器版本 ' + health.version}>
              v{health.version}
            </span>
          )}
        </div>
        <div className="crumb" aria-label="当前页面">
          <i aria-hidden="true"></i>
          <span>{meta.crumb}</span>
        </div>
        <div className="winctl" aria-hidden="true"></div>
      </header>
      <div className="shell">
        <Sidebar page={page} onNavigate={navigate} onOpenLauncherUpdateDetail={openLauncherUpdateDetail} />
        <main className="main">
          {connectionLost && (
            <div className="conn-banner" role="status">
              <Icon name="info-circle" />
              <span>与启动器服务的实时连接已中断，正在自动重连… 状态与日志可能不是最新，恢复后将自动补齐。</span>
            </div>
          )}
          <LauncherUpdateBanner onOpenDetail={openLauncherUpdateDetail} />
          {showSkeleton ? (
            <PageSkeleton />
          ) : showError ? (
            <LoadError
              message={initialError ?? '无法连接到启动器服务'}
              onRetry={() => {
                void refreshAll()
              }}
              loading={initialLoading}
            />
          ) : page === 'overview' ? (
            <OverviewPage onNavigate={navigate} />
          ) : page === 'settings' ? (
            <SettingsPage />
          ) : page === 'plugins' ? (
            <PluginsPage />
          ) : (
            <UpgradePage />
          )}
          <LogDock />
          <StatusBar />
        </main>
      </div>
      <Toasts />
      {activeExitGuard && bridgeState && (
        <ExitGuardDialog
          guardId={activeExitGuard.id}
          operations={activeExitGuard.operations}
          keepDshOnExit={bridgeState.effectiveConfig.keepDshOnExit}
          dsh={bridgeState.dsh}
          onRespond={respondToExitGuard}
        />
      )}
      {!activeExitGuard && activeClosePrompt && bridgeState && (
        <ClosePromptDialog
          promptId={activeClosePrompt.id}
          keepDshOnExit={bridgeState.effectiveConfig.keepDshOnExit}
          dsh={bridgeState.dsh}
          onRespond={respondToClosePrompt}
        />
      )}
      <LauncherUpdateOverlay
        detailOpen={launcherUpdateDetailOpen}
        onCloseDetail={closeLauncherUpdateDetail}
        suspended={activeExitGuard !== null || activeClosePrompt !== null}
      />
    </div>
  )
}
