# SPDX-License-Identifier: Elastic-2.0
"""Render the benchmark images used in the README, from measured results.

    python make_charts.py RESULTS_JSON OUT_DIR

RESULTS_JSON (written by the commands in README.md) holds:
  "recall_at_k": [{"k": int, "bamboo": float, "bm25": float}, ...]  recall_all@k, 0-1
  "recall_source": str
  "combined_from": {"file": str, "bamboo": LABEL, "bm25": LABEL, "ks": [int, ...]}
                   the README chart's points, read from that recall_by_k.py output
                   (path relative to RESULTS_JSON); its split and question count
                   become the chart's source line
  "combined_label": str
  "cards": [{"value": str, "label": str, "bench": str}, ...]
           a card with "recall_by_k": {"system": LABEL, "k": int} instead of
           "value" takes its value from the same file
  "curve": [{"tokens": int, "bamboo": float, "bm25": float}, ...]   recall@5, 0-1
  "curve_source": str

Writes OUT_DIR/bench-half-{light,dark}.svg (the README chart: smooth Recall@k
of Bamboo's combined search vs BM25, top 3-15, with the gap in percentage
points at the last point), OUT_DIR/bench-length-{light,dark}.svg
(Recall@5 vs history length), OUT_DIR/bench-recall-{light,dark}.svg
(Recall@k, top 1-50) and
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


def length_chart(curve, source, t):
    """Real Recall@5 for Bamboo and LongMemEval's BM25 baseline by history
    length; the shaded band is Bamboo's lead."""
    W, H = 790, 430
    left, right, top, bottom = 64, 660, 128, 360
    ymin, ymax = 50, 100
    xs = [math.log(p["tokens"]) for p in curve]
    x0, x1 = min(xs), max(xs)

    def X(tok):
        return left + (math.log(tok) - x0) / (x1 - x0) * (right - left)

    def Y(v):
        return bottom - (v * 100 - ymin) / (ymax - ymin) * (bottom - top)

    gap = (curve[-1]["bamboo"] - curve[-1]["bm25"]) * 100
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" '
         f'role="img" aria-label="Recall at 5 versus conversation length. '
         + escape("; ".join(f"{fmt_tokens(p['tokens'])}: Bamboo {p['bamboo']*100:.1f}%, BM25 {p['bm25']*100:.1f}%" for p in curve)) + '">',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">',
         f'<text x="32" y="44" font-size="20" font-weight="600" fill="{t["ink"]}">Bamboo\'s lead over BM25 grows with conversation length</text>',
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
            low = [(X(p["tokens"]), Y(p["bm25"])) for p in curve]
            band = path + " " + " ".join(f"L{x:.1f},{y:.1f}" for x, y in reversed(low)) + " Z"
            o.append(f'<path d="{band}" fill="{t[col]}" fill-opacity="0.12" stroke="none"/>')
        o.append(f'<path d="{path}" fill="none" stroke="{t[col]}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>')
        for x, y in pts:
            o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="4" fill="{t[col]}" stroke="{t["surface"]}" stroke-width="2"/>')
    # direct end labels (text ink), nudged apart only if they would overlap
    last = curve[-1]
    yb, ym = Y(last["bamboo"]), Y(last["bm25"])
    if abs(yb - ym) < 16:
        yb, ym = (yb - 8, ym + 8) if yb <= ym else (yb + 8, ym - 8)
    ex = X(last["tokens"]) + 10
    o.append(f'<text x="{ex:.1f}" y="{yb+4:.1f}" font-size="13" font-weight="600" fill="{t["ink"]}">Bamboo {last["bamboo"]*100:.1f}%</text>')
    o.append(f'<text x="{ex:.1f}" y="{ym+4:.1f}" font-size="13" fill="{t["ink2"]}">BM25 {last["bm25"]*100:.1f}%</text>')
    # the lead at the longest history, centred in the band's last segment
    prev = curve[-2]
    xm = (X(prev["tokens"]) + X(last["tokens"])) / 2
    ymid = (Y(prev["bamboo"]) + Y(last["bamboo"]) + Y(prev["bm25"]) + Y(last["bm25"])) / 4
    o.append(f'<text x="{xm:.1f}" y="{ymid+4:.1f}" font-size="12" font-weight="600" fill="{t["ink"]}" text-anchor="middle">+{gap:.1f} pts</text>')
    o.append('</g></svg>')
    return "\n".join(o)


