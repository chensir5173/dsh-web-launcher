import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useLauncher, type LogFilter } from '../state/LauncherContext'
import { LOG_STREAM_LABELS, formatClock, logStreamLabel } from '../lib/format'
import { copyText, formatNumber } from '../lib/utils'
import { Icon } from './Icon'

const MAX_RENDER = 2000
const FILTERS: { value: LogFilter; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'stdout', label: LOG_STREAM_LABELS.stdout },
  { value: 'stderr', label: LOG_STREAM_LABELS.stderr },
  { value: 'system', label: LOG_STREAM_LABELS.system },
  { value: 'upgrade', label: LOG_STREAM_LABELS.upgrade },
]

function logTs(ts: string): string {
  return formatClock(ts, '—')
}

function LogBar({ onExpand }: { onExpand: () => void }) {
  const { logs, logTotal, connected, connectionLost } = useLauncher()
  const last = logs.length > 0 ? logs[logs.length - 1] : null
  return (
    <div className="logbar">
      <button
        type="button"
        className="logbar-main"
        onClick={onExpand}
        aria-label="展开运行日志"
        title="展开运行日志"
      >
        <Icon name="terminal" />
        <span className="name">运行日志</span>
        <span className={'logbadge' + (connected ? '' : ' off')}>
          <span className="dot" aria-hidden="true" />
          {connected ? '实时' : connectionLost ? '连接中断' : '连接中'}
        </span>
        <span className="meta">{formatNumber(logTotal)} 行</span>
        <span className="last">{last ? last.text : '暂无日志输出'}</span>
      </button>
      <button type="button" className="expand" onClick={onExpand} aria-label="展开日志窗口">
        展开日志
        <Icon name="chevron-up" />
      </button>
    </div>
  )
}

function LogPanel() {
  const {
    logs,
    logTotal,
    logFilter,
    setLogFilter,
    logAutoScroll,
    setLogAutoScroll,
    logScrollSignal,
    requestLogScrollBottom,
    clearLogs,
    closeLogs,
    connected,
    connectionLost,
    pushToast,
  } = useLauncher()
  const consoleRef = useRef<HTMLDivElement | null>(null)
  const [pinned, setPinned] = useState(true)

  const filtered = useMemo(
    () => (logFilter === 'all' ? logs : logs.filter((l) => l.stream === logFilter)),
    [logs, logFilter],
  )
  const visible = useMemo(() => filtered.slice(-MAX_RENDER), [filtered])
  const hiddenCount = filtered.length - visible.length

  const scrollToBottom = useCallback(() => {
    const el = consoleRef.current
    if (!el) return
    el.scrollTop = el.scrollHeight
  }, [])

  // 打开日志抽屉 / 侧栏点击时滚动到底部
  useEffect(() => {
    scrollToBottom()
  }, [logScrollSignal, scrollToBottom])

  useEffect(() => {
    scrollToBottom()
  }, [scrollToBottom])

  // 新日志到达时，如果处于跟随状态则滚到底部
  useEffect(() => {
    if (logAutoScroll && pinned) scrollToBottom()
  }, [logs, logFilter, visible.length, logAutoScroll, pinned, scrollToBottom])

  const handleScroll = () => {
    const el = consoleRef.current
    if (!el) return
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight
    const atBottom = distance <= 40
    if (atBottom !== pinned) setPinned(atBottom)
  }

  const handleFilter = (f: LogFilter) => {
    setLogFilter(f)
    setPinned(true)
    requestLogScrollBottom()
  }

  const handleJump = () => {
    setPinned(true)
    scrollToBottom()
  }

  const toggleAutoScroll = () => {
    const next = !logAutoScroll
    setLogAutoScroll(next)
    if (next) {
      setPinned(true)
      requestLogScrollBottom()
    }
  }

  const handleCopy = async () => {
    if (filtered.length === 0) {
      pushToast('info', '没有可复制的日志')
      return
    }
    const text = filtered
      .slice(-5000)
      .map((l) => '[' + logTs(l.ts) + '] [' + logStreamLabel(l.stream) + '] ' + l.text)
      .join('\n')
    const ok = await copyText(text)
    pushToast(ok ? 'success' : 'error', ok ? '已复制日志' : '复制失败，请手动选择日志文本复制')
  }

  const handleClear = async () => {
    if (typeof window !== 'undefined' && typeof window.confirm === 'function') {
      const ok = window.confirm('确定清空全部运行日志吗？此操作不可撤销。')
      if (!ok) return
    }
    await clearLogs()
  }

  return (
    <section className="logpanel" id="log-dock" aria-label="运行日志窗口">
      <div className="logpanel-head">
        <div className="logpanel-title">
          <Icon name="terminal" />
          <span>运行日志</span>
          <span className={'logbadge' + (connected ? '' : ' off')}>
            <span className="dot" aria-hidden="true" />
            {connected ? '实时' : connectionLost ? '连接中断' : '连接中'}
          </span>
        </div>
        <span className="meta">{formatNumber(logTotal)} 行</span>
        <div className="logpanel-controls">
          <div className="segmented" role="group" aria-label="日志过滤">
            {FILTERS.map((f) => (
              <button
                key={f.value}
                type="button"
                className={logFilter === f.value ? 'on' : undefined}
                aria-pressed={logFilter === f.value}
                onClick={() => handleFilter(f.value)}
              >
                {f.label}
              </button>
            ))}
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={logAutoScroll}
            className="autoscroll-btn"
            onClick={toggleAutoScroll}
            title="自动滚动到最新日志"
          >
            <span className="sw-mini" aria-hidden="true" />
            自动滚动
          </button>
          <button type="button" className="btn sm" onClick={handleCopy}>
            <Icon name="copy" />
            复制日志
          </button>
          <button type="button" className="btn sm ghost danger" onClick={handleClear}>
            <Icon name="x" />
            清空日志
          </button>
          <button type="button" className="btn sm" onClick={closeLogs}>
            <Icon name="chevron-down" />
            收起日志
          </button>
        </div>
      </div>
      <div className="logpanel-body">
        <div
          className="logconsole"
          ref={consoleRef}
          onScroll={handleScroll}
          role="log"
          aria-label="运行日志内容"
          tabIndex={0}
        >
          {visible.length === 0 ? (
            <div className="log-empty">
              {logTotal > 0 ? '当前筛选条件下没有日志' : '暂无日志输出'}
            </div>
          ) : (
            <>
              {hiddenCount > 0 && (
                <div className="log-trunc">
                  仅渲染最近 {MAX_RENDER} 行；当前筛选共 {formatNumber(filtered.length)} 行
                </div>
              )}
              {visible.map((line) => (
                <div key={line.seq} className={'logline ' + line.stream}>
                  <span className="ts">[{logTs(line.ts)}]</span>
                  <span className="tag">[{logStreamLabel(line.stream)}]</span>
                  <span className="txt">{line.text}</span>
                </div>
              ))}
            </>
          )}
        </div>
        {!pinned && (
          <button type="button" className="log-jump" onClick={handleJump}>
            <Icon name="chevron-down" />
            回到底部
          </button>
        )}
      </div>
    </section>
  )
}

export function LogDock() {
  const { logDrawerOpen, toggleLogs } = useLauncher()
  if (logDrawerOpen) return <LogPanel />
  return <LogBar onExpand={toggleLogs} />
}
