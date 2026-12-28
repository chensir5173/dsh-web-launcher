import { useEffect, useMemo, useRef, useState, type ChangeEvent, type KeyboardEvent } from 'react'
import { useLauncher } from '../state/LauncherContext'
import { getLocalIps } from '../lib/api'
import type { CloseWindowAction, Config, LocalIp, LocalIpsResponse, WindowMode } from '../lib/types'
import { DEFAULT_CONFIG } from '../lib/defaults'
import { WINDOW_MODE_LABELS } from '../lib/format'
import { buildPreviewCommand, quoteArg } from '../lib/commandPreview'
import { copyText, errorMessage } from '../lib/utils'
import { Icon } from '../components/Icon'
import { Switch } from '../components/Switch'
import {
  autoCheckLauncherUpdatesDefault,
  autoCheckLauncherUpdatesPatch,
} from '../lib/launcherUpdateForm'

interface SettingsForm {
  profile: string
  dshPath: string
  host: string
  port: string
  publicUrl: string
  trustedHosts: string[]
  tlsCert: string
  tlsKey: string
  extraArgs: string
  autoStart: boolean
  openWindowOnLaunch: boolean
  noOpen: boolean
  windowMode: WindowMode
  closeWindowAction: CloseWindowAction
  keepDshOnExit: boolean
  autoCheckLauncherUpdates: boolean
  logBufferSize: string
}

interface FormErrors {
  profile?: string
  port?: string
  publicUrl?: string
  tls?: string
  logBufferSize?: string
}

function toForm(cfg: Config): SettingsForm {
  return {
    profile: cfg.profile,
    dshPath: cfg.dshPath ?? '',
    host: cfg.host ?? '',
    port: cfg.port === null || cfg.port === undefined ? '' : String(cfg.port),
    publicUrl: cfg.publicUrl ?? '',
    trustedHosts: [...(cfg.trustedHosts ?? [])],
    tlsCert: cfg.tlsCert ?? '',
    tlsKey: cfg.tlsKey ?? '',
    extraArgs: (cfg.extraArgs ?? []).join(' '),
    autoStart: cfg.autoStart,
    openWindowOnLaunch: cfg.openWindowOnLaunch,
    noOpen: cfg.noOpen,
    windowMode: cfg.windowMode === 'browser' ? 'browser' : 'app',
    closeWindowAction:
      cfg.closeWindowAction === 'minimize' || cfg.closeWindowAction === 'quit'
        ? cfg.closeWindowAction
        : 'ask',
    keepDshOnExit: cfg.keepDshOnExit === true,
    autoCheckLauncherUpdates: cfg.autoCheckLauncherUpdates !== false,
    logBufferSize: String(cfg.logBufferSize),
  }
}

const CLOSE_WINDOW_ACTION_OPTIONS: { value: CloseWindowAction; label: string }[] = [
  { value: 'ask', label: '每次询问' },
  { value: 'minimize', label: '最小化到托盘' },
  { value: 'quit', label: '直接退出' },
]

const CLOSE_WINDOW_ACTION_HINTS: Record<CloseWindowAction, string> = {
  ask: '弹框选择最小化或退出，可勾选「不再询问」',
  minimize: '关闭主窗口时隐藏到托盘，启动器与 dsh 继续在后台运行',
  quit: '关闭主窗口时直接退出启动器；有进行中的操作会先确认',
}

function splitArgs(raw: string): string[] {
  const trimmed = raw.trim()
  if (trimmed === '') return []
  return trimmed.split(/\s+/).filter((s) => s !== '')
}

function cleanTags(list: string[]): string[] {
  const out: string[] = []
  for (const raw of list) {
    const t = raw.trim()
    if (t !== '' && !out.includes(t)) out.push(t)
  }
  return out
}

function validateForm(form: SettingsForm): FormErrors {
  const errors: FormErrors = {}
  if (form.profile.trim() === '') errors.profile = 'profile 不能为空'
  const portRaw = form.port.trim()
  if (portRaw !== '') {
    if (!/^\d+$/.test(portRaw) || Number(portRaw) > 65535) {
      errors.port = 'port 必须在 0 到 65535 之间'
    }
  }
  const url = form.publicUrl.trim()
  if (url !== '' && !/^https?:\/\//i.test(url)) {
    errors.publicUrl = 'publicUrl 必须以 http:// 或 https:// 开头'
  }
  const cert = form.tlsCert.trim()
  const key = form.tlsKey.trim()
  if ((cert === '') !== (key === '')) {
    errors.tls = 'tlsCert 与 tlsKey 必须成对配置：证书链和私钥要么都填写，要么都留空'
  }
  const bufRaw = form.logBufferSize.trim()
  if (!/^\d+$/.test(bufRaw) || Number(bufRaw) < 1 || Number(bufRaw) > 1000000) {
    errors.logBufferSize = 'logBufferSize 必须在 1 到 1000000 之间'
  }
  return errors
}

