/**
 * 插件导出/导入（跨主机迁移）纯函数：
 * - 校验并解析导出的 JSON 文档；
 * - 计算暂存清单的逐项动作、汇总与 install-batch 请求体；
 * - 持久化字段的序列化/恢复与结果文案格式化。
 * 本模块不访问网络与浏览器存储，便于单测直接导入（Node 24 类型擦除）。
 */
import type {
  PluginExportDocument,
  PluginExportItem,
  PluginInfo,
  PluginInstallBatchRequest,
  PluginInstallItem,
  PluginInstallResult,
  PluginInstallStatus,
  PluginRegistryVersionsResponse,
  PluginSource,
} from './types'
import { compareVersions, sortVersionsDesc } from './versions.ts'

/** 导出文档格式标识（与后端 GET /api/plugins/export 契约一致） */
export const PLUGIN_EXPORT_FORMAT = 'dsh-web-launcher.plugins'
/** 当前前端支持的导出文档版本 */
export const PLUGIN_EXPORT_VERSION = 1
/** localStorage 中保存导入暂存清单的键名 */
export const PLUGIN_IMPORT_STORAGE_KEY = 'dsh-launcher.pluginImport'
/** 批量查询 registry 版本时的最大并发数 */
export const PLUGIN_IMPORT_VERSION_CONCURRENCY = 4

/** 支持的插件来源集合（用于运行时校验外部 JSON 与 localStorage） */
const PLUGIN_SOURCES: readonly PluginSource[] = ['registry', 'local', 'git', 'url']

/** 解析导出文档的结果：成功时带规范化文档与插件列表，失败时带中文错误 */
export type PluginImportParseResult =
  | { ok: true; document: PluginExportDocument; items: PluginExportItem[] }
  | { ok: false; error: string }

/** 暂存清单中每个插件在目标主机的动作类型 */
export type ImportActionKind = 'install' | 'update' | 'downgrade' | 'none' | 'select'

/** 动作标签文案 */
export type ImportActionLabel = '待安装' | '待更新' | '待降级' | '无需变更' | '待选版本'

/** 暂存清单项的运行时结构（含异步版本查询字段） */
export interface ImportPlanItem {
  name: string
  source: PluginSource
  spec: string
  /** 导出文档记录的版本（仅作参考） */
  exportedVersion: string | null
  /** 导出文档记录的启用状态（仅作参考） */
  exportedEnabled: boolean
  /** 用户选择的目标版本；registry 默认 latest，非 registry 固定为 null */
  targetVersion: string | null
  /** 查询到的可用版本（已降序） */
  versions: string[]
  /** registry 最新版本（无可用版本时可能来自 latest 字段） */
  latest: string | null
  /** 版本查询返回的当前已安装版本（可被页面插件列表回退/覆盖） */
  currentVersion: string | null
  /** 是否正在等待或执行版本查询 */
  loading: boolean
  /** 版本查询失败原因 */
  error: string | null
  /** 是否已成功完成一次版本查询（即使结果为空） */
  versionsLoaded: boolean
}

/** 逐项动作计算结果 */
export interface ImportActionInfo {
  kind: ImportActionKind
  label: ImportActionLabel
  /** 是否会进入 install-batch 请求（安装/更新/降级为 true） */
  executable: boolean
  /** 目标主机当前已安装版本；未安装或未知为 null */
  currentVersion: string | null
}

/** 暂存清单汇总 */
export interface ImportPlanSummary {
  total: number
  installCount: number
  /** 待更新 + 待降级的总数 */
  updateCount: number
  downgradeCount: number
  noopCount: number
  selectCount: number
  /** 实际会发往 install-batch 的数量（installCount + updateCount） */
  executableCount: number
}

/** 持久化到 localStorage 的单个插件条目（仅保留迁移所需字段） */
export interface PersistedImportItem {
  name: string
  source: PluginSource
  spec: string
  exportedVersion: string | null
  exportedEnabled: boolean
  targetVersion: string | null
}

/** 持久化到 localStorage 的暂存清单 */
export interface PersistedImportPlan {
  profile: string
  items: PersistedImportItem[]
}

