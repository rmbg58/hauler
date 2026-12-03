#!/usr/bin/env bash
# Regenerate every raster icon from assets/logo.svg.
#
# Requires: rsvg-convert (brew install librsvg) and python3 with Pillow.
# Run from anywhere; paths are resolved relative to the repo root.
#
#   16 px comes from logo-16.svg, not logo.svg -- see the comment in that file.
set -euo pipefail

cd "$(dirname "$0")/.."

command -v rsvg-convert >/dev/null || { echo "missing rsvg-convert" >&2; exit 1; }

for s in 512 256 128 64 32; do
  rsvg-convert -w "$s" -h "$s" assets/logo.svg -o "assets/logo-$s.png"
done
rsvg-convert -w 16 -h 16 assets/logo-16.svg -o assets/logo-16.png

# Windows executable icon: 16 and 32 are the sizes Explorer actually uses in
# list and detail views, 256 is the large-tile view.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
rsvg-convert -w 16 -h 16 assets/logo-16.svg -o "$tmp/16.png"
for s in 32 48 64 128 256; do
  rsvg-convert -w "$s" -h "$s" assets/logo.svg -o "$tmp/$s.png"
done

python3 - "$tmp" <<'PY'
import struct, sys
from pathlib import Path
from PIL import Image

tmp = Path(sys.argv[1])
frames = [(s, (tmp / f"{s}.png").read_bytes()) for s in (16, 32, 48, 64, 128, 256)]

# ICO container: 6-byte header, one 16-byte directory entry per frame, then the
# PNG payloads. Directory width/height are 0 for 256.
out = bytearray(struct.pack("<HHH", 0, 1, len(frames)))
offset = 6 + 16 * len(frames)
for size, data in frames:
    dim = 0 if size >= 256 else size
    out += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
    offset += len(data)
for _, data in frames:
    out += data
Path("assets/hauler.ico").write_bytes(bytes(out))
PY

# Raw RGBA for the GUI window icon: embedding a PNG would drag an image decoder
# into the gui feature just to draw 128x128 pixels.
python3 - <<'PY'
from PIL import Image
with Image.open("assets/logo-128.png") as im:
    open("assets/icon-128.rgba", "wb").write(im.convert("RGBA").tobytes())
PY

ls -la assets/logo-*.png assets/hauler.ico assets/icon-128.rgba
