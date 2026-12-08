#!/usr/bin/env python3
"""Convert a HAULER_SNAPSHOT framebuffer dump to PNG.

The debug GUI writes `w, h` as two little-endian u32 followed by `w*h` RGBA
pixels (see `src/gui.rs`, `HAULER_SNAPSHOT`). Pillow wants the rows in a flat
buffer, so this is a struct unpack plus one `frombytes`.

    python3 scripts/snapshot-to-png.py /tmp/shot.raw docs-gui.png
"""
import struct
import sys

from PIL import Image


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    src, dst = sys.argv[1], sys.argv[2]
    raw = open(src, "rb").read()
    w, h = struct.unpack_from("<II", raw)
    body = raw[8:]
    if w * h * 4 != len(body):
        print(f"size mismatch: {w}x{h} needs {w * h * 4} bytes, got {len(body)}", file=sys.stderr)
        return 1
    # egui's Color32 is sRGBA with premultiplied alpha; the framebuffer is opaque
    # (the window is filled), so a straight RGBA read is exact.
    Image.frombytes("RGBA", (w, h), body).convert("RGB").save(dst, optimize=True)
    print(f"{dst}: {w}x{h}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