/** 规范化后的 registry 版本查询结果 */
export interface NormalizedRegistryVersions {
  versions: string[]
  latest: string | null
  current: string | null
  error: string | null
}

/** 批量安装/更新结果统计 */
export interface InstallResultSummary {
  total: number
  installed: number
  updated: number
  skipped: number
  failed: number
}

/** 批量安装/更新结果动作对应的中文标签 */
export const INSTALL_ACTION_LABELS: Record<PluginInstallStatus, string> = {
  installed: '已安装',
  updated: '已更新',
  skipped: '已跳过',
  failed: '失败',
}

/** 判断值是否为普通对象（非 null 且非数组）。 */
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

/** 判断未知值是否为受支持的插件来源。 */
export function isPluginSource(value: unknown): value is PluginSource {
  return typeof value === 'string' && (PLUGIN_SOURCES as readonly string[]).includes(value)
}

/** 把字符串去除首尾空白；非字符串或空串归一为 null。 */
function cleanString(value: unknown): string | null {
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  return trimmed === '' ? null : trimmed
}

/**
 * 功能作用：解析并校验插件导出 JSON 文本，仅做结构校验，不访问网络也不修改任何状态。
 * 参数类型：
 *   text: string -- 导出文件文本，例如 '{"format":"dsh-web-launcher.plugins",...}'
 * 返回值：
 *   PluginImportParseResult -- 成功 { ok: true, document, items }；失败 { ok: false, error: '中文原因' }
 * 调用样例：
 *   const parsed = parsePluginExportDocument(await file.text());
 *   if (!parsed.ok) pushToast('error', parsed.error);
 */
export function parsePluginExportDocument(text: string): PluginImportParseResult {
  let raw: unknown
  try {
    raw = JSON.parse(text)
  } catch (cause) {
    const detail = cause instanceof Error ? cause.message : String(cause)
    return { ok: false, error: '导入文件不是有效的 JSON：' + detail }
  }
  if (!isRecord(raw)) {
    return { ok: false, error: '导入文件格式无效：根节点应为 JSON 对象' }
  }
  if (raw.format !== PLUGIN_EXPORT_FORMAT) {
    return {
      ok: false,
      error: '导入文件格式不匹配：不是 dsh-web-launcher 插件导出文件（format 应为 ' + PLUGIN_EXPORT_FORMAT + '）',
    }
  }
  if (raw.version !== PLUGIN_EXPORT_VERSION) {
    if (typeof raw.version === 'number') {
      return {
        ok: false,
        error: '不支持的导出版本：' + String(raw.version) + '（当前仅支持版本 ' + PLUGIN_EXPORT_VERSION + '）',
      }
    }
    return {
      ok: false,
      error: '导入文件缺少有效的导出版本（version 应为 ' + PLUGIN_EXPORT_VERSION + '）',
    }
  }
  const profile = cleanString(raw.profile)
  if (profile === null) return { ok: false, error: '导入文件缺少有效的 profile' }
  if (!Array.isArray(raw.plugins)) {
    return { ok: false, error: '导入文件格式无效：plugins 应为数组' }
  }
  const items: PluginExportItem[] = []
  const seen = new Set<string>()
  for (let i = 0; i < raw.plugins.length; i += 1) {
    const entry: unknown = raw.plugins[i]
    const prefix = '导入文件第 ' + (i + 1) + ' 项无效：'
    if (!isRecord(entry)) return { ok: false, error: prefix + '应为对象' }
    const name = cleanString(entry.name)
    if (name === null) return { ok: false, error: prefix + '缺少有效的插件名 name' }
    if (!isPluginSource(entry.source)) {
      return {
        ok: false,
        error: prefix + '插件 ' + name + ' 的 source 无效（应为 registry / local / git / url）',
      }
    }
    const spec = cleanString(entry.spec)
    if (spec === null) return { ok: false, error: prefix + '插件 ' + name + ' 缺少有效的规格 spec' }
    let version: string | null
    if (entry.version === null || entry.version === undefined) {
      version = null
    } else if (typeof entry.version === 'string') {
      version = cleanString(entry.version)
    } else {
      return { ok: false, error: prefix + '插件 ' + name + ' 的 version 应为字符串或 null' }
    }
    if (typeof entry.enabled !== 'boolean') {
      return { ok: false, error: prefix + '插件 ' + name + ' 的 enabled 应为布尔值' }
    }
    const key = name.toLowerCase()
    if (seen.has(key)) return { ok: false, error: prefix + '插件名重复：' + name }
    seen.add(key)
    items.push({ name, spec, version, enabled: entry.enabled, source: entry.source })
  }
  const exportedAt = typeof raw.exportedAt === 'string' ? raw.exportedAt.trim() : ''
  const launcherVersion = typeof raw.launcherVersion === 'string' ? raw.launcherVersion.trim() : ''
  const document: PluginExportDocument = {
    format: PLUGIN_EXPORT_FORMAT,
    version: PLUGIN_EXPORT_VERSION,
    exportedAt,
    launcherVersion,
    profile,
    plugins: items,
  }
  return { ok: true, document, items }
}

