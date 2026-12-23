#!/usr/bin/env bash
# macOS 打包脚本：把 release 可执行文件打成带图标、可双击启动的 .app。
# 输出：release/dsh-web-launcher-<版本>-macos/DSH Web Launcher.app
#      release/dsh-web-launcher-<版本>-macos-<arch>.zip（arch：arm64 / x64）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "此脚本只能在 macOS 上运行" >&2
  exit 1
fi

VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)"
if [[ -z "$VERSION" ]]; then
  echo "无法从 Cargo.toml 读取版本号" >&2
  exit 1
fi

if [[ ! -f web/dist/index.html ]]; then
  echo "缺少 web/dist/index.html，请先执行：cd web && npm ci && npm run build" >&2
  exit 1
fi

# SKIP_BUILD=1 时复用已有 release 产物，无需 cargo。
REQUIRED_TOOLS="sips iconutil plutil ditto"
if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  REQUIRED_TOOLS="cargo ${REQUIRED_TOOLS}"
fi
for tool in $REQUIRED_TOOLS; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    if [[ "$tool" == "cargo" ]]; then
      echo "缺少 macOS 打包所需命令：cargo（请安装 Rust 工具链 https://rustup.rs ，并确认 ~/.cargo/bin 在 PATH 中）" >&2
    else
      echo "缺少 macOS 打包所需命令：$tool" >&2
    fi
    exit 1
  fi
done

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  cargo build --release
fi

BIN="target/release/dsh-web-launcher"
if [[ ! -x "$BIN" ]]; then
  echo "缺少 release 可执行文件：$BIN（去掉 SKIP_BUILD=1 重新打包）" >&2
  exit 1
fi

OUT="release/dsh-web-launcher-${VERSION}-macos"
APP="$OUT/DSH Web Launcher.app"
ICON_SRC="design/brand-icon.png"

if [[ ! -f "$ICON_SRC" ]]; then
  echo "缺少应用图标源文件：$ICON_SRC" >&2
  exit 1
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/dsh-web-launcher"
chmod +x "$APP/Contents/MacOS/dsh-web-launcher"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# design/brand-icon.png (1024x1024) -> AppIcon.icns
ICONSET_TMP="$(mktemp -d "${TMPDIR:-/tmp}/dsh-web-launcher.iconset.XXXXXX")"
ICONSET_DIR="$ICONSET_TMP/AppIcon.iconset"
mkdir -p "$ICONSET_DIR"
cleanup() { rm -rf "$ICONSET_TMP"; }
trap cleanup EXIT

make_icon() {
  local size="$1" name="$2"
  sips -z "$size" "$size" "$ICON_SRC" --out "$ICONSET_DIR/$name" >/dev/null
}
make_icon 16 icon_16x16.png
make_icon 32 icon_16x16@2x.png
make_icon 32 icon_32x32.png
make_icon 64 icon_32x32@2x.png
make_icon 128 icon_128x128.png
make_icon 256 icon_128x128@2x.png
make_icon 256 icon_256x256.png
make_icon 512 icon_256x256@2x.png
make_icon 512 icon_512x512.png
make_icon 1024 icon_512x512@2x.png
iconutil -c icns "$ICONSET_DIR" -o "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>zh_CN</string>
  <key>CFBundleDisplayName</key><string>DSH Web Launcher</string>
  <key>CFBundleExecutable</key><string>dsh-web-launcher</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIdentifier</key><string>com.dsh.web-launcher</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>DSH Web Launcher</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsLocalNetworking</key><true/>
    <key>NSAllowsArbitraryLoadsInWebContent</key><true/>
  </dict>
</dict>
</plist>
PLIST

cp README.md "$OUT/README.md"

plutil -lint "$APP/Contents/Info.plist"

# 本机使用不需要开发者证书，但加一个 ad-hoc 签名可避免部分系统校验报错。
if command -v codesign >/dev/null 2>&1; then
  codesign --force --sign - "$APP"
  codesign --verify --deep --strict "$APP"
else
  echo "警告：未找到 codesign，跳过 ad-hoc 签名" >&2
fi

REPORTED="$("$APP/Contents/MacOS/dsh-web-launcher" --version)"
if [[ "$REPORTED" != *"$VERSION"* ]]; then
  echo "版本校验失败：Cargo.toml=$VERSION，可执行文件报告：$REPORTED" >&2
  exit 1
fi

echo "OK: $APP"
echo "版本: $VERSION ($REPORTED)"
echo "启动: open \"$APP\""

# 生成发行 zip：zip 根为 DSH Web Launcher.app，保留符号链接、权限与签名。
RAW_ARCH="$(uname -m)"
case "$RAW_ARCH" in
  arm64|aarch64) ARCH="arm64" ;;
  x86_64|amd64) ARCH="x64" ;;
  *) ARCH="$RAW_ARCH" ;;
esac
ZIP="release/dsh-web-launcher-${VERSION}-macos-${ARCH}.zip"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
if [[ ! -s "$ZIP" ]]; then
  echo "zip 生成失败：$ZIP" >&2
  exit 1
fi
echo "ZIP: $ZIP"
