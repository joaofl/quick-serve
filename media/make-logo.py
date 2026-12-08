#!/usr/bin/env python3
"""Writes the logo and the app icon as SVG, and renders them to PNG.

    python3 media/make-logo.py

Needs ImageMagick with librsvg, Pillow, and the Open Sans font (for the wordmark).
"""

import pathlib
import subprocess

HERE = pathlib.Path(__file__).parent

ACCENT = "#2f81f7"   # the folder and the speed lines
DRINK = "#f0883e"    # what is being served


def mark(ink: str, accent: str = ACCENT, drink: str = DRINK) -> str:
    """A waiter's hand serving a folder (and a drink), quickly. 128x128."""
    return f"""
  <g stroke-linecap="round" stroke-linejoin="round">
    <!-- speed lines -->
    <g stroke="{accent}" stroke-width="5" opacity="0.85">
      <line x1="4" y1="50" x2="12" y2="50"/>
      <line x1="0" y1="60" x2="12" y2="60"/>
      <line x1="6" y1="70" x2="12" y2="70"/>
    </g>
    <!-- folder -->
    <path d="M20 44 h15 l5 6 h22 a3 3 0 0 1 3 3 v21 h-45 z" fill="{accent}"/>
    <path d="M20 56 h45 v18 h-45 z" fill="{accent}" opacity="0.75"/>
    <!-- glass: bowl, drink, stem, foot, and a cherry on a pick -->
    <path d="M72 32 L108 32 L90 54 Z" fill="none" stroke="{ink}" stroke-width="4"/>
    <path d="M78.5 37 L101.5 37 L90 51 Z" fill="{drink}"/>
    <line x1="90" y1="54" x2="90" y2="71" stroke="{ink}" stroke-width="4"/>
    <line x1="81" y1="72" x2="99" y2="72" stroke="{ink}" stroke-width="4"/>
    <line x1="93" y1="44" x2="104" y2="22" stroke="{ink}" stroke-width="2.5"/>
    <circle cx="105" cy="19" r="5" fill="{drink}"/>
    <!-- tray -->
    <rect x="14" y="74" width="102" height="7" rx="3.5" fill="{ink}"/>
    <!-- hand, seen from the side: palm under the tray, forearm, sleeve -->
    <path d="M44 83 H86 Q88 93 81 99 L89 112 H70 L66 105 Q50 99 44 83 Z" fill="{ink}"/>
    <path d="M68 115 H91 L97 126 H73 Z" fill="{ink}"/>
  </g>"""


def advance(text: str, weight: str, size: int) -> float:
    """Width of `text` in Open Sans, to place the drawn letter among the real ones"""
    from PIL import ImageFont
    path = {"bold": "OpenSans-Bold.ttf", "light": "OpenSans-Light.ttf"}[weight]
    return ImageFont.truetype(f"/usr/share/fonts/open-sans/{path}", size).getlength(text)


def logo(ink: str, text: str) -> str:
    """The wordmark: "quick", then "serve" carried on the tray, its "v" a glass"""
    size, base = 80, 104                  # font size and baseline
    xh = 0.525 * size                     # x-height of Open Sans
    quick_x = 40
    serve_x = quick_x + advance("quick", "bold", size) + 36
    glass_x = serve_x + advance("ser", "light", size)
    glass_w = 44                          # a bit wider than a "v"
    e_x = glass_x + glass_w
    end_x = e_x + advance("e", "light", size)
    mid = glass_x + glass_w / 2
    tray_x0, tray_x1 = serve_x - 14, end_x + 14
    tray_cx = (tray_x0 + tray_x1) / 2
    width = int(tray_x1 + 20)

    # The bowl of the glass spans the x-height, like the "v" it replaces
    top, apex = base - xh - 1, base - 13
    left, right = glass_x + 2, glass_x + glass_w - 2
    inset = 6                             # the drink, inside the bowl
    d_top = top + inset
    d_half = (right - left) / 2 * (apex - d_top - 2) / (apex - top)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="172" viewBox="0 0 {width} 172">
  <g stroke-linecap="round" stroke-linejoin="round">
    <!-- speed lines -->
    <g stroke="{ACCENT}" stroke-width="5" opacity="0.85">
      <line x1="16" y1="{base - 44}" x2="28" y2="{base - 44}"/>
      <line x1="8" y1="{base - 30}" x2="28" y2="{base - 30}"/>
      <line x1="18" y1="{base - 16}" x2="28" y2="{base - 16}"/>
    </g>
    <!-- the glass, as the "v" -->
    <path d="M{left} {top} L{right} {top} L{mid} {apex} Z" fill="none" stroke="{ACCENT}" stroke-width="4.5"/>
    <path d="M{mid - d_half} {d_top} L{mid + d_half} {d_top} L{mid} {apex - 3} Z" fill="{DRINK}"/>
    <line x1="{mid}" y1="{apex}" x2="{mid}" y2="{base - 2}" stroke="{ACCENT}" stroke-width="4.5"/>
    <line x1="{mid - 11}" y1="{base - 1}" x2="{mid + 11}" y2="{base - 1}" stroke="{ACCENT}" stroke-width="4.5"/>
    <line x1="{mid + 3}" y1="{apex - 10}" x2="{right + 6}" y2="{top - 22}" stroke="{ink}" stroke-width="2.5"/>
    <circle cx="{right + 8}" cy="{top - 26}" r="6" fill="{DRINK}"/>
    <!-- the tray, and the hand under it -->
    <rect x="{tray_x0}" y="{base + 2}" width="{tray_x1 - tray_x0}" height="7" rx="3.5" fill="{ink}"/>
    <g transform="translate({tray_cx - 65 * 0.85} {base + 9 - 83 * 0.85}) scale(0.85)">
      <path d="M44 83 H86 Q88 93 81 99 L89 112 H70 L66 105 Q50 99 44 83 Z" fill="{ink}"/>
      <path d="M68 115 H91 L97 126 H73 Z" fill="{ink}"/>
    </g>
  </g>
  <g font-family="Open Sans, sans-serif" font-size="{size}">
    <text x="{quick_x}" y="{base}" font-weight="700" fill="{text}">quick</text>
    <text x="{serve_x}" y="{base}" font-weight="300" fill="{ACCENT}">ser</text>
    <text x="{e_x}" y="{base}" font-weight="300" fill="{ACCENT}">e</text>
  </g>
</svg>
"""


def icon() -> str:
    """The mark on a rounded square, readable on any taskbar"""
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
  <rect width="256" height="256" rx="56" fill="#1f2937"/>
  <g transform="translate(30 6) scale(1.7)">{mark("#e5e7eb")}
  </g>
</svg>
"""


def render(svg: str, png: str, width: int) -> None:
    subprocess.run(
        ["magick", "-background", "none", "-density", "300", f"RSVG:{HERE / svg}", "-resize", f"{width}x", "-depth", "8", str(HERE / png)],
        check=True,
    )


if __name__ == "__main__":
    files = {
        "logo.svg": logo(ink="#475569", text="#334155"),
        "logo-dark.svg": logo(ink="#cbd5e1", text="#e2e8f0"),
        "icon.svg": icon(),
    }
    for name, svg in files.items():
        (HERE / name).write_text(svg)
    render("logo.svg", "logo.png", 1040)
    render("logo-dark.svg", "logo-dark.png", 1040)
    render("icon.svg", "icon.png", 256)