/**
 * 功能作用：计算 registry 插件的默认目标版本：优先 latest，latest 缺失或不在可用版本中时回退 versions[0]。
 * 参数类型：
 *   latest: string | null | undefined -- latest 标签版本，例如 '1.4.0'
 *   versions: string[] -- 已按降序排列的可用版本，例如 ['1.4.0', '1.3.0']
 * 返回值：
 *   string | null -- 例如 '1.4.0'；没有任何可用信息时为 null
 * 调用样例：
 *   pickDefaultTargetVersion('1.4.0', ['1.4.0', '1.3.0']); // '1.4.0'
 */
export function pickDefaultTargetVersion(
  latest: string | null | undefined,
  versions: string[],
): string | null {
  const cleanLatest = cleanString(latest)
  if (cleanLatest !== null && (versions.length === 0 || versions.includes(cleanLatest))) {
    return cleanLatest
  }
  if (versions.length > 0) return versions[0]
  return cleanLatest
}

/**
 * 功能作用：版本列表返回后决定 registry 项的目标版本：保留仍可用的手动选择，否则回退默认最新版本。
 * 参数类型：
 *   previousTarget: string | null | undefined -- 之前保存/选择的目标版本，例如 '1.2.0'
 *   latest: string | null | undefined -- latest 标签版本，例如 '1.4.0'
 *   versions: string[] -- 降序可用版本，例如 ['1.4.0', '1.3.0', '1.2.0']
 * 返回值：
 *   string | null -- 例如 '1.2.0'（手动保留）或 '1.4.0'（默认最新）
 * 调用样例：
 *   resolveRegistryTargetVersion('1.2.0', '1.4.0', ['1.4.0', '1.2.0']); // '1.2.0'
 */
export function resolveRegistryTargetVersion(
  previousTarget: string | null | undefined,
  latest: string | null | undefined,
  versions: string[],
): string | null {
  const prev = cleanString(previousTarget)
  if (prev !== null && versions.includes(prev)) return prev
  return pickDefaultTargetVersion(latest, versions)
}

/**
 * 功能作用：规范化 GET /api/plugins/registry-versions 响应（去重、降序、latest/current/error 归一）。
 * 参数类型：
 *   res: PluginRegistryVersionsResponse -- 后端响应，例如 { name:'dsh-pet', current:'1.2.0', latest:'1.4.0', tags:{ latest:'1.4.0' }, versions:['1.3.0','1.4.0'], error:null }
 * 返回值：
 *   NormalizedRegistryVersions -- 例如 { versions:['1.4.0','1.3.0'], latest:'1.4.0', current:'1.2.0', error:null }
 * 调用样例：
 *   const { versions, latest } = normalizeRegistryVersions(await getPluginRegistryVersions('dsh-pet'));
 */
