/**
 * 发布说明的有限 Markdown 解析器。
 *
 * Release 正文来自远端，视为不可信文本：只识别一小段 Markdown（段落、列表、强调、行内代码、
 * HTTP(S) 链接），输出普通 AST，由 React 逐节点转义渲染。这里不生成任何 HTML 字符串，
 * 原始 HTML 只会作为文字显示。外链目标经过与后端一致的公网 HTTP(S) 校验，不允许本地/私网，
 * 且必须由用户明确点击后才调用宿主打开。
 */

export type ReleaseNoteInline =
  | { type: 'text'; text: string }
  | { type: 'emphasis'; children: ReleaseNoteInline[] }
  | { type: 'strong'; children: ReleaseNoteInline[] }
  | { type: 'code'; text: string }
  | { type: 'link'; url: string; children: ReleaseNoteInline[] }

export type ReleaseNoteBlock =
  | { type: 'paragraph'; children: ReleaseNoteInline[] }
  | { type: 'list'; ordered: boolean; items: ReleaseNoteInline[][] }

const MAX_RELEASE_NOTES_CHARS = 256 * 1024
const MAX_INLINE_DEPTH = 8
const MAX_EXTERNAL_URL_CHARS = 2048

const INTERNAL_SUFFIXES = [
  'localhost',
  '.localhost',
  '.local',
  '.localdomain',
  '.internal',
  '.lan',
  '.home',
  '.home.arpa',
  '.arpa',
]

function parseIpv4Parts(host: string): number[] | null {
  const parts = host.split('.')
  if (parts.length !== 4) return null
  const out: number[] = []
  for (const part of parts) {
    if (!/^[0-9]{1,3}$/.test(part)) return null
    const value = Number(part)
    if (value > 255) return null
    out.push(value)
  }
  return out
}

function isPublicIpv4Parts(parts: number[]): boolean {
  const [a, b, c] = parts
  if (a === 0 || a === 10 || a === 127 || a >= 224) return false
  if (a === 100 && b >= 64 && b <= 127) return false
  if (a === 169 && b === 254) return false
  if (a === 172 && b >= 16 && b <= 31) return false
  if (a === 192 && b === 168) return false
  if (a === 192 && b === 0 && (c === 0 || c === 2)) return false
  if (a === 198 && (b === 18 || b === 19)) return false
  if (a === 198 && b === 51 && c === 100) return false
  if (a === 203 && b === 0 && c === 113) return false
  if (a === 192 && b === 88 && c === 99) return false
  return true
}

function splitIpv6Groups(text: string): number[] | null {
  if (text === '') return []
  const out: number[] = []
  for (const group of text.split(':')) {
    if (!/^[0-9a-fA-F]{1,4}$/.test(group)) return null
    out.push(parseInt(group, 16))
  }
  return out
}

function parseIpv6Parts(raw: string): number[] | null {
  let text = raw.toLowerCase()
  if (text.includes('%')) return null
  if (text.includes('.')) {
    const lastColon = text.lastIndexOf(':')
    if (lastColon < 0) return null
    const v4 = parseIpv4Parts(text.slice(lastColon + 1))
    if (v4 === null) return null
    text =
      text.slice(0, lastColon + 1) +
      ((v4[0] << 8) | v4[1]).toString(16) +
      ':' +
      ((v4[2] << 8) | v4[3]).toString(16)
  }
  const halves = text.split('::')
  if (halves.length > 2) return null
  if (halves.length === 2) {
    const head = splitIpv6Groups(halves[0])
    const tail = splitIpv6Groups(halves[1])
    if (head === null || tail === null) return null
    if (head.length + tail.length >= 8) return null
    return [...head, ...Array(8 - head.length - tail.length).fill(0), ...tail]
  }
  const groups = splitIpv6Groups(text)
  if (groups === null || groups.length !== 8) return null
  return groups
}

function embeddedIpv4(high: number, low: number): number[] {
  return [high >> 8, high & 0xff, low >> 8, low & 0xff]
}

