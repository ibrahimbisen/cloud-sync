#!/usr/bin/env python3
"""Writes the custom SF Symbol template for the Finder sidebar: a simple outline cloud."""
import math, os, sys
K = 0.8                                   # small-scale glyph size
CIRCLES = [((27, 16), 16), ((53, 29), 23), ((80, 18.5), 18.5)]
RECT = (27, 0, 80, 26)                    # x0, y0, x1, y1 (y up, baseline 0)
C = (53, 20)                              # inside point for ray casting
N = 180

def inside(x, y, w):
    for (cx, cy), r in CIRCLES:
        if (x - cx) ** 2 + (y - cy) ** 2 <= (r - w) ** 2: return True
    x0, y0, x1, y1 = RECT
    return x0 + w <= x <= x1 - w and y0 + w <= y <= y1 - w

def contour(w):
    pts = []
    for i in range(N):
        a = 2 * math.pi * i / N
        dx, dy = math.cos(a), math.sin(a)
        t = 0.0
        while inside(C[0] + dx * (t + 0.5), C[1] + dy * (t + 0.5), w): t += 0.5
        lo, hi = t, t + 0.5
        for _ in range(30):
            mid = (lo + hi) / 2
            if inside(C[0] + dx * mid, C[1] + dy * mid, w): lo = mid
            else: hi = mid
        pts.append((C[0] + dx * lo, C[1] + dy * lo))
    return pts

def path(thick, k):
    outer = contour(0)
    inner = contour(thick / k)[::-1]
    def sub(ps):
        return "M" + " L".join(f"{x*k:.3f} {-y*k:.3f}" for x, y in ps) + " Z"
    return sub(outer) + " " + sub(inner)

# variant: (left x, baseline y, glyph scale, outline thickness)
VARIANTS = {
    "Ultralight-S": (500.0, 696, 1.12, 1.8),
    "Regular-S": (1350.0, 696, 1.12, 5.2),
    "Black-S": (2800.0, 696, 1.12, 10.0),
    "Regular-M": (1350.0, 1126, 1.4, 6.5),
    "Regular-L": (1350.0, 1556, 1.8, 8.3),
}
GLYPH_X = -8.0                             # left bearing

blue = 'style="fill:none;stroke:#27AAE1;opacity:1;stroke-width:0.5;"'
margin = 'style="fill:none;stroke:#00AEEF;stroke-width:0.5;opacity:1.0;"'
lines = []
for s_, base, cap in (("S", 696, 625.541), ("M", 1126, 1055.54), ("L", 1556, 1485.54)):
    lines.append(f'  <line id="Baseline-{s_}" {blue} x1="263" x2="3036" y1="{base}" y2="{base}"/>')
    lines.append(f'  <line id="Capline-{s_}" {blue} x1="263" x2="3036" y1="{cap}" y2="{cap}"/>')
symbols = []
for v, (x, base, k, thick) in VARIANTS.items():
    width = 100 * k
    lines.append(f'  <line id="left-margin-{v}" {margin} x1="{x}" x2="{x}" y1="{base - 96}" y2="{base + 24}"/>')
    lines.append(f'  <line id="right-margin-{v}" {margin} x1="{x + width:.1f}" x2="{x + width:.1f}" y1="{base - 96}" y2="{base + 24}"/>')
    symbols.append(f'  <g id="{v}" transform="matrix(1 0 0 1 {x + GLYPH_X} {base})">\n   <path d="{path(thick, k)}"/>\n  </g>')

svg = f'''<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="3300" height="2200">
 <!--glyph: "", point size: 100.0, font version: "", template writer version: "138.0.0"-->
 <g id="Notes">
  <rect height="2200" id="artboard" style="fill:white;opacity:1" width="3300" x="0" y="0"/>
 </g>
 <g id="Guides">
{chr(10).join(lines)}
 </g>
 <g id="Symbols">
{chr(10).join(symbols)}
 </g>
</svg>
'''
out = sys.argv[1]
open(out, "w").write(svg)
print("wrote", out)
