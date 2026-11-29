#!/usr/bin/env python3
"""Generate icon.bmp (64x64, 24bpp) for the launcher: a fish and a dart."""
import struct
import sys

W = H = 64
px = [[(8, 24, 48)] * W for _ in range(H)]  # deep sea


def set_px(x, y, c):
    if 0 <= x < W and 0 <= y < H:
        px[y][x] = c


def ellipse(cx, cy, rx, ry, c):
    for y in range(cy - ry, cy + ry + 1):
        for x in range(cx - rx, cx + rx + 1):
            if rx and ry and ((x - cx) / rx) ** 2 + ((y - cy) / ry) ** 2 <= 1:
                set_px(x, y, c)


def tri(a, b, c, col):
    minx, maxx = min(a[0], b[0], c[0]), max(a[0], b[0], c[0])
    miny, maxy = min(a[1], b[1], c[1]), max(a[1], b[1], c[1])
    area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    if area == 0:
        return
    for y in range(miny, maxy + 1):
        for x in range(minx, maxx + 1):
            w0 = (b[0] - x) * (c[1] - y) - (b[1] - y) * (c[0] - x)
            w1 = (c[0] - x) * (a[1] - y) - (c[1] - y) * (a[0] - x)
            w2 = (a[0] - x) * (b[1] - y) - (a[1] - y) * (b[0] - x)
            inside = (w0 >= 0 and w1 >= 0 and w2 >= 0) if area > 0 else (w0 <= 0 and w1 <= 0 and w2 <= 0)
            if inside:
                set_px(x, y, col)


# Big fish on the right
ellipse(40, 26, 17, 8, (214, 69, 65))
tri((54, 26), (63, 18), (63, 34), (150, 40, 40))
set_px(30, 23, (255, 255, 255))
set_px(30, 23, (255, 255, 255))
for dx in range(2):
    for dy in range(2):
        set_px(29 + dx, 22 + dy, (20, 20, 30))
# Dart on the left
tri((2, 44), (20, 40), (2, 36), (120, 220, 255))
tri((4, 47), (12, 41), (4, 41), (70, 150, 210))
tri((4, 33), (12, 39), (4, 39), (70, 150, 210))
# Bubbles
for (bx, by, br) in [(12, 12, 2), (24, 8, 1), (50, 50, 2), (58, 44, 1)]:
    ellipse(bx, by, br, br, (60, 130, 180))

row_size = (W * 3 + 3) & ~3
img_size = row_size * H
file_size = 54 + img_size
out = bytearray()
out += b"BM" + struct.pack("<IHHI", file_size, 0, 0, 54)
out += struct.pack("<IiiHHIIiiII", 40, W, H, 1, 24, 0, img_size, 2835, 2835, 0, 0)
for y in range(H - 1, -1, -1):  # bottom-up
    row = bytearray()
    for x in range(W):
        r, g, b = px[y][x]
        row += bytes([b, g, r])
    row += b"\x00" * (row_size - W * 3)
    out += row

path = sys.argv[1] if len(sys.argv) > 1 else "icon.bmp"
with open(path, "wb") as f:
    f.write(out)
print(f"wrote {path} ({len(out)} bytes)")
