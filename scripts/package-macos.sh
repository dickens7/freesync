#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CARGO_BIN="${CARGO_BIN:-$HOME/.cargo/bin/cargo}"
if ! command -v "$CARGO_BIN" >/dev/null 2>&1 && [ ! -x "$CARGO_BIN" ]; then
  CARGO_BIN="$(command -v cargo)"
fi

BUILD_ID="${FREESYNC_BUILD_ID:-$(date -u +%Y%m%d)}"
ARCH="$(uname -m)"
if [ "$ARCH" = "arm64" ]; then
  ARCH="aarch64"
fi
OUT_NAME="macos-${ARCH}-${BUILD_ID}"
OUT_DIR="$ROOT_DIR/dist/$OUT_NAME"
APP_DIR="$OUT_DIR/FreeSync.app"

"$CARGO_BIN" build --locked --release --workspace

rm -rf "$OUT_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources" "$OUT_DIR/docs"
cp target/release/freesync-ui "$OUT_DIR/freesync-ui"
cp target/release/freesyncd "$OUT_DIR/freesyncd"
cp target/release/freesync-ui "$APP_DIR/Contents/MacOS/FreeSync"
cp target/release/freesyncd "$APP_DIR/Contents/MacOS/freesyncd"
cp README.md LICENSE scripts/Start-FreeSync.command "$OUT_DIR/"
cp docs/*.md "$OUT_DIR/docs/"

if [ -f assets/FreeSync.icns ]; then
  cp assets/FreeSync.icns "$APP_DIR/Contents/Resources/FreeSync.icns"
fi
if [ -f assets/freesync-icon-concept.png ]; then
  cp assets/freesync-icon-concept.png "$APP_DIR/Contents/Resources/FreeSync.png"
fi

cat > "$APP_DIR/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key>
    <string>FreeSync</string>
    <key>CFBundleExecutable</key>
    <string>FreeSync</string>
    <key>CFBundleIconFile</key>
    <string>FreeSync</string>
    <key>CFBundleIconName</key>
    <string>FreeSync</string>
    <key>CFBundleIdentifier</key>
    <string>com.freesync.desktop</string>
    <key>CFBundleName</key>
    <string>FreeSync</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>0.1.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
</dict>
</plist>
PLIST

if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "$APP_DIR"
fi

TAR_ARCHIVE="$ROOT_DIR/dist/freesync-$BUILD_ID-macos-$ARCH.tar.gz"
ZIP_ARCHIVE="$ROOT_DIR/dist/freesync-$BUILD_ID-macos-$ARCH.zip"
rm -f "$TAR_ARCHIVE" "$ZIP_ARCHIVE"
COPYFILE_DISABLE=1 tar -czf "$TAR_ARCHIVE" -C "$ROOT_DIR/dist" "$OUT_NAME"
(cd "$ROOT_DIR/dist" && zip -qr "freesync-$BUILD_ID-macos-$ARCH.zip" "$OUT_NAME")

echo "macOS package: $OUT_DIR"
echo "tar.gz: $TAR_ARCHIVE"
echo "zip: $ZIP_ARCHIVE"