function toConfig(form: SettingsForm): Config {
  const portRaw = form.port.trim()
  const bufRaw = form.logBufferSize.trim()
  return {
    profile: form.profile.trim(),
    dshPath: form.dshPath.trim() === '' ? null : form.dshPath.trim(),
    host: form.host.trim() === '' ? null : form.host.trim(),
    port: portRaw === '' ? null : Number(portRaw),
    noOpen: form.noOpen,
    publicUrl: form.publicUrl.trim() === '' ? null : form.publicUrl.trim(),
    trustedHosts: cleanTags(form.trustedHosts),
    tlsCert: form.tlsCert.trim() === '' ? null : form.tlsCert.trim(),
    tlsKey: form.tlsKey.trim() === '' ? null : form.tlsKey.trim(),
    extraArgs: splitArgs(form.extraArgs),
    autoStart: form.autoStart,
    openWindowOnLaunch: form.openWindowOnLaunch,
    windowMode: form.windowMode,
    closeWindowAction: form.closeWindowAction,
    keepDshOnExit: form.keepDshOnExit,
    autoCheckLauncherUpdates: form.autoCheckLauncherUpdates,
    logBufferSize: Number(bufRaw),
  }
}

const MANUAL_HOST_VALUE = '__manual__'

function hostOptionLabel(ip: LocalIp): string {
  const iface =
    ip.interface && ip.interface.trim() !== '' ? ip.interface.trim() : ip.family === 'ipv6' ? 'IPv6' : 'IPv4'
  return ip.address + ' · ' + iface + (ip.recommended ? '（推荐）' : '')
}

