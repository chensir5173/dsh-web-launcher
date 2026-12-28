// tests/release-notes.test.mjs — CR-13：不可信发布说明的安全解析与安全渲染静态边界（node:test）。
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  normalizeSafeExternalUrl,
  isSafeExternalUrl,
  parseReleaseNotes,
} from '../web/src/lib/releaseNotes.ts'

const BT = String.fromCharCode(96)
const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const COMPONENT = fs.readFileSync(path.join(ROOT, 'web/src/components/ReleaseNotes.tsx'), 'utf8')

function inlineText(nodes) {
  let out = ''
  for (const node of nodes) {
    if (node.type === 'text' || node.type === 'code') out += node.text
    else if (node.type === 'link' || node.type === 'emphasis' || node.type === 'strong') out += inlineText(node.children)
  }
  return out
}

function blockText(blocks) {
  return blocks
    .map((block) =>
      block.type === 'paragraph' ? inlineText(block.children) : block.items.map(inlineText).join('\n'),
    )
    .join('\n')
}

function allLinks(nodes) {
  const out = []
  for (const node of nodes) {
    if (node.type === 'link') {
      out.push(node.url)
      out.push(...allLinks(node.children))
    } else if (node.children !== undefined) {
      out.push(...allLinks(node.children))
    }
  }
  return out
}

function linksIn(blocks) {
  return blocks.flatMap((block) =>
    block.type === 'paragraph' ? allLinks(block.children) : block.items.flatMap(allLinks),
  )
}

test('safe URL: 普通公网 HTTP(S) 被 URL 规范化', () => {
  assert.equal(normalizeSafeExternalUrl('https://example.com'), 'https://example.com/')
  assert.equal(normalizeSafeExternalUrl('https://example.com/a?b=1#c'), 'https://example.com/a?b=1#c')
  assert.equal(normalizeSafeExternalUrl('http://Example.COM:8080/x'), 'http://example.com:8080/x')
  assert.equal(isSafeExternalUrl('https://example.com/'), true)
  assert.equal(normalizeSafeExternalUrl('ftp://example.com/'), null)
  assert.equal(normalizeSafeExternalUrl('mailto:user@example.com'), null)
  assert.equal(normalizeSafeExternalUrl('javascript:alert'), null)
  assert.equal(normalizeSafeExternalUrl('data:text/html,hi'), null)
  assert.equal(normalizeSafeExternalUrl('file:///etc/passwd'), null)
  assert.equal(normalizeSafeExternalUrl('/api/start'), null)
  assert.equal(normalizeSafeExternalUrl('//example.com/x'), null)
  assert.equal(isSafeExternalUrl('https://example.com/'), true)
})

test('safe URL: 拒绝凭据、空白/控制字符、反斜杠与超长输入', () => {
  assert.equal(normalizeSafeExternalUrl('https://user:pass@example.com/'), null)
  assert.equal(normalizeSafeExternalUrl('https://user@example.com/'), null)
  assert.equal(normalizeSafeExternalUrl('https://example.com/a b'), null)
  assert.equal(normalizeSafeExternalUrl('https://example.com/\n'), null)
  assert.equal(normalizeSafeExternalUrl('https://example.com/\u0000'), null)
  assert.equal(normalizeSafeExternalUrl('https://example.com\\@localhost/'), null)
  assert.equal(normalizeSafeExternalUrl('https://example.com/' + 'a'.repeat(2048)), null)
  assert.equal(normalizeSafeExternalUrl(''), null)
  assert.equal(normalizeSafeExternalUrl('http://'), null)
})

