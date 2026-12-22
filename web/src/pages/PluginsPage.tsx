import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useLauncher } from '../state/LauncherContext'
import * as api from '../lib/api'
import type {
  PluginBatchUpgradeResponse,
  PluginInfo,
  PluginsResponse,
  PluginMutationResponse,
  PluginSource,
  PluginUpdateInfo,
  PluginVersionsResponse,
} from '../lib/types'
import { compareVersions, isPrerelease, sortVersionsDesc } from '../lib/versions'
import { VERSION_PREVIEW_LIMIT, previewVersions } from '../lib/versionList'
import { errorMessage } from '../lib/utils'
import { Icon } from '../components/Icon'
import { Switch } from '../components/Switch'

type PluginFilter = 'all' | 'enabled' | 'disabled'

interface FilterOption {
  value: PluginFilter
  label: string
}

const FILTERS: FilterOption[] = [
  { value: 'all', label: '全部' },
  { value: 'enabled', label: '已启用' },
  { value: 'disabled', label: '已关闭' },
]

const SOURCE_LABELS: Record<PluginSource, string> = {
  registry: 'npm',
  local: '本地',
  git: 'Git',
  url: 'URL',
}

const SOURCE_TITLES: Record<PluginSource, string> = {
  registry: '来自 npm registry，支持启停、删除与版本切换',
  local: '本地来源（file:/link:/portal:/workspace:），仅支持启停/删除',
  git: 'Git 仓库来源，仅支持启停/删除',
  url: '远程 URL 来源，仅支持启停/删除',
}

const NON_REGISTRY_HINT = '非 npm 来源，仅支持启停/删除'

function sourceLabel(source: PluginSource | string): string {
  return SOURCE_LABELS[source as PluginSource] ?? String(source)
}

function sourceTitle(source: PluginSource | string): string {
  return SOURCE_TITLES[source as PluginSource] ?? '非 npm 来源，仅支持启停/删除'
}

function isRegistryPlugin(plugin: PluginInfo): boolean {
  return plugin.source === 'registry' && plugin.upgradable
}

function toggleSummary(action: 'enable' | 'disable', res: PluginMutationResponse): string {
  const verb = action === 'enable' ? '启用' : '关闭'
  const changed = Array.isArray(res.changed) ? res.changed : []
  const unchanged = Array.isArray(res.unchanged) ? res.unchanged : []
  const parts: string[] = []
  if (changed.length > 0) parts.push('已' + verb + ' ' + changed.length + ' 个插件')
  if (unchanged.length > 0) {
    parts.push(unchanged.length + ' 个插件已是' + (action === 'enable' ? '启用' : '关闭') + '状态')
  }
  return parts.length > 0 ? parts.join('，') : '插件状态未发生变化'
}

function toggleErrorText(action: 'enable' | 'disable'): string {
  return action === 'enable' ? '启用插件失败' : '关闭插件失败'
}

interface BusyState {
  kind: 'toggle' | 'batch' | 'remove' | 'upgrade'
  label: string
}

interface VersionPanelState {
  name: string
  loading: boolean
  data: PluginVersionsResponse | null
  error: string | null
  selected: string | null
  expanded: boolean
  submitting: boolean
  submitError: string | null
}

interface UpgradeDialogState {
  names: string[]
  report: PluginBatchUpgradeResponse | null
  error: string | null
}

function isPanelOpen(panel: VersionPanelState | null, name: string): boolean {
  return panel !== null && panel.name === name
}

