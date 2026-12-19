#!/usr/bin/env python3
"""Deterministic CursorPop icon generator (stdlib only, no network/deps).

Renders a bold white cursor arrow with a subtle dark ink outline and an amber
"pop" sparkle accent at several standard icon sizes, then packs the result as
a multi-resolution Windows .ico (16/20/24/32/40/48/64 BMP entries + a 256 px
PNG entry). Re-run from the repo root:

    python tools/generate_icon.py

The output is written to assets/cursorpop.ico and is byte-for-byte
deterministic for a given Python/zlib build.
"""

from __future__ import annotations

import math
import struct
import zlib
from pathlib import Path

SIZES = (16, 20, 24, 32, 40, 48, 64, 256)

# Classic up-left pointer arrow, normalized to the 0..1 icon square. Leaves
# the upper-right corner clear for the pop sparkle.
ARROW_POLY = (
    (0.15, 0.07),
    (0.15, 0.80),
    (0.35, 0.63),
    (0.50, 0.95),
    (0.66, 0.87),
    (0.51, 0.57),
    (0.80, 0.56),
)

# Four-point star centered at (0.81, 0.20); outer radius 0.155.
STAR_CENTER = (0.81, 0.20)
STAR_OUTER = 0.155
STAR_INNER = 0.048
STAR_ROT = math.radians(18.0)

OUTLINE_COLOR = (29, 35, 48, 255)       # subtle dark ink
ARROW_TOP = (255, 255, 255)
ARROW_BOTTOM = (228, 236, 248)         # faint cool shading
ACCENT_TOP = (255, 216, 92)
ACCENT_BOTTOM = (255, 151, 24)
OUTLINE_W = 0.072
STAR_OUTLINE_W = 0.050


def star_poly():
    pts = []
    for i in range(8):
        angle = STAR_ROT + i * math.pi / 4.0
        radius = STAR_OUTER if i % 2 == 0 else STAR_INNER
        pts.append(
            (
                STAR_CENTER[0] + math.cos(angle) * radius,
                STAR_CENTER[1] + math.sin(angle) * radius,
            )
        )
    return tuple(pts)


STAR_POLY = star_poly()


def inside_polygon(x: float, y: float, poly) -> bool:
    inside = False
    n = len(poly)
    j = n - 1
    for i in range(n):
        xi, yi = poly[i]
        xj, yj = poly[j]
        if ((yi > y) != (yj > y)) and (
            x < (xj - xi) * (y - yi) / (yj - yi) + xi
        ):
            inside = not inside
        j = i
    return inside


def dist_to_polygon_edges(x: float, y: float, poly) -> float:
    best = 1e9
    n = len(poly)
    for i in range(n):
        ax, ay = poly[i]
        bx, by = poly[(i + 1) % n]
        dx = bx - ax
        dy = by - ay
        len2 = dx * dx + dy * dy
        if len2 <= 1e-12:
            d = math.hypot(x - ax, y - ay)
        else:
            t = ((x - ax) * dx + (y - ay) * dy) / len2
            if t < 0.0:
                t = 0.0
            elif t > 1.0:
                t = 1.0
            px = ax + dx * t
            py = ay + dy * t
            d = math.hypot(x - px, y - py)
        best = min(best, d)
    return best


def lerp(a, b, t: float):
    if t < 0.0:
        t = 0.0
    elif t > 1.0:
        t = 1.0
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def sample_color(x: float, y: float):
    """Return premultiplied (r*a, g*a, b*a, a) for a point in the unit square."""
    # Sparkle sits on top of the arrow silhouette.
    if inside_polygon(x, y, STAR_POLY):
        r, g, b = lerp(ACCENT_TOP, ACCENT_BOTTOM, (x + y) * 0.72)
        return (r, g, b, 255)
    if dist_to_polygon_edges(x, y, STAR_POLY) <= STAR_OUTLINE_W:
        return OUTLINE_COLOR

    if inside_polygon(x, y, ARROW_POLY):
        r, g, b = lerp(ARROW_TOP, ARROW_BOTTOM, (x * 0.45 + y * 0.55 - 0.08) * 1.05)
        return (r, g, b, 255)
    if dist_to_polygon_edges(x, y, ARROW_POLY) <= OUTLINE_W:
        return OUTLINE_COLOR
    return (0, 0, 0, 0)


def render_rgba(size: int):
    """Rasterize one size with deterministic supersampling -> list of RGBA tuples."""
    ss = 3 if size >= 256 else 4
    inv = 1.0 / (size * ss)
    samples = ss * ss
    rows = []
    # Pre-multiply 0..255 -> 0..1? Accumulate integer-ish floats.
    for py in range(size):
        row = []
        for px in range(size):
            sr = sg = sb = sa = 0.0
            for sy in range(ss):
                y = (py * ss + sy + 0.5) * inv
                for sx in range(ss):
                    x = (px * ss + sx + 0.5) * inv
                    r, g, b, a = sample_color(x, y)
                    f = a / 255.0
                    sr += r * f
                    sg += g * f
                    sb += b * f
                    sa += a
            a = sa / samples
            if a <= 0.5:
                row.append((0, 0, 0, 0))
            else:
                # Un-premultiply for straight-alpha ICON/PNG data.
                rf = sr / samples
                gf = sg / samples
                bf = sb / samples
                scale = 255.0 / a
                row.append(
                    (
                        max(0, min(255, round(rf * scale))),
                        max(0, min(255, round(gf * scale))),
                        max(0, min(255, round(bf * scale))),
                        max(0, min(255, round(a))),
                    )
                )
        rows.append(row)
    return rows


def encode_png(size: int, pixels) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = bytearray()
    for row in pixels:
        raw.append(0)  # filter: none
        for r, g, b, a in row:
            raw.extend((r, g, b, a))
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def encode_dib(size: int, pixels) -> bytes:
    xor = bytearray()
    for row in reversed(pixels):
        for r, g, b, a in row:
            xor.extend((b, g, r, a))
    mask_stride = ((size + 31) // 32) * 4
    and_mask = bytearray()
    for row in reversed(pixels):
        line = bytearray(mask_stride)
        for x, (_r, _g, _b, a) in enumerate(row):
            if a < 128:
                line[x // 8] |= 0x80 >> (x % 8)
        and_mask.extend(line)
    header = struct.pack(
        "<IiiHHIIiiII",
        40,                # biSize
        size,              # biWidth
        size * 2,          # biHeight (XOR + AND masks)
        1,                 # biPlanes
        32,                # biBitCount
        0,                 # biCompression BI_RGB
        len(xor) + len(and_mask),
        0,
        0,
        0,
        0,
    )
    return header + bytes(xor) + bytes(and_mask)


def build_ico() -> bytes:
    entries = []
    for size in SIZES:
        pixels = render_rgba(size)
        if size >= 256:
            entries.append((size, encode_png(size, pixels)))
        else:
            entries.append((size, encode_dib(size, pixels)))

    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    directory = bytearray()
    blobs = bytearray()
    for size, data in entries:
        w = 0 if size >= 256 else size
        h = 0 if size >= 256 else size
        directory.extend(
            struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(data), offset)
        )
        blobs.extend(data)
        offset += len(data)
    return header + bytes(directory) + bytes(blobs)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    out = root / "assets" / "cursorpop.ico"
    out.parent.mkdir(parents=True, exist_ok=True)
    data = build_ico()
    out.write_bytes(data)
    print(f"wrote {out} ({len(data)} bytes, sizes={list(SIZES)})")


if __name__ == "__main__":
    main()
