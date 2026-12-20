import type { CommandPreview } from './types'

export interface PreviewInput {
  profile: string
  dshPath: string
  host: string
  port: number | null
  publicUrl: string
  trustedHosts: string[]
  tlsCert: string
  tlsKey: string
  noOpen: boolean
  extraArgs: string[]
}

/**
 * 复刻 src/args.rs 的 quote_arg：空串输出两个双引号；
 * 含空白或 " & | < > ^ ( ) % ! ; , 时按 Windows argv 规则加引号。
 */
export function quoteArg(arg: string): string {
  if (arg.length === 0) return '""'
  const needsQuote = /[\s"&|<>^()%!;,]/.test(arg)
  if (!needsQuote) return arg
  let out = '"'
  let backslashes = 0
  for (const ch of arg) {
    if (ch === '\\') {
      backslashes += 1
      out += '\\'
    } else if (ch === '"') {
      out += '\\'.repeat(backslashes + 1) + '"'
      backslashes = 0
    } else {
      backslashes = 0
      out += ch
    }
  }
  out += '\\'.repeat(backslashes) + '"'
  return out
}

/** 复刻 src/args.rs 的 format_command_line。 */
export function formatCommandLine(program: string, args: string[]): string {
  return [program, ...args].map(quoteArg).join(' ')
}

/**
 * 复刻 src/args.rs 的 build_dsh_args + resolve_dsh（未提供 dshPath 时回退到 dsh）。
 * 注意：后端实际解析 PATH 后可能是 dsh.cmd 或绝对路径；前端预览以用户填写值或 dsh 展示。
 */
export function buildPreviewCommand(input: PreviewInput): CommandPreview {
  const args: string[] = []
  const profile = input.profile.trim()
  const host = input.host.trim()
  const publicUrl = input.publicUrl.trim()
  const tlsCert = input.tlsCert.trim()
  const tlsKey = input.tlsKey.trim()

  args.push('--profile', profile)
  if (host !== '') args.push('--host', host)
  if (input.port !== null) args.push('--port', String(input.port))
  if (publicUrl !== '') args.push('--public-url', publicUrl)
  for (const item of input.trustedHosts) {
    const h = item.trim()
    if (h !== '') args.push('--trusted-host', h)
  }
  if (input.noOpen) args.push('--no-open')
  if (tlsCert !== '' && tlsKey !== '') args.push('--tls-cert', tlsCert, '--tls-key', tlsKey)
  for (const extra of input.extraArgs) {
    if (extra !== '') args.push(extra)
  }

  const path = input.dshPath.trim()
  const program = path !== '' ? path : 'dsh'
  return { program, args, commandLine: formatCommandLine(program, args) }
}
