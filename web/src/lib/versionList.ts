/** 版本列表折叠：DSH 版本列表与插件版本面板共用（默认只展示最新 5 个）。 */

/** 默认最多直接展示的版本数量。 */
export const VERSION_PREVIEW_LIMIT = 5

/**
 * 返回应当展示的版本切片：
 * - expanded = true 时展示全部；
 * - 否则最多展示前 limit 个（入参已按所需顺序排好，不修改原数组）。
 */
export function previewVersions(
  list: string[],
  expanded: boolean,
  limit: number = VERSION_PREVIEW_LIMIT,
): string[] {
  const cap = Math.max(0, Math.floor(limit))
  if (expanded || list.length <= cap) return list.slice()
  return list.slice(0, cap)
}

/** 列表数量是否超过折叠上限（超过时才显示「展开更多」/「收起」）。 */
export function hasMoreVersions(list: string[], limit: number = VERSION_PREVIEW_LIMIT): boolean {
  return list.length > Math.max(0, Math.floor(limit))
}