export function normalizeRegistryVersions(
  res: PluginRegistryVersionsResponse,
): NormalizedRegistryVersions {
  const rawVersions: unknown[] = Array.isArray(res.versions) ? res.versions : []
  const unique: string[] = []
  const seen = new Set<string>()
  for (const value of rawVersions) {
    const version = cleanString(value)
    if (version === null || seen.has(version)) continue
    seen.add(version)
    unique.push(version)
  }
  const versions = sortVersionsDesc(unique)
  const tags: unknown = res.tags
  const tagLatest = isRecord(tags) ? cleanString(tags.latest) : null
  const rawLatest = cleanString(res.latest) ?? tagLatest
  const latest =
    rawLatest !== null && (versions.length === 0 || versions.includes(rawLatest))
      ? rawLatest
      : (versions[0] ?? rawLatest ?? null)
  return {
    versions,
    latest,
    current: cleanString(res.current),
    error: cleanString(res.error),
  }
}

/**
 * 功能作用：把导出文档中的单个插件转换为暂存清单项（registry 项进入待查询状态，目标版本初始为 null）。
 * 参数类型：
 *   plugin: PluginExportItem -- 导出条目，例如 { name:'dsh-pet', spec:'^1.2.3', version:'1.2.3', enabled:true, source:'registry' }
 * 返回值：
 *   ImportPlanItem -- 运行时暂存项（registry 项 loading=true、targetVersion=null）
 * 调用样例：
 *   const item = createImportPlanItem(parsed.items[0]);
 */
export function createImportPlanItem(plugin: PluginExportItem): ImportPlanItem {
  const registry = plugin.source === 'registry'
  return {
    name: plugin.name,
    source: plugin.source,
    spec: plugin.spec,
    exportedVersion: plugin.version,
    exportedEnabled: plugin.enabled,
    targetVersion: null,
    versions: [],
    latest: null,
    currentVersion: null,
    loading: registry,
    error: null,
    versionsLoaded: false,
  }
}

/** 把导出条目列表整体转换为暂存清单（保留原顺序）。 */
export function createImportPlan(plugins: PluginExportItem[]): ImportPlanItem[] {
  return plugins.map((plugin) => createImportPlanItem(plugin))
}

/**
 * 功能作用：解析目标主机当前已安装版本：优先当前插件列表中的版本，读不到时回退到暂存项记录。
 * 参数类型：
 *   item: ImportPlanItem -- 暂存项，例如 { name:'dsh-pet', currentVersion:'1.2.0', ... }
 *   plugins: PluginInfo[] -- 目标主机插件列表，例如 [{ name:'dsh-pet', version:'1.3.0', ... }]
 * 返回值：
 *   string | null -- 已安装版本，例如 '1.3.0'；未安装/未知为 null
 * 调用样例：
 *   const current = effectiveCurrentVersion(item, plugins);
 */
export function effectiveCurrentVersion(item: ImportPlanItem, plugins: PluginInfo[]): string | null {
  const installed = plugins.find((p) => p.name === item.name)
  if (installed && typeof installed.version === 'string') {
    const v = installed.version.trim()
    if (v !== '') return v
  }
  const recorded = cleanString(item.currentVersion)
  return recorded
}

/** 构造动作结果对象（集中维护 executable 判定）。 */
function actionInfo(kind: ImportActionKind, currentVersion: string | null): ImportActionInfo {
  const labels: Record<ImportActionKind, ImportActionLabel> = {
    install: '待安装',
    update: '待更新',
    downgrade: '待降级',
    none: '无需变更',
    select: '待选版本',
  }
  return {
    kind,
    label: labels[kind],
    executable: kind === 'install' || kind === 'update' || kind === 'downgrade',
    currentVersion,
  }
}

/**
 * 功能作用：根据暂存项与目标主机当前插件列表计算动作标签及是否可执行（纯函数）。
 * 参数类型：
 *   item: ImportPlanItem -- 暂存清单项，例如 { name:'dsh-pet', source:'registry', targetVersion:'1.4.0', loading:false, error:null, ... }
 *   plugins: PluginInfo[] -- 目标主机当前插件列表，例如 [{ name:'dsh-pet', version:'1.2.0', spec:'^1.2.3', ... }]
 * 返回值：
 *   ImportActionInfo -- 例如 { kind:'update', label:'待更新', executable:true, currentVersion:'1.2.0' }
 * 调用样例：
 *   const action = computeImportAction(planItem, plugins);
 */
