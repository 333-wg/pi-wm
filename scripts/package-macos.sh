#!/usr/bin/env bash
set -euo pipefail

# Package Pi-Wm pure-Rust desktop & CLI for macOS (.app, .dmg, portable .zip, and .sha256).
# Usage:
#   ./scripts/package-macos.sh [--arch arm64|x64] [--target-dir <path>] [--skip-build]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

ARCH=""
TARGET_TRIPLE=""
SKIP_BUILD=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch)
      ARCH="${2:-}"
      shift 2
      ;;
    --target)
      TARGET_TRIPLE="${2:-}"
      shift 2
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ -z "$ARCH" ]]; then
  RAW_ARCH="$(uname -m)"
  case "$RAW_ARCH" in
    arm64|aarch64) ARCH="arm64" ;;
    x86_64|amd64)  ARCH="x64" ;;
    *) echo "Unsupported macOS architecture: $RAW_ARCH" >&2; exit 1 ;;
  esac
fi

if [[ -z "$TARGET_TRIPLE" ]]; then
  case "$ARCH" in
    arm64) TARGET_TRIPLE="aarch64-apple-darwin" ;;
    x64)   TARGET_TRIPLE="x86_64-apple-darwin" ;;
    *) echo "Unsupported --arch: $ARCH (expected arm64 or x64)" >&2; exit 1 ;;
  esac
fi