def monotone_path(pts):
    """Smooth SVG path through pts (x ascending) with monotone cubic
    (Fritsch-Carlson) interpolation: it passes through every measured point
    and never overshoots between them."""
    n = len(pts)
    dx = [pts[i + 1][0] - pts[i][0] for i in range(n - 1)]
    sl = [(pts[i + 1][1] - pts[i][1]) / dx[i] for i in range(n - 1)]
    m = [sl[0]] + [0.0 if sl[i - 1] * sl[i] <= 0 else (sl[i - 1] + sl[i]) / 2 for i in range(1, n - 1)] + [sl[-1]]
    for i in range(n - 1):
        if sl[i] == 0:
            m[i] = m[i + 1] = 0.0
            continue
        a, b = m[i] / sl[i], m[i + 1] / sl[i]
        h = a * a + b * b
        if h > 9:
            k = 3 / math.sqrt(h)
            m[i], m[i + 1] = k * a * sl[i], k * b * sl[i]
    d = f"M{pts[0][0]:.1f},{pts[0][1]:.1f}"
    for i in range(n - 1):
        (x0, y0), (x1, y1) = pts[i], pts[i + 1]
        d += (f" C{x0 + dx[i] / 3:.1f},{y0 + m[i] * dx[i] / 3:.1f}"
              f" {x1 - dx[i] / 3:.1f},{y1 - m[i + 1] * dx[i] / 3:.1f} {x1:.1f},{y1:.1f}")
    return d


GRADIENT = {"light": ("#0ea5c6", "#2f6fe0", "#7c4ddb"), "dark": ("#38c6f0", "#4f7df3", "#8f63f5")}


def half_chart(points, source, label, mode, t):
    """Recall@k for k = 3..15 as two smooth curves on a 50-100% axis, with
    each line's end value and the gap in percentage points at the last point."""
    pts = [p for p in points if 3 <= p["k"] <= 15]
    ymin = 0.5
    W, H = 790, 580
    left, right, top, bottom = 70, 630, 120, 500
    xmax = 15

    def X(k):
        return left + k / xmax * (right - left)

    def Y(v):
        return bottom - (v - ymin) / (1 - ymin) * (bottom - top)

    g = GRADIENT[mode]
    bam = [(X(p["k"]), Y(p["bamboo"])) for p in pts]
    bm = [(X(p["k"]), Y(p["bm25"])) for p in pts]
    last = pts[-1]
    # The gap in percentage points, from the rounded end values shown, so the
    # gap label is exactly the difference of the two end labels.
    gain = round(round(last["bamboo"] * 100, 1) - round(last["bm25"] * 100, 1), 1)
    lead = f"{abs(gain):.1f} percentage points " + ("behind" if gain < 0 else "ahead")
    o = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" '
         f'aria-label="Smooth line chart of Recall at k on LongMemEval-S. '
         + escape("; ".join(f"top {p['k']}: Bamboo {p['bamboo']*100:.1f}%, BM25 {p['bm25']*100:.1f}%" for p in pts))
         + f". At top {last['k']}, Bamboo is {lead}" + '">',
         f'<defs><linearGradient id="bamboo-{mode}" gradientUnits="userSpaceOnUse" x1="{left}" y1="0" x2="{right}" y2="0">'
         f'<stop offset="0" stop-color="{g[0]}"/><stop offset="0.45" stop-color="{g[1]}"/><stop offset="1" stop-color="{g[2]}"/>'
         f'</linearGradient></defs>',
         f'<rect x="0.5" y="0.5" width="{W-1}" height="{H-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
         f'<g font-family="{FONT}">',
         f'<text x="32" y="56" font-size="30" font-weight="500" fill="{t["ink"]}">Bamboo retrieval</text>',
         f'<text x="32" y="82" font-size="13" fill="{t["ink2"]}">Questions with all evidence in the top k sessions · {escape(source)}</text>',
         f'<text x="32" y="102" font-size="13" fill="{t["ink2"]}">{escape(label)}</text>']
    # axes: thin, no grid, like a keynote slide
    o.append(f'<line x1="{left}" y1="{top-10}" x2="{left}" y2="{bottom}" stroke="{t["axis"]}" stroke-width="1.5"/>'
             f'<line x1="{left}" y1="{bottom}" x2="{right+20}" y2="{bottom}" stroke="{t["axis"]}" stroke-width="1.5"/>')
    for v in range(50, 101, 10):
        o.append(f'<text x="{left-10}" y="{Y(v/100)+4:.1f}" font-size="11" fill="{t["ink2"]}" text-anchor="end" style="font-variant-numeric: tabular-nums">{v}%</text>')
    for k in range(0, xmax + 1, 3):
        o.append(f'<text x="{X(k):.1f}" y="{bottom+20}" font-size="11" fill="{t["ink2"]}" text-anchor="middle" style="font-variant-numeric: tabular-nums">{k}</text>')
    o.append(f'<text x="{(left+right)/2:.0f}" y="{bottom+44}" font-size="12" fill="{t["ink2"]}" text-anchor="middle">Sessions returned per question</text>')
    o.append(f'<text transform="translate(24 {(top+bottom)/2:.0f}) rotate(-90)" font-size="12" fill="{t["ink2"]}" text-anchor="middle">Evidence found</text>')
    # curves
    o.append(f'<path d="{monotone_path(bm)}" fill="none" stroke="{t["muted"]}" stroke-width="4" stroke-linecap="round"/>')
    o.append(f'<path d="{monotone_path(bam)}" fill="none" stroke="url(#bamboo-{mode})" stroke-width="4" stroke-linecap="round"/>')
    # measured points, small
    for (x, y) in bm:
        o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="2.5" fill="{t["surface"]}" stroke="{t["muted"]}" stroke-width="1.5"/>')
    for i, (x, y) in enumerate(bam):
        o.append(f'<circle cx="{x:.1f}" cy="{y:.1f}" r="2.5" fill="{t["surface"]}" stroke="{g[0] if i == 0 else g[1] if i < len(bam) - 1 else g[2]}" stroke-width="1.5"/>')
    # the gap at the end of the lines: dotted connector (top end to bottom end,
    # whichever line is higher) + signed gain
    (xb, yb), (xm, ym) = bam[-1], bm[-1]
    (xh, yh), (xl, yl) = sorted([(xb, yb), (xm, ym)], key=lambda p: p[1])
    o.append(f'<line x1="{xh:.1f}" y1="{yh+8:.1f}" x2="{xl:.1f}" y2="{yl-8:.1f}" stroke="{t["ink"]}" stroke-width="2" stroke-dasharray="0.1 5" stroke-linecap="round"/>')
    o.append(f'<text x="{xb-12:.1f}" y="{(yb + ym) / 2 + 6:.1f}" font-size="17" font-weight="600" fill="{t["ink"]}" text-anchor="end">{gain:+.1f} pts</text>')
    # series names and end values
    o.append(f'<text x="{xb+14:.1f}" y="{yb+6:.1f}" font-size="16" font-weight="600" fill="{t["ink"]}">Bamboo {last["bamboo"]*100:.1f}%</text>')
    o.append(f'<text x="{xm+14:.1f}" y="{ym+6:.1f}" font-size="16" font-weight="600" fill="{t["ink2"]}">BM25 {last["bm25"]*100:.1f}%</text>')
    o.append('</g></svg>')
    return "\n".join(o)