export function computeImportAction(item: ImportPlanItem, plugins: PluginInfo[]): ImportActionInfo {
  const currentVersion = effectiveCurrentVersion(item, plugins)
  if (item.source !== 'registry') {
    const installed = plugins.find((p) => p.name === item.name)
    if (!installed) return actionInfo('install', currentVersion)
    if (installed.spec.trim() === item.spec.trim()) return actionInfo('none', currentVersion)
    return actionInfo('update', currentVersion)
  }
  // 版本信息尚未就绪或查询失败时不提供可执行动作，避免用过期目标误装
  if (item.loading || item.error !== null) return actionInfo('select', currentVersion)
  const target = cleanString(item.targetVersion)
  if (target === null) return actionInfo('select', currentVersion)
  if (currentVersion === null) return actionInfo('install', null)
  const cmp = compareVersions(target, currentVersion)
  if (target === currentVersion || cmp === 0) return actionInfo('none', currentVersion)
  return actionInfo(cmp > 0 ? 'update' : 'downgrade', currentVersion)
}

/**
 * 功能作用：汇总暂存清单中各类动作数量（按当前目标主机插件列表实时计算）。
 * 参数类型：
 *   items: ImportPlanItem[] -- 暂存清单，例如 [registry 待更新项, 非 registry 待安装项]
 *   plugins: PluginInfo[] -- 目标主机当前插件列表，例如 []
 * 返回值：
 *   ImportPlanSummary -- 例如 { total:2, installCount:1, updateCount:1, downgradeCount:0, noopCount:0, selectCount:0, executableCount:2 }
 * 调用样例：
 *   const summary = summarizeImportPlan(plan, plugins);
 */
export function summarizeImportPlan(
  items: ImportPlanItem[],
  plugins: PluginInfo[],
): ImportPlanSummary {
  let installCount = 0
  let updateOnlyCount = 0
  let downgradeCount = 0
  let noopCount = 0
  let selectCount = 0
  for (const item of items) {
    const action = computeImportAction(item, plugins)
    switch (action.kind) {
      case 'install':
        installCount += 1
        break
      case 'update':
        updateOnlyCount += 1
        break
      case 'downgrade':
        downgradeCount += 1
        break
      case 'none':
        noopCount += 1
        break
      default:
        selectCount += 1
        break
    }
  }
  const updateCount = updateOnlyCount + downgradeCount
  return {
    total: items.length,
    installCount,
    updateCount,
    downgradeCount,
    noopCount,
    selectCount,
    executableCount: installCount + updateCount,
  }
}

/**
 * 功能作用：生成暂存清单主执行按钮文案（仅安装 / 仅更新或降级 / 两者都有 / 无待执行项）。
 * 参数类型：
 *   summary: ImportPlanSummary -- 汇总结果，例如 { installCount:1, updateCount:1, ... }
 * 返回值：
 *   string -- 例如 '立即安装 / 更新（2）'、'立即安装（1）'、'立即更新（1）'、'暂无可执行项'
 * 调用样例：
 *   const label = planPrimaryActionLabel(summary);
 */
export function planPrimaryActionLabel(summary: ImportPlanSummary): string {
  const { installCount, updateCount } = summary
  if (installCount > 0 && updateCount > 0) {
    return '立即安装 / 更新（' + (installCount + updateCount) + '）'
  }
  if (installCount > 0) return '立即安装（' + installCount + '）'
  if (updateCount > 0) return '立即更新（' + updateCount + '）'
  return '暂无可执行项'
}

/**
 * 功能作用：生成执行中的按钮文案：仅安装「正在安装…」、仅更新/降级「正在更新…」、混合「正在执行…」。
 * 参数类型：
 *   summary: ImportPlanSummary -- 发起执行时的汇总快照
 * 返回值：
 *   string -- 例如 '正在安装…' / '正在更新…' / '正在执行…'
 * 调用样例：
 *   const runningLabel = planRunningLabel(summary);
 */
export function planRunningLabel(summary: ImportPlanSummary): string {
  const hasInstall = summary.installCount > 0
  const hasUpdate = summary.updateCount > 0
  if (hasInstall && !hasUpdate) return '正在安装…'
  if (!hasInstall && hasUpdate) return '正在更新…'
  return '正在执行…'
}

