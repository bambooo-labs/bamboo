# SPDX-License-Identifier: Elastic-2.0
"""Render the benchmark images used in the README, from measured results.

    python make_charts.py RESULTS_JSON OUT_DIR

RESULTS_JSON (written by the sweep commands in README.md) holds:
  "curve": [{"tokens": int, "bamboo": float, "bm25": float}, ...]   recall@5, 0-1
  "cards": [{"value": str, "label": str, "bench": str}, ...]
  "curve_source": str

Writes OUT_DIR/bench-length-{light,dark}.svg and
OUT_DIR/bench-cards-{light,dark}.svg. Each mode is its own selected palette
(not an automatic flip), shown on GitHub with <picture> + prefers-color-scheme.

Design: emphasis form - Bamboo in the accent hue, the baseline in a
de-emphasis gray; 2px lines, r=4 markers with a 2px surface ring, a ~10%
area wash, hairline solid grid, a legend plus direct end labels in text ink.
"""

import json
import math
import os
import sys
from html import escape

THEMES = {
    "light": {
        "surface": "#ffffff", "border": "rgba(11,11,11,0.10)", "ink": "#191919",
        "ink2": "#666666", "grid": "#e7e7e7", "axis": "#c2c2c2",
        "accent": "#257de0", "muted": "#8a8a8a",
    },
    "dark": {
        "surface": "#191919", "border": "rgba(255,255,255,0.10)", "ink": "#efefef",
        "ink2": "#9c9c9c", "grid": "#303030", "axis": "#474747",
        "accent": "#338ced", "muted": "#6e6e6e",
    },
}
FONT = 'system-ui, -apple-system, &quot;Segoe UI&quot;, Helvetica, Arial, sans-serif'


def fmt_tokens(n):
    if n >= 1_000_000:
        v = n / 1_000_000
        return f"{v:.1f}M".replace(".0M", "M")
    return f"{round(n / 1000)}K"