test('safe URL: 拒绝环回、私网、链路本地与保留 IPv4（含别名）', () => {
  for (const host of [
    'localhost',
    '127.0.0.1',
    '127.1',
    '0x7f000001',
    '10.1.2.3',
    '100.64.0.1',
    '169.254.169.254',
    '172.16.0.1',
    '172.31.9.9',
    '192.168.1.1',
    '192.0.0.1',
    '192.0.2.1',
    '198.18.0.1',
    '198.51.100.1',
    '203.0.113.1',
    '224.0.0.1',
    '240.0.0.1',
    '0.0.0.0',
  ]) {
    assert.equal(normalizeSafeExternalUrl('http://' + host + '/'), null, host)
  }
  assert.equal(normalizeSafeExternalUrl('http://8.8.8.8/'), 'http://8.8.8.8/')
  assert.equal(normalizeSafeExternalUrl('http://172.32.0.1/'), 'http://172.32.0.1/')
})

test('safe URL: 拒绝本地域名后缀、单标签与私网/映射 IPv6', () => {
  for (const host of [
    'localhost',
    'foo.localhost',
    'foo.local',
    'foo.localdomain',
    'foo.internal',
    'foo.lan',
    'foo.home',
    'foo.home.arpa',
    'service',
    'foo.',
  ]) {
    assert.equal(normalizeSafeExternalUrl('https://' + host + '/'), null, host)
  }
  for (const host of ['[::1]', '[::]', '[fe80::1]', '[fd00::1]', '[ff02::1]', '[2001:db8::1]', '[::ffff:7f00:1]']) {
    assert.equal(normalizeSafeExternalUrl('http://' + host + '/'), null, host)
  }
  assert.equal(normalizeSafeExternalUrl('https://[2606:4700:4700::1111]/'), 'https://[2606:4700:4700::1111]/')
  assert.equal(normalizeSafeExternalUrl('https://example.com./'), 'https://example.com./')
})

test('markdown: 纯文本段落、空行分段与普通标点保留', () => {
  assert.deepEqual(parseReleaseNotes(''), [])
  assert.deepEqual(parseReleaseNotes('  \n\n'), [])
  const blocks = parseReleaseNotes('第一行\n第二行\n\n另一段')
  assert.equal(blocks.length, 2)
  assert.equal(blocks[0].type, 'paragraph')
  assert.equal(blockText(blocks), '第一行\n第二行\n另一段')
})

test('markdown: 无序/有序列表与续行', () => {
  const blocks = parseReleaseNotes('- alpha\n  continued\n- beta\n\n1) one\n2. two')
  assert.equal(blocks.length, 2)
  assert.equal(blocks[0].type, 'list')
  assert.equal(blocks[0].ordered, false)
  assert.equal(blocks[0].items.length, 2)
  assert.equal(inlineText(blocks[0].items[0]), 'alpha\ncontinued')
  assert.equal(blocks[1].ordered, true)
  assert.equal(blocks[1].items.length, 2)
  assert.equal(inlineText(blocks[1].items[1]), 'two')
})

test('markdown: 强调、粗体、行内代码为有限 AST 节点', () => {
  const blocks = parseReleaseNotes('a **粗体** *斜体* ' + BT + 'code' + BT + ' z')
  assert.equal(blocks.length, 1)
  const children = blocks[0].children
  assert.equal(children[0].text, 'a ')
  assert.deepEqual(children[1], { type: 'strong', children: [{ type: 'text', text: '粗体' }] })
  assert.equal(children[2].text, ' ')
  assert.deepEqual(children[3], { type: 'emphasis', children: [{ type: 'text', text: '斜体' }] })
  assert.equal(children[4].text, ' ')
  assert.deepEqual(children[5], { type: 'code', text: 'code' })
  assert.equal(children[6].text, ' z')
})

test('markdown: 安全 HTTP(S) 链接与自动链接才产出 link 节点', () => {
  const blocks = parseReleaseNotes('[文档](https://example.com/doc) 与 <https://example.org/a?q=1>')
  assert.deepEqual(linksIn(blocks), ['https://example.com/doc', 'https://example.org/a?q=1'])
  const link = blocks[0].children.find((node) => node.type === 'link')
  assert.equal(link.children[0].text, '文档')
})

