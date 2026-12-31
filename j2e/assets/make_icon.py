#!/usr/bin/env python3
"""Generate the J2E icon (.ico) — the SVG source is hand-maintained next to this file."""
from pathlib import Path
from PIL import Image, ImageDraw

OUT = Path(__file__).resolve().parent
BG = (11, 15, 20, 255)        # #0B0F14
BORDER = (29, 39, 51, 255)    # #1D2733
FG = (230, 230, 230, 255)     # #E6E6E6
CYAN = (86, 180, 233, 255)    # #56B4E9
SIZES = [16, 24, 32, 48, 64, 128, 256]


def render(size: int) -> Image.Image:
    ss = 8
    s = size * ss
    im = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    u = s / 256.0
    phi = (1.0 + 5.0 ** 0.5) / 2.0
    tile_r = (256.0 / phi ** 3) * u
    d.rounded_rectangle((0, 0, s - 1, s - 1), radius=tile_r, fill=BG,
                        outline=BORDER, width=max(1, round(4 * u)))

    sw = max(2, round(14 * u))
    # speech bubble: tail first so the outline stroke fuses with it
    d.polygon([(72 * u, 168 * u), (74 * u, 212 * u), (116 * u, 170 * u)], fill=FG)
    d.rounded_rectangle((36 * u, 54 * u, 220 * u, 176 * u), radius=26 * u,
                        outline=FG, width=sw)
    # re-cut the bubble interior under the tail seam so the body reads as one shape
    d.rounded_rectangle((36 * u + sw, 54 * u + sw, 220 * u - sw, 176 * u - sw),
                        radius=max(1, 26 * u - sw), fill=BG)
    d.polygon([(80 * u, 168 * u), (82 * u, 198 * u), (110 * u, 170 * u)], fill=FG)

    # two caption lines: spoken source in white, translated line in cyan
    d.rounded_rectangle((74 * u, 93 * u, 182 * u, 108 * u), radius=7.5 * u, fill=FG)
    d.rounded_rectangle((104 * u, 123 * u, 182 * u, 138 * u), radius=7.5 * u, fill=CYAN)
    return im.resize((size, size), Image.Resampling.LANCZOS)


def main() -> None:
    imgs = [render(s) for s in SIZES]
    imgs[-1].save(OUT / "j2e.ico", format="ICO",
                  sizes=[(s, s) for s in SIZES], append_images=imgs[:-1])
    for s, im in zip(SIZES, imgs):
        if s in (32, 256):
            im.save(OUT / f"j2e-{s}.png")
    print("wrote", OUT / "j2e.ico")


if __name__ == "__main__":
    main()
