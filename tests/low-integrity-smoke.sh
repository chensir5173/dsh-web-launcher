#!/usr/bin/env bash
# low-integrity-smoke.sh — 低完整性（Low Mandatory Level）退化/降级冒烟包装器。
# 背景：低完整性下 WebView2 会崩溃（msedge.dll 0x80000003），启动器不得尝试创建 WebView2；
#       运维/测试应看到中文低完整性警告与系统日志（提示手动在浏览器打开 URL），POST /api/open 任意 mode 返回 409 中文错误且不自动启动浏览器。
# 沙箱里 Node child_process 被 EPERM：由 bash 启动 PowerShell 窗口/进程助手（tests/win-gui-helper.ps1），
# node tests/low-integrity-smoke.mjs --attach 经文件 spool RPC 控制助手（launcher 启动、进程/窗口/事件日志查询、清理）。
# 用法：bash tests/low-integrity-smoke.sh [--bin <exe>]   （默认 target/release/dsh-web-launcher.exe）
# 退出码：0 全部 PASS；1 存在 FAIL；2 环境/准备错误（如当前不是低完整性环境）。
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
BIN="${LOW_SMOKE_BIN:-}"
if [ -z "$BIN" ]; then BIN="$ROOT/target/release/dsh-web-launcher.exe"; fi
if [ "$#" -ge 2 ] && [ "$1" = "--bin" ]; then BIN="$2"; shift 2; fi
case "$BIN" in
  [A-Za-z]:/*|[A-Za-z]:\\*) ;;
  /*) ;;
  *) BIN="$ROOT/$BIN" ;;
esac
if [ ! -f "$BIN" ]; then echo "缺少可执行文件 $BIN（先 cargo build --offline 或 --bin 指定）" >&2; exit 2; fi
BINW="$(cygpath -w "$BIN")"

# 环境守卫：本脚本专门验证低完整性降级路径；在 Medium 及以上运行会因前提不满足而失去意义。
WINWHOAMI="/c/Windows/System32/whoami.exe"
if [ -x "$WINWHOAMI" ]; then
  IG_LINE="$("$WINWHOAMI" /groups 2>/dev/null | grep -E 'Mandatory Label' | head -n 1)"
  if ! printf '%s' "$IG_LINE" | grep -Eq 'Low Mandatory Level|Untrusted Mandatory Level|S-1-16-4096'; then
    echo "当前环境不是低完整性（$IG_LINE），无法验证低完整性回退；请在低完整性环境运行；中等完整性请运行 bash tests/run-gui-smoke.sh" >&2
    exit 2
  fi
fi

DIR="$ROOT/0-AI-WorkSpace/tmp/low-integrity-run"
DIRW="$(cygpath -w "$DIR")"
echo "== 低完整性冒烟二进制：$BINW"
if command -v sha256sum >/dev/null 2>&1; then echo "== 二进制 sha256：$(sha256sum "$BIN" | awk '{print $1}')"; fi
echo "== 低完整性守卫通过：${IG_LINE:-unknown}"
PREP="$(node tests/low-integrity-smoke.mjs --prepare "$DIRW" --bin "$BINW" --api-port 17998 --dsh-port 31998)" || { echo "prepare 失败" >&2; exit 2; }
echo "prepared: $PREP"
if [ ! -f "$DIR/env.sh" ]; then echo "缺少 $DIR/env.sh" >&2; exit 2; fi
# shellcheck disable=SC1091
. "$DIR/env.sh"

echo "== 启动 PowerShell 窗口/进程助手（spool: $DIRW/spool）"
env "ProgramFiles=$LOW_PROGRAMFILES" "ProgramFiles(x86)=$LOW_PROGRAMFILES" "LocalAppData=$LOW_LOCALAPPDATA" powershell -NoProfile -ExecutionPolicy Bypass -File tests/win-gui-helper.ps1 -Spool "$DIRW/spool" < /dev/null > "$DIR/helper.stdout.log" 2> "$DIR/helper.stderr.log" &
HPID=$!
echo "helper bash pid=$HPID"
echo "== 执行低完整性冒烟断言（attach 模式）"
node tests/low-integrity-smoke.mjs --attach --dir "$DIRW" --bin "$BINW" --api-port 17998 --dsh-port 31998
CODE=$?

echo "== wrapper 兜底清理"
PIDS="$(node -e '
  const fs = require("fs");
  const out = new Set();
  try { const j = JSON.parse(fs.readFileSync(process.argv[1], "utf8")); for (const p of (j.pids || [])) out.add(Number(p)); } catch {}
  try {
    const lines = fs.readFileSync(process.argv[2], "utf8").split(/\r?\n/).filter(Boolean);
    for (const l of lines) { try { const o = JSON.parse(l); if (o.event === "start" && o.pid) out.add(Number(o.pid)); } catch {} }
  } catch {}
  console.log([...out].join(" "));
' "$DIRW/pids.json" "$DIRW/fake-dsh.log" 2>/dev/null)"
for p in $PIDS; do
  powershell -NoProfile -Command "Stop-Process -Id $p -Force -ErrorAction SilentlyContinue" >/dev/null 2>&1 || true
done
kill "$HPID" 2>/dev/null || true

echo "== 低完整性冒烟退出码：$CODE"
if [ "$CODE" != "0" ]; then
  echo "--- helper.stderr.log (tail)"; tail -20 "$DIR/helper.stderr.log" 2>/dev/null
  echo "--- launcher.stderr.log (tail)"; tail -30 "$DIR/launcher.stderr.log" 2>/dev/null
  echo "--- launcher.stdout.log (tail)"; tail -15 "$DIR/launcher.stdout.log" 2>/dev/null
  echo "--- low-report.json (summary)"; node -e 'try{const r=require(process.argv[1]); console.log(JSON.stringify({integrity:r.integrity,total:r.total,passed:r.passed,failed:r.failed,skipped:r.skipped,warnings:r.warnings,failedTests:(r.results||[]).filter(x=>x.status==="FAIL").map(x=>({id:x.id,error:x.error,expected:x.expected,actual:x.actual})),skippedTests:(r.results||[]).filter(x=>x.status==="SKIP").map(x=>({id:x.id,reason:x.reason}))},null,2));}catch(e){console.log("no report: "+e.message)}' "$DIRW/low-report.json" 2>/dev/null
fi
exit "$CODE"
