"""HyperFluid's boot animation: the word in our own round-ended letters, with
a slow wave of colour through it. No image library: letters are strokes, and
a pixel is as opaque as it is near one. python bootanimation.py out.zip"""
import math, struct, sys, zipfile, zlib

W, H, FPS, FRAMES = 480, 160, 15, 30
STROKE = 3.4  # half the width of a line
COLORS = [(0x2F, 0x6B, 0xFF), (0x6F, 0x9B, 0xFF), (0x8F, 0x7B, 0xFF), (0x36, 0xC3, 0xD2)]


def arc(cx, cy, rx, ry, a, b, n=14):
    """Points from angle a to b in degrees, clockwise from the right."""
    return [(cx + rx * math.cos(math.radians(a + (b - a) * i / n)), cy + ry * math.sin(math.radians(a + (b - a) * i / n))) for i in range(n + 1)]


# Letters: width, strokes. The base line is y = 0, x height -34, capitals -52.
LETTERS = {
    "H": (36, [[(0, 0), (0, -52)], [(36, 0), (36, -52)], [(0, -27), (36, -27)]]),
    "y": (28, [[(0, -34), (14, -2)], [(28, -34), (14, -2), (10, 8), (7, 13), (0, 15)]]),
    "p": (30, [[(0, -34), (0, 16)], arc(15, -17, 15, 17, 0, 360, 32)]),
    "e": (29, [[(0, -18), (29, -18)] + arc(14.5, -17, 14.5, 17, -4, -325, 32)]),
    "r": (15, [[(0, 0), (0, -34)], [(0, -20)] + arc(14, -19, 14, 15, 180, 275, 10)]),
    "F": (30, [[(0, 0), (0, -52), (30, -52)], [(0, -26), (25, -26)]]),
    "l": (0, [[(0, 0), (0, -54)]]),
    "u": (28, [[(0, -34)] + arc(14, -14, 14, 14, 180, 0, 18) + [(28, -34)], [(28, -34), (28, 0)]]),
    "i": (0, [[(0, 0), (0, -34)], [(0, -48), (0, -48.1)]]),
    "d": (30, [[(30, 0), (30, -54)], arc(15, -17, 15, 17, 0, 360, 32)]),
}


def mask(word="HyperFluid", gap=13):
    """Opacity 0..255 of each pixel."""
    total = sum(LETTERS[c][0] for c in word) + gap * (len(word) - 1)
    x0, base = (W - total) / 2, H / 2 + 18
    near = [1e9] * (W * H)
    for c in word:
        width, strokes = LETTERS[c]
        for points in strokes:
            for (ax, ay), (bx, by) in zip(points, points[1:]):
                ax, bx, ay, by = ax + x0, bx + x0, ay + base, by + base
                dx, dy = bx - ax, by - ay
                n = dx * dx + dy * dy
                r = STROKE + 2
                for y in range(int(min(ay, by) - r), int(max(ay, by) + r) + 2):
                    for x in range(int(min(ax, bx) - r), int(max(ax, bx) + r) + 2):
                        t = max(0, min(1, ((x - ax) * dx + (y - ay) * dy) / n))
                        d = math.hypot(x - ax - t * dx, y - ay - t * dy)
                        if d < near[y * W + x]:
                            near[y * W + x] = d
        x0 += width + gap
    return [round(255 * max(0, min(1, STROKE + 0.5 - d))) for d in near]


def frame(alpha, phase):
    """One picture as a PNG: the colours' wave at `phase` (0..1) of its loop."""
    light = []
    for x in range(W):
        p = (x / W * 0.8 - phase) % 1 * len(COLORS)
        a, b, t = COLORS[int(p) % len(COLORS)], COLORS[(int(p) + 1) % len(COLORS)], p % 1
        pulse = 0.72 + 0.28 * math.cos(2 * math.pi * (x / W * 0.6 - phase))
        light.append([(u + (v - u) * t) * pulse / 255 for u, v in zip(a, b)])
    rows = bytearray()
    for y in range(H):
        rows.append(0)
        row = alpha[y * W : (y + 1) * W]
        if not any(row):
            rows += bytes(3 * W)
            continue
        for a, (r, g, b) in zip(row, light):
            rows += bytes((round(a * r), round(a * g), round(a * b)))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(bytes(rows), 9)) + chunk(b"IEND", b"")


def write(path):
    """Android maps the pictures as they are in the file: stored, not packed.
    The part repeats until Android has started ("p 0 0")."""
    alpha = mask()
    with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as z:
        # Android 17 stretches the whole picture over the screen, so its shape
        # must be the screen's: HyperFluid writes the size, and where the
        # word goes in it, over these numbers (desktop.rs, fit_animation).
        files = [("desc.txt", f"{W:04} {H:04} {FPS}\np 0 0 part0\n".encode())]
        files += [("part0/trim.txt", f"{W:04}x{H:04}+0000+0000\n".encode() * FRAMES)]
        files += [(f"part0/{i:03}.png", frame(alpha, i / FRAMES)) for i in range(FRAMES)]
        for name, data in files:
            z.writestr(zipfile.ZipInfo(name), data)  # (the same bytes each time)


if __name__ == "__main__":
    write(sys.argv[1])
