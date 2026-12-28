import { useLauncher } from '../state/LauncherContext'
import { useLauncherUpdate } from '../state/LauncherUpdateContext'
import { latestVersion, isNewerVersion } from '../lib/versions'
import { DEFAULT_API_PORT } from '../lib/defaults'
import type { PageKey } from '../lib/navigation'
import { resolveLauncherUpdateSidebarView } from '../lib/launcherUpdateView'
import { Icon } from './Icon'

interface SidebarProps {
  page: PageKey
  onNavigate: (page: PageKey) => void
  /** 打开启动器更新详情；未传入时标记仍展示但不响应点击。 */
  onOpenLauncherUpdateDetail?: () => void
}

export function Sidebar({ page, onNavigate, onOpenLauncherUpdateDetail }: SidebarProps) {
  const { status, versions } = useLauncher()
  const { snapshot, postponedVersion } = useLauncherUpdate()
  const installed = status?.version ?? versions?.current ?? null
  const latest = latestVersion(versions)
  const canUpgrade = latest !== null && installed !== null && isNewerVersion(latest, installed)
  // 「稍后」只隐藏横幅，不隐藏这里；有未忽略且可执行的候选就保留标记。
  const launcherUpdate = resolveLauncherUpdateSidebarView(snapshot, postponedVersion)

  return (
    <aside className="side">
      <div className="nav-label">工作台</div>
      <nav className="nav" aria-label="主导航">
        <button
          type="button"
          className={page === 'overview' ? 'active' : undefined}
          aria-current={page === 'overview' ? 'page' : undefined}
          onClick={() => onNavigate('overview')}
        >
          <Icon name="world" />
          服务概览
        </button>
        <button
          type="button"
          className={page === 'settings' ? 'active' : undefined}
          aria-current={page === 'settings' ? 'page' : undefined}
          onClick={() => onNavigate('settings')}
        >
          <Icon name="settings" />
          启动设置
        </button>
        <button
          type="button"
          className={page === 'plugins' ? 'active' : undefined}
          aria-current={page === 'plugins' ? 'page' : undefined}
          onClick={() => onNavigate('plugins')}
        >
          <Icon name="folder" />
          插件管理
        </button>
        <button
          type="button"
          className={page === 'upgrade' ? 'active' : undefined}
          aria-current={page === 'upgrade' ? 'page' : undefined}
          onClick={() => onNavigate('upgrade')}
        >
          <Icon name="upload" />
          版本与升级
        </button>
      </nav>
      <div className="side-foot">
        <div className="lbl">已安装 dsh</div>
        <div className="ver">
          <span>{installed ?? '未检测到'}</span>
        </div>
        {canUpgrade && latest && (
          <button type="button" className="upd" onClick={() => onNavigate('upgrade')} title={'可升级至 ' + latest}>
            <Icon name="upload" />
            可升级至 {latest}
          </button>
        )}
        {launcherUpdate && (
          <div className="launch-foot">
            <div className="lbl">启动器</div>
            <div className="ver">
              <span>{launcherUpdate.currentVersionText}</span>
            </div>
            {launcherUpdate.markerVisible && launcherUpdate.markerLabel && (
              onOpenLauncherUpdateDetail ? (
                <button
                  type="button"
                  className="lt"
                  title={launcherUpdate.markerLabel}
                  onClick={() => onOpenLauncherUpdateDetail()}
                >
                  <Icon name="download" />
                  {launcherUpdate.markerLabel}
                </button>
              ) : (
                <span className="lt" title={launcherUpdate.markerLabel}>
                  <Icon name="download" />
                  {launcherUpdate.markerLabel}
                </span>
              )
            )}
          </div>
        )}
      </div>
    </aside>
  )
}

export function StatusBar() {
  const { status, health } = useLauncher()
  const apiPort = status?.apiPort ?? DEFAULT_API_PORT
  return (
    <footer className="statusbar">
      <span title={health?.configPath}>{'配置 · ' + (health?.configPath ?? '读取中…')}</span>
      <span>{'API 127.0.0.1:' + apiPort + ' · CLI 同源'}</span>
    </footer>
  )
}

export function Toasts() {
  const { toasts, dismissToast, logDrawerOpen } = useLauncher()
  if (toasts.length === 0) return null
  return (
    <div className="toasts" role="status" aria-live="polite" style={{ bottom: logDrawerOpen ? 362 : 84 }}>
      {toasts.map((t) => (
        <div
          key={t.id}
          className={'toast ' + t.kind}
          onClick={() => dismissToast(t.id)}
          title="点击关闭"
        >
          <Icon name={t.kind === 'success' ? 'check' : t.kind === 'error' ? 'x' : 'info-circle'} />
          <span>{t.message}</span>
        </div>
      ))}
    </div>
  )
}

export function PageSkeleton() {
  return (
    <div className="page" aria-busy="true" aria-label="加载中">
      <div className="skel-head">
        <div className="skel-head-lines">
          <span className="skeleton" style={{ width: 120, height: 20, display: 'block' }} />
          <span className="skeleton" style={{ width: 320, height: 12, display: 'block' }} />
        </div>
        <span className="skeleton" style={{ width: 140, height: 32, display: 'block' }} />
      </div>
      <div className="skel-hero">
        <span className="skeleton" style={{ width: 96, height: 14, display: 'block', marginBottom: 12 }} />
        <span className="skeleton" style={{ width: '72%', height: 28, display: 'block', marginBottom: 14 }} />
        <span className="skeleton" style={{ width: 160, height: 38, display: 'block' }} />
      </div>
      <div className="skel-facts">
        {[0, 1, 2, 3].map((i) => (
          <div key={i} className="skel-card" style={{ marginBottom: 0 }}>
            <span className="skeleton skel-fact short" style={{ display: 'block', marginBottom: 8 }} />
            <span className="skeleton skel-fact" style={{ display: 'block' }} />
          </div>
        ))}
      </div>
      <div style={{ display: 'grid', gridTemplateColumns: '1.25fr 1fr', gap: 12 }}>
        <div className="skel-card" style={{ marginBottom: 0 }}>
          <span className="skeleton" style={{ display: 'block', width: 100, height: 14, marginBottom: 16 }} />
          {[0, 1, 2, 3, 4].map((i) => (
            <span key={i} className="skeleton" style={{ display: 'block', height: 16, marginBottom: 10 }} />
          ))}
        </div>
        <div className="skel-card" style={{ marginBottom: 0 }}>
          <span className="skeleton" style={{ display: 'block', width: 100, height: 14, marginBottom: 16 }} />
          <span className="skeleton" style={{ display: 'block', height: 18, marginBottom: 12 }} />
          <span className="skeleton" style={{ display: 'block', height: 18, marginBottom: 12 }} />
          <span className="skeleton" style={{ display: 'block', height: 40, marginBottom: 6 }} />
        </div>
      </div>
    </div>
  )
}

export function LoadError({ message, onRetry, loading }: { message: string; onRetry: () => void; loading: boolean }) {
  return (
    <div className="page">
      <div className="page-load-error" role="alert">
        <h2>无法连接到启动器服务</h2>
        <p>{message}</p>
        <p>请确认启动器后端已在本机启动（默认 127.0.0.1:17800），然后重试。</p>
        <button type="button" className="btn primary" onClick={onRetry} disabled={loading}>
          <Icon name="refresh" className={loading ? 'ic spin' : 'ic'} />
          {loading ? '正在重试…' : '重试连接'}
        </button>
      </div>
    </div>
  )
}
