#!/usr/bin/env bash
# run-gui-smoke.sh — 桌面 GUI/WebView2 黑盒冒烟包装器。
# 沙箱里 Node child_process 会被 EPERM 拒绝：由 bash 启动 PowerShell 窗口/进程助手（tests/win-gui-helper.ps1），
# tests/gui-smoke.mjs 以 --attach 模式经文件 spool RPC 驱动助手完成起停进程、枚举/关闭窗口与断言。
# 用法：bash tests/run-gui-smoke.sh [--bin <exe>]   （默认 target/release/dsh-web-launcher.exe）
# 退出码：0 全部 PASS；1 有 FAIL；2 环境/准备错误；3 当前为低完整性环境（WebView2 不支持）——请改用 low-integrity-smoke。
# 低完整性守卫：低完整性（Low Mandatory Level / S-1-16-4096）下不启动 launcher/WebView2，直接输出明确提示并退出 3，绝不假通过；
# 中等及以上完整性才会真正启动桌面窗口并检查 WebView2 控制器日志。
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
BIN="${GUI_SMOKE_BIN:-}"
if [ -z "$BIN" ]; then BIN="$ROOT/target/release/dsh-web-launcher.exe"; fi
if [ "$#" -ge 2 ] && [ "$1" = "--bin" ]; then BIN="$2"; shift 2; fi
case "$BIN" in
  [A-Za-z]:/*|[A-Za-z]:\\*) ;;
  /*) ;;
  *) BIN="$ROOT/$BIN" ;;
esac
if [ ! -f "$BIN" ]; then echo "缺少可执行文件 $BIN（先 cargo build --offline 或 --bin 指定）" >&2; exit 2; fi
BINW="$(cygpath -w "$BIN")"

# 低完整性守卫：低完整性下 WebView2 必然失败，直接提示并退出 3，不启动任何进程。
WINWHOAMI="/c/Windows/System32/whoami.exe"
if [ -x "$WINWHOAMI" ]; then
  IG_LINE="$("$WINWHOAMI" /groups 2>/dev/null | grep -E 'Mandatory Label' | head -n 1)"
  if printf '%s' "$IG_LINE" | grep -Eq 'Low Mandatory Level|Untrusted Mandatory Level|S-1-16-4096'; then
    echo "低完整性环境不支持 WebView2 桌面窗口，请使用 low-integrity-smoke"
    echo "低完整性环境不支持 WebView2 桌面窗口，请使用 low-integrity-smoke" >&2
    exit 3
  fi
fi

DIR="$ROOT/0-AI-WorkSpace/tmp/gui-run"
DIRW="$(cygpath -w "$DIR")"
echo "== GUI 冒烟二进制：$BINW"
PREP="$(node tests/gui-smoke.mjs --prepare "$DIRW" --bin "$BINW" --api-port 17995)" || { echo "prepare 失败" >&2; exit 2; }
echo "prepared: $PREP"
if [ ! -f "$DIR/env.sh" ]; then echo "缺少 $DIR/env.sh" >&2; exit 2; fi
# shellcheck disable=SC1091
. "$DIR/env.sh"
echo "== 启动 PowerShell 窗口/进程助手（spool: $DIRW/spool）"
env "ProgramFiles=$GUI_PROGRAMFILES" "ProgramFiles(x86)=$GUI_PROGRAMFILES_X86" "LocalAppData=$GUI_LOCALAPPDATA" powershell -NoProfile -ExecutionPolicy Bypass -File tests/win-gui-helper.ps1 -Spool "$DIRW/spool" < /dev/null > "$DIR/helper.stdout.log" 2> "$DIR/helper.stderr.log" &
HPID=$!
echo "helper bash pid=$HPID"
echo "== 执行 GUI 冒烟断言（attach 模式）"
node tests/gui-smoke.mjs --attach --dir "$DIRW" --bin "$BINW" --api-port 17995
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
echo "== GUI 冒烟退出码：$CODE"
if [ "$CODE" != "0" ]; then
  echo "--- helper.stderr.log (tail)"; tail -20 "$DIR/helper.stderr.log" 2>/dev/null
  echo "--- launcher.stderr.log (tail)"; tail -20 "$DIR/launcher.stderr.log" 2>/dev/null
  echo "--- gui-report.json (summary)"; node -e 'try{const r=require(process.argv[1]); console.log(JSON.stringify({total:r.total,passed:r.passed,failed:r.failed,skipped:r.skipped,failedTests:(r.results||[]).filter(x=>x.status==="FAIL").map(x=>({id:x.id,error:x.error,expected:x.expected,actual:x.actual}))},null,2));}catch(e){console.log("no report: "+e.message)}' "$DIRW/gui-report.json" 2>/dev/null
fi
exit "$CODE"