function isPublicIpv6Parts(parts: number[]): boolean {
  const [first, second] = parts
  const allZero = parts.every((part) => part === 0)
  if (allZero) return false
  if (first === 0 && second === 0 && parts.slice(2).every((part) => part === 0) && parts[7] === 1) {
    return false
  }
  if ((first & 0xfe00) === 0xfc00) return false
  if ((first & 0xffc0) === 0xfe80 || (first & 0xffc0) === 0xfec0) return false
  if ((first & 0xff00) === 0xff00) return false
  if (first === 0x2001 && second === 0x0db8) return false
  if (first === 0x2001 && second <= 0x0003) return false
  if (parts.slice(0, 5).every((part) => part === 0) && (parts[5] === 0xffff || parts[5] === 0)) {
    if (parts[5] !== 0xffff) return false
    return isPublicIpv4Parts(embeddedIpv4(parts[6], parts[7]))
  }
  if (first === 0x2002) {
    return isPublicIpv4Parts(embeddedIpv4(second, parts[2]))
  }
  if (
    first === 0x0064 &&
    second === 0xff9b &&
    parts[2] === 0 &&
    parts[3] === 0 &&
    parts[4] === 0 &&
    parts[5] === 0
  ) {
    return isPublicIpv4Parts(embeddedIpv4(parts[6], parts[7]))
  }
  return true
}

function isPublicHostname(hostname: string): boolean {
  if (hostname.startsWith('[') && hostname.endsWith(']')) {
    const parts = parseIpv6Parts(hostname.slice(1, -1))
    return parts !== null && isPublicIpv6Parts(parts)
  }
  const host = hostname.replace(/\.+$/, '')
  if (host === '' || host.length > 253 || !/^[a-zA-Z0-9.-]+$/.test(host)) return false
  const ipv4 = parseIpv4Parts(host)
  if (ipv4 !== null) return isPublicIpv4Parts(ipv4)
  const labels = host.split('.')
  if (labels.length < 2) return false
  for (const label of labels) {
    if (label === '' || label.length > 63) return false
    if (label.startsWith('-') || label.endsWith('-')) return false
  }
  const lower = host.toLowerCase()
  for (const suffix of INTERNAL_SUFFIXES) {
    if (suffix.startsWith('.')) {
      if (lower.endsWith(suffix)) return false
    } else if (lower === suffix) {
      return false
    }
  }
  return true
}

/**
 * 校验并规范化外链 URL；只返回可以从发布说明打开的公网 HTTP(S) 地址，否则返回 null。
 * 使用 WHATWG URL 规范化 IPv4 别名（如 127.1、0x7f000001），再按地址段与域名拦截本机目标。
 */
