#!/usr/bin/env python3
"""Generate ui/enclosure.jpg, the rusted steel behind the Sustainer faceplate.

The texture is procedural and original: seeded value noise built with Pillow,
no photos or third-party art. Rerunning the script gives the same image.

    python3 tools/enclosure_texture.py            # writes ui/enclosure.jpg

It needs only Pillow (`pip install pillow`). The faceplate is 700 x 900
logical pixels; the texture is drawn at 1.5x so it stays crisp on HiDPI
screens without growing the plugin by much.
"""

import os
import random
import sys

from PIL import Image, ImageChops, ImageDraw, ImageFilter

W, H = 1050, 1350
SEED = 4  # cListen4
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "ui", "enclosure.jpg")


def noise(rng, cells_x, cells_y, blur=0.0):
    """Value noise: random grey cells scaled up smoothly to W x H (mode L)."""
    small = Image.new("L", (cells_x, cells_y))
    small.putdata([rng.randrange(256) for _ in range(cells_x * cells_y)])
    img = small.resize((W, H), Image.BICUBIC)
    return img.filter(ImageFilter.GaussianBlur(blur)) if blur else img


def fbm(rng, base, octaves, blur=0.0):
    """Sum octaves of value noise, each finer octave at half the weight."""
    out = noise(rng, base, int(base * H / W) + 1, blur)
    weight = 0.5
    for i in range(1, octaves):
        cells = base * (2 ** i)
        layer = noise(rng, cells, int(cells * H / W) + 1)
        out = Image.blend(out, layer, weight / (1.0 + weight))
        weight *= 0.5
    return out.point(_stretch(out))


def _stretch(img):
    lo, hi = img.getextrema()
    span = max(hi - lo, 1)
    return lambda v: int((v - lo) * 255 / span)


def edge_bias():
    """0 in the middle, rising toward the edges and corners (rust collects there)."""
    small_w, small_h = 70, 90
    data = []
    for y in range(small_h):
        for x in range(small_w):
            dx = abs(x - (small_w - 1) / 2) / ((small_w - 1) / 2)
            dy = abs(y - (small_h - 1) / 2) / ((small_h - 1) / 2)
            d = max(dx, dy) ** 3 * 0.75 + (dx * dy) ** 2 * 0.6
            data.append(int(min(d, 1.0) * 255))
    small = Image.new("L", (small_w, small_h))
    small.putdata(data)
    return small.resize((W, H), Image.BICUBIC).filter(ImageFilter.GaussianBlur(20))


def colorize(gray, dark, light):
    """Map a grey image onto a two-colour ramp."""
    return Image.merge(
        "RGB",
        [gray.point(lambda v, a=a, b=b: int(a + (b - a) * v / 255)) for a, b in zip(dark, light)],
    )


def main():
    rng = random.Random(SEED)

    # Aged steel: mottled grey-brown with horizontal brushing.
    mottle = fbm(rng, 6, 5)
    steel = colorize(mottle, (58, 54, 50), (122, 114, 104))
    brushed_small = Image.new("L", (24, H))
    brushed_small.putdata([rng.randrange(256) for _ in range(24 * H)])
    brushed = brushed_small.resize((W, H), Image.BICUBIC).filter(ImageFilter.GaussianBlur(0.6))
    steel = Image.blend(steel, colorize(brushed, (52, 49, 46), (128, 122, 114)), 0.28)

    # Rust: low-frequency blotches, heavier toward the edges and corners.
    blotch = fbm(rng, 5, 6)
    bias = edge_bias()
    mask = ImageChops.add(blotch.point(lambda v: int(v * 0.62)), bias.point(lambda v: int(v * 0.5)))
    mask = mask.point(lambda v: 0 if v < 118 else min(255, int((v - 118) * 255 / 46)))
    # Freckles of rust across the bare steel.
    freckle = fbm(rng, 22, 3).point(lambda v: 0 if v < 196 else min(255, (v - 196) * 5))
    mask = ImageChops.lighter(mask, freckle).filter(ImageFilter.GaussianBlur(2.0))

    tone = fbm(rng, 14, 4)
    rust = colorize(tone, (66, 30, 14), (168, 82, 34))
    grain_small = Image.new("L", (W // 2, H // 2))
    grain_small.putdata([rng.randrange(256) for _ in range((W // 2) * (H // 2))])
    grain = grain_small.resize((W, H), Image.BICUBIC)
    rust = Image.blend(rust, colorize(grain, (40, 18, 8), (190, 104, 46)), 0.35)

    plate = Image.composite(rust, steel, mask)

    # A thin orange bloom where the rust meets bare steel.
    halo = mask.filter(ImageFilter.GaussianBlur(6)).point(lambda v: int(max(0, 1 - abs(v - 90) / 90) * 110))
    plate = Image.composite(Image.new("RGB", (W, H), (150, 74, 30)), plate, halo)

    # Pitting: small dark specks, denser in the rusted patches.
    draw = ImageDraw.Draw(plate)
    mask_px = mask.load()
    for _ in range(5200):
        x, y = rng.randrange(W), rng.randrange(H)
        if rng.random() * 255 > mask_px[x, y] + 30:
            continue
        r = rng.choice((0.8, 1.0, 1.3, 1.8, 2.4))
        shade = rng.randrange(18, 46)
        draw.ellipse((x - r, y - r, x + r, y + r), fill=(shade + 10, shade, shade - 8 if shade > 8 else 0))

    # Fine grain over everything, then a soft vignette.
    fine_small = Image.new("L", (W, H))
    fine_small.putdata([rng.randrange(256) for _ in range(W * H)])
    fine = colorize(fine_small.filter(ImageFilter.GaussianBlur(0.5)), (0, 0, 0), (255, 255, 255))
    plate = ImageChops.overlay(plate, Image.blend(Image.new("RGB", (W, H), (128, 128, 128)), fine, 0.18))
    vignette = bias.point(lambda v: 255 - int(v * 0.35))
    plate = ImageChops.multiply(plate, Image.merge("RGB", [vignette] * 3))

    plate.save(OUT, "JPEG", quality=80, optimize=True, progressive=True)
    print(f"wrote {os.path.normpath(OUT)} ({os.path.getsize(OUT) // 1024} KB)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
