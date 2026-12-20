export type PageKey = 'overview' | 'settings' | 'plugins' | 'upgrade'

export interface PageMeta {
  title: string
  crumb: string
}

export const PAGE_META: Record<PageKey, PageMeta> = {
  overview: { title: '服务概览', crumb: '概览' },
  settings: { title: '启动设置', crumb: '启动设置' },
  plugins: { title: '插件管理', crumb: '插件管理' },
  upgrade: { title: '版本与升级', crumb: '版本与升级' },
}

export const PAGE_KEYS: PageKey[] = ['overview', 'settings', 'plugins', 'upgrade']

export function isPageKey(value: string): value is PageKey {
  return value === 'overview' || value === 'settings' || value === 'plugins' || value === 'upgrade'
}

/** 从 location.hash 解析页面；无效或空 hash 回退到 overview。 */
export function pageFromHash(hash: string): PageKey {
  const clean = hash.replace(/^#\/?/, '').replace(/\/+$/, '')
  return isPageKey(clean) ? clean : 'overview'
}

export function hashForPage(page: PageKey): string {
  return '#/' + page
}
