#!/usr/bin/env bash
# run-e2e.sh — 沙箱/包装模式下的一键黑盒验收：准备夹具 -> 启动 launcher -> CLI 冒烟 -> node e2e 断言 -> 清理。
# 说明：本沙箱中 Node child_process 创建子进程会被 EPERM 拒绝，故由 bash 负责启动/清理进程，
#       tests/e2e.mjs 以 --attach 模式执行 HTTP/SSE 断言；正常桌面环境可直接 node tests/e2e.mjs。
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
BIN="$ROOT/target/debug/dsh-web-launcher.exe"
DIR="$ROOT/0-AI-WorkSpace/tmp/e2e-run"
DIRW="$(cygpath -w "$DIR")"
API_PORT=17987
BASE="http://127.0.0.1:$API_PORT"

if [ ! -x "$BIN" ]; then
  echo "缺少可执行文件 $BIN，请先 cargo build --offline" >&2
  exit 2
fi

PREP="$(node tests/e2e.mjs --prepare "$DIRW")" || { echo "prepare 失败" >&2; exit 2; }
echo "prepared: $PREP"
if [ ! -f "$DIR/env.sh" ]; then echo "缺少 $DIR/env.sh" >&2; exit 2; fi
# shellcheck disable=SC1091
. "$DIR/env.sh"
mkdir -p "$DIR/cli"

echo "== 启动 launcher（serve --api-port $API_PORT --no-window --config $E2E_CONFIG）"
env "ProgramFiles=$E2E_PROGRAMFILES" "ProgramFiles(x86)=$E2E_PROGRAMFILES" "LocalAppData=$E2E_LOCALAPPDATA" \
  "$BIN" serve --api-port "$API_PORT" --no-window --config "$E2E_CONFIG" < /dev/null > "$DIR/launcher.stdout.log" 2> "$DIR/launcher.stderr.log" &
LPID=$!
echo "launcher bash pid=$LPID"

wait_health() {
  node -e '
    const base = process.argv[1];
    (async () => {
      const deadline = Date.now() + 15000;
      while (Date.now() < deadline) {
        try { const r = await fetch(base + "/api/health", { signal: AbortSignal.timeout(800) }); if (r.ok) process.exit(0); } catch {}
        await new Promise(r => setTimeout(r, 150));
      }
      process.exit(1);
    })();
  ' "$BASE"
}
if ! wait_health; then
  echo "launcher 启动失败或健康检查超时" >&2
  echo "--- launcher.stdout.log"; cat "$DIR/launcher.stdout.log" 2>/dev/null | tail -30
  echo "--- launcher.stderr.log"; cat "$DIR/launcher.stderr.log" 2>/dev/null | tail -30
  kill "$LPID" 2>/dev/null
  exit 2
fi

run_cli() {
  key="$1"; shift
  "$BIN" "$@" > "$DIR/cli/$key.out" 2> "$DIR/cli/$key.err"
  echo $? > "$DIR/cli/$key.code"
}
echo "== CLI 冒烟"
run_cli version --version
run_cli help --help
run_cli status status --api-port "$API_PORT"
run_cli status_no_server status --api-port 17999
run_cli config_path config path --config "$E2E_CLI_CONFIG"
run_cli config_get_profile config get profile --config "$E2E_CLI_CONFIG"
run_cli config_get_port config get port --config "$E2E_CLI_CONFIG"
run_cli config_set_port config set port 31999 --config "$E2E_CLI_CONFIG" --api-port 17999
run_cli config_get_port_after config get port --config "$E2E_CLI_CONFIG"
run_cli config_set_trusted config set trustedHosts '["a.test","b.test"]' --config "$E2E_CLI_CONFIG" --api-port 17999
run_cli config_get_trusted config get trustedHosts --config "$E2E_CLI_CONFIG"
run_cli config_set_invalid config set port 70000 --config "$E2E_CLI_CONFIG" --api-port 17999

echo "== 执行 e2e 断言（attach 模式）"
node tests/e2e.mjs --attach --dir "$DIRW" --api-port "$API_PORT"
E2E_CODE=$?

echo "== 清理"
# 再确保 dsh 已停止（e2e 末尾通常已 stop）
node -e 'fetch(process.argv[1] + "/api/stop", { method: "POST", signal: AbortSignal.timeout(3000) }).catch(() => {}).finally(() => process.exit(0))' "$BASE"
sleep 0.4
kill "$LPID" 2>/dev/null
sleep 0.4
# 清理可能残留的 fake-dsh 进程（从 fake-dsh.log 取 pid，用 MSYS kill 尝试）
if [ -f "$DIR/fake-dsh.log" ]; then
  PIDS="$(node -e '
    const fs = require("fs");
    const lines = fs.readFileSync(process.argv[1], "utf8").split(/\r?\n/).filter(Boolean);
    const pids = new Set();
    for (const l of lines) { try { const o = JSON.parse(l); if (o.pid && (o.event === "start" || o.event === "ready")) pids.add(o.pid); } catch {} }
    console.log([...pids].join(" "));
  ' "$DIRW\\fake-dsh.log" 2>/dev/null)"
  for p in $PIDS; do kill -9 "$p" 2>/dev/null || true; done
fi
echo "e2e exit code: $E2E_CODE"
if [ "$E2E_CODE" != "0" ]; then
  echo "--- launcher.stdout.log (tail)"; tail -15 "$DIR/launcher.stdout.log" 2>/dev/null
  echo "--- launcher.stderr.log (tail)"; tail -15 "$DIR/launcher.stderr.log" 2>/dev/null
fi
exit "$E2E_CODE"
