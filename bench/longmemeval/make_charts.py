# SPDX-License-Identifier: Elastic-2.0
"""Render the benchmark images used in the README, from measured results.

    python make_charts.py RESULTS_JSON OUT_DIR

RESULTS_JSON (written by the commands in README.md) holds:
  "recall_at_k": [{"k": int, "bamboo": float, "bm25": float}, ...]  recall_all@k, 0-1
  "recall_source": str
  "cards": [{"value": str, "label": str, "bench": str}, ...]
  ("curve"/"curve_source", the LongMemEval_M length sweep, feed the cards.)

Writes OUT_DIR/bench-recall-{light,dark}.svg and
OUT_DIR/bench-cards-{light,dark}.svg. Each mode is its own selected palette
(not an automatic flip), shown on GitHub with <picture> + prefers-color-scheme.

Design: emphasis form - Bamboo in the accent hue, the BM25 baseline in a
de-emphasis gray, both real measurements; a legend plus
direct end labels in text ink; 2px lines, r=4 markers with a 2px surface
ring, a ~10% wash for the gap between the lines, hairline solid grid.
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


def recall_chart(points, source, t):
    """Real Recall@k for Bamboo and LongMemEval's BM25 baseline.

    x: sessions returned (k, evenly spaced); y: share of questions with all
    evidence in the top k (recall_all@k), 0-100%. The band between the two
    lines is Bamboo's lead; both lines are measured values.
    """
    W, H = 790, 450
    left, right, top, bottom = 64, 700, 120, 380
    n = len(points)

    def X(i):
        return left + i / (n - 1) * (right - left)

    def Y(v):
        return bottom - v * (bottom - top)

    hi = max(points, key=lambda p: p["bamboo"] - p["bm25"])
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" '
         f'aria-label="Line chart of Recall at k on LongMemEval-S for Bamboo and BM25. Both rise as more sessions are returned; '
         + escape("; ".join(f"top {p['k']}: Bamboo {p['bamboo']*100:.1f}%, BM25 {p['bm25']*100:.1f}%" for p in points)) + '">',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">',
         f'<text x="32" y="44" font-size="20" font-weight="600" fill="{t["ink"]}">Bamboo finds the evidence sooner than BM25</text>',
         f'<text x="32" y="68" font-size="13" fill="{t["ink2"]}">Questions with all evidence in the top k sessions (Recall@k) · {escape(source)}</text>']
    lx = 32
    for key, name in (("accent", "Bamboo"), ("muted", "BM25 (LongMemEval baseline)")):
        o.append(f'<line x1="{lx}" y1="94" x2="{lx+18}" y2="94" stroke="{t[key]}" stroke-width="2" stroke-linecap="round"/>'
                 f'<circle cx="{lx+9}" cy="94" r="4" fill="{t[key]}" stroke="{t["surface"]}" stroke-width="2"/>'
                 f'<text x="{lx+26}" y="98.5" font-size="13" fill="{t["ink2"]}">{name}</text>')
        lx += 26 + 7 * len(name) + 28
    for v in range(0, 101, 20):
        y = Y(v / 100)
        o.append(f'<line x1="{left}" y1="{y:.1f}" x2="{right}" y2="{y:.1f}" stroke="{t["axis"] if v == 0 else t["grid"]}" stroke-width="1"/>'
                 f'<text x="{left-10}" y="{y+4:.1f}" font-size="12" fill="{t["ink2"]}" text-anchor="end" style="font-variant-numeric: tabular-nums">{v}%</text>')
    for i, p in enumerate(points):
        x = X(i)
        o.append(f'<line x1="{x:.1f}" y1="{bottom}" x2="{x:.1f}" y2="{bottom+5}" stroke="{t["axis"]}" stroke-width="1"/>'
                 f'<text x="{x:.1f}" y="{bottom+21}" font-size="12" fill="{t["ink2"]}" text-anchor="middle" style="font-variant-numeric: tabular-nums">top {p["k"]}</text>')
    o.append(f'<text x="{(left+right)/2:.0f}" y="{bottom+48}" font-size="12" fill="{t["ink2"]}" text-anchor="middle">Sessions returned per question</text>')
    bam = [(X(i), Y(p["bamboo"])) for i, p in enumerate(points)]
    bm = [(X(i), Y(p["bm25"])) for i, p in enumerate(points)]

    def line(pts):
        return " ".join(f"{'M' if i == 0 else 'L'}{x:.1f},{y:.1f}" for i, (x, y) in enumerate(pts))

    band = line(bam) + " " + " ".join(f"L{x:.1f},{y:.1f}" for x, y in reversed(bm)) + " Z"
    o.append(f'<path d="{band}" fill="{t["accent"]}" fill-opacity="0.10" stroke="none"/>')
    for pts, key in ((bm, "muted"), (bam, "accent")):
        o.append(f'<path d="{line(pts)}" fill="none" stroke="{t[key]}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
        for x, y in pts:
            o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4" fill="{t[key]}" stroke="{t["surface"]}" stroke-width="2"/>')
    # Direct labels at the widest gap (text ink, never the series color).
    i = points.index(hi)
    (xa, ya), (xb, yb) = bam[i], bm[i]
    o.append(f'<text x="{xa-10:.1f}" y="{ya-12:.1f}" font-size="13" font-weight="600" fill="{t["ink"]}" text-anchor="end">Bamboo {hi["bamboo"]*100:.1f}%</text>')
    o.append(f'<text x="{xb+10:.1f}" y="{yb+20:.1f}" font-size="13" fill="{t["ink2"]}">BM25 {hi["bm25"]*100:.1f}%</text>')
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
        with open(os.path.join(out_dir, f"bench-recall-{mode}.svg"), "w") as f:
            f.write(recall_chart(r["recall_at_k"], r["recall_source"], t))
        with open(os.path.join(out_dir, f"bench-cards-{mode}.svg"), "w") as f:
            f.write(cards_svg(r["cards"], t))
    print(f"wrote 4 SVGs to {out_dir}")


if __name__ == "__main__":
    main()