def cards_svg(cards, t):
    cols = 3
    rows = math.ceil(len(cards) / cols)
    cw, ch, pad = 270, 132, 20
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


SPLIT_NAMES = {"all": "scored", "heldout": "held-out", "tuning": "tuning"}


def load_combined(results_file, r):
    """Fill combined_at_k, combined_source and recall_by_k card values from the
    recall_by_k.py output named in combined_from, so nothing is copied by hand."""
    spec = r["combined_from"]
    path = os.path.join(os.path.dirname(os.path.abspath(results_file)), spec["file"])
    rk = json.load(open(path))
    systems = rk["systems"]

    def pct(label, k):
        if label not in systems or str(k) not in systems[label]:
            raise SystemExit(f"{spec['file']}: no recall_all@{k} for {label!r}")
        return systems[label][str(k)]

    r["combined_at_k"] = [
        {"k": k, "bamboo": pct(spec["bamboo"], k) / 100, "bm25": pct(spec["bm25"], k) / 100}
        for k in spec["ks"]
    ]
    split = SPLIT_NAMES.get(rk.get("split"))
    if split is None:
        raise SystemExit(f"{spec['file']}: unknown or missing split {rk.get('split')!r}")
    r["combined_source"] = f"LongMemEval_S, {rk['scored_questions']} {split} questions"
    for c in r["cards"]:
        ref = c.pop("recall_by_k", None)
        if ref is not None:
            c["value"] = f"{pct(ref['system'], ref['k']):.1f}%"


def main():
    results_file, out_dir = sys.argv[1:3]
    r = json.load(open(results_file))
    load_combined(results_file, r)
    os.makedirs(out_dir, exist_ok=True)
    for mode, t in THEMES.items():
        with open(os.path.join(out_dir, f"bench-length-{mode}.svg"), "w") as f:
            f.write(length_chart(r["curve"], r["curve_source"], t))
        with open(os.path.join(out_dir, f"bench-half-{mode}.svg"), "w") as f:
            f.write(half_chart(r["combined_at_k"], r["combined_source"], r["combined_label"], mode, t))
        with open(os.path.join(out_dir, f"bench-recall-{mode}.svg"), "w") as f:
            f.write(recall_chart(r["recall_at_k"], r["recall_source"], t))
        with open(os.path.join(out_dir, f"bench-cards-{mode}.svg"), "w") as f:
            f.write(cards_svg(r["cards"], t))
    print(f"wrote 8 SVGs to {out_dir}")


if __name__ == "__main__":
    main()