VERSION="$(awk '
  /^\[workspace\.package\]/ { in_ws=1; next }
  /^\[/ { in_ws=0 }
  in_ws && /^version[[:space:]]*=/ {
    gsub(/.*=[[:space:]]*"/, "", $0);
    gsub(/".*/, "", $0);
    print $0;
    exit
  }
' "$ROOT_DIR/Cargo.toml")"
VERSION="${VERSION:-0.2.0}"

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.0}"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "Building Pi-Wm v${VERSION} for macOS (${TARGET_TRIPLE}, minOS ${MACOSX_DEPLOYMENT_TARGET})..."
  (cd "$ROOT_DIR" && cargo build --release --target "$TARGET_TRIPLE" -p wuming-desktop -p wuming-cli)
fi

BIN_DIR="$ROOT_DIR/target/$TARGET_TRIPLE/release"
if [[ ! -f "$BIN_DIR/wuming-desktop" ]]; then
  BIN_DIR="$ROOT_DIR/target/release"
fi
if [[ ! -f "$BIN_DIR/wuming-desktop" || ! -f "$BIN_DIR/wuming" ]]; then
  echo "Compiled binaries not found in $BIN_DIR" >&2
  exit 1
fi

DIST_DIR="$ROOT_DIR/dist"
STAGE_DIR="$DIST_DIR/macos-${ARCH}-stage"
APP_DIR="$STAGE_DIR/Pi-Wm.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

rm -rf "$STAGE_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR" "$DIST_DIR"

cp "$BIN_DIR/wuming-desktop" "$MACOS_DIR/wuming-desktop"
cp "$BIN_DIR/wuming" "$MACOS_DIR/wuming"
chmod +x "$MACOS_DIR/wuming-desktop" "$MACOS_DIR/wuming"

EXPECTED_LIPO_ARCH="x86_64"
if [[ "$ARCH" == "arm64" ]]; then
  EXPECTED_LIPO_ARCH="arm64"
fi
if command -v lipo >/dev/null 2>&1; then
  for bin in "$MACOS_DIR/wuming-desktop" "$MACOS_DIR/wuming"; do
    ACTUAL_ARCHS="$(lipo -archs "$bin")"
    echo "Verified binary arch ($(basename "$bin")): $ACTUAL_ARCHS"
    if [[ "$ACTUAL_ARCHS" != *"$EXPECTED_LIPO_ARCH"* ]]; then
      echo "ERROR: Expected $EXPECTED_LIPO_ARCH in $bin, got $ACTUAL_ARCHS" >&2
      exit 1
    fi
  done
fi

cp "$ROOT_DIR/README.md" "$RESOURCES_DIR/README.md"
if [[ -f "$ROOT_DIR/THIRD_PARTY_NOTICES.md" ]]; then
  cp "$ROOT_DIR/THIRD_PARTY_NOTICES.md" "$RESOURCES_DIR/THIRD_PARTY_NOTICES.md"
fi
if [[ -f "$ROOT_DIR/LICENSE" ]]; then
  cp "$ROOT_DIR/LICENSE" "$RESOURCES_DIR/LICENSE"
fi

# Generate macOS .icns icon from assets/wuming-clover.png using built-in sips + iconutil
ICON_PNG="$ROOT_DIR/assets/wuming-clover.png"
if [[ -f "$ICON_PNG" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ICONSET_DIR="$STAGE_DIR/AppIcon.iconset"
  mkdir -p "$ICONSET_DIR"
  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$ICON_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$ICON_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICONSET_DIR" -o "$RESOURCES_DIR/AppIcon.icns"
  rm -rf "$ICONSET_DIR"
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>Pi-Wm</string>
  <key>CFBundleExecutable</key>
  <string>wuming-desktop</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>com.piwm.desktop.rust</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Pi-Wm</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSPrincipalClass</key>
  <string>NSApplication</string>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsLocalNetworking</key>
    <true/>
  </dict>
  <key>NSMicrophoneUsageDescription</key>
  <string>Pi-Wm 需要访问麦克风以支持语音对话与 Pi-Dive 语音控制。</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>Pi-Wm 需要屏幕录制权限以在您授权时通过 Pi-Dive 感知屏幕画面。</string>
  <key>NSAccessibilityUsageDescription</key>
  <string>Pi-Wm 需要辅助功能权限以支持 Pi-Dive 后台无干扰操控与急停监听。</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>Pi-Wm 需要系统事件权限以支持打开项目文件夹与切换已打开窗口。</string>
</dict>
</plist>
EOF

# Ad-hoc sign so macOS Gatekeeper / TCC permissions bind consistently to the app bundle
if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "$APP_DIR"
  codesign --verify --deep --strict "$APP_DIR"
fi

PREFIX="Pi-Wm-${VERSION}-mac-${ARCH}"
ZIP_PATH="$DIST_DIR/${PREFIX}.zip"
DMG_PATH="$DIST_DIR/${PREFIX}.dmg"
SHA_PATH="$DIST_DIR/${PREFIX}.sha256"

rm -f "$ZIP_PATH" "$DMG_PATH" "$SHA_PATH"

echo "Creating portable ZIP: $ZIP_PATH"
ditto -c -k --sequesterRsrc --keepParent "$APP_DIR" "$ZIP_PATH"

echo "Creating DMG installer: $DMG_PATH"
DMG_ROOT="$STAGE_DIR/dmg-root"
mkdir -p "$DMG_ROOT"
cp -R "$APP_DIR" "$DMG_ROOT/Pi-Wm.app"
ln -s /Applications "$DMG_ROOT/Applications"
DMG_OK=0
for attempt in 1 2 3; do
  rm -f "$DMG_PATH"
  if hdiutil create -volname "Pi-Wm ${VERSION}" -srcfolder "$DMG_ROOT" -ov -format UDZO "$DMG_PATH" >/dev/null; then
    DMG_OK=1
    break
  fi
  echo "hdiutil create attempt ${attempt} failed (likely transient Spotlight lock); retrying..." >&2
  sleep 3
done
if [[ "$DMG_OK" -ne 1 ]]; then
  echo "hdiutil create failed after 3 attempts" >&2
  exit 1
fi

(cd "$DIST_DIR" && shasum -a 256 "$(basename "$DMG_PATH")" "$(basename "$ZIP_PATH")" > "$(basename "$SHA_PATH")")

rm -rf "$STAGE_DIR"

echo "=== macOS (${ARCH}) Release Artifacts Ready ==="
ls -lh "$DMG_PATH" "$ZIP_PATH" "$SHA_PATH"
cat "$SHA_PATH"
