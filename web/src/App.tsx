import { useCallback, useEffect, useState } from 'react'
import { useLauncher } from './state/LauncherContext'
import { PAGE_META, hashForPage, pageFromHash, type PageKey } from './lib/navigation'
import { OverviewPage } from './pages/OverviewPage'
import { SettingsPage } from './pages/SettingsPage'
import { PluginsPage } from './pages/PluginsPage'
import { UpgradePage } from './pages/UpgradePage'
import { LogDock } from './components/LogDock'
import { LoadError, PageSkeleton, Sidebar, StatusBar, Toasts } from './components/Shell'
import { Icon } from './components/Icon'

export function App() {
  const { status, health, connectionLost, initialLoading, initialError, refreshAll } = useLauncher()
  const [page, setPage] = useState<PageKey>(() => pageFromHash(window.location.hash))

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
        <Sidebar page={page} onNavigate={navigate} />
        <main className="main">
          {connectionLost && (
            <div className="conn-banner" role="status">
              <Icon name="info-circle" />
              <span>与启动器服务的实时连接已中断，正在自动重连… 状态与日志可能不是最新，恢复后将自动补齐。</span>
            </div>
          )}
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
    </div>
  )
}
