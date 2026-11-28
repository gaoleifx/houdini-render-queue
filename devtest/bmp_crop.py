"""纯标准库的 BMP 裁剪/放大工具（本机没有 PIL，也不想为看一眼截图装依赖）。

只处理 workbuddy 快照写出的 32bpp 未压缩 BMP：读出指定矩形、按整数倍最近邻放大，
再手写 PNG 落盘（zlib 现成）。
用法: python devtest/bmp_crop.py <in.bmp> <out.png> <x> <y> <w> <h> [scale]
"""
import struct
import sys
import zlib


def load(path):
    raw = open(path, "rb").read()
    off = struct.unpack_from("<I", raw, 10)[0]
    w, h = struct.unpack_from("<ii", raw, 18)
    bpp = struct.unpack_from("<H", raw, 28)[0]
    if bpp not in (32, 24):
        raise SystemExit(f"只支持 24/32 位 BMP，这里是 {bpp}")
    step = bpp // 8
    stride = (w * step + 3) // 4 * 4
    flip = h > 0
    h = abs(h)
    rows = []
    for y in range(h):
        src = off + (h - 1 - y if flip else y) * stride
        line = raw[src : src + w * step]
        rows.append(line)
    return w, h, step, rows


def crop(rows, step, x, y, cw, ch):
    out = []
    for yy in range(y, y + ch):
        line = rows[yy]
        px = bytearray()
        for xx in range(x, x + cw):
            i = xx * step
            b, g, r = line[i], line[i + 1], line[i + 2]
            px += bytes((r, g, b))
        out.append(bytes(px))
    return out


def write_png(path, w, h, rows_rgb):
    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    raw = b"".join(b"\x00" + r for r in rows_rgb)
    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 6))
    png += chunk(b"IEND", b"")
    open(path, "wb").write(png)


def main():
    src, dst = sys.argv[1], sys.argv[2]
    x, y, cw, ch = (int(v) for v in sys.argv[3:7])
    scale = int(sys.argv[7]) if len(sys.argv) > 7 else 1
    w, h, step, rows = load(src)
    x, y = max(0, x), max(0, y)
    cw, ch = min(cw, w - x), min(ch, h - y)
    small = crop(rows, step, x, y, cw, ch)
    if scale > 1:
        big = []
        for line in small:
            grown = bytearray()
            for i in range(0, len(line), 3):
                grown += line[i : i + 3] * scale
            for _ in range(scale):
                big.append(bytes(grown))
        small = big
        cw, ch = cw * scale, ch * scale
    write_png(dst, cw, ch, small)
    print(f"{dst} {cw}x{ch}")


if __name__ == "__main__":
    main()
