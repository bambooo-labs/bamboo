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

Design: one series (Bamboo's relative recall gain over BM25) in the accent
hue, so the title names it and no legend is needed; 2px line, r=4 markers
with a 2px surface ring, a ~10% area wash, hairline solid grid, direct
label on the endpoint in text ink.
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


def lead_chart(curve, source, t):
    """Bamboo's relative Recall@5 gain over the BM25 baseline, by history length.

    One series, so no legend: the title names it. Gain = Bamboo's Recall@5
    divided by BM25's, minus one, in percent; the zero line is BM25.
    """
    W, H = 790, 400
    left, right, top, bottom = 64, 662, 104, 330
    leads = [(p["bamboo"] / p["bm25"] - 1) * 100 for p in curve]
    ymax = 5 * math.ceil(max(leads) / 5 + 0.2)
    xs = [math.log(p["tokens"]) for p in curve]
    x0, x1 = min(xs), max(xs)

    def X(tok):
        return left + (math.log(tok) - x0) / (x1 - x0) * (right - left)

    def Y(v):
        return bottom - v / ymax * (bottom - top)

    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" '
         f'aria-label="Bamboo\'s Recall at 5 gain over the LongMemEval BM25 baseline grows with conversation length, '
         f'from {leads[0]:+.1f}% at {fmt_tokens(curve[0]["tokens"])} tokens to {leads[-1]:+.1f}% at {fmt_tokens(curve[-1]["tokens"])}">',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">',
         f'<text x="32" y="44" font-size="20" font-weight="600" fill="{t["ink"]}">Bamboo vs BM25: recall gain grows with conversation length</text>',
         f'<text x="32" y="68" font-size="13" fill="{t["ink2"]}">Recall@5 gain over LongMemEval\'s BM25 baseline (Bamboo ÷ BM25 − 1) · {escape(source)}</text>']
    for v in range(0, ymax + 1, 5):
        y = Y(v)
        label = "0%" if v == 0 else f"+{v}%"
        o.append(f'<line x1="{left}" y1="{y:.1f}" x2="{right}" y2="{y:.1f}" stroke="{t["axis"] if v == 0 else t["grid"]}" stroke-width="1"/>'
                 f'<text x="{left-10}" y="{y+4:.1f}" font-size="12" fill="{t["ink2"]}" text-anchor="end" style="font-variant-numeric: tabular-nums">{label}</text>')
    for p in curve:
        x = X(p["tokens"])
        o.append(f'<line x1="{x:.1f}" y1="{bottom}" x2="{x:.1f}" y2="{bottom+5}" stroke="{t["axis"]}" stroke-width="1"/>'
                 f'<text x="{x:.1f}" y="{bottom+21}" font-size="12" fill="{t["ink2"]}" text-anchor="middle" style="font-variant-numeric: tabular-nums">{fmt_tokens(p["tokens"])}</text>')
    o.append(f'<text x="{(left+right)/2:.0f}" y="{bottom+48}" font-size="12" fill="{t["ink2"]}" text-anchor="middle">Conversation history per question, tokens (log scale)</text>')
    pts = [(X(p["tokens"]), Y(v)) for p, v in zip(curve, leads)]
    path = " ".join(f"{'M' if i == 0 else 'L'}{x:.1f},{y:.1f}" for i, (x, y) in enumerate(pts))
    area = path + f" L{pts[-1][0]:.1f},{bottom} L{pts[0][0]:.1f},{bottom} Z"
    o.append(f'<path d="{area}" fill="{t["accent"]}" fill-opacity="0.10" stroke="none"/>')
    o.append(f'<path d="{path}" fill="none" stroke="{t["accent"]}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
    for x, y in pts:
        o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4" fill="{t["accent"]}" stroke="{t["surface"]}" stroke-width="2"/>')
    # The zero line is BM25 itself; label it so the reference is explicit.
    o.append(f'<text x="{right:.1f}" y="{Y(0)-8:.1f}" font-size="12" fill="{t["ink2"]}" text-anchor="end">BM25 baseline</text>')
    # Direct label on the endpoint only (text ink, never the series color).
    xb, yb = pts[-1]
    o.append(f'<text x="{xb+10:.1f}" y="{yb+4:.1f}" font-size="13" font-weight="600" fill="{t["ink"]}">{leads[-1]:+.1f}%</text>'
             f'<text x="{xb+10:.1f}" y="{yb+20:.1f}" font-size="12" fill="{t["ink2"]}">vs BM25</text>')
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
            f.write(lead_chart(r["curve"], r["curve_source"], t))
        with open(os.path.join(out_dir, f"bench-cards-{mode}.svg"), "w") as f:
            f.write(cards_svg(r["cards"], t))
    print(f"wrote 4 SVGs to {out_dir}")


if __name__ == "__main__":
    main()
