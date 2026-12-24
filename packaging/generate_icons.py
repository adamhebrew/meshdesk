#!/usr/bin/env python3
"""
Zero-dependency app icon generator for Drift (macOS .icns + Windows .ico).
Renders a crisp rounded-square gradient icon with a stylized white 'd' emblem
using only the Python 3 standard library.
"""

import argparse
import math
import os
import struct
import zlib


def encode_png(width: int, height: int, rgba: bytes) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    raw = bytearray()
    stride = width * 4
    for y in range(height):
        raw.append(0)  # Filter type 0 (None)
        row_start = y * stride
        raw.extend(rgba[row_start : row_start + stride])

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), level=6))
        + chunk(b"IEND", b"")
    )


def clamp(v: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if v < lo else (hi if v > hi else v)


def smoothstep(edge0: float, edge1: float, x: float) -> float:
    t = clamp((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def sdf_rounded_box(px: float, py: float, bx: float, by: float, r: float) -> float:
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    outside = math.hypot(max(qx, 0.0), max(qy, 0.0))
    inside = min(max(qx, qy), 0.0)
    return outside + inside - r


def render_icon(size: int) -> bytes:
    out = bytearray(size * size * 4)
    inv = 1.0 / size
    aa = 1.6 * inv

    for y in range(size):
        ny = (y + 0.5) * inv * 2.0 - 1.0
        for x in range(size):
            nx = (x + 0.5) * inv * 2.0 - 1.0

            d_box = sdf_rounded_box(nx, ny, 0.86, 0.86, 0.36)
            alpha_bg = 1.0 - smoothstep(-aa, aa, d_box)
            if alpha_bg <= 0.0:
                continue

            t = clamp((nx + ny + 1.8) / 3.6)
            r = 28.0 + t * (6.0 - 28.0) + (1.0 - t) * 32.0
            g = 96.0 + t * (196.0 - 96.0)
            b = 242.0 + t * (218.0 - 242.0)

            hl = clamp(1.0 - (ny + 0.85) * 0.9) * 0.16
            r = min(255.0, r + 255.0 * hl)
            g = min(255.0, g + 255.0 * hl)
            b = min(255.0, b + 255.0 * hl)

            border_band = 1.0 - smoothstep(0.0, 0.035, abs(d_box + 0.025))
            r = min(255.0, r + 35.0 * border_band)
            g = min(255.0, g + 45.0 * border_band)
            b = min(255.0, b + 55.0 * border_band)

            dist_bowl = math.hypot(nx + 0.06, ny - 0.16)
            d_bowl_ring = max(dist_bowl - 0.36, 0.17 - dist_bowl)
            d_stem = sdf_rounded_box(nx - 0.205, ny - 0.0, 0.095, 0.52, 0.06)

            d_glyph = min(d_bowl_ring, d_stem)
            alpha_glyph = 1.0 - smoothstep(-aa, aa, d_glyph)

            fr = r * (1.0 - alpha_glyph) + 255.0 * alpha_glyph
            fg = g * (1.0 - alpha_glyph) + 255.0 * alpha_glyph
            fb = b * (1.0 - alpha_glyph) + 255.0 * alpha_glyph

            idx = (y * size + x) * 4
            out[idx] = int(clamp(fr, 0.0, 255.0))
            out[idx + 1] = int(clamp(fg, 0.0, 255.0))
            out[idx + 2] = int(clamp(fb, 0.0, 255.0))
            out[idx + 3] = int(clamp(alpha_bg * 255.0, 0.0, 255.0))

    return bytes(out)


def generate_macos_icns(out_path: str) -> None:
    parent = os.path.dirname(os.path.abspath(out_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    specs = [
        (b"icp4", 16),
        (b"icp5", 32),
        (b"icp6", 64),
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic09", 512),
        (b"ic10", 1024),
        (b"ic11", 32),
        (b"ic12", 64),
        (b"ic13", 256),
        (b"ic14", 512),
    ]
    cache = {}
    body = bytearray()
    for ostype, sz in specs:
        if sz not in cache:
            cache[sz] = encode_png(sz, sz, render_icon(sz))
        data = cache[sz]
        body.extend(ostype)
        body.extend(struct.pack(">I", 8 + len(data)))
        body.extend(data)

    total_len = 8 + len(body)
    with open(out_path, "wb") as f:
        f.write(b"icns")
        f.write(struct.pack(">I", total_len))
        f.write(body)


def generate_windows_ico(out_path: str) -> None:
    parent = os.path.dirname(os.path.abspath(out_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    sizes = [16, 32, 48, 64, 128, 256]
    pngs = [encode_png(sz, sz, render_icon(sz)) for sz in sizes]

    header = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    entries = bytearray()
    for sz, data in zip(sizes, pngs):
        w_byte = 0 if sz >= 256 else sz
        h_byte = 0 if sz >= 256 else sz
        entries.extend(
            struct.pack(
                "<BBBBHHII",
                w_byte,
                h_byte,
                0,
                0,
                1,
                32,
                len(data),
                offset,
            )
        )
        offset += len(data)

    with open(out_path, "wb") as f:
        f.write(header)
        f.write(entries)
        for data in pngs:
            f.write(data)


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Drift app icons")
    parser.add_argument("--macos-icns", help="Output .icns file path")
    parser.add_argument("--windows-ico", help="Output .ico file path")
    args = parser.parse_args()

    if args.macos_icns:
        generate_macos_icns(args.macos_icns)
        print(f"Generated macOS ICNS: {args.macos_icns}")
    if args.windows_ico:
        generate_windows_ico(args.windows_ico)
        print(f"Generated Windows ICO: {args.windows_ico}")
    if not args.macos_icns and not args.windows_ico:
        parser.error("Specify --macos-icns and/or --windows-ico")


if __name__ == "__main__":
    main()