export function PluginsPage() {
  const { status, pushToast } = useLauncher()

  const [data, setData] = useState<PluginsResponse | null>(null)
  const [loading, setLoading] = useState(true)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [opError, setOpError] = useState<string | null>(null)
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState<PluginFilter>('all')
  const [selected, setSelected] = useState<string[]>([])
  const [busy, setBusy] = useState<BusyState | null>(null)
  const [confirmRemove, setConfirmRemove] = useState<string[] | null>(null)
  const [panel, setPanel] = useState<VersionPanelState | null>(null)
  const panelReqRef = useRef(0)
  const [updates, setUpdates] = useState<Record<string, PluginUpdateInfo>>({})
  const [updatesLoading, setUpdatesLoading] = useState(true)
  const [updatesError, setUpdatesError] = useState<string | null>(null)
  const updatesReqRef = useRef(0)
  const [upgradeDialog, setUpgradeDialog] = useState<UpgradeDialogState | null>(null)

  const plugins = useMemo(() => data?.plugins ?? [], [data])

  const applyPlugins = useCallback((list: PluginInfo[]) => {
    const next = Array.isArray(list) ? list : []
    setData((prev) => (prev ? { ...prev, plugins: next } : prev))
    setSelected((prev) => prev.filter((n) => next.some((p) => p.name === n)))
  }, [])

  /** mode = 'silent' 不显示整页加载态，用于变更后的静默重新拉取。 */
  const loadPlugins = useCallback(async (mode: 'initial' | 'refresh' | 'silent' = 'initial'): Promise<PluginsResponse | null> => {
    if (mode !== 'silent') setLoading(true)
    try {
      const res = await api.getPlugins()
      const list = Array.isArray(res.plugins) ? res.plugins : []
      const normalized: PluginsResponse = { ...res, plugins: list }
      setData(normalized)
      setLoadError(null)
      setSelected((prev) => prev.filter((n) => list.some((p) => p.name === n)))
      return normalized
    } catch (err) {
      setLoadError(errorMessage(err, '插件列表加载失败'))
      return null
    } finally {
      if (mode !== 'silent') setLoading(false)
    }
  }, [])

  useEffect(() => {
    void loadPlugins('initial')
  }, [loadPlugins])

  /** 单独查询更新状态：失败不影响插件列表，但会清掉旧结果，避免基于过期信息展示升级按钮。 */
  const loadUpdates = useCallback(async (): Promise<void> => {
    const req = ++updatesReqRef.current
    setUpdatesLoading(true)
    setUpdatesError(null)
    try {
      const res = await api.getPluginUpdates()
      if (updatesReqRef.current !== req) return
      const next: Record<string, PluginUpdateInfo> = {}
      for (const item of Array.isArray(res.plugins) ? res.plugins : []) {
        if (item && typeof item.name === 'string') next[item.name] = item
      }
      setUpdates(next)
    } catch (err) {
      if (updatesReqRef.current !== req) return
      setUpdates({})
      setUpdatesError(errorMessage(err, '检查插件更新失败'))
    } finally {
      if (updatesReqRef.current === req) setUpdatesLoading(false)
    }
  }, [])

  useEffect(() => {
    void loadUpdates()
    return () => {
      updatesReqRef.current += 1
    }
  }, [loadUpdates])

  const closePanel = useCallback(() => {
    panelReqRef.current += 1
    setPanel(null)
  }, [])

  const requestVersions = useCallback(
    async (plugin: PluginInfo) => {
      const req = ++panelReqRef.current
      const name = plugin.name
      setPanel({
        name,
        loading: true,
        data: null,
        error: null,
        selected: null,
        expanded: false,
        submitting: false,
        submitError: null,
      })
      try {
        const res = await api.getPluginVersions(name)
        if (panelReqRef.current !== req) return
        const rawVersions = Array.isArray(res.versions) ? res.versions.filter((v): v is string => typeof v === 'string') : []
        const versions = sortVersionsDesc(rawVersions)
        const latest = typeof res.latest === 'string' && res.latest.trim() !== '' ? res.latest : null
        const preferred = latest && versions.includes(latest) ? latest : (versions[0] ?? latest ?? null)
        const normalized: PluginVersionsResponse = { ...res, name: res.name || name, versions, latest }
        setPanel((prev) =>
          prev && prev.name === name && panelReqRef.current === req
            ? {
                ...prev,
                loading: false,
                data: normalized,
                error: res.error ? res.error : null,
                selected: preferred,
              }
            : prev,
        )
      } catch (err) {
        if (panelReqRef.current !== req) return
        const msg = errorMessage(err, '获取插件版本失败')
        setPanel((prev) =>
          prev && prev.name === name && panelReqRef.current === req
            ? { ...prev, loading: false, error: msg }
            : prev,
        )
      }
    },
    [],
  )

  const panelSubmitting = panel?.submitting ?? false
  const anyBusy = busy !== null || panelSubmitting

  const openPanel = (plugin: PluginInfo) => {
    if (anyBusy) return
    if (panel && panel.name === plugin.name) {
      closePanel()
      return
    }
    void requestVersions(plugin)
  }

  const retryPanelVersions = () => {
    if (!panel || anyBusy) return
    const target = plugins.find((p) => p.name === panel.name)
    if (!target) return
    void requestVersions(target)
  }

  const toggleExpanded = () => {
    if (panelSubmitting) return
    setPanel((prev) => (prev ? { ...prev, expanded: !prev.expanded } : prev))
  }

  const selectVersion = (version: string) => {
    if (panelSubmitting) return
    setPanel((prev) => (prev ? { ...prev, selected: version, submitError: null } : prev))
  }

  const handleToggle = async (plugin: PluginInfo, next: boolean) => {
    if (anyBusy) return
    const action: 'enable' | 'disable' = next ? 'enable' : 'disable'
    setOpError(null)
    setBusy({ kind: 'toggle', label: (next ? '正在启用 ' : '正在关闭 ') + plugin.name + '…' })
    try {
      const res = await api.setPluginsEnabled([plugin.name], next)
      applyPlugins(res.plugins)
      pushToast('success', toggleSummary(action, res))
      if (res.warning) pushToast('error', res.warning)
      await loadPlugins('silent')
    } catch (err) {
      const msg = errorMessage(err, toggleErrorText(action))
      setOpError(msg)
      pushToast('error', msg)
      await loadPlugins('silent')
    } finally {
      setBusy(null)
    }
  }

  const handleBatchToggle = async (next: boolean) => {
    if (anyBusy || selected.length === 0) return
    const names = [...selected]
    const action: 'enable' | 'disable' = next ? 'enable' : 'disable'
    setOpError(null)
    setBusy({ kind: 'batch', label: next ? '正在批量启用…' : '正在批量关闭…' })
    try {
      const res = await api.setPluginsEnabled(names, next)
      applyPlugins(res.plugins)
      pushToast('success', toggleSummary(action, res))
      if (res.warning) pushToast('error', res.warning)
      await loadPlugins('silent')
    } catch (err) {
      const msg = errorMessage(err, next ? '批量启用插件失败' : '批量关闭插件失败')
      setOpError(msg)
      pushToast('error', msg)
      await loadPlugins('silent')
    } finally {
      setBusy(null)
    }
  }

  const handleRemove = async (names: string[]) => {
    if (anyBusy || names.length === 0) return
    setOpError(null)
    setBusy({ kind: 'remove', label: '正在删除所选插件…' })
    try {
      const res = await api.removePlugins(names)
      applyPlugins(res.plugins)
      const removed = Array.isArray(res.removed) ? res.removed : []
      if (panel && removed.includes(panel.name)) closePanel()
      pushToast(
        'success',
        removed.length > 0 ? '已删除 ' + removed.length + ' 个插件：' + removed.join('、') : '没有插件被删除',
      )
      if (res.warning) pushToast('error', res.warning)
      setSelected((prev) => prev.filter((n) => !removed.includes(n)))
      setConfirmRemove(null)
      await loadPlugins('silent')
    } catch (err) {
      const msg = errorMessage(err, '删除插件失败')
      setOpError(msg)
      pushToast('error', msg)
      setConfirmRemove(null)
      await loadPlugins('silent')
    } finally {
      setBusy(null)
    }
  }

  const handleUpgradeSubmit = async () => {
    if (!panel || busy !== null || panel.submitting) return
    const name = panel.name
    const target = panel.selected
    const currentData = panel.data
    if (!currentData || !target) return
    const plugin = plugins.find((p) => p.name === name)
    const currentVersion = plugin?.version ?? currentData.current ?? null
    if (target === currentVersion) return
    const downgrade = currentVersion !== null && compareVersions(target, currentVersion) < 0
    setPanel((prev) => (prev && prev.name === name ? { ...prev, submitting: true, submitError: null } : prev))
    try {
      const res = await api.upgradePlugin(name, target)
      applyPlugins(res.plugins)
      const finalVersion = res.version || target
      pushToast(
        'success',
        downgrade
          ? '已将 ' + name + ' 切换到 ' + finalVersion
          : '已升级 ' + name + ' 到 ' + finalVersion,
      )
      if (res.warning) pushToast('error', res.warning)
      closePanel()
      await loadPlugins('silent')
      void loadUpdates()
    } catch (err) {
      const msg = errorMessage(err, '升级插件失败')
      setPanel((prev) =>
        prev && prev.name === name ? { ...prev, submitting: false, submitError: msg } : prev,
      )
      pushToast('error', msg)
    }
  }

  const handleBatchUpgrade = async () => {
    if (!upgradeDialog || anyBusy) return
    const names = [...upgradeDialog.names]
    if (names.length === 0) return
    setOpError(null)
    setUpgradeDialog((prev) => (prev ? { ...prev, error: null } : prev))
    setBusy({ kind: 'upgrade', label: '正在批量升级所选插件…' })
    try {
      const res = await api.upgradePlugins(names)
      applyPlugins(res.plugins)
      setUpgradeDialog((prev) => (prev ? { ...prev, report: res, error: null } : prev))
      const results = Array.isArray(res.results) ? res.results : []
      const upgraded = results.filter((r) => r.status === 'upgraded')
      const skipped = results.filter((r) => r.status === 'skipped').length
      const failed = results.filter((r) => r.status === 'failed').length
      if (upgraded.length > 0) {
        const done = new Set(upgraded.map((r) => r.name))
        setSelected((prev) => prev.filter((n) => !done.has(n)))
      }
      const parts: string[] = []
      if (upgraded.length > 0) parts.push('已升级 ' + upgraded.length + ' 个')
      if (skipped > 0) parts.push('跳过 ' + skipped + ' 个')
      if (failed > 0) parts.push('失败 ' + failed + ' 个')
      pushToast(
        failed > 0 ? 'error' : 'success',
        parts.length > 0 ? '批量升级完成：' + parts.join('，') : '没有插件需要处理',
      )
      if (res.warning) pushToast('error', res.warning)
      await loadPlugins('silent')
      void loadUpdates()
    } catch (err) {
      const msg = errorMessage(err, '批量升级插件失败')
      setUpgradeDialog((prev) => (prev ? { ...prev, error: msg } : prev))
      setOpError(msg)
      pushToast('error', msg)
      await loadPlugins('silent')
    } finally {
      setBusy(null)
    }
  }

  // 确认弹窗：Esc 关闭（操作进行中不响应）
  useEffect(() => {
    if (!confirmRemove && !upgradeDialog) return
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || anyBusy) return
      if (confirmRemove) setConfirmRemove(null)
      if (upgradeDialog) setUpgradeDialog(null)
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [confirmRemove, upgradeDialog, anyBusy])

  const keyword = query.trim().toLowerCase()
  const filtered = useMemo(() => {
    return plugins.filter((p) => {
      if (filter === 'enabled' && !p.enabled) return false
      if (filter === 'disabled' && p.enabled) return false
      if (keyword !== '') {
        const haystack = (p.name + ' ' + (p.spec ?? '')).toLowerCase()
        if (!haystack.includes(keyword)) return false
      }
      return true
    })
  }, [plugins, filter, keyword])

  const enabledCount = plugins.filter((p) => p.enabled).length
  const disabledCount = plugins.length - enabledCount
  const selectedPlugins = plugins.filter((p) => selected.includes(p.name))
  const selectedEnabledCount = selectedPlugins.filter((p) => p.enabled).length
  const selectedDisabledCount = selectedPlugins.length - selectedEnabledCount
  const selectedUpgradeCount = upgradeCandidates(selected, plugins, updates).filter(
    (c) => c.canUpgrade || c.needsCheck,
  ).length
  const filteredSelectedCount = filtered.filter((p) => selected.includes(p.name)).length
  const allFilteredSelected = filtered.length > 0 && filteredSelectedCount === filtered.length
  const someFilteredSelected = filteredSelectedCount > 0 && !allFilteredSelected

  const toggleSelectAll = () => {
    if (anyBusy) return
    if (allFilteredSelected) {
      const names = new Set(filtered.map((p) => p.name))
      setSelected((prev) => prev.filter((n) => !names.has(n)))
    } else {
      setSelected((prev) => {
        const merged = [...prev]
        for (const p of filtered) if (!merged.includes(p.name)) merged.push(p.name)
        return merged
      })
    }
  }

  const toggleSelectOne = (name: string) => {
    if (anyBusy) return
    setSelected((prev) => (prev.includes(name) ? prev.filter((n) => n !== name) : [...prev, name]))
  }

  const clearFilters = () => {
    setQuery('')
    setFilter('all')
  }

  const handleRefresh = () => {
    if (anyBusy || loading) return
    setOpError(null)
    void loadPlugins('refresh')
    void loadUpdates()
  }

  const serviceActive = status?.state === 'running' || status?.state === 'starting' || status?.state === 'stopping'
  const profileName = data?.profile || status?.profile || '—'
  const headCount = plugins.length === 0 ? 0 : enabledCount + disabledCount
  const modalRunningText = serviceActive
    ? '当前 DSH 正在运行：删除前会先停止服务，完成后自动重启并恢复运行。'
    : '若操作期间 DSH 正在运行，会先停止服务，完成后自动重启并恢复运行。'

  return (
    <div className="page">
      <div className="head">
        <div>
          <h1>插件管理</h1>
          <div className="sub">启用、关闭、删除、批量升级第三方插件或切换版本；官方 @deepseek-ai/* 插件不在管理范围</div>
        </div>
        <div className="head-actions">
          <button type="button" className="btn" onClick={handleRefresh} disabled={anyBusy || loading}>
            <Icon name="refresh" className={loading ? 'ic spin' : 'ic'} />
            {loading ? '刷新中…' : '刷新插件列表'}
          </button>
        </div>
      </div>

      <section className="facts" aria-label="插件概况">
        <div className="fact">
          <div className="k">当前 profile</div>
          <div className="v accent" title={profileName}>
            {profileName}
          </div>
        </div>
        <div className="fact">
          <div className="k">第三方插件</div>
          <div className="v" title={data ? '共 ' + headCount + ' 个第三方插件' : undefined}>
            {data ? '共 ' + headCount + ' 个' : loading ? '…' : '—'}
          </div>
        </div>
        <div className="fact">
          <div className="k">已启用 / 已关闭</div>
          <div className="v" title="已启用 / 已关闭">
            {data ? enabledCount + ' / ' + disabledCount : loading ? '…' : '—'}
          </div>
        </div>
        <div className="fact">
          <div className="k">插件目录</div>
          <div className="v" title={data?.profileDir ?? undefined}>
            {data?.profileDir ? data.profileDir : loading ? '…' : '—'}
          </div>
        </div>
      </section>

      <section className="card plg-card" aria-label="第三方插件列表">
        <div className="card-head">
          <span className="card-title">第三方插件</span>
          <span className="badge neutral">
            {data
              ? filtered.length === plugins.length
                ? '共 ' + plugins.length + ' 个'
                : '显示 ' + filtered.length + ' / ' + plugins.length + ' 个'
              : loading
                ? '加载中…'
                : '共 0 个'}
          </span>
        </div>

        <div className="plg-toolbar">
          <input
            className="input"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="搜索插件包名或规格…"
            aria-label="搜索插件"
            autoComplete="off"
            spellCheck={false}
          />
          <div className="segmented" role="group" aria-label="插件状态筛选">
            {FILTERS.map((f) => (
              <button
                key={f.value}
                type="button"
                className={filter === f.value ? 'on' : undefined}
                aria-pressed={filter === f.value}
                onClick={() => setFilter(f.value)}
              >
                {f.label}
              </button>
            ))}
          </div>
        </div>

        {data?.error && (
          <div className="alert info" role="status">
            <Icon name="info-circle" />
            <span>{data.error}</span>
          </div>
        )}

        {updatesError && (
          <div className="v-error" role="alert">
            <Icon name="info-circle" />
            <div className="v-error-body">
              <span>{updatesError}</span>
              <button type="button" className="btn" onClick={() => void loadUpdates()} disabled={anyBusy || updatesLoading}>
                <Icon name="refresh" className={updatesLoading ? 'ic spin' : 'ic'} />
                重试检查
              </button>
            </div>
          </div>
        )}

        {updatesLoading && data && (
          <div className="plg-updates-note" role="status">
            <Icon name="refresh" className="ic spin" />
            <span>正在检查可升级版本…</span>
          </div>
        )}

        {loadError && data && (
          <div className="v-error" role="alert">
            <Icon name="info-circle" />
            <div className="v-error-body">
              <span>{loadError}</span>
              <button type="button" className="btn" onClick={handleRefresh} disabled={anyBusy || loading}>
                <Icon name="refresh" className={loading ? 'ic spin' : 'ic'} />
                重试
              </button>
            </div>
          </div>
        )}

        {loading && !data ? (
          <div className="vlist-skel" aria-busy="true" aria-label="插件列表加载中">
            {[0, 1, 2, 3, 4].map((i) => (
              <div key={i} className="skeleton skel-row" />
            ))}
          </div>
        ) : !data ? (
          <div className="plg-empty" role="alert">
            <Icon name="info-circle" />
            <div className="plg-empty-title">无法加载插件列表</div>
            <div className="plg-empty-sub">{loadError ?? '请检查启动器服务后重试'}</div>
            <button type="button" className="btn primary" onClick={handleRefresh} disabled={loading || anyBusy}>
              <Icon name="refresh" className={loading ? 'ic spin' : 'ic'} />
              {loading ? '正在重试…' : '重试'}
            </button>
          </div>
        ) : plugins.length === 0 ? (
          <div className="plg-empty" role="status">
            <Icon name="folder" />
            <div className="plg-empty-title">当前 profile 暂未安装第三方插件</div>
            <div className="plg-empty-sub">
              {data.error
                ? '请先确认 profile 清单是否存在且格式正确，然后点击右上角刷新重试。'
                : '安装的第三方插件会显示在这里；官方 @deepseek-ai/* 插件不在管理范围内。'}
            </div>
          </div>
        ) : (
          <>
            {opError && (
              <div className="v-error" role="alert">
                <Icon name="info-circle" />
                <div className="v-error-body">
                  <span>{opError}</span>
                  <button type="button" className="btn" onClick={() => setOpError(null)}>
                    关闭提示
                  </button>
                </div>
              </div>
            )}

            {serviceActive && (
              <div className="plg-running-note" role="note">
                <Icon name="info-circle" />
                <span>DSH 正在运行：启用、关闭、删除或升级插件时会先停止服务，并在操作结束后自动重启。</span>
              </div>
            )}

            <div className="plg-bulk" role="group" aria-label="批量操作">
              <label className="plg-selectall" title="全选或取消全选当前筛选结果">
                <input
                  type="checkbox"
                  checked={allFilteredSelected}
                  ref={(el) => {
                    if (el) el.indeterminate = someFilteredSelected
                  }}
                  onChange={toggleSelectAll}
                  disabled={anyBusy || filtered.length === 0}
                  aria-label="全选当前筛选"
                />
                <span>全选当前筛选</span>
              </label>
              <span className="plg-selected" aria-live="polite">
                已选 <b>{selected.length}</b> 个
              </span>
              {busy && (
                <span className="plg-busy" role="status">
                  <Icon name="refresh" className="ic spin" />
                  {busy.label}
                </span>
              )}
              <div className="plg-bulk-actions">
                <button
                  type="button"
                  className="btn sm"
                  disabled={anyBusy || selectedEnabledCount === 0}
                  title={selected.length === 0 ? '请先选择插件' : '关闭所选插件（保留依赖，可随时重新启用）'}
                  onClick={() => void handleBatchToggle(false)}
                >
                  <Icon name="power" />
                  批量关闭
                </button>
                <button
                  type="button"
                  className="btn sm"
                  disabled={anyBusy || selectedDisabledCount === 0}
                  title={selected.length === 0 ? '请先选择插件' : '重新启用所选已关闭的插件'}
                  onClick={() => void handleBatchToggle(true)}
                >
                  <Icon name="check" />
                  批量启用
                </button>
                <button
                  type="button"
                  className="btn sm"
                  disabled={anyBusy || selectedUpgradeCount === 0 || updatesLoading}
                  title={
                    selected.length === 0
                      ? '请先选择插件'
                      : selectedUpgradeCount === 0
                        ? '所选插件均无需升级（已是最新版本或非 npm 来源）'
                        : '升级所选插件，无需升级的插件会自动跳过'
                  }
                  onClick={() => {
                    if (anyBusy || updatesLoading || selectedUpgradeCount === 0) return
                    setUpgradeDialog({ names: [...selected], report: null, error: null })
                  }}
                >
                  <Icon name="upload" />
                  批量升级
                </button>
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={anyBusy || selected.length === 0}
                  title={selected.length === 0 ? '请先选择插件' : '删除所选插件（需要确认）'}
                  onClick={() => {
                    if (anyBusy || selected.length === 0) return
                    setConfirmRemove([...selected])
                  }}
                >
                  <Icon name="x" />
                  批量删除
                </button>
              </div>
            </div>

            {filtered.length === 0 ? (
              <div className="plg-empty plg-empty-filter" role="status">
                <Icon name="folder" />
                <div className="plg-empty-title">没有符合筛选条件的插件</div>
                <div className="plg-empty-sub">可以调整搜索关键词或状态筛选，也可以清除全部条件查看所有插件。</div>
                <button type="button" className="linkbtn" onClick={clearFilters}>
                  清除筛选条件
                </button>
              </div>
            ) : (
              <div className="plg-list" role="list" aria-label="第三方插件">
                {filtered.map((p) => {
                  const open = isPanelOpen(panel, p.name)
                  const registry = isRegistryPlugin(p)
                  const checked = selected.includes(p.name)
                  const hasUpdate = registry && updates[p.name]?.updateAvailable === true
                  return (
                    <Fragment key={p.name}>
                      <div className={'plg-row' + (open ? ' open' : '')} role="listitem">
                        <input
                          type="checkbox"
                          className="plg-check"
                          checked={checked}
                          onChange={() => toggleSelectOne(p.name)}
                          disabled={anyBusy}
                          aria-label={'选择 ' + p.name}
                        />
                        <div className="plg-name">
                          <span className="plg-pkg" title={p.name}>{p.name}</span>
                          <span className="plg-meta">
                            <span className={'plg-source ' + p.source} title={sourceTitle(p.source)}>
                              {sourceLabel(p.source)}
                            </span>
                            <span className="plg-spec" title={'规格 ' + p.spec}>{p.spec || '—'}</span>
                            {!registry && (
                              <span className="plg-hint" title={NON_REGISTRY_HINT}>
                                {NON_REGISTRY_HINT}
                              </span>
                            )}
                          </span>
                        </div>
                        <div className="plg-ver" title={p.version ? '已安装版本 ' + p.version : '未读取到已安装版本'}>
                          <span className="k">已安装版本</span>
                          <span className={'v' + (p.version ? '' : ' unknown')}>{p.version ?? '未知'}</span>
                        </div>
                        <div className="plg-state">
                          <span className={'plg-status ' + (p.enabled ? 'on' : 'off')}>
                            {p.enabled ? '已启用' : '已关闭'}
                          </span>
                          <Switch
                            checked={p.enabled}
                            onChange={(next) => void handleToggle(p, next)}
                            label={p.name + ' 启用状态'}
                            disabled={anyBusy}
                            title={p.enabled ? '点击关闭 ' + p.name : '点击启用 ' + p.name}
                          />
                        </div>
                        <div className="plg-actions">
                          {registry && hasUpdate && (
                            <button
                              type="button"
                              className={'btn sm primary plg-upgrade-btn' + (open ? ' on' : '')}
                              aria-expanded={open}
                              aria-controls={'plugin-panel-' + p.name}
                              disabled={anyBusy}
                              onClick={() => openPanel(p)}
                              title={
                                updates[p.name]?.latest
                                  ? '升级到 ' + updates[p.name].latest
                                  : open
                                    ? '收起版本面板'
                                    : '查看可用版本并升级'
                              }
                            >
                              <Icon name="upload" />
                              升级
                            </button>
                          )}
                          {registry && (
                            <button
                              type="button"
                              className={'btn sm plg-version-btn' + (open && !hasUpdate ? ' on' : '')}
                              aria-expanded={open}
                              aria-controls={'plugin-panel-' + p.name}
                              disabled={anyBusy}
                              onClick={() => openPanel(p)}
                              title={open ? '收起版本面板' : '查看版本并切换'}
                            >
                              版本
                            </button>
                          )}
                        </div>
                      </div>
                      {open && panel && (
                        <div className="plg-panel-wrap">
                          <PluginVersionPanel
                            plugin={p}
                            panel={panel}
                            currentVersion={p.version ?? panel.data?.current ?? null}
                            disabled={busy !== null}
                            onSelect={selectVersion}
                            onToggleExpanded={toggleExpanded}
                            onRetry={retryPanelVersions}
                            onClose={closePanel}
                            onSubmit={() => void handleUpgradeSubmit()}
                          />
                        </div>
                      )}
                    </Fragment>
                  )
                })}
              </div>
            )}
          </>
        )}
      </section>

      {confirmRemove && (
        <div
          className="plg-modal-mask"
          role="presentation"
          onClick={(e) => {
            if (e.target === e.currentTarget && !anyBusy) setConfirmRemove(null)
          }}
        >
          <div
            className="plg-modal"
            role="dialog"
            aria-modal="true"
            aria-labelledby="plg-remove-title"
            aria-describedby="plg-remove-desc"
          >
            <div className="plg-modal-head">
              <Icon name="info-circle" />
              <h2 id="plg-remove-title">确认删除所选插件？</h2>
            </div>
            <p className="plg-modal-desc" id="plg-remove-desc">
              将调用 DSH 官方插件命令移除以下 {confirmRemove.length} 个插件：
            </p>
            <ul className="plg-remove-list" aria-label="待删除的插件">
              {confirmRemove.map((n) => (
                <li key={n}>{n}</li>
              ))}
            </ul>
            <p className="plg-modal-note">
              删除会移除依赖和本地安装文件，之后需要重新安装才能恢复。{modalRunningText}
            </p>
            <div className="plg-modal-actions">
              <button
                type="button"
                className="btn"
                onClick={() => setConfirmRemove(null)}
                disabled={anyBusy}
                autoFocus
              >
                取消
              </button>
              <button
                type="button"
                className="btn danger"
                onClick={() => void handleRemove(confirmRemove)}
                disabled={anyBusy}
              >
                <Icon name={busy?.kind === 'remove' ? 'refresh' : 'x'} className={busy?.kind === 'remove' ? 'ic spin' : 'ic'} />
                {busy?.kind === 'remove' ? '正在删除…' : '确认删除'}
              </button>
            </div>
          </div>
        </div>
      )}

      {upgradeDialog && (
        <BatchUpgradeDialog
          names={upgradeDialog.names}
          plugins={plugins}
          updates={updates}
          report={upgradeDialog.report}
          error={upgradeDialog.error}
          busy={anyBusy}
          busyLabel={busy?.label ?? null}
          onConfirm={() => void handleBatchUpgrade()}
          onClose={() => {
            if (anyBusy) return
            setUpgradeDialog(null)
          }}
        />
      )}
    </div>
  )
}

interface BatchUpgradeDialogProps {
  names: string[]
  plugins: PluginInfo[]
  updates: Record<string, PluginUpdateInfo>
  report: PluginBatchUpgradeResponse | null
  error: string | null
  busy: boolean
  busyLabel: string | null
  onConfirm: () => void
  onClose: () => void
}

interface UpgradeCandidate {
  name: string
  plugin: PluginInfo | null
  update: PluginUpdateInfo | undefined
  canUpgrade: boolean
  needsCheck: boolean
  skipReason: string | null
}

const BATCH_STATUS_LABELS: Record<string, string> = {
  upgraded: '已升级',
  skipped: '已跳过',
  failed: '失败',
}

function upgradeCandidates(
  names: string[],
  plugins: PluginInfo[],
  updates: Record<string, PluginUpdateInfo>,
): UpgradeCandidate[] {
  const byName = new Map(plugins.map((p) => [p.name, p]))
  return names.map((name) => {
    const plugin = byName.get(name) ?? null
    const update = updates[name]
    if (!plugin) {
      return { name, plugin: null, update, canUpgrade: false, needsCheck: false, skipReason: '不在当前插件列表中' }
    }
    if (!isRegistryPlugin(plugin)) {
      return { name, plugin, update, canUpgrade: false, needsCheck: false, skipReason: NON_REGISTRY_HINT }
    }
    if (!update) {
      return {
        name,
        plugin,
        update,
        canUpgrade: false,
        needsCheck: true,
        skipReason: '尚未获取更新信息，升级时会再次检查最新版本',
      }
    }
    if (update.error) {
      return { name, plugin, update, canUpgrade: false, needsCheck: true, skipReason: update.error }
    }
    if (update.updateAvailable !== true) {
      const reason = !plugin.version
        ? '未读取到当前版本，无法确认是否需要升级'
        : update.latest && plugin.version === update.latest
          ? '已是最新版本'
          : '无需升级'
      return { name, plugin, update, canUpgrade: false, needsCheck: false, skipReason: reason }
    }
    return { name, plugin, update, canUpgrade: true, needsCheck: false, skipReason: null }
  })
}

function BatchUpgradeDialog({
  names,
  plugins,
  updates,
  report,
  error,
  busy,
  busyLabel,
  onConfirm,
  onClose,
}: BatchUpgradeDialogProps) {
  const candidates = useMemo(
    () => upgradeCandidates(names, plugins, updates),
    [names, plugins, updates],
  )
  const pending = candidates.filter((c) => c.canUpgrade)
  const needsCheck = candidates.filter((c) => c.needsCheck)
  const skipped = candidates.filter((c) => !c.canUpgrade && !c.needsCheck)
  const actionable = pending.length + needsCheck.length
  const selectionParts = [
    pending.length > 0 ? pending.length + ' 个可升级' : null,
    needsCheck.length > 0 ? needsCheck.length + ' 个将再次检查最新版本' : null,
    skipped.length > 0 ? skipped.length + ' 个无需升级并将跳过' : null,
  ].filter(Boolean)

  if (report) {
    const results = Array.isArray(report.results) ? report.results : []
    const upgraded = results.filter((r) => r.status === 'upgraded').length
    const skippedCount = results.filter((r) => r.status === 'skipped').length
    const failed = results.filter((r) => r.status === 'failed').length
    return (
      <div
        className="plg-modal-mask"
        role="presentation"
        onClick={(e) => {
          if (e.target === e.currentTarget && !busy) onClose()
        }}
      >
        <div
          className="plg-modal plg-upgrade-modal"
          role="dialog"
          aria-modal="true"
          aria-labelledby="plg-upgrade-title"
        >
          <div className="plg-modal-head">
            <Icon name={failed > 0 ? 'info-circle' : 'check'} />
            <h2 id="plg-upgrade-title">批量升级结果</h2>
          </div>
          <div className="plg-upgrade-summary" aria-label="批量升级结果统计">
            <span className="stat upgraded">已升级<b>{upgraded}</b></span>
            <span className="stat skipped">已跳过<b>{skippedCount}</b></span>
            <span className="stat failed">失败<b>{failed}</b></span>
          </div>
          {results.length > 0 ? (
            <ul className="plg-upgrade-list" aria-label="批量升级明细">
              {results.map((r) => (
                <li key={r.name} className="plg-upgrade-item">
                  <span className="plg-upgrade-name">{r.name}</span>
                  <span className="plg-upgrade-detail">
                    {r.status === 'upgraded'
                      ? (r.from ?? '未知版本') + ' → ' + (r.version ?? '未知版本')
                      : (r.message ?? '未提供说明')}
                    {r.status !== 'upgraded' && r.message && r.from && r.version
                      ? '（' + r.from + ' → ' + r.version + '）'
                      : ''}
                  </span>
                  <span className={'plg-upgrade-state ' + r.status}>
                    {BATCH_STATUS_LABELS[r.status] ?? r.status}
                  </span>
                </li>
              ))}
            </ul>
          ) : (
            <p className="plg-modal-note">服务未返回逐项升级结果。</p>
          )}
          {report.warning && (
            <div className="v-error" role="alert">
              <Icon name="info-circle" />
              <div className="v-error-body">
                <span>{report.warning}</span>
              </div>
            </div>
          )}
          {report.restarted && <p className="plg-modal-note">DSH 已自动重启，服务恢复运行。</p>}
          <div className="plg-modal-actions">
            <button
              type="button"
              className="btn primary"
              onClick={onClose}
              disabled={busy}
              autoFocus={!busy}
            >
              <Icon name={busy ? 'refresh' : 'check'} className={busy ? 'ic spin' : 'ic'} />
              {busy ? '正在刷新…' : '完成'}
            </button>
          </div>
        </div>
      </div>
    )
  }

  return (
    <div
      className="plg-modal-mask"
      role="presentation"
      onClick={(e) => {
        if (e.target === e.currentTarget && !busy) onClose()
      }}
    >
      <div
        className="plg-modal plg-upgrade-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="plg-upgrade-title"
        aria-describedby="plg-upgrade-desc"
      >
        <div className="plg-modal-head">
          <Icon name="upload" />
          <h2 id="plg-upgrade-title">确认批量升级</h2>
        </div>
        <p className="plg-modal-desc" id="plg-upgrade-desc">
          已选择 {names.length} 个插件
          {selectionParts.length > 0 ? '，其中 ' + selectionParts.join('，') + '。' : '。'}
        </p>
        {actionable === 0 ? (
          <p className="plg-modal-note">所选插件中暂无可升级项。关闭本窗口后，请重新选择需要升级的插件。</p>
        ) : (
          <>
            {pending.length > 0 && (
              <section className="plg-upgrade-section" aria-label="将升级的插件">
                <div className="plg-upgrade-section-title">将升级</div>
                <ul className="plg-upgrade-list">
                  {pending.map((c) => (
                    <li key={c.name} className="plg-upgrade-item">
                      <span className="plg-upgrade-name">{c.name}</span>
                      <span className="plg-upgrade-detail">
                        {(c.update?.current ?? c.plugin?.version ?? '未知版本') + ' → ' + (c.update?.latest ?? '最新版本')}
                      </span>
                      <span className="plg-upgrade-state pending">待升级</span>
                    </li>
                  ))}
                </ul>
              </section>
            )}
            {needsCheck.length > 0 && (
              <section className="plg-upgrade-section" aria-label="将再次检查更新的插件">
                <div className="plg-upgrade-section-title">将再次检查更新</div>
                <ul className="plg-upgrade-list">
                  {needsCheck.map((c) => (
                    <li key={c.name} className="plg-upgrade-item">
                      <span className="plg-upgrade-name">{c.name}</span>
                      <span className="plg-upgrade-detail">{c.skipReason ?? '尚未确认是否有新版本'}</span>
                      <span className="plg-upgrade-state pending">待检查</span>
                    </li>
                  ))}
                </ul>
              </section>
            )}
            {skipped.length > 0 && (
              <section className="plg-upgrade-section" aria-label="将跳过的插件">
                <div className="plg-upgrade-section-title">无需升级，将跳过</div>
                <ul className="plg-upgrade-list">
                  {skipped.map((c) => (
                    <li key={c.name} className="plg-upgrade-item">
                      <span className="plg-upgrade-name">{c.name}</span>
                      <span className="plg-upgrade-detail">{c.skipReason ?? '无需升级'}</span>
                      <span className="plg-upgrade-state skipped">跳过</span>
                    </li>
                  ))}
                </ul>
              </section>
            )}
          </>
        )}
        {error && (
          <div className="v-error" role="alert">
            <Icon name="info-circle" />
            <div className="v-error-body">
              <span>{error}</span>
            </div>
          </div>
        )}
        <p className="plg-modal-note">
          升级会先停止正在运行的 DSH，按顺序升级后自动重启并保留插件启停状态；无需升级的插件不会改动。
        </p>
        <div className="plg-modal-actions">
          <button type="button" className="btn" onClick={onClose} disabled={busy} autoFocus>
            取消
          </button>
          <button
            type="button"
            className="btn primary"
            onClick={onConfirm}
            disabled={busy || actionable === 0}
          >
            <Icon name={busy ? 'refresh' : 'upload'} className={busy ? 'ic spin' : 'ic'} />
            {busy
              ? busyLabel ?? '正在升级…'
              : pending.length > 0
                ? '确认升级（' + actionable + '）'
                : '继续检查更新（' + needsCheck.length + '）'}
          </button>
        </div>
      </div>
    </div>
  )
}

interface PluginVersionPanelProps {
  plugin: PluginInfo
  panel: VersionPanelState
  currentVersion: string | null
  disabled: boolean
  onSelect: (version: string) => void
  onToggleExpanded: () => void
  onRetry: () => void
  onClose: () => void
  onSubmit: () => void
}

function PluginVersionPanel({
  plugin,
  panel,
  currentVersion,
  disabled,
  onSelect,
  onToggleExpanded,
  onRetry,
  onClose,
  onSubmit,
}: PluginVersionPanelProps) {
  const data = panel.data
  const versions = data?.versions ?? []
  const latest = data?.latest ?? null
  const target = panel.selected
  const submitting = panel.submitting
  const visible = previewVersions(versions, panel.expanded)
  const isCurrent = target !== null && target === currentVersion
  const isDowngrade =
    target !== null && currentVersion !== null && compareVersions(target, currentVersion) < 0
  const locked = disabled || submitting
  const submitLabel = submitting
    ? '提交中…'
    : target
      ? isDowngrade
        ? '切换到 ' + target
        : '升级到 ' + target
      : '升级'
  const submitDisabled = submitting || disabled || !target || isCurrent || !data || !!panel.error
  const currentText = currentVersion ?? '未知'

  return (
    <div
      className="plg-panel"
      id={'plugin-panel-' + plugin.name}
      role="region"
      aria-label={plugin.name + ' 版本管理'}
    >
      <div className="plg-panel-head">
        <div className="plg-panel-title">
          <Icon name="upload" />
          <b>版本管理 · {plugin.name}</b>
          <span className="plg-panel-tag cur">当前 {currentText}</span>
          {latest && <span className="plg-panel-tag latest">最新 {latest}</span>}
        </div>
        <button
          type="button"
          className="btn sm ghost icon-only plg-panel-close"
          onClick={onClose}
          disabled={submitting}
          aria-label="收起版本面板"
          title="收起版本面板"
        >
          <Icon name="x" />
        </button>
      </div>

      {panel.loading ? (
        <div className="vlist-skel" aria-busy="true" aria-label="插件版本列表加载中">
          {[0, 1, 2, 3, 4].map((i) => (
            <div key={i} className="skeleton skel-row" />
          ))}
        </div>
      ) : panel.error ? (
        <div className="v-error" role="alert">
          <Icon name="info-circle" />
          <div className="v-error-body">
            <span>{panel.error}</span>
            <button type="button" className="btn" onClick={onRetry} disabled={locked}>
              <Icon name="refresh" className={panel.loading ? 'ic spin' : 'ic'} />
              重试获取版本
            </button>
          </div>
        </div>
      ) : versions.length === 0 ? (
        <div className="v-empty">该插件暂无可选版本，无法切换版本</div>
      ) : (
        <>
          <div className="selinfo plg-panel-selinfo">
            当前版本 <b>{currentText}</b> · 目标版本 <b>{target ?? '—'}</b>
            {isCurrent ? '（已是当前版本）' : ' · 可升级或降级到任意已发布版本'}
          </div>
          <div className="plg-vlist" role="radiogroup" aria-label={plugin.name + ' 可用版本'}>
            {visible.map((v) => {
              const sel = target === v
              return (
                <button
                  key={v}
                  type="button"
                  role="radio"
                  aria-checked={sel}
                  className={'vrow' + (sel ? ' sel' : '')}
                  disabled={locked}
                  onClick={() => onSelect(v)}
                >
                  <span className="radio" aria-hidden="true" />
                  <span className="num">{v}</span>
                  <span className="tags">
                    {v === latest && <span className="tagx latest">LATEST</span>}
                    {isPrerelease(v) && <span className="tagx alpha">预发布</span>}
                    {v === currentVersion && <span className="tagx cur">当前</span>}
                  </span>
                </button>
              )
            })}
          </div>
          {versions.length > VERSION_PREVIEW_LIMIT && (
            <div className="v-more plg-more">
              <button
                type="button"
                className="v-more-btn"
                aria-expanded={panel.expanded}
                onClick={onToggleExpanded}
                disabled={submitting}
              >
                <Icon name={panel.expanded ? 'chevron-up' : 'chevron-down'} />
                {panel.expanded ? '收起' : '展开更多（共 ' + versions.length + ' 个版本）'}
              </button>
            </div>
          )}
        </>
      )}

      {panel.submitError && (
        <div className="v-error" role="alert">
          <Icon name="info-circle" />
          <div className="v-error-body">
            <span>{panel.submitError}</span>
          </div>
        </div>
      )}

      {!panel.loading && !panel.error && data && (
        <div className="plg-panel-foot">
          <div className="selinfo">
            {isCurrent ? (
              <>
                已是当前版本 <b>{target}</b>，无需切换；可选择其他版本进行升级或降级
              </>
            ) : target ? (
              <>
                将 {isDowngrade ? '降级' : '切换'}到 <b>{target}</b>；操作会调用 DSH 插件命令，运行中的服务将自动重启
              </>
            ) : (
              <>请选择一个目标版本</>
            )}
          </div>
          <button type="button" className="btn primary sm" disabled={submitDisabled} onClick={onSubmit}>
            <Icon name={submitting ? 'refresh' : 'download'} className={submitting ? 'ic spin' : 'ic'} />
            {submitLabel}
          </button>
        </div>
      )}
    </div>
  )
}
