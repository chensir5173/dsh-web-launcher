import { useEffect, useMemo, useState } from 'react'
import { useLauncher } from '../state/LauncherContext'
import type { UpgradePhase } from '../lib/types'
import { isPrerelease, latestVersion, sortVersionsDesc } from '../lib/versions'
import { UPGRADE_PHASE_LABELS, formatClock, formatDateTime } from '../lib/format'
import { VERSION_PREVIEW_LIMIT, previewVersions } from '../lib/versionList'
import { formatNumber } from '../lib/utils'
import { Icon } from '../components/Icon'
import { Switch } from '../components/Switch'
import { LauncherUpdateCard } from '../components/LauncherUpdateCard'

type VersionTab = 'all' | 'stable' | 'prerelease'

const TABS: { value: VersionTab; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'stable', label: '稳定' },
  { value: 'prerelease', label: '预发布' },
]

function phaseLabel(phase: UpgradePhase): string {
  return UPGRADE_PHASE_LABELS[phase] ?? phase
}

export function UpgradePage() {
  const {
    status,
    versions,
    versionsLoading,
    versionsError,
    upgrade,
    logs,
    refreshVersions,
    startUpgrade,
    openLogs,
  } = useLauncher()

  const [selected, setSelected] = useState<string | null>(null)
  const [query, setQuery] = useState('')
  const [tab, setTab] = useState<VersionTab>('all')
  const [autoRestart, setAutoRestart] = useState(true)
  const [submitting, setSubmitting] = useState(false)
  // 版本列表默认只展示前 5 个，点击「展开更多」后再展示全部
  const [showAll, setShowAll] = useState(false)

  // 版本列表始终按语义化版本降序展示（最新版本在最上方）
  const list = useMemo(() => sortVersionsDesc(versions?.versions ?? []), [versions])
  const latest = latestVersion(versions)
  const current: string | null =
    (versions?.current && versions.current !== '' ? versions.current : null) ?? status?.version ?? null
  const upgrading = upgrade.running || !!status?.upgrading

  // 默认选中 latest 或最高版本（list[0]）；已选且仍存在时保留
  useEffect(() => {
    if (list.length === 0) {
      setSelected(null)
      return
    }
    setSelected((prev) => {
      if (prev && list.includes(prev)) return prev
      const pref = latest && list.includes(latest) ? latest : list[0]
      return pref ?? null
    })
  }, [list, latest])

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    return list.filter((v) => {
      if (tab === 'stable' && isPrerelease(v)) return false
      if (tab === 'prerelease' && !isPrerelease(v)) return false
      if (q !== '' && !v.toLowerCase().includes(q)) return false
      return true
    })
  }, [list, query, tab])

  // 切换筛选或搜索词时收起回默认的前 5 个版本
  useEffect(() => {
    setShowAll(false)
  }, [tab, query])

  // 默认只展示筛选排序后的前 5 个；展开后展示全部；当前选中版本不在前 5 时仍保留选中
  const preview = previewVersions(filtered, showAll)

  const upgradeLines = useMemo(() => logs.filter((l) => l.stream === 'upgrade').slice(-6), [logs])

  const handleRefresh = () => {
    if (versionsLoading || upgrading) return
    void refreshVersions(true)
  }

  const handleUpgrade = async () => {
    if (!selected || upgrading || submitting) return
    if (selected === current) return
    setSubmitting(true)
    try {
      await startUpgrade(selected, autoRestart)
    } finally {
      setSubmitting(false)
    }
  }

  const currentSelected = selected !== null && selected === current
  const restartHint = autoRestart
    ? '升级前自动停止 dsh，完成后重启并刷新入口'
    : '升级期间保持当前 dsh 运行，完成后不自动重启'
  const progressVisible = upgrading || submitting || (upgrade.phase !== 'idle' && !!upgrade.message)
  const progressRunning = upgrading || submitting
  const progressCls = progressRunning
    ? 'running'
    : upgrade.phase === 'done'
      ? 'done'
      : upgrade.phase === 'error'
        ? 'error'
        : ''
  const progressTitle = progressRunning
    ? upgrading
      ? phaseLabel(upgrade.phase === 'idle' ? 'running' : upgrade.phase)
      : '正在提交升级请求'
    : phaseLabel(upgrade.phase)
  const progressText = progressRunning
    ? upgrade.message ?? (submitting ? '正在发送升级请求…' : '正在处理 ' + (upgrade.target ?? '') + '…')
    : upgrade.message ?? ''

  const latestText = latest ?? (versionsLoading && !versions ? '…' : '—')
  const lastUpgradeText = formatDateTime(upgrade.finishedAt, '无记录')
  const btnLabel = upgrading
    ? upgrade.target
      ? '升级中（' + upgrade.target + '）…'
      : '升级中…'
    : submitting
      ? '提交中…'
      : currentSelected
        ? '已是当前版本'
        : selected
          ? '升级到 ' + selected
          : '升级'
  const btnDisabled = !selected || upgrading || submitting || currentSelected

  return (
    <div className="page">
      <div className="head">
        <div>
          <h1>版本与升级</h1>
          <div className="sub">通过 npm 全局安装切换 @deepseek-ai/dsh 版本，升级输出实时写入日志窗口</div>
        </div>
        <div className="head-actions">
          <button type="button" className="btn" onClick={handleRefresh} disabled={versionsLoading || upgrading}>
            <Icon name="refresh" className={versionsLoading ? 'ic spin' : 'ic'} />
            {versionsLoading ? '刷新中…' : '刷新版本列表'}
          </button>
        </div>
      </div>

      <LauncherUpdateCard />

      <section className="facts" aria-label="版本事实">
        <div className="fact">
          <div className="k">当前版本</div>
          <div className="v" title={current ?? undefined}>
            {current ?? '—'}
          </div>
        </div>
        <div className="fact">
          <div className="k">最新稳定版（latest）</div>
          <div className={'v' + (latest ? ' accent' : '')}>{latestText}</div>
        </div>
        <div className="fact">
          <div className="k">安装方式</div>
          <div className="v">npm -g @deepseek-ai/dsh</div>
        </div>
        <div className="fact">
          <div className="k">上次升级</div>
          <div className="v" title={upgrade.finishedAt ?? undefined}>
            {lastUpgradeText}
          </div>
        </div>
      </section>

      <div className="up-grid">
        <section className="card versions-card" aria-label="选择版本">
          <div className="card-head">
            <span className="card-title">选择版本</span>
            <span className="badge neutral">
              {versions ? '共 ' + formatNumber(list.length) + ' 个版本' : versionsLoading ? '加载中…' : '共 0 个版本'}
            </span>
          </div>

          <div className="vfoot">
            <div className="selinfo">
              {upgrading ? (
                <>
                  正在升级
                  {upgrade.target ? (
                    <>
                      {' '}
                      <b>{upgrade.target}</b>
                    </>
                  ) : null}
                  {' '}
                  · {restartHint}
                </>
              ) : currentSelected ? (
                <>
                  已选目标版本 <b>{selected}</b> · 当前已安装此版本，无需升级
                </>
              ) : selected ? (
                <>
                  已选目标版本 <b>{selected}</b> · {restartHint}
                </>
              ) : (
                <>请选择一个目标版本</>
              )}
            </div>
            <button type="button" className="btn primary" disabled={btnDisabled} onClick={handleUpgrade}>
              <Icon
                name={upgrading || submitting ? 'refresh' : 'upload'}
                className={upgrading || submitting ? 'ic spin' : 'ic'}
              />
              {btnLabel}
            </button>
          </div>

          {progressVisible && (
            <div className={'up-progress ' + progressCls} role="status" aria-live="polite">
              <Icon
                name={progressRunning ? 'refresh' : upgrade.phase === 'done' ? 'check' : 'info-circle'}
                className={progressRunning ? 'ic spin' : 'ic'}
              />
              <div>
                <b>{progressTitle}</b>
                {progressText ? '：' + progressText : ''}
                {upgrade.finishedAt ? '（' + formatDateTime(upgrade.finishedAt) + '）' : ''}
              </div>
            </div>
          )}

          <div className="vtoolbar">
            <input
              className="input"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="筛选版本号，例如 0.3 或 alpha"
              aria-label="筛选版本号"
              autoComplete="off"
              spellCheck={false}
            />
            <div className="segmented" role="group" aria-label="版本筛选">
              {TABS.map((t) => (
                <button
                  key={t.value}
                  type="button"
                  className={tab === t.value ? 'on' : undefined}
                  aria-pressed={tab === t.value}
                  onClick={() => setTab(t.value)}
                >
                  {t.label}
                </button>
              ))}
            </div>
          </div>

          {versionsError && (
            <div className="v-error" role="alert">
              <Icon name="info-circle" />
              <div className="v-error-body">
                <span>{versionsError}</span>
                <button
                  type="button"
                  className="btn"
                  onClick={() => void refreshVersions(true)}
                  disabled={versionsLoading || upgrading}
                >
                  <Icon name="refresh" className={versionsLoading ? 'ic spin' : 'ic'} />
                  重试
                </button>
              </div>
            </div>
          )}

          <div className="vlist" role="radiogroup" aria-label="可用版本">
            {versionsLoading && !versions ? (
              <div className="vlist-skel" aria-busy="true" aria-label="版本列表加载中">
                {[0, 1, 2, 3, 4, 5].map((i) => (
                  <div key={i} className="skeleton skel-row" />
                ))}
              </div>
            ) : list.length === 0 ? (
              versionsError ? null : (
                <div className="v-empty">暂无可选版本，点击右上角「刷新版本列表」重试</div>
              )
            ) : filtered.length === 0 ? (
              <div className="v-empty">没有符合筛选条件的版本</div>
            ) : (
              preview.map((v) => {
                const isSel = selected === v
                return (
                  <button
                    key={v}
                    type="button"
                    role="radio"
                    aria-checked={isSel}
                    className={'vrow' + (isSel ? ' sel' : '')}
                    disabled={upgrading || submitting}
                    onClick={() => setSelected(v)}
                  >
                    <span className="radio" aria-hidden="true" />
                    <span className="num">{v}</span>
                    <span className="tags">
                      {v === latest && <span className="tagx latest">LATEST</span>}
                      {isPrerelease(v) && <span className="tagx alpha">预发布</span>}
                      {v === current && <span className="tagx cur">当前</span>}
                    </span>
                  </button>
                )
              })
            )}
          </div>

          {filtered.length > VERSION_PREVIEW_LIMIT && (
            <div className="v-more">
              <button
                type="button"
                className="v-more-btn"
                aria-expanded={showAll}
                onClick={() => setShowAll((v) => !v)}
              >
                <Icon name={showAll ? 'chevron-up' : 'chevron-down'} />
                {showAll ? '收起' : `展开更多（共 ${filtered.length} 个版本）`}
              </button>
            </div>
          )}

        </section>

        <div className="up-side">
          <section className="card" aria-label="升级过程">
            <div className="card-head">
              <span className="card-title">升级过程</span>
            </div>
            <div className="steps">
              <div className="step">
                <span className="n">1</span>
                <div>
                  <b>选择版本并确认</b>：调用 npm 安装 @deepseek-ai/dsh@{selected ?? 'x'}，输出逐行写入日志。
                </div>
              </div>
              <div className="step">
                <span className="n">2</span>
                <div>
                  <b>升级前自动停止 dsh</b>：安装期间暂不能启动或重启 dsh，避免包文件被占用导致 npm 安装失败；日志窗口实时显示 npm 输出。
                </div>
              </div>
              <div className="step">
                <span className="n">3</span>
                <div>
                  <b>升级后自动重启并刷新入口</b>：安装成功后启动新版本 dsh，识别新的 Web 入口 URL；若安装失败，会自动恢复运行原版本 dsh。
                </div>
              </div>
            </div>
            <div className="divider"></div>
            <div className="opt-row">
              <span>升级后自动重启服务</span>
              <Switch
                checked={autoRestart}
                onChange={setAutoRestart}
                label="升级后自动重启服务"
                disabled={upgrading || submitting}
              />
            </div>
            <div className="opt-row">
              <span>安装失败时保留当前版本</span>
              <Switch
                checked={true}
                onChange={() => {}}
                label="安装失败时保留当前版本（始终开启）"
                disabled
                title="npm 全局安装失败时不会移除当前已安装的版本；若升级前停止了 dsh，会自动恢复运行原版本"
              />
            </div>
          </section>

          <section className="card" aria-label="升级输出">
            <div className="card-head">
              <span className="card-title">升级输出</span>
              <span className="badge neutral">日志窗口</span>
            </div>
            <div className="up-log" aria-label="升级输出">
              {upgradeLines.length > 0 ? (
                upgradeLines.map((l) => (
                  <span className="up-line" key={l.seq}>
                    <span className="up-ts">[{formatClock(l.ts, '—')}]</span>
                    {l.text}
                  </span>
                ))
              ) : upgrade.message ? (
                <span className="up-line">{upgrade.message}</span>
              ) : (
                <span className="up-empty">暂无升级输出</span>
              )}
            </div>
            <div className="up-log-foot">
              <button type="button" className="linkbtn" onClick={() => openLogs('upgrade')}>
                在日志窗口中查看
              </button>
            </div>
          </section>
        </div>
      </div>
    </div>
  )
}