export function normalizeSafeExternalUrl(raw: string): string | null {
  if (typeof raw !== 'string' || raw.length === 0 || raw.length > MAX_EXTERNAL_URL_CHARS) return null
  if (!/^https?:\/\//i.test(raw)) return null
  if (/[\s\u0000-\u001f\u007f\\]/.test(raw)) return null
  let url: URL
  try {
    url = new URL(raw)
  } catch {
    return null
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null
  if (url.username !== '' || url.password !== '') return null
  if (!isPublicHostname(url.hostname)) return null
  return url.href
}

export function isSafeExternalUrl(raw: string): boolean {
  return normalizeSafeExternalUrl(raw) !== null
}

function pushTextNode(nodes: ReleaseNoteInline[], text: string): void {
  if (text === '') return
  const last = nodes[nodes.length - 1]
  if (last !== undefined && last.type === 'text') {
    last.text += text
  } else {
    nodes.push({ type: 'text', text })
  }
}

function appendNodes(target: ReleaseNoteInline[], source: ReleaseNoteInline[]): void {
  for (const node of source) {
    if (node.type === 'text') pushTextNode(target, node.text)
    else target.push(node)
  }
}

function parseInline(text: string, depth: number, allowLinks: boolean): ReleaseNoteInline[] {
  if (text === '') return []
  if (depth > MAX_INLINE_DEPTH) return [{ type: 'text', text }]
  const nodes: ReleaseNoteInline[] = []
  let buffer = ''
  let i = 0
  const flush = (): void => {
    if (buffer !== '') {
      pushTextNode(nodes, buffer)
      buffer = ''
    }
  }
  while (i < text.length) {
    const ch = text[i]
    if (ch === '\u0060') {
      const end = text.indexOf('\u0060', i + 1)
      if (end > i + 1) {
        flush()
        nodes.push({ type: 'code', text: text.slice(i + 1, end) })
        i = end + 1
        continue
      }
    } else if (ch === '*') {
      const marker = text.startsWith('**', i) ? '**' : '*'
      const closing = text.indexOf(marker, i + marker.length)
      if (closing > i + marker.length) {
        const inner = text.slice(i + marker.length, closing)
        flush()
        const children = parseInline(inner, depth + 1, allowLinks)
        nodes.push(marker === '**' ? { type: 'strong', children } : { type: 'emphasis', children })
        i = closing + marker.length
        continue
      }
    } else if (allowLinks && ch === '[') {
      const closeBracket = text.indexOf(']', i + 1)
      if (closeBracket > i + 1 && text[closeBracket + 1] === '(') {
        const closeParen = text.indexOf(')', closeBracket + 2)
        if (closeParen > closeBracket + 2) {
          const label = text.slice(i + 1, closeBracket)
          const url = normalizeSafeExternalUrl(text.slice(closeBracket + 2, closeParen))
          flush()
          if (url !== null) {
            nodes.push({ type: 'link', url, children: parseInline(label, depth + 1, false) })
          } else {
            // 不安全/无效的目标绝不生成 link 节点，只保留可读的标签文本。
            appendNodes(nodes, parseInline(label, depth + 1, false))
          }
          i = closeParen + 1
          continue
        }
      }
    } else if (allowLinks && ch === '<') {
      const close = text.indexOf('>', i + 1)
      if (close > i + 1) {
        const candidate = text.slice(i + 1, close)
        const url = normalizeSafeExternalUrl(candidate)
        if (url !== null) {
          flush()
          nodes.push({ type: 'link', url, children: [{ type: 'text', text: candidate }] })
          i = close + 1
          continue
        }
      }
    }
    buffer += ch
    i += 1
  }
  flush()
  return nodes
}

/** 把不可信远端 Markdown 解析为有限 AST；异常输入不会产生 HTML、脚本或任意协议链接。 */
export function parseReleaseNotes(markdown: string): ReleaseNoteBlock[] {
  if (typeof markdown !== 'string' || markdown.trim() === '') return []
  const input =
    markdown.length > MAX_RELEASE_NOTES_CHARS
      ? markdown.slice(0, MAX_RELEASE_NOTES_CHARS) + '\n\n[发布说明过长，后续内容已省略]'
      : markdown
  const lines = input.replace(/\r\n?/g, '\n').split('\n')
  const blocks: ReleaseNoteBlock[] = []
  let paragraph: string[] = []
  let list: { ordered: boolean; items: string[] } | null = null

  const flushParagraph = (): void => {
    if (paragraph.length === 0) return
    blocks.push({ type: 'paragraph', children: parseInline(paragraph.join('\n'), 0, true) })
    paragraph = []
  }
  const flushList = (): void => {
    if (list === null || list.items.length === 0) {
      list = null
      return
    }
    blocks.push({
      type: 'list',
      ordered: list.ordered,
      items: list.items.map((item) => parseInline(item, 0, true)),
    })
    list = null
  }

  for (const line of lines) {
    const bullet = /^ {0,3}[-*+] +(.*)$/.exec(line)
    const ordered = /^ {0,3}\d+[.)] +(.*)$/.exec(line)
    if (bullet !== null || ordered !== null) {
      flushParagraph()
      const isOrdered = ordered !== null
      if (list !== null && list.ordered !== isOrdered) flushList()
      if (list === null) list = { ordered: isOrdered, items: [] }
      const content = ordered !== null ? ordered[1] : bullet![1]
      list.items.push(content ?? '')
      continue
    }
    if (line.trim() === '') {
      flushParagraph()
      flushList()
      continue
    }
    if (list !== null) {
      const last = list.items.length - 1
      list.items[last] += '\n' + line.trim()
      continue
    }
    paragraph.push(line.trim())
  }
  flushParagraph()
  flushList()
  return blocks
}