def length_chart(curve, source, t):
    W, H = 790, 430
    left, right, top, bottom = 64, 716, 128, 360
    ymin, ymax = 50, 100
    xs = [math.log(p["tokens"]) for p in curve]
    x0, x1 = min(xs), max(xs)

    def X(tok):
        return left + (math.log(tok) - x0) / (x1 - x0) * (right - left)

    def Y(v):
        return bottom - (v * 100 - ymin) / (ymax - ymin) * (bottom - top)

    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" '
         f'role="img" aria-label="Retrieval recall at 5 versus conversation length for Bamboo and the LongMemEval BM25 baseline">',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">',
         f'<text x="32" y="44" font-size="20" font-weight="600" fill="{t["ink"]}">Retrieval recall vs conversation length</text>',
         f'<text x="32" y="68" font-size="13" fill="{t["ink2"]}">Share of questions with all evidence in the top 5 (Recall@5) · {escape(source)}</text>']
    # legend
    lx = 32
    for key, name in (("accent", "Bamboo"), ("muted", "LongMemEval BM25 baseline")):
        o.append(f'<line x1="{lx}" y1="94" x2="{lx+18}" y2="94" stroke="{t[key]}" stroke-width="2" stroke-linecap="round"/>'
                 f'<circle cx="{lx+9}" cy="94" r="4" fill="{t[key]}" stroke="{t["surface"]}" stroke-width="2"/>'
                 f'<text x="{lx+26}" y="98.5" font-size="13" fill="{t["ink2"]}">{name}</text>')
        lx += 26 + 8 * len(name) + 28
    # grid + y ticks
    for v in range(ymin, ymax + 1, 10):
        y = Y(v / 100)
        o.append(f'<line x1="{left}" y1="{y:.1f}" x2="{right}" y2="{y:.1f}" stroke="{t["grid"] if v != ymin else t["axis"]}" stroke-width="1"/>'
                 f'<text x="{left-10}" y="{y+4:.1f}" font-size="12" fill="{t["ink2"]}" text-anchor="end" style="font-variant-numeric: tabular-nums">{v}%</text>')
    # x ticks at measured history sizes
    for p in curve:
        x = X(p["tokens"])
        o.append(f'<line x1="{x:.1f}" y1="{bottom}" x2="{x:.1f}" y2="{bottom+5}" stroke="{t["axis"]}" stroke-width="1"/>'
                 f'<text x="{x:.1f}" y="{bottom+21}" font-size="12" fill="{t["ink2"]}" text-anchor="middle" style="font-variant-numeric: tabular-nums">{fmt_tokens(p["tokens"])}</text>')
    o.append(f'<text x="{(left+right)/2:.0f}" y="{bottom+48}" font-size="12" fill="{t["ink2"]}" text-anchor="middle">Conversation history per question, tokens (log scale)</text>')
    # series
    for key, col in (("bm25", "muted"), ("bamboo", "accent")):
        pts = [(X(p["tokens"]), Y(p[key])) for p in curve]
        path = " ".join(f"{'M' if i == 0 else 'L'}{x:.1f},{y:.1f}" for i, (x, y) in enumerate(pts))
        if key == "bamboo":
            area = path + f" L{pts[-1][0]:.1f},{bottom} L{pts[0][0]:.1f},{bottom} Z"
            o.append(f'<path d="{area}" fill="{t[col]}" fill-opacity="0.10" stroke="none"/>')
        o.append(f'<path d="{path}" fill="none" stroke="{t[col]}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
        for x, y in pts:
            o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4" fill="{t[col]}" stroke="{t["surface"]}" stroke-width="2"/>')
    # direct end labels (text ink), nudged apart only if they would overlap
    last = curve[-1]
    yb, ym = Y(last["bamboo"]), Y(last["bm25"])
    if abs(yb - ym) < 16:
        yb, ym = (yb - 8, ym + 8) if yb <= ym else (yb + 8, ym - 8)
    ex = X(last["tokens"]) + 10
    o.append(f'<text x="{ex:.1f}" y="{yb+4:.1f}" font-size="13" font-weight="600" fill="{t["ink"]}">{last["bamboo"]*100:.1f}%</text>')
    o.append(f'<text x="{ex:.1f}" y="{ym+4:.1f}" font-size="13" fill="{t["ink2"]}">{last["bm25"]*100:.1f}%</text>')
    o.append('</g></svg>')
    return "\n".join(o)


def cards_svg(cards, t):
    cols = 3
    rows = math.ceil(len(cards) / cols)
    cw, ch, pad = 250, 132, 20
    W = cols * cw + 2 * pad
    H = rows * ch + 2 * pad
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" '
         f'aria-label="Bamboo benchmark results: ' + escape("; ".join(f"{c['value']} {c['label']} ({c['bench']})" for c in cards)) + '">',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">']
    for i, c in enumerate(cards):
        r, k = divmod(i, cols)
        x, y = pad + k * cw, pad + r * ch
        if k:
            o.append(f'<line x1="{x}" y1="{y+12}" x2="{x}" y2="{y+ch-12}" stroke="{t["grid"]}" stroke-width="1"/>')
        if r:
            o.append(f'<line x1="{x+12}" y1="{y}" x2="{x+cw-12}" y2="{y}" stroke="{t["grid"]}" stroke-width="1"/>')
        o.append(f'<text x="{x+20}" y="{y+52}" font-size="38" font-weight="600" fill="{t["ink"]}">{escape(c["value"])}</text>')
        o.append(f'<text x="{x+20}" y="{y+80}" font-size="14" fill="{t["ink2"]}">{escape(c["label"])}</text>')
        o.append(f'<text x="{x+20}" y="{y+108}" font-size="11" letter-spacing="1.2" fill="{t["ink2"]}">{escape(c["bench"].upper())}</text>')
    o.append('</g></svg>')
    return "\n".join(o)


def main():
    results_file, out_dir = sys.argv[1:3]
    r = json.load(open(results_file))
    os.makedirs(out_dir, exist_ok=True)
    for mode, t in THEMES.items():
        with open(os.path.join(out_dir, f"bench-length-{mode}.svg"), "w") as f:
            f.write(length_chart(r["curve"], r["curve_source"], t))
        with open(os.path.join(out_dir, f"bench-cards-{mode}.svg"), "w") as f:
            f.write(cards_svg(r["cards"], t))
    print(f"wrote 4 SVGs to {out_dir}")


if __name__ == "__main__":
    main()
