"""把 32 位 BMP 快照按整数倍最近邻缩小并写成 PNG（只用标准库，避免装 PIL）。"""
import struct
import sys
import zlib

src, dst, scale = sys.argv[1], sys.argv[2], int(sys.argv[3])

data = open(src, "rb").read()
off = int.from_bytes(data[10:14], "little")
w = int.from_bytes(data[18:22], "little", signed=True)
h_raw = int.from_bytes(data[22:26], "little", signed=True)
bpp = int.from_bytes(data[28:30], "little")
h = abs(h_raw)
assert bpp == 32, f"只支持 32 位 BMP，实际 {bpp}"
row = w * 4


def px(x, y):
    yf = (h - 1 - y) if h_raw > 0 else y
    i = off + yf * row + x * 4
    return data[i + 2], data[i + 1], data[i]


w2, h2 = w // scale, h // scale
raw = bytearray()
for y in range(h2):
    raw.append(0)  # filter type 0
    sy = y * scale
    for x in range(w2):
        r, g, b = px(x * scale, sy)
        raw += bytes((r, g, b))


def chunk(tag, body):
    return (struct.pack(">I", len(body)) + tag + body
            + struct.pack(">I", zlib.crc32(tag + body) & 0xFFFFFFFF))


png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", w2, h2, 8, 2, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(bytes(raw), 9))
png += chunk(b"IEND", b"")
open(dst, "wb").write(png)
print(f"{src} {w}x{h} -> {dst} {w2}x{h2} ({len(png)} bytes)")
