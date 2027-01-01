#!/usr/bin/env python3
"""Draw asciinema casts as GIF (and MP4), in a plain terminal window.

usage:
    pip install pyte pillow
    python3 tools/demos/render.py [--mp4 DIR] docs/public/*.cast

Writes assets/<name>.gif. Needs ffmpeg and the JetBrains Mono font.
"""

import argparse
import json
import subprocess
import tempfile
from functools import lru_cache
from pathlib import Path

import pyte
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
FONTS = Path("/usr/share/fonts/truetype/jetbrains-mono")
FPS = 15
BG, FG, BAR = "#0b1220", "#e2e8f0", "#1e293b"
NAMED = {
    "black": "#1e293b", "red": "#f87171", "green": "#4ade80", "brown": "#facc15",
    "blue": "#60a5fa", "magenta": "#c084fc", "cyan": "#22d3ee", "white": "#e2e8f0",
}


def color(value, default):
    if value == "default":
        return default
    return NAMED.get(value) or f"#{value}"


class Renderer:
    def __init__(self, cols, rows, title, scale):
        self.cols, self.rows, self.title, self.s = cols, rows, title, scale
        size = 16 * scale
        self.regular = ImageFont.truetype(str(FONTS / "JetBrainsMono-Regular.ttf"), size)
        self.bold = ImageFont.truetype(str(FONTS / "JetBrainsMono-Bold.ttf"), size)
        self.cw = round(self.regular.getlength("M"))
        self.ch = 21 * scale
        self.pad, self.top = 12 * scale, 34 * scale
        w = cols * self.cw + 2 * self.pad
        h = rows * self.ch + self.top + self.pad
        self.size = (w + w % 2, h + h % 2)

    @lru_cache(maxsize=None)
    def base(self):
        im = Image.new("RGB", self.size, BG)
        d = ImageDraw.Draw(im)
        d.rectangle([0, 0, self.size[0], 26 * self.s], fill=BAR)
        for i, c in enumerate(("#f87171", "#facc15", "#4ade80")):
            x, y, r = (18 + 18 * i) * self.s, 13 * self.s, 5 * self.s
            d.ellipse([x - r, y - r, x + r, y + r], fill=c)
        font = self.regular.font_variant(size=13 * self.s)
        d.text((self.size[0] / 2, 13 * self.s), self.title, fill="#94a3b8", font=font, anchor="mm")
        return im

    def frame(self, screen):
        im = self.base().copy()
        d = ImageDraw.Draw(im)
        for y in range(self.rows):
            for x in range(self.cols):
                c = screen.buffer[y][x]
                fg, bg = color(c.fg, FG), color(c.bg, BG)
                if c.reverse:
                    fg, bg = bg, fg
                if not screen.cursor.hidden and (screen.cursor.x, screen.cursor.y) == (x, y):
                    fg, bg = BG, FG
                px, py = self.pad + x * self.cw, self.top + y * self.ch
                if bg != BG:
                    d.rectangle([px, py, px + self.cw - 1, py + self.ch - 1], fill=bg)
                if c.data.strip():
                    font = self.bold if c.bold else self.regular
                    d.text((px, py + self.ch * 0.76), c.data, fill=fg, font=font, anchor="ls")
        return im


def frames(cast, scale):
    """Yield (image, seconds), one per change, at most FPS a second."""
    lines = cast.read_text().splitlines()
    head, events = json.loads(lines[0]), [json.loads(l) for l in lines[1:]]
    screen = pyte.Screen(head["width"], head["height"])
    stream = pyte.Stream(screen)
    renderer = Renderer(head["width"], head["height"], head["title"], scale)
    # Skip tmux's start-up redraw.
    ticks, i, last, held = round(events[-1][0] * FPS), 0, None, 0
    for tick in range(round(0.4 * FPS), ticks + 1):
        changed = False
        while i < len(events) and events[i][0] * FPS <= tick:
            stream.feed(events[i][2])
            i, changed = i + 1, True
        if changed or last is None:
            image = renderer.frame(screen)
            if last is None or image.tobytes() != last.tobytes():
                if last is not None:
                    yield last, held / FPS
                last, held = image, 0
        held += 1
    yield last, held / FPS


def encode(cast, scale, out, args):
    with tempfile.TemporaryDirectory() as tmp:
        listing, name = [], ""
        for n, (image, seconds) in enumerate(frames(cast, scale)):
            name = f"{tmp}/{n:05}.png"
            image.save(name, compress_level=1)
            listing.append(f"file '{name}'\nduration {seconds:.4f}")
        listing.append(f"file '{name}'")
        Path(tmp, "list").write_text("\n".join(listing))
        subprocess.run(
            ["ffmpeg", "-y", "-v", "error", "-f", "concat", "-safe", "0", "-i", f"{tmp}/list",
             *args, str(out)],
            check=True,
        )
    print(f"{out}: {out.stat().st_size // 1024} KiB")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--mp4", type=Path, help="also write MP4s to this directory")
    parser.add_argument("cast", nargs="+", type=Path)
    args = parser.parse_args()
    palette = "split[a][b];[a]palettegen=max_colors=64:stats_mode=full[p];[b][p]paletteuse=dither=none"
    for cast in args.cast:
        encode(cast, 1, ROOT / "assets" / f"{cast.stem}.gif",
               ["-fps_mode", "vfr", "-filter_complex", palette])
        if args.mp4:
            encode(cast, 2, args.mp4 / f"{cast.stem}.mp4",
                   ["-r", "30", "-c:v", "libx264", "-crf", "20", "-pix_fmt", "yuv420p",
                    "-movflags", "+faststart"])
