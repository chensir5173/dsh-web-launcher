import { useState } from 'react'
import { useLauncher } from '../state/LauncherContext'
import type { Config, ProcessState } from '../lib/types'
import { PROCESS_STATE_LABELS, formatClock, formatExitCode } from '../lib/format'
import { latestVersion } from '../lib/versions'
import { copyText } from '../lib/utils'
import { Icon } from '../components/Icon'
import type { PageKey } from '../lib/navigation'

interface BadgeInfo {
  cls: 'ok' | 'warn' | 'danger' | 'neutral'
  text: string
}

function badgeFor(state: ProcessState, url: string | null): BadgeInfo {
  switch (state) {
    case 'running':
      return url
        ? { cls: 'ok', text: '运行中 · 可访问' }
        : { cls: 'warn', text: '运行中 · 等待入口地址' }
    case 'starting':
      return { cls: 'warn', text: PROCESS_STATE_LABELS.starting }
    case 'stopping':
      return { cls: 'warn', text: PROCESS_STATE_LABELS.stopping }
    case 'error':
      return { cls: 'danger', text: PROCESS_STATE_LABELS.error }
    default:
      return { cls: 'neutral', text: PROCESS_STATE_LABELS.stopped }
  }
}

function splitUrl(url: string): { base: string; token: string } {
  const idx = url.indexOf('?token=')
  if (idx >= 0) return { base: url.slice(0, idx), token: url.slice(idx) }
  const q = url.indexOf('?')
  if (q >= 0) return { base: url.slice(0, q), token: url.slice(q) }
  return { base: url, token: '' }
}

function listenAddress(url: string | null, cfg: Config): string {
  if (url) {
    try {
      const u = new URL(url)
      if (u.host) return u.host
    } catch {
      // 忽略非法 URL，回退到配置值
    }
  }
  const host = cfg.host && cfg.host.trim() !== '' ? cfg.host.trim() : ''
  const port = cfg.port
  if (host !== '' && port !== null) return host + ':' + String(port)
  if (host !== '') return host
  if (port !== null) return ':' + String(port)
  return '—'
}

interface ArgRow {
  flag: string
  val: string
  on?: boolean
}

function buildArgRows(cfg: Config): ArgRow[] {
  const rows: ArgRow[] = []
  if (cfg.profile && cfg.profile.trim() !== '') rows.push({ flag: '--profile', val: cfg.profile.trim() })
  if (cfg.host && cfg.host.trim() !== '') rows.push({ flag: '--host', val: cfg.host.trim() })
  if (cfg.port !== null && cfg.port !== undefined) rows.push({ flag: '--port', val: String(cfg.port) })
  if (cfg.publicUrl && cfg.publicUrl.trim() !== '') rows.push({ flag: '--public-url', val: cfg.publicUrl.trim() })
  for (const h of cfg.trustedHosts ?? []) {
    const t = h.trim()
    if (t !== '') rows.push({ flag: '--trusted-host', val: t })
  }
  if (cfg.noOpen) rows.push({ flag: '--no-open', val: '已开启', on: true })
  if (cfg.tlsCert && cfg.tlsCert.trim() !== '') rows.push({ flag: '--tls-cert', val: cfg.tlsCert.trim() })
  if (cfg.tlsKey && cfg.tlsKey.trim() !== '') rows.push({ flag: '--tls-key', val: cfg.tlsKey.trim() })
  for (const extra of cfg.extraArgs ?? []) {
    const t = String(extra).trim()
    if (t !== '') rows.push({ flag: t, val: '附加参数' })
  }
  return rows
}