/** 生成底部汇总文案（四项数量与总数）。 */
export function formatPlanSummaryText(summary: ImportPlanSummary): string {
  if (summary.total === 0) return '暂存清单为空'
  return (
    '共 ' + summary.total + ' 项：待安装 ' + summary.installCount + ' 项、待更新/降级 ' +
    summary.updateCount + ' 项、无需变更 ' + summary.noopCount + ' 项、待选版本 ' +
    summary.selectCount + ' 项'
  )
}

/** 生成非 registry 来源的迁移提示（目标主机需能访问对应路径/仓库/URL）。 */
export function nonRegistryMigrationHint(source: PluginSource): string {
  if (source === 'local') {
    return '按原规格迁移：保持原规格不变，目标主机需能访问对应路径（本地/链接路径），否则安装或更新会失败。'
  }
  if (source === 'git') {
    return '按原规格迁移：保持原规格不变，目标主机需能访问对应 Git 仓库，否则安装或更新会失败。'
  }
  if (source === 'url') {
    return '按原规格迁移：保持原规格不变，目标主机需能访问对应 URL，否则安装或更新会失败。'
  }
  return '按原规格迁移：保持原规格不变，目标主机需能访问对应路径 / Git 仓库 / URL，否则安装或更新会失败。'
}

/**
 * 功能作用：构造 install-batch 的 items 数组：只包含安装/更新/降级项；registry 带 version，非 registry 不带 version。
 * 参数类型：
 *   items: ImportPlanItem[] -- 暂存清单
 *   plugins: PluginInfo[] -- 目标主机当前插件列表
 * 返回值：
 *   PluginInstallItem[] -- 例如 [{ name:'dsh-pet', source:'registry', spec:'^1.2.3', version:'1.4.0' }]
 * 调用样例：
 *   const itemsToInstall = buildInstallBatchItems(plan, plugins);
 */
export function buildInstallBatchItems(
  items: ImportPlanItem[],
  plugins: PluginInfo[],
): PluginInstallItem[] {
  const batch: PluginInstallItem[] = []
  for (const item of items) {
    const action = computeImportAction(item, plugins)
    if (!action.executable) continue
    const spec = item.spec.trim()
    if (item.source === 'registry') {
      const version = cleanString(item.targetVersion)
      if (version === null) continue
      batch.push({ name: item.name, source: 'registry', spec, version })
    } else {
      // 非 registry 项不带 version 字段，由后端按原规格迁移
      batch.push({ name: item.name, source: item.source, spec })
    }
  }
  return batch
}

/** 构造 POST /api/plugins/install-batch 完整请求体 { items }。 */
export function buildInstallBatchPayload(
  items: ImportPlanItem[],
  plugins: PluginInfo[],
): PluginInstallBatchRequest {
  return { items: buildInstallBatchItems(items, plugins) }
}

/** 把导出文档格式化为可读的 JSON 文本（2 空格缩进，用于预览/复制/下载）。 */
export function formatPluginExportJson(doc: PluginExportDocument): string {
  return JSON.stringify(doc, null, 2)
}

/** 数字补零到两位（用于文件名时间戳）。 */
function pad2(value: number): string {
  return value < 10 ? '0' + String(value) : String(value)
}

/**
 * 功能作用：生成导出文件名 dsh-plugins-<profile>-<UTC 时间戳>.json（profile 做安全字符归一）。
 * 参数类型：
 *   profile: string -- 当前 profile，例如 'web'
 *   date: Date -- 导出时间，默认当前时间；例如 new Date('2026-12-23T15:45:12Z')
 * 返回值：
 *   string -- 例如 'dsh-plugins-web-20261223-154512.json'
 * 调用样例：
 *   a.download = buildPluginExportFilename(doc.profile);
 */
