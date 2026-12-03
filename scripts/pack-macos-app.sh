#!/usr/bin/env bash
# Package hauler.app for macOS from an already-built binary.
#
#   ./scripts/pack-macos-app.sh                      # -> ~/Applications
#   ./scripts/pack-macos-app.sh --out /Applications  # system-wide
#   ./scripts/pack-macos-app.sh --bin target/release/hauler --work-dir ~/Downloads/hauler
#
# macOS only: the icon goes through iconutil, and the bundle is signed ad-hoc
# so a locally built app does not get re-verified on every launch.
#
# Two details in the generated wrapper are load-bearing:
#   1. the bare binary prints help when given no subcommand, but a double-click
#      means "show the window", so the wrapper always appends `gui`;
#   2. launched from Finder the working directory is `/`, where the default
#      ./downloads cannot be created, so the wrapper pins --dir explicitly.
set -euo pipefail

cd "$(dirname "$0")/.."

BIN="target/release/hauler"
OUT="$HOME/Applications"
WORK_DIR="$HOME/Downloads/hauler"

while [ $# -gt 0 ]; do
  case "$1" in
    --bin) BIN="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --work-dir) WORK_DIR="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

[ "$(uname -s)" = "Darwin" ] || { echo "macOS only" >&2; exit 1; }
[ -x "$BIN" ] || { echo "no built binary at $BIN (run cargo build --release --features full)" >&2; exit 1; }
command -v iconutil >/dev/null || { echo "missing iconutil" >&2; exit 1; }

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
APP="$OUT/hauler.app"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Icon: macOS expects margin around the artwork, so the square tile is scaled to
# 824/1024 and centred. Without this the app looks oversized next to system icons.
mkdir -p "$TMP/AppIcon.iconset"
python3 - "$TMP/AppIcon.iconset" <<'PY'
import sys
from PIL import Image

dest = sys.argv[1]
src = Image.open("assets/logo-512.png").convert("RGBA")
canvas = Image.new("RGBA", (1024, 1024), (0, 0, 0, 0))
inner = src.resize((824, 824), Image.LANCZOS)
canvas.paste(inner, (100, 100), inner)

for px, name in [(16, "icon_16x16"), (32, "icon_16x16@2x"), (32, "icon_32x32"),
                 (64, "icon_32x32@2x"), (128, "icon_128x128"), (256, "icon_128x128@2x"),
                 (256, "icon_256x256"), (512, "icon_256x256@2x"), (512, "icon_512x512"),
                 (1024, "icon_512x512@2x")]:
    canvas.resize((px, px), Image.LANCZOS).save(f"{dest}/{name}.png")
PY
iconutil -c icns "$TMP/AppIcon.iconset" -o "$TMP/AppIcon.icns"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/hauler-bin"
chmod +x "$APP/Contents/MacOS/hauler-bin"
cp "$TMP/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/MacOS/hauler" <<SH
#!/bin/bash
exec "\$(cd "\$(dirname "\$0")" && pwd)/hauler-bin" --dir "$WORK_DIR" gui "\$@"
SH
chmod +x "$APP/Contents/MacOS/hauler"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>               <string>hauler</string>
  <key>CFBundleDisplayName</key>        <string>hauler</string>
  <key>CFBundleIdentifier</key>         <string>com.rmbg58.hauler</string>
  <key>CFBundleExecutable</key>         <string>hauler</string>
  <key>CFBundleIconFile</key>           <string>AppIcon</string>
  <key>CFBundlePackageType</key>        <string>APPL</string>
  <key>CFBundleShortVersionString</key> <string>$VERSION</string>
  <key>CFBundleVersion</key>            <string>$VERSION</string>
  <key>LSMinimumSystemVersion</key>     <string>11.0</string>
  <key>NSHighResolutionCapable</key>    <true/>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP" 2>/dev/null || echo "codesign skipped"
echo "$APP"
