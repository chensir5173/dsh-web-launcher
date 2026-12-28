import { useMemo, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import {
  parseReleaseNotes,
  type ReleaseNoteInline,
} from '../lib/releaseNotes'

export interface ReleaseNotesProps {
  /** 远端 Release 正文，只作为不可信文本解析为有限 AST 后逐节点渲染。 */
  markdown: string
  /**
   * 用户明确点击安全链接后调用；生产环境传 api.ts 的 openExternalLink，由宿主
   * 把已校验的 HTTP(S) 地址交给系统浏览器。组件自身不发任何网络或控制请求。
   */
  onOpenExternal: (url: string) => Promise<unknown>
  className?: string
}

function linkErrorDetail(error: unknown): string {
  if (error instanceof Error && error.message.trim() !== '') return error.message.trim()
  if (typeof error === 'string' && error.trim() !== '') return error.trim()
  return '请重试。'
}

function InlineNodes({
  nodes,
  onOpenExternal,
  openingUrl,
  openLink,
}: {
  nodes: readonly ReleaseNoteInline[]
  onOpenExternal: ReleaseNotesProps['onOpenExternal']
  openingUrl: string | null
  openLink: (url: string) => void
}) {
  return nodes.map((node, index): ReactNode => {
    switch (node.type) {
      case 'text':
        return node.text
      case 'emphasis':
        return (
          <em key={index}>
            <InlineNodes
              nodes={node.children}
              onOpenExternal={onOpenExternal}
              openingUrl={openingUrl}
              openLink={openLink}
            />
          </em>
        )
      case 'strong':
        return (
          <strong key={index}>
            <InlineNodes
              nodes={node.children}
              onOpenExternal={onOpenExternal}
              openingUrl={openingUrl}
              openLink={openLink}
            />
          </strong>
        )
      case 'code':
        return <code key={index}>{node.text}</code>
      case 'link':
        return (
          <a
            key={index}
            href={node.url}
            title={node.url}
            target="_blank"
            rel="noopener noreferrer"
            aria-busy={openingUrl === node.url ? true : undefined}
            onClick={(event) => {
              // 只有明确点击才调用宿主；绝不跟随页面内导航或获得启动器权限。
              event.preventDefault()
              openLink(node.url)
            }}
          >
            <InlineNodes
              nodes={node.children}
              onOpenExternal={onOpenExternal}
              openingUrl={openingUrl}
              openLink={openLink}
            />
          </a>
        )
    }
  })
}

/**
 * 安全呈现 Release 正文：只输出 React 文本节点和有限元素，不使用 HTML 注入或事件属性字符串。
 * 外部链接的 href 已被 parser 的 HTTP(S) 公网规则规范化；点击后才打开系统浏览器。
 */
export function ReleaseNotes({ markdown, onOpenExternal, className }: ReleaseNotesProps) {
  const blocks = useMemo(() => parseReleaseNotes(markdown), [markdown])
  const [openingUrl, setOpeningUrl] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const openingRef = useRef(false)

  const openLink = (url: string): void => {
    if (openingRef.current) return
    openingRef.current = true
    setOpeningUrl(url)
    setError(null)
    void onOpenExternal(url)
      .catch((cause: unknown) => {
        setError('无法打开外部链接：' + linkErrorDetail(cause))
      })
      .finally(() => {
        openingRef.current = false
        setOpeningUrl(null)
      })
  }

  return (
    <div
      className={className === undefined ? 'release-notes-body' : 'release-notes-body ' + className}
      aria-label="发布说明"
    >
      {blocks.length === 0 ? (
        <p className="release-notes-empty">暂无发布说明</p>
      ) : (
        blocks.map((block, index) => {
          if (block.type === 'paragraph') {
            return (
              <p key={index} className="release-notes-paragraph">
                <InlineNodes
                  nodes={block.children}
                  onOpenExternal={onOpenExternal}
                  openingUrl={openingUrl}
                  openLink={openLink}
                />
              </p>
            )
          }
          const List = block.ordered ? 'ol' : 'ul'
          return (
            <List key={index} className="release-notes">
              {block.items.map((item, itemIndex) => (
                <li key={itemIndex}>
                  <InlineNodes
                    nodes={item}
                    onOpenExternal={onOpenExternal}
                    openingUrl={openingUrl}
                    openLink={openLink}
                  />
                </li>
              ))}
            </List>
          )
        })
      )}
      {error !== null && (
        <p className="release-notes-error" role="alert">
          {error}
        </p>
      )}
    </div>
  )
}