export function buildPluginExportFilename(profile: string, date: Date = new Date()): string {
  const raw = typeof profile === 'string' ? profile.trim() : ''
  const safe =
    raw
      .replace(/[^A-Za-z0-9_-]+/g, '-')
      .replace(/-{2,}/g, '-')
      .replace(/^-+|-+$/g, '') || 'profile'
  const at = Number.isNaN(date.getTime()) ? new Date() : date
  const stamp =
    String(at.getUTCFullYear()) +
    pad2(at.getUTCMonth() + 1) +
    pad2(at.getUTCDate()) +
    '-' +
    pad2(at.getUTCHours()) +
    pad2(at.getUTCMinutes()) +
    pad2(at.getUTCSeconds())
  return 'dsh-plugins-' + safe + '-' + stamp + '.json'
}

/** 把暂存清单转换为持久化结构（仅保留迁移所需字段，不含查询态/异步字段）。 */
export function serializeImportPlan(profile: string, items: ImportPlanItem[]): PersistedImportPlan {
  const persisted: PersistedImportItem[] = items.map((item) => ({
    name: item.name,
    source: item.source,
    spec: item.spec,
    exportedVersion: item.exportedVersion,
    exportedEnabled: item.exportedEnabled,
    targetVersion: item.source === 'registry' ? item.targetVersion : null,
  }))
  return { profile, items: persisted }
}

/**
 * 功能作用：校验并解析 localStorage 中的暂存清单（损坏或空清单返回 null）。
 * 参数类型：
 *   raw: string | null -- localStorage.getItem 的原始值，例如 '{"profile":"web","items":[...]}'
 * 返回值：
 *   PersistedImportPlan | null -- 有效时返回结构化清单，否则 null
 * 调用样例：
 *   const stored = parseStoredImportPlan(localStorage.getItem(PLUGIN_IMPORT_STORAGE_KEY));
 */
export function parseStoredImportPlan(raw: string | null | undefined): PersistedImportPlan | null {
  if (typeof raw !== 'string' || raw.trim() === '') return null
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return null
  }
  if (!isRecord(parsed)) return null
  const profile = cleanString(parsed.profile)
  if (profile === null) return null
  if (!Array.isArray(parsed.items) || parsed.items.length === 0) return null
  const items: PersistedImportItem[] = []
  const seen = new Set<string>()
  for (const entry of parsed.items) {
    if (!isRecord(entry)) return null
    const name = cleanString(entry.name)
    if (name === null) return null
    if (!isPluginSource(entry.source)) return null
    const spec = cleanString(entry.spec)
    if (spec === null) return null
    let exportedVersion: string | null = null
    if (entry.exportedVersion !== null && entry.exportedVersion !== undefined) {
      if (typeof entry.exportedVersion !== 'string') return null
      exportedVersion = cleanString(entry.exportedVersion)
    }
    if (typeof entry.exportedEnabled !== 'boolean') return null
    let targetVersion: string | null = null
    if (entry.targetVersion !== null && entry.targetVersion !== undefined) {
      if (typeof entry.targetVersion !== 'string') return null
      targetVersion = cleanString(entry.targetVersion)
    }
    const key = name.toLowerCase()
    if (seen.has(key)) return null
    seen.add(key)
    items.push({
      name,
      source: entry.source,
      spec,
      exportedVersion,
      exportedEnabled: entry.exportedEnabled,
      targetVersion: entry.source === 'registry' ? targetVersion : null,
    })
  }
  return { profile, items }
}

/**
 * 功能作用：把持久化清单恢复为运行时清单；profile 不一致或为空时返回 null（由调用方丢弃并清键）。
 * 参数类型：
 *   stored: PersistedImportPlan | null -- parseStoredImportPlan 的结果
 *   profile: string -- 当前 profile，例如 'web'
 * 返回值：
 *   ImportPlanItem[] | null -- registry 项恢复待查询状态并保留已保存的 targetVersion；不一致返回 null
 * 调用样例：
 *   const restored = restoreImportPlan(stored, currentProfile);
 */
export function restoreImportPlan(
  stored: PersistedImportPlan | null,
  profile: string,
): ImportPlanItem[] | null {
  if (stored === null || stored.profile !== profile || stored.items.length === 0) return null
  return stored.items.map((entry) => {
    const registry = entry.source === 'registry'
    return {
      name: entry.name,
      source: entry.source,
      spec: entry.spec,
      exportedVersion: entry.exportedVersion,
      exportedEnabled: entry.exportedEnabled,
      targetVersion: registry ? entry.targetVersion : null,
      versions: [],
      latest: null,
      currentVersion: null,
      loading: registry,
      error: null,
      versionsLoaded: false,
    }
  })
}