export function SettingsPage() {
  const { status, config, saveConfig, pushToast } = useLauncher()
  const saved: Config = config ?? status?.config ?? DEFAULT_CONFIG
  const [draft, setDraft] = useState<SettingsForm | null>(null)
  const [tagDraft, setTagDraft] = useState('')
  const [saving, setSaving] = useState(false)
  const [saveError, setSaveError] = useState<string | null>(null)
  const tagInputRef = useRef<HTMLInputElement | null>(null)
  const [localIps, setLocalIps] = useState<LocalIpsResponse | null>(null)
  const [localIpsLoading, setLocalIpsLoading] = useState(true)
  const [localIpsError, setLocalIpsError] = useState<string | null>(null)
  const [hostManual, setHostManual] = useState(false)

  const form = draft ?? toForm(saved)
  const errors = validateForm(form)

  const preview = useMemo(() => {
    const portRaw = form.port.trim()
    const portNum = /^\d+$/.test(portRaw) && Number(portRaw) <= 65535 ? Number(portRaw) : null
    return buildPreviewCommand({
      profile: form.profile.trim(),
      dshPath: form.dshPath.trim(),
      host: form.host.trim(),
      port: portNum,
      publicUrl: form.publicUrl.trim(),
      trustedHosts: cleanTags(form.trustedHosts),
      tlsCert: form.tlsCert.trim(),
      tlsKey: form.tlsKey.trim(),
      noOpen: form.noOpen,
      extraArgs: splitArgs(form.extraArgs),
    })
  }, [form])

  const patch = (p: Partial<SettingsForm>) => {
    setSaveError(null)
    setDraft((prev) => ({ ...(prev ?? toForm(saved)), ...p }))
  }

  useEffect(() => {
    let cancelled = false
    setLocalIpsLoading(true)
    getLocalIps()
      .then((res) => {
        if (cancelled) return
        setLocalIps(res)
        const msg = (res.error ?? '').trim()
        setLocalIpsError(msg !== '' ? msg : null)
      })
      .catch((err) => {
        if (cancelled) return
        setLocalIps(null)
        setLocalIpsError(errorMessage(err, '无法获取本机 IP'))
      })
      .finally(() => {
        if (!cancelled) setLocalIpsLoading(false)
      })
    return () => {
      cancelled = true
    }
  }, [])

  const detectedIps = localIps?.ips ?? []
  const hostValue = form.host.trim()
  const hostInList = detectedIps.some((ip) => ip.address === hostValue)
  const loadingInitial = localIpsLoading && localIps === null
  const pendingHost = loadingInitial && hostValue !== '' && !hostInList
  const isManualHost = hostManual || (!loadingInitial && hostValue !== '' && !hostInList)
  const hostSelectValue = isManualHost ? MANUAL_HOST_VALUE : hostValue
  const hostHint = loadingInitial
    ? '正在自动获取当前系统 IP 地址…'
    : localIpsError !== null
      ? '未能自动获取本机 IP（' + localIpsError + '），请选择「手动输入…」手动填写，或留空使用 dsh 默认值'
      : detectedIps.length > 0
        ? '已自动获取当前系统 IP（共 ' + detectedIps.length + ' 个地址）；候选仅作可选地址（标注推荐），不会自动填入或覆盖，始终按上次保存的选择显示；可按网卡切换，特殊情况选择「手动输入…」或留空'
        : '未检测到可用的本机 IP 地址；可选择「手动输入…」手动填写，或留空使用 dsh 默认值'

  const handleHostSelect = (value: string) => {
    setSaveError(null)
    if (value === MANUAL_HOST_VALUE) {
      setHostManual(true)
      return
    }
    setHostManual(false)
    patch({ host: value })
  }

  const addTags = (raw: string) => {
    const parts = raw
      .split(/[,\s]+/)
      .map((s) => s.trim())
      .filter((s) => s !== '')
    if (parts.length === 0) {
      setTagDraft('')
      return
    }
    const next = [...form.trustedHosts]
    for (const p of parts) {
      if (!next.includes(p)) next.push(p)
    }
    patch({ trustedHosts: next })
    setTagDraft('')
  }

  const removeTag = (index: number) => {
    patch({ trustedHosts: form.trustedHosts.filter((_, i) => i !== index) })
  }

  const handleTagChange = (e: ChangeEvent<HTMLInputElement>) => {
    const value = e.target.value
    if (/[,\s]/.test(value)) {
      addTags(value)
    } else {
      setTagDraft(value)
    }
  }

  const handleTagKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.nativeEvent.isComposing) return
    if (e.key === 'Enter') {
      e.preventDefault()
      if (tagDraft.trim() !== '') addTags(tagDraft)
      return
    }
    if (e.key === ',' || e.key === ' ') {
      if (tagDraft.trim() !== '') {
        e.preventDefault()
        addTags(tagDraft)
      } else if (e.key === ',') {
        e.preventDefault()
      }
      return
    }
    if (e.key === 'Backspace' && tagDraft === '' && form.trustedHosts.length > 0) {
      e.preventDefault()
      removeTag(form.trustedHosts.length - 1)
    }
  }

  const handleTagBlur = () => {
    if (tagDraft.trim() !== '') addTags(tagDraft)
  }

  const handleReset = () => {
    setHostManual(false)
    setDraft({ ...toForm(DEFAULT_CONFIG), ...autoCheckLauncherUpdatesPatch(autoCheckLauncherUpdatesDefault()) })
    setTagDraft('')
    setSaveError(null)
    pushToast('info', '已恢复默认配置，点击「保存设置」后生效')
  }

  const handleSave = async () => {
    if (saving) return
    let f = form
    if (tagDraft.trim() !== '') {
      const merged = cleanTags([...f.trustedHosts, ...tagDraft.split(/[,\s]+/)])
      f = { ...f, trustedHosts: merged }
      setDraft(f)
      setTagDraft('')
    }
    if (Object.keys(validateForm(f)).length > 0) {
      setSaveError('请先修正表单中的校验错误，再保存设置')
      return
    }
    setSaving(true)
    setSaveError(null)
    try {
      await saveConfig(toConfig(f))
      setDraft(null)
      const runningNow = status?.state === 'running' || status?.state === 'starting'
      pushToast('success', runningNow ? '已保存，重启 dsh 后生效' : '已保存')
    } catch (err) {
      const msg = errorMessage(err, '保存设置失败')
      setSaveError(msg)
      pushToast('error', '保存设置失败：' + msg)
    } finally {
      setSaving(false)
    }
  }

  const handleCopyCommand = async () => {
    const ok = await copyText(preview.commandLine)
    pushToast(ok ? 'success' : 'error', ok ? '已复制命令' : '复制失败，请手动选择命令复制')
  }

  return (
    <div className="page">
      <div className="head">
        <div>
          <h1>启动设置</h1>
          <div className="sub">这些参数会在启动或重启 dsh 时透传到命令行；已运行的服务需重启后生效</div>
        </div>
        <div className="head-actions">
          <button type="button" className="btn" onClick={handleReset} disabled={saving}>
            恢复默认
          </button>
          <button type="button" className="btn primary" onClick={handleSave} disabled={saving}>
            {saving && <Icon name="refresh" className="ic spin" />}
            {saving ? '保存中…' : '保存设置'}
          </button>
        </div>
      </div>

      <div className="settings-grid">
        <form
          className="card form-card"
          aria-label="启动设置表单"
          onSubmit={(e) => {
            e.preventDefault()
            void handleSave()
          }}
        >
          <div className="sec-title">
            <Icon name="server" />
            服务与入口
          </div>
          <div className="grid2">
            <div className="field">
              <label htmlFor="s-profile">dsh 配置文件（profile）</label>
              <input
                id="s-profile"
                className={'input mono' + (errors.profile ? ' invalid' : '')}
                value={form.profile}
                onChange={(e) => patch({ profile: e.target.value })}
                placeholder="web"
                autoComplete="off"
                spellCheck={false}
                aria-invalid={errors.profile ? true : undefined}
              />
              {errors.profile && (
                <span className="field-error" role="alert">
                  {errors.profile}
                </span>
              )}
            </div>

            <div className="field">
              <label htmlFor="s-dshpath">dsh 可执行文件</label>
              <input
                id="s-dshpath"
                className="input mono"
                value={form.dshPath}
                onChange={(e) => patch({ dshPath: e.target.value })}
                placeholder="自动检测（PATH / npm 全局目录）"
                autoComplete="off"
                spellCheck={false}
              />
            </div>

            <div className="field">
              <label htmlFor={isManualHost ? 's-host' : 's-host-select'}>--host 绑定地址</label>
              <select
                id="s-host-select"
                className="select mono"
                value={hostSelectValue}
                onChange={(e) => handleHostSelect(e.target.value)}
                aria-label={isManualHost ? '--host 地址候选' : undefined}
              >
                {loadingInitial && hostValue === '' && (
                  <option value="" disabled>
                    正在获取本机 IP…
                  </option>
                )}
                {pendingHost && <option value={hostValue}>{hostValue}（当前配置）</option>}
                {(!loadingInitial || hostValue !== '') && <option value="">留空（使用 dsh 默认值）</option>}
                {detectedIps.map((ip) => (
                  <option key={ip.address} value={ip.address}>
                    {hostOptionLabel(ip)}
                  </option>
                ))}
                <option value={MANUAL_HOST_VALUE}>手动输入…</option>
              </select>
              {isManualHost && (
                <input
                  id="s-host"
                  className="input mono"
                  value={form.host}
                  onChange={(e) => patch({ host: e.target.value })}
                  placeholder="例如 192.168.1.10、0.0.0.0 或主机名"
                  autoComplete="off"
                  spellCheck={false}
                />
              )}
              <span className="hint">{hostHint}</span>
            </div>

            <div className="field">
              <label htmlFor="s-port">--port 监听端口</label>
              <input
                id="s-port"
                className={'input mono' + (errors.port ? ' invalid' : '')}
                value={form.port}
                onChange={(e) => patch({ port: e.target.value })}
                placeholder="留空使用 dsh 默认值"
                inputMode="numeric"
                autoComplete="off"
                aria-invalid={errors.port ? true : undefined}
              />
              {errors.port ? (
                <span className="field-error" role="alert">
                  {errors.port}
                </span>
              ) : (
                <span className="hint">0 表示由系统分配随机端口</span>
              )}
            </div>

            <div className="field span2">
              <label htmlFor="s-publicurl">--public-url 对外发布地址</label>
              <input
                id="s-publicurl"
                className={'input mono' + (errors.publicUrl ? ' invalid' : '')}
                value={form.publicUrl}
                onChange={(e) => patch({ publicUrl: e.target.value })}
                placeholder="留空使用监听地址，例如 https://dsh.example.com"
                autoComplete="off"
                spellCheck={false}
                aria-invalid={errors.publicUrl ? true : undefined}
              />
              {errors.publicUrl ? (
                <span className="field-error" role="alert">
                  {errors.publicUrl}
                </span>
              ) : (
                <span className="hint">反向代理场景下浏览器实际访问的根地址；留空则使用监听地址</span>
              )}
            </div>
          </div>

          <div className="divider"></div>

          <div className="sec-title">
            <Icon name="lock" />
            访问与安全
          </div>
          <div className="grid2">
            <div className="field span2">
              <label htmlFor="s-trustedhost">--trusted-host 受信任主机</label>
              <div
                className="taginput"
                onClick={(e) => {
                  if (e.target === e.currentTarget) tagInputRef.current?.focus()
                }}
              >
                {form.trustedHosts.map((tag, idx) => (
                  <span className="tag" key={tag + '-' + String(idx)}>
                    {tag}
                    <button
                      type="button"
                      className="x"
                      aria-label={'移除 ' + tag}
                      title={'移除 ' + tag}
                      onClick={() => removeTag(idx)}
                    >
                      <Icon name="x" />
                    </button>
                  </span>
                ))}
                <input
                  id="s-trustedhost"
                  ref={tagInputRef}
                  value={tagDraft}
                  onChange={handleTagChange}
                  onKeyDown={handleTagKeyDown}
                  onBlur={handleTagBlur}
                  placeholder="添加 host 或 host:port，回车确认"
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <span className="hint">每个条目生成一个 --trusted-host 参数，可重复添加</span>
            </div>

            <div className="field">
              <label htmlFor="s-tlscert">--tls-cert 证书链文件</label>
              <input
                id="s-tlscert"
                className={'input mono' + (errors.tls ? ' invalid' : '')}
                value={form.tlsCert}
                onChange={(e) => patch({ tlsCert: e.target.value })}
                placeholder="PEM 证书路径（可选）"
                autoComplete="off"
                spellCheck={false}
                aria-invalid={errors.tls ? true : undefined}
              />
            </div>

            <div className="field">
              <label htmlFor="s-tlskey">--tls-key 私钥文件</label>
              <input
                id="s-tlskey"
                className={'input mono' + (errors.tls ? ' invalid' : '')}
                value={form.tlsKey}
                onChange={(e) => patch({ tlsKey: e.target.value })}
                placeholder="未加密 PEM 私钥（需与证书成对）"
                autoComplete="off"
                spellCheck={false}
                aria-invalid={errors.tls ? true : undefined}
              />
              {errors.tls && (
                <span className="field-error" role="alert">
                  {errors.tls}
                </span>
              )}
            </div>
          </div>

          <div className="divider"></div>

          <div className="sec-title">
            <Icon name="power" />
            窗口与退出
          </div>
          <div className="pref-list">
            <div className="pref-row">
              <div className="pref-text">
                <b>关闭主窗口时</b>
                <span>{CLOSE_WINDOW_ACTION_HINTS[form.closeWindowAction]}</span>
              </div>
              <div className="segmented" role="group" aria-label="关闭主窗口时的行为">
                {CLOSE_WINDOW_ACTION_OPTIONS.map((option) => (
                  <button
                    key={option.value}
                    type="button"
                    className={form.closeWindowAction === option.value ? 'on' : undefined}
                    aria-pressed={form.closeWindowAction === option.value}
                    onClick={() => patch({ closeWindowAction: option.value })}
                  >
                    {option.label}
                  </button>
                ))}
              </div>
            </div>
            <div className="pref-row">
              <div className="pref-text">
                <b>退出启动器时保留 dsh</b>
                <span>
                  关闭则随启动器一起停止；开启后正在运行的 dsh 会在启动器退出后继续在后台运行，下次启动自动接管
                </span>
              </div>
              <Switch
                checked={form.keepDshOnExit}
                onChange={(next) => patch({ keepDshOnExit: next })}
                label="退出启动器时保留 dsh"
              />
            </div>
          </div>

          <div className="divider"></div>

          <div className="sec-title">
            <Icon name="refresh" />
            启动器更新
          </div>
          <div className="pref-list">
            <div className="pref-row">
              <div className="pref-text">
                <b>自动检查启动器更新</b>
                <span>
                  启动后及每 24 小时从 GitHub Releases 检查一次最新正式版；关闭后仍可手动「检查更新」。保存后生效，不影响 DSH 升级设置
                </span>
              </div>
              <Switch
                checked={form.autoCheckLauncherUpdates}
                onChange={(next) => patch(autoCheckLauncherUpdatesPatch(next))}
                label="自动检查启动器更新"
              />
            </div>
          </div>

          {saveError && (
            <div className="form-error" role="alert">
              <Icon name="info-circle" />
              <span>{saveError}</span>
            </div>
          )}
        </form>

        <div className="side-col">
          <section className="card" aria-label="最终命令预览">
            <div className="card-head">
              <span className="card-title">最终命令预览</span>
              <span className="badge neutral">实时</span>
            </div>
            <div className="preview-code" aria-label="最终命令预览">
              <b>{preview.program}</b>
              {preview.args.map((arg) => ' ' + quoteArg(arg)).join('')}
            </div>
            <div className="preview-foot">
              <div className="note">
                <Icon name="info-circle" />
                <span>保存后在重启 dsh 时生效</span>
              </div>
              <button type="button" className="linkbtn" onClick={handleCopyCommand}>
                复制命令
              </button>
            </div>
          </section>

          <section className="card side-card" aria-label="启动行为">
            <div className="card-head">
              <span className="card-title">启动行为</span>
            </div>

            <div className="field">
              <span className="label" id="s-windowmode-label">
                打开 Web UI 的方式
              </span>
              <div className="segmented" role="group" aria-labelledby="s-windowmode-label">
                <button
                  type="button"
                  className={form.windowMode === 'app' ? 'on' : undefined}
                  aria-pressed={form.windowMode === 'app'}
                  onClick={() => patch({ windowMode: 'app' })}
                >
                  {WINDOW_MODE_LABELS.app}
                </button>
                <button
                  type="button"
                  className={form.windowMode === 'browser' ? 'on' : undefined}
                  aria-pressed={form.windowMode === 'browser'}
                  onClick={() => patch({ windowMode: 'browser' })}
                >
                  {WINDOW_MODE_LABELS.browser}
                </button>
              </div>
              <span className="hint">在桌面内嵌窗口中打开，不经过浏览器；选择默认浏览器则用系统浏览器打开</span>
            </div>

            <div>
              <div className="inline-row">
                <label htmlFor="s-logbuf">日志缓冲行数</label>
                <input
                  id="s-logbuf"
                  className={'input mono' + (errors.logBufferSize ? ' invalid' : '')}
                  value={form.logBufferSize}
                  onChange={(e) => patch({ logBufferSize: e.target.value })}
                  inputMode="numeric"
                  autoComplete="off"
                  aria-invalid={errors.logBufferSize ? true : undefined}
                />
              </div>
              {errors.logBufferSize && (
                <div className="field-error" role="alert">
                  {errors.logBufferSize}
                </div>
              )}
            </div>

            <div className="field">
              <label htmlFor="s-extraargs">透传附加参数（extraArgs）</label>
              <textarea
                id="s-extraargs"
                className="textarea"
                rows={2}
                value={form.extraArgs}
                onChange={(e) => patch({ extraArgs: e.target.value })}
                placeholder="例如 --verbose"
                spellCheck={false}
              />
              <span className="hint">按空格拆分成参数，追加到 dsh 命令末尾</span>
            </div>

            <div className="option-row">
              <div className="txt">
                <b>自动启动 dsh</b>
                <span>打开启动器即托管 Web 服务</span>
              </div>
              <Switch
                checked={form.autoStart}
                onChange={(next) => patch({ autoStart: next })}
                label="自动启动 dsh"
              />
            </div>
            <div className="option-row">
              <div className="txt">
                <b>启动时打开启动器窗口</b>
                <span>关闭全部窗口后启动器退出，服务停止</span>
              </div>
              <Switch
                checked={form.openWindowOnLaunch}
                onChange={(next) => patch({ openWindowOnLaunch: next })}
                label="启动时打开启动器窗口"
              />
            </div>
            <div className="option-row">
              <div className="txt">
                <b>向 dsh 传 --no-open</b>
                <span>避免 dsh 自行弹出默认浏览器</span>
              </div>
              <Switch
                checked={form.noOpen}
                onChange={(next) => patch({ noOpen: next })}
                label="向 dsh 传 --no-open"
              />
            </div>
          </section>
        </div>
      </div>
    </div>
  )
}