export function OverviewPage({ onNavigate }: { onNavigate: (page: PageKey) => void }) {
  const {
    status,
    config,
    versions,
    versionsError,
    upgrade,
    restartService,
    stopService,
    startService,
    openWebUi,
    pushToast,
  } = useLauncher()
  const [busy, setBusy] = useState<null | 'restart' | 'stop' | 'start'>(null)
  const [opening, setOpening] = useState(false)

  if (!status) return null

  const state = status.state
  const url = status.url
  const cfg = status.config ?? config
  const upgrading = upgrade.running || status.upgrading
  const badge = badgeFor(state, url)
  const parts = url ? splitUrl(url) : null
  const rows = cfg ? buildArgRows(cfg) : []

  const canRestart = state === 'running' && !upgrading && busy === null
  // starting 状态也允许停止：后端会终止进行中的启动进程树并收敛为 stopped
  const canStop = (state === 'running' || state === 'starting') && !upgrading && busy === null
  const canStart = (state === 'stopped' || state === 'error') && !upgrading && busy === null
  const showStop = state === 'running' || state === 'starting' || state === 'stopping'
  const canOpen = state === 'running' && !!url && !opening
  const stopTitle = upgrading
    ? '升级进行中，暂不可操作服务'
    : busy === 'stop' || state === 'stopping'
      ? '正在停止 dsh，请稍候'
      : state === 'starting'
        ? '正在启动 dsh，点击停止立即终止启动进程'
        : state === 'running'
          ? '停止正在运行的 dsh 服务'
          : undefined

  const runAction = async (kind: 'restart' | 'stop' | 'start', fn: () => Promise<boolean>) => {
    if (busy !== null) return
    setBusy(kind)
    try {
      await fn()
    } finally {
      setBusy(null)
    }
  }

  const handleOpen = async () => {
    if (!canOpen) return
    setOpening(true)
    try {
      await openWebUi()
    } finally {
      setOpening(false)
    }
  }

  const handleCopy = async () => {
    if (!url) return
    const ok = await copyText(url)
    if (ok) pushToast('success', '已复制完整链接')
    else pushToast('error', '复制失败，请手动选择链接复制')
  }

  const currentVersion = status.version ?? versions?.current ?? null
  const latest = latestVersion(versions)
  const latestText = latest ?? (versionsError ? '—' : versions ? '—' : '…')
  const openTitle = !url
    ? 'Web 入口地址尚未就绪'
    : state !== 'running'
      ? 'dsh 运行中才可打开 Web UI'
      : '按「启动设置」中选择的方式打开 Web UI'

  return (
    <div className="page">
      <div className="head">
        <div>
          <h1>服务概览</h1>
          <div className="sub">本机 DeepSeek Harness Web 服务由启动器托管；关闭全部窗口后服务会停止</div>
        </div>
        <div className="head-actions">
          <button
            type="button"
            className="btn"
            disabled={!canRestart}
            onClick={() => runAction('restart', restartService)}
            title={upgrading ? '升级进行中，暂不可操作服务' : undefined}
          >
            <Icon name="refresh" className={busy === 'restart' ? 'ic spin' : 'ic'} />
            {busy === 'restart' ? '重启中…' : '重启'}
          </button>
          {showStop ? (
            <button
              type="button"
              className="btn danger"
              disabled={!canStop}
              onClick={() => runAction('stop', stopService)}
              title={stopTitle}
            >
              <Icon
                name={busy === 'stop' ? 'refresh' : 'player-stop'}
                className={busy === 'stop' ? 'ic spin' : 'ic'}
              />
              {busy === 'stop' ? '停止中…' : '停止'}
            </button>
          ) : (
            <button
              type="button"
              className="btn primary"
              disabled={!canStart}
              onClick={() => runAction('start', startService)}
              title={upgrading ? '升级进行中，暂不可操作服务' : undefined}
            >
              <Icon
                name={busy === 'start' ? 'refresh' : 'player-play'}
                className={busy === 'start' ? 'ic spin' : 'ic'}
              />
              {busy === 'start' ? '启动中…' : '启动'}
            </button>
          )}
        </div>
      </div>

      <section className="hero" aria-label="Web 入口">
        <div className="hero-top">
          <span className="eyebrow">WEB 入口</span>
          <span className={'badge ' + badge.cls}>
            <span className="dot" aria-hidden="true" />
            {badge.text}
          </span>
        </div>
        <div className="urlbox">
          {parts ? (
            <div className="url">
              {parts.base}
              {parts.token && <span className="tok">{parts.token}</span>}
            </div>
          ) : (
            <div className="url empty">
              {state === 'starting'
                ? '正在启动 dsh，等待 Web 入口地址…'
                : state === 'running'
                  ? 'dsh 正在运行，但尚未检测到带令牌的 Web 入口地址'
                  : '服务启动后，这里会显示带令牌的完整 Web 入口地址'}
            </div>
          )}
        </div>
        <div className="hero-actions">
          <button
            type="button"
            className="btn primary big"
            disabled={!canOpen}
            onClick={handleOpen}
            title={openTitle}
            aria-busy={opening || undefined}
          >
            <Icon name={opening ? 'refresh' : 'world'} className={opening ? 'ic spin' : 'ic'} />
            打开 Web UI
          </button>
          <button type="button" className="btn big" disabled={!url} onClick={handleCopy}>
            <Icon name="copy" />
            复制链接
          </button>
          <span className="hint">带令牌的完整地址，打开方式由「启动设置」决定（桌面内嵌窗口 / 默认浏览器）</span>
        </div>
      </section>

      {status.error && (
        <div className="alert danger" role="alert">
          <Icon name="info-circle" />
          <span>{status.error}</span>
        </div>
      )}
      {state === 'stopped' && status.exitCode !== null && (
        <div className="alert info" role="status">
          <Icon name="info-circle" />
          <span>上次进程退出码：{formatExitCode(status.exitCode)}</span>
        </div>
      )}

      <section className="facts" aria-label="运行事实">
        <div className="fact">
          <div className="k">进程 PID</div>
          <div className="v">{status.pid !== null && status.pid !== undefined ? String(status.pid) : '—'}</div>
        </div>
        <div className="fact">
          <div className="k">启动时间</div>
          <div className="v" title={status.startedAt ?? undefined}>
            {status.startedAt ? formatClock(status.startedAt) : '—'}
          </div>
        </div>
        <div className="fact">
          <div className="k">监听地址</div>
          <div className="v" title={url ?? undefined}>
            {listenAddress(url, cfg ?? { host: null, port: null } as Config)}
          </div>
        </div>
        <div className="fact">
          <div className="k">dsh 版本</div>
          <div className="v">{currentVersion ?? '—'}</div>
        </div>
      </section>

      <div className="cards">
        <section className="card" aria-label="本次启动参数">
          <div className="card-head">
            <span className="card-title">本次启动参数</span>
            <button type="button" className="card-link" onClick={() => onNavigate('settings')}>
              编辑启动设置
            </button>
          </div>
          {rows.length > 0 ? (
            <div className="args">
              {rows.map((r, i) => (
                <div className="arg" key={r.flag + '-' + String(i)}>
                  <span className="flag">{r.flag}</span>
                  {r.on ? (
                    <span className="on">{r.val}</span>
                  ) : (
                    <span className="val" title={r.val}>
                      {r.val}
                    </span>
                  )}
                </div>
              ))}
            </div>
          ) : (
            <div className="card-empty">当前配置没有显式参数，将使用 dsh 默认值启动（--profile web 由配置提供）。</div>
          )}
        </section>

        <section className="card" aria-label="版本与升级">
          <div className="card-head">
            <span className="card-title">版本与升级</span>
            <button type="button" className="card-link" onClick={() => onNavigate('upgrade')}>
              选择版本
            </button>
          </div>
          <div className="ver-row">
            <span className="k">当前版本</span>
            <span className="v">{currentVersion ?? '—'}</span>
          </div>
          <div className="ver-row">
            <span className="k">最新稳定版</span>
            <span className={'v' + (latest ? ' new' : '')}>{latestText}</span>
          </div>
          <div className="ver-note">
            升级会调用 npm 全局安装，完成后自动重启正在运行的 dsh 服务，日志同步写入下方日志窗口。
          </div>
        </section>
      </div>
    </div>
  )
}