/** 返回批量安装/更新结果动作的中文标签；未知动作原样返回。 */
export function installActionLabel(action: string): string {
  return (INSTALL_ACTION_LABELS as Record<string, string>)[action] ?? action
}

/** 统计批量安装/更新结果中各类动作的数量。 */
export function summarizeInstallResults(results: PluginInstallResult[]): InstallResultSummary {
  const summary: InstallResultSummary = { total: results.length, installed: 0, updated: 0, skipped: 0, failed: 0 }
  for (const result of results) {
    if (result.action === 'installed') summary.installed += 1
    else if (result.action === 'updated') summary.updated += 1
    else if (result.action === 'skipped') summary.skipped += 1
    else if (result.action === 'failed') summary.failed += 1
  }
  return summary
}

/** 生成执行完成 toast 汇总文案（已安装/已更新/已跳过/失败数量）。 */
export function formatInstallResultToast(summary: InstallResultSummary): string {
  if (summary.total === 0) return '导入执行完成，但服务未返回逐项结果'
  return (
    '导入执行完成：已安装 ' + summary.installed + ' 个，已更新 ' + summary.updated +
    ' 个，已跳过 ' + summary.skipped + ' 个，失败 ' + summary.failed + ' 个'
  )
}

/** 返回应从暂存清单移除的插件名（动作 installed/updated/skipped 视为已处理，failed 保留）。 */
export function collectCompletedImportNames(results: PluginInstallResult[]): string[] {
  const completed: string[] = []
  for (const result of results) {
    if (result.action !== 'installed' && result.action !== 'updated' && result.action !== 'skipped') continue
    if (typeof result.name !== 'string' || result.name === '') continue
    if (!completed.includes(result.name)) completed.push(result.name)
  }
  return completed
}

/** 按逐项结果过滤暂存清单：已处理（installed/updated/skipped）移除，failed 与未执行项保留。 */
export function removeCompletedImportItems(
  items: ImportPlanItem[],
  results: PluginInstallResult[],
): ImportPlanItem[] {
  const done = new Set(collectCompletedImportNames(results))
  if (done.size === 0) return items.slice()
  return items.filter((item) => !done.has(item.name))
}

/**
 * 功能作用：生成对话框逐项结果明细文案（不修改入参）。
 * 参数类型：
 *   result: PluginInstallResult -- 例如 { name:'dsh-pet', action:'updated', from:'1.2.0', version:'1.4.0', message:null }
 * 返回值：
 *   string -- 例如 '1.2.0 → 1.4.0'；失败时至少返回中文原因占位
 * 调用样例：
 *   const detail = formatInstallResultDetail(itemResult);
 */
export function formatInstallResultDetail(result: PluginInstallResult): string {
  const from = cleanString(result.from)
  const version = cleanString(result.version)
  const message = cleanString(result.message)
  if (result.action === 'installed') {
    const base = version !== null ? '安装 ' + version : '已安装'
    return message !== null ? base + '（' + message + '）' : base
  }
  if (result.action === 'updated') {
    const base = (from ?? '未知版本') + ' → ' + (version ?? '未知版本')
    return message !== null ? base + '（' + message + '）' : base
  }
  if (result.action === 'skipped') {
    const base = message ?? '已跳过'
    if (from !== null || version !== null) {
      return base + '（' + (from ?? '当前') + ' → ' + (version ?? '目标') + '）'
    }
    return base
  }
  const base = message ?? '未提供失败原因'
  if (from !== null && version !== null && from !== version) {
    return base + '（' + from + ' → ' + version + '）'
  }
  if (version !== null) return base + '（目标 ' + version + '）'
  return base
}

/** 生成持久化写入内容（JSON 文本）；空清单时调用方应移除 key。 */
export function encodeImportPlanStorage(profile: string, items: ImportPlanItem[]): string {
  return JSON.stringify(serializeImportPlan(profile, items))
}