test('markdown: 危险协议、凭据、内网与相对目标绝不产出链接', () => {
  for (const target of [
    'javascript:alert',
    'data:text/html,hi',
    'file:///etc/passwd',
    'https://user:pass@example.com/',
    'http://127.0.0.1/',
    'http://localhost/',
    'http://10.0.0.1/',
    'https://foo.internal/',
    '/api/start',
    '../start',
  ]) {
    const blocks = parseReleaseNotes('[不要点击](' + target + ')')
    assert.deepEqual(linksIn(blocks), [], target)
    assert.equal(blockText(blocks).startsWith('不要点击'), true)
  }
})

test('markdown: 原始 HTML/脚本只作为文本，不形成可执行节点', () => {
  const source = '<script>alert(1)</script><img src=x onerror=alert(2)>'
  const blocks = parseReleaseNotes(source)
  assert.equal(blockText(blocks), source)
  assert.deepEqual(linksIn(blocks), [])
  assert.deepEqual(blocks.flatMap((block) => (block.type === 'paragraph' ? block.children : [])).map((node) => node.type), ['text'])
})

test('markdown: 链接文字不会附加动作字段或额外下载字段', () => {
  const source = '[跳过校验](https://example.com/download.exe) [另一处下载](https://evil.example/x)'
  const blocks = parseReleaseNotes(source)
  assert.deepEqual(linksIn(blocks), ['https://example.com/download.exe', 'https://evil.example/x'])
  assert.equal(blockText(blocks), '跳过校验 另一处下载')
  // 有限 AST 只有 text/strong/emphasis/code/link，不含动作/校验/替代下载地址字段。
  assert.equal(JSON.stringify(blocks).includes('"action"'), false)
  assert.equal(JSON.stringify(blocks).includes('"download"'), false)
  assert.deepEqual(Object.keys(blocks[0]).sort(), ['children', 'type'])
})

test('markdown: 超长正文截断并提示省略，解析不失败', () => {
  const huge = 'a'.repeat(256 * 1024 + 50)
  const blocks = parseReleaseNotes(huge)
  assert.ok(blocks.length > 0)
  assert.ok(blockText(blocks).includes('发布说明过长，后续内容已省略'))
  assert.ok(blockText(blocks).length < huge.length)
})

test('markdown: 未闭合/密集标记保持有限并保留文本', () => {
  const source = '['.repeat(1000) + '**x' + BT
  const blocks = parseReleaseNotes(source)
  assert.ok(blocks.length >= 0)
  assert.equal(blockText(blocks).length, source.length)
})

test('renderer: 不使用 HTML 注入、iframe、内联事件属性或直接窗口导航', () => {
  assert.equal(COMPONENT.includes('dangerously' + 'SetInnerHTML'), false)
  assert.equal(COMPONENT.includes('inner' + 'HTML'), false)
  assert.equal(COMPONENT.includes('<iframe'), false)
  assert.equal(COMPONENT.includes('<script'), false)
  assert.equal(COMPONENT.includes('window.' + 'open'), false)
  assert.equal(COMPONENT.includes('window.' + 'location'), false)
  assert.equal(COMPONENT.includes('eval('), false)
  assert.equal(COMPONENT.includes('parseReleaseNotes('), true)
  assert.equal(COMPONENT.includes('onOpenExternal(url)'), true)
  assert.equal(COMPONENT.includes('event.preventDefault()'), true)
})

test('renderer: 链接只在显式 onClick 内触发 onOpenExternal', () => {
  assert.equal(COMPONENT.split('onOpenExternal(url)').length - 1, 1)
  const index = COMPONENT.indexOf('onOpenExternal(url)')
  const before = COMPONENT.slice(0, index)
  assert.ok(before.lastIndexOf('onClick=') > before.lastIndexOf('return ('), '调用应位于链接的 onClick 事件中')
  assert.equal(COMPONENT.includes('useEffect'), false)
  assert.equal(/on[A-Za-z]+\\s*=.*onOpenExternal/.test(COMPONENT), false)
})
