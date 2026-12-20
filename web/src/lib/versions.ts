import type { VersionsResponse } from './types'

/** 取最新版本：优先 tags.latest，缺失时按语义化版本取最高版本（不是 npm 返回顺序的第一个）。 */
export function latestVersion(res: VersionsResponse | null | undefined): string | null {
  if (!res) return null
  const tag = res.tags && typeof res.tags.latest === 'string' ? res.tags.latest.trim() : ''
  if (tag !== '') return tag
  const sorted = sortVersionsDesc(res.versions ?? [])
  return sorted.length > 0 ? sorted[0] : null
}

/** 版本号是否预发布（含 '-'，例如 rc / alpha / beta）。 */
export function isPrerelease(version: string): boolean {
  return version.includes('-')
}

function parseVersion(version: string): { nums: number[]; pre: string } {
  const idx = version.indexOf('-')
  const core = idx >= 0 ? version.slice(0, idx) : version
  const pre = idx >= 0 ? version.slice(idx + 1) : ''
  const nums = core
    .replace(/^v/i, '')
    .split('.')
    .map((p) => {
      const n = parseInt(p, 10)
      return Number.isFinite(n) ? n : 0
    })
  return { nums, pre }
}

/** 比较两个版本号：a 比 b 新返回正数，旧返回负数，相等返回 0（简化 semver：主/次/修订号 + 预发布标识）。 */
export function compareVersions(a: string, b: string): number {
  const pa = parseVersion(a)
  const pb = parseVersion(b)
  const len = Math.max(pa.nums.length, pb.nums.length)
  for (let i = 0; i < len; i++) {
    const x = pa.nums[i] ?? 0
    const y = pb.nums[i] ?? 0
    if (x !== y) return x > y ? 1 : -1
  }
  if (pa.pre === pb.pre) return 0
  if (pa.pre === '') return 1
  if (pb.pre === '') return -1
  const as = pa.pre.split('.')
  const bs = pb.pre.split('.')
  const plen = Math.max(as.length, bs.length)
  for (let i = 0; i < plen; i++) {
    const x = as[i]
    const y = bs[i]
    if (x === undefined) return -1
    if (y === undefined) return 1
    const xn = /^\d+$/.test(x)
    const yn = /^\d+$/.test(y)
    if (xn && yn) {
      const nx = parseInt(x, 10)
      const ny = parseInt(y, 10)
      if (nx !== ny) return nx > ny ? 1 : -1
    } else if (xn !== yn) {
      return xn ? -1 : 1
    } else if (x !== y) {
      return x > y ? 1 : -1
    }
  }
  return 0
}

/** 版本号列表按语义化版本降序排列（最新在前，不修改入参）。 */
export function sortVersionsDesc(list: string[]): string[] {
  return [...list].sort((a, b) => compareVersions(b, a))
}

/** 判断 candidate 是否比 base 新（用于侧栏「可升级至」与版本标签）。 */
export function isNewerVersion(candidate: string | null | undefined, base: string | null | undefined): boolean {
  if (!candidate || !base) return false
  if (candidate === base) return false
  return compareVersions(candidate, base) > 0
}
