#!/usr/bin/env bash
# macOS 双击入口：在访达中双击本文件，即可调用 scripts/build-release.mjs 构建并打包 zip。
# 也可在终端执行：./build-release.command [--skip-build]
set -uo pipefail

cd "$(dirname "$0")" || exit 1

if ! command -v node >/dev/null 2>&1; then
  echo "[错误] 未找到 node，请先安装 Node.js 20+ 并加入 PATH。" >&2
  echo "按回车键关闭窗口…"
  read -r _ || true
  exit 1
fi

node scripts/build-release.mjs "$@"
status=$?
echo
if [[ $status -eq 0 ]]; then
  echo "[完成] 发行包已生成到 release/ 目录。"
else
  echo "[失败] 构建失败（退出码 $status）。" >&2
fi

# 双击运行时保留窗口，方便查看构建结果；非交互场景不等待。
if [[ -t 0 ]]; then
  echo
  echo "按回车键关闭窗口…"
  read -r _ || true
fi
exit $status
