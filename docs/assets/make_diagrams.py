#!/usr/bin/env python3
# SPDX-License-Identifier: Elastic-2.0
"""Draw the README's engineering diagrams as SVG, one light and one dark file each.

    python3 docs/assets/make_diagrams.py            # writes docs/assets/diagram-*-{light,dark}.svg

Edit this script and regenerate; never hand-edit the SVGs. Standard library only.
The palette and font match bench/longmemeval/make_charts.py.
"""
from __future__ import annotations

import os
from html import escape

OUT_DIR = os.path.dirname(os.path.abspath(__file__))

FONT = 'system-ui, -apple-system, &quot;Segoe UI&quot;, Helvetica, Arial, sans-serif'
MONO = 'ui-monospace, SFMono-Regular, Menlo, Consolas, &quot;DejaVu Sans Mono&quot;, monospace'

THEMES = {
    "light": {
        "surface": "#ffffff", "panel": "#f6f7f9", "border": "#d6d9de", "ink": "#191919",
        "ink2": "#5f6368", "muted": "#9aa0a6", "accent": "#257de0", "accent_soft": "#eaf2fd",
        "store": "#1f9d74", "store_soft": "#e7f6f0", "warn": "#b26a00", "warn_soft": "#fdf3e1",
        "code_bg": "#f1f3f5",
    },
    "dark": {
        "surface": "#191919", "panel": "#222326", "border": "#3b3d42", "ink": "#efefef",
        "ink2": "#a3a7ad", "muted": "#6e7378", "accent": "#338ced", "accent_soft": "#1a2738",
        "store": "#2fbf8f", "store_soft": "#16302a", "warn": "#e0a040", "warn_soft": "#2d2515",
        "code_bg": "#26282c",
    },
}


class Svg:
    """A tiny drawing helper: boxes, arrows and text in one theme."""

    def __init__(self, w: int, h: int, t: dict, title: str, subtitle: str, desc: str):
        self.w, self.h, self.t = w, h, t
        self.o = [
            f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" aria-label="{escape(desc)}">',
            f'<title>{escape(title)}</title><desc>{escape(desc)}</desc>',
            "<defs>",
            self._marker("ah", t["ink2"]),
            self._marker("ah-accent", t["accent"]),
            self._marker("ah-store", t["store"]),
            self._marker("ah-warn", t["warn"]),
            "</defs>",
            f'<rect x="0.5" y="0.5" width="{w-1}" height="{h-1}" rx="12" fill="{t["surface"]}" stroke="{t["border"]}"/>',
            f'<g font-family="{FONT}">',
            f'<text x="32" y="44" font-size="20" font-weight="600" fill="{t["ink"]}">{escape(title)}</text>',
            f'<text x="32" y="68" font-size="13" fill="{t["ink2"]}">{escape(subtitle)}</text>',
        ]

    @staticmethod
    def _marker(mid: str, color: str) -> str:
        return (f'<marker id="{mid}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" '
                f'orient="auto-start-reverse"><path d="M0,0 L10,5 L0,10 z" fill="{color}"/></marker>')

    def styles(self, kind: str):
        t = self.t
        return {
            "plain": (t["panel"], t["border"], ""),
            "accent": (t["accent_soft"], t["accent"], ""),
            "store": (t["store_soft"], t["store"], ""),
            "warn": (t["warn_soft"], t["warn"], ""),
            "ghost": (t["surface"], t["muted"], ' stroke-dasharray="5 4"'),
            "frame": ("none", t["accent"], ' stroke-dasharray="6 5"'),
            "code": (t["code_bg"], t["border"], ""),
        }[kind]

    def box(self, x, y, w, h, title=None, lines=(), kind="plain", mono_title=False, rx=10,
            title_size=14, line_size=12, pad=14, center=False):
        fill, stroke, extra = self.styles(kind)
        t = self.t
        self.o.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" fill="{fill}" stroke="{stroke}"{extra}/>')
        tx = x + w / 2 if center else x + pad
        anchor = ' text-anchor="middle"' if center else ""
        cy = y + pad + title_size - 2
        if title:
            fam = f' font-family="{MONO}"' if mono_title else ""
            color = t["muted"] if kind == "ghost" else t["ink"]
            self.o.append(f'<text x="{tx}" y="{cy}" font-size="{title_size}" font-weight="600" fill="{color}"{fam}{anchor}>{escape(title)}</text>')
            cy += line_size + 7
        for line in lines:
            mono = isinstance(line, tuple)
            text = (line[0] if mono else line).replace("  ", "\u00a0\u00a0")
            fam = f' font-family="{MONO}"' if mono else ""
            size = line_size - 0.5 if mono else line_size
            color = t["muted"] if kind == "ghost" else (t["ink"] if mono else t["ink2"])
            self.o.append(f'<text x="{tx}" y="{cy}" font-size="{size}" fill="{color}"{fam}{anchor}>{escape(text)}</text>')
            cy += line_size + 6

    def pill(self, x, y, w, h, text, kind="plain", size=13, mono=False):
        fill, stroke, extra = self.styles(kind)
        fam = f' font-family="{MONO}"' if mono else ""
        self.o.append(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{h/2}" fill="{fill}" stroke="{stroke}"{extra}/>')
        self.o.append(f'<text x="{x+w/2}" y="{y+h/2+size*0.36:.1f}" font-size="{size}" font-weight="600" fill="{self.t["ink"]}" text-anchor="middle"{fam}>{escape(text)}</text>')

    def chip(self, x, y, text, kind="accent", size=10.5):
        w = len(text) * size * 0.62 + 12
        fill, stroke, _ = self.styles(kind)
        self.o.append(f'<rect x="{x}" y="{y}" width="{w:.1f}" height="17" rx="8.5" fill="{fill}" stroke="{stroke}"/>')
        self.o.append(f'<text x="{x+w/2:.1f}" y="{y+12.2}" font-size="{size}" fill="{stroke}" text-anchor="middle" font-family="{MONO}">{escape(text)}</text>')
        return w

    def arrow(self, pts, label=None, color="ink2", dashed=False, label_at=0.5, label_dx=0, label_dy=-6,
              both=False, label_anchor="middle", width=1.4):
        c = self.t[color]
        marker = {"ink2": "ah", "accent": "ah-accent", "store": "ah-store", "warn": "ah-warn"}[color]
        d = "M" + " L".join(f"{x},{y}" for x, y in pts)
        dash = ' stroke-dasharray="5 4"' if dashed else ""
        start = f' marker-start="url(#{marker})"' if both else ""
        self.o.append(f'<path d="{d}" fill="none" stroke="{c}" stroke-width="{width}"{dash}{start} marker-end="url(#{marker})"/>')
        if label:
            # Place the label on the longest segment, at label_at along it.
            segs = list(zip(pts, pts[1:]))
            (x1, y1), (x2, y2) = max(segs, key=lambda s: abs(s[1][0]-s[0][0]) + abs(s[1][1]-s[0][1]))
            lx, ly = x1 + (x2 - x1) * label_at + label_dx, y1 + (y2 - y1) * label_at + label_dy
            self.text(lx, ly, label, size=11, color="ink2", anchor=label_anchor, halo=True)

    def text(self, x, y, s, size=12, color="ink2", anchor="start", weight=None, mono=False, halo=False, italic=False):
        fam = f' font-family="{MONO}"' if mono else ""
        wt = f' font-weight="{weight}"' if weight else ""
        it = ' font-style="italic"' if italic else ""
        an = f' text-anchor="{anchor}"' if anchor != "start" else ""
        h = (f' stroke="{self.t["surface"]}" stroke-width="4" paint-order="stroke" stroke-linejoin="round"'
             if halo else "")
        self.o.append(f'<text x="{x}" y="{y}" font-size="{size}" fill="{self.t[color]}"{fam}{wt}{it}{an}{h}>{escape(s)}</text>')

    def line(self, x1, y1, x2, y2, color="border", width=1, dashed=False):
        dash = ' stroke-dasharray="4 4"' if dashed else ""
        self.o.append(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{self.t[color]}" stroke-width="{width}"{dash}/>')

    def render(self) -> str:
        return "\n".join(self.o + ["</g>", "</svg>", ""])


# --------------------------------------------------------------------------- architecture

def architecture(t):
    s = Svg(1000, 600, t, "How Bamboo fits together",
            "One program, bamboo serve. Every write is one atomic batch in SlateDB, kept in a folder or a bucket.",
            "Architecture: AI apps reach bamboo serve through MCP, HTTP, gRPC or the memory proxy. Inside, a gateway checks tokens and scopes, "
            "the engine runs openCypher and memory.recall and a single fenced writer commits each statement as one SlateDB WriteBatch. "
            "SlateDB with a foyer cache stores everything in a local folder or an S3-compatible bucket. Embeddings are optional.")
    s.text(32, 100, "YOUR AI", size=11, weight=600, color="muted")
    s.text(252, 100, "WAYS IN", size=11, weight=600, color="muted")
    s.text(812, 100, "STORAGE", size=11, weight=600, color="muted")

    apps = [
        ("Claude Desktop · Claude Code", ["Cursor · Windsurf · VS Code"]),
        ("ChatGPT, online assistants", ["remote MCP over HTTPS"]),
        ("Your own agents", ["Python · TypeScript SDK · curl"]),
        ("An OpenAI / Anthropic app", ["only its base URL changes"]),
    ]
    ways = [
        ("bamboo mcp", ["stdio bridge, added to each", "app by bamboo connect"]),
        ("POST /mcp", ["OAuth 2.1 sign-in", "HTTPS (rustls)"]),
        ("/v1/remember  /v1/recall", ["/v1/cypher · HTTP/2 JSON", "gRPC bamboo.v1.Bamboo"]),
        ("bamboo proxy :8787", ["adds a <memory> block", "to each request"]),
    ]
    ys = [112, 200, 288, 376]
    for (title, lines), (wt, wl), y in zip(apps, ways, ys):
        s.box(32, y, 190, 72, title, lines, title_size=13)
        s.box(252, y, 196, 72, wt, wl, kind="code", mono_title=True, title_size=12.5)
        s.arrow([(222, y + 36), (252, y + 36)])
    s.box(252, 480, 196, 56, "OpenAI / Anthropic API", ["your key, passed through"], kind="ghost", title_size=12.5)
    s.arrow([(350, 448), (350, 480)], color="ink2")

    # bamboo serve frame
    s.box(484, 92, 300, 480, kind="frame", rx=14)
    s.text(500, 114, "bamboo serve", size=13, weight=600, color="accent", mono=True)
    s.text(768, 114, "~20 MB idle", size=11, color="ink2", anchor="end")
    for y in ys:
        s.arrow([(448, y + 36), (500, y + 36)], color="accent")
    # Gateway spans the four inputs.
    s.box(500, 128, 268, 304, kind="accent")
    s.text(516, 154, "Gateway", size=14, weight=600, color="ink")
    gw = ["bearer tokens (stored hashed)", "or anonymous on 127.0.0.1",
          "scopes: private · team:<id> · company", "rate limits · audit actor"]
    for i, l in enumerate(gw):
        s.text(516, 176 + i * 18, l, size=12)
    s.box(516, 260, 236, 160, "Engine", [
        "reads: openCypher planner,",
        "  memory.recall (BM25 ∥ vectors",
        "  → weighted RRF → graph)",
        "writes: one fenced writer per",
        "  partition, lease in the bucket",
        "visibility checked inside scans",
    ], kind="plain", title_size=13, line_size=11.5)
    s.box(500, 448, 268, 108, "SlateDB + foyer cache", [
        "one atomic WriteBatch per statement:",
        ("V/ E/ AO/ AI/ LB/ PI/ FT/ VEC/ TX/ AU/",),
        "records, adjacency, BM25, int8 vectors,",
        "idempotency and audit commit together",
    ], kind="store", title_size=13, line_size=11)
    s.arrow([(634, 420), (634, 448)], color="store", both=True)

    # Embeddings (optional)
    s.box(812, 236, 160, 96, "Embeddings", ["optional · local Ollama", "or any OpenAI-", "compatible endpoint"], kind="ghost", title_size=13)
    s.arrow([(752, 300), (812, 300)], label="text → vector", label_dy=-8, dashed=True)

    # Storage
    s.box(812, 380, 160, 176, "Object storage", [
        "a local folder (file://)",
        "Amazon S3",
        "Cloudflare R2",
        "SeaweedFS · RustFS",
        "conditional puts for",
        "the writer lease",
    ], kind="store", title_size=13)
    s.arrow([(768, 502), (812, 502)], color="store")
    return s.render()


# --------------------------------------------------------------------------- recall pipeline

def recall_pipeline(t):
    s = Svg(1000, 484, t, "How recall picks the facts",
            "memory.recall: the same steps behind MCP, HTTP and the SDKs (the proxy packs ≤ 1,200 tokens). Default settings shown.",
            "Recall pipeline: the question runs a BM25 keyword search and an int8 vector search in parallel; weighted reciprocal rank fusion "
            "combines them (keyword weight 1, vector weight 3, k 60); graph expansion adds connected facts; results are ranked by relevance and "
            "packed into a 1,500-token budget as a numbered memory block. Vector search needs an embedding model; without one, recall uses "
            "keywords and the graph. Visibility and time are filtered inside every scan.")
    s.box(32, 150, 140, 92, "Question", [("why did",), ("checkout-api", ), ("return ERR_504?",)], kind="code", title_size=13)
    s.box(204, 100, 190, 88, "Keyword search", ["BM25 over FT/ postings", "stemmed English", "k1 0.6 · b 0.75"], title_size=13)
    s.box(204, 204, 190, 88, "Meaning search", ["optional: needs a model", "int8 dot product over VEC/", "or VI/ clusters"], kind="ghost", title_size=13)
    s.arrow([(172, 180), (188, 180), (188, 146), (204, 146)])
    s.arrow([(172, 212), (188, 212), (188, 246), (204, 246)])
    s.box(424, 144, 164, 104, "Weighted RRF", [("1/(60+rank_kw)",), ("+ 3/(60+rank_vec)",), "ties share a rank"], kind="accent", title_size=13)
    s.arrow([(394, 146), (409, 146), (409, 180), (424, 180)])
    s.arrow([(394, 246), (409, 246), (409, 212), (424, 212)])
    s.box(614, 144, 156, 104, "Graph expansion", ["top 8 seeds, 1 hop", "neighbour × 0.5", "shared entity × 0.05"], kind="accent", title_size=13)
    s.arrow([(588, 196), (614, 196)])
    s.box(796, 144, 176, 104, "Rank & pack", ["relevance first; ties go to", "confidence, then newer", "≤ 1,500 tokens"], title_size=13, line_size=11.5)
    s.arrow([(770, 196), (796, 196)])

    # output block
    s.box(204, 312, 768, 96, kind="code")
    out = [
        '<memory query="why did checkout-api return ERR_504?" facts="2">',
        "[1] Alex raised the checkout-api timeout to 30 seconds after ERR_504 · about: Alex, checkout-api",
        "[2] ERR_504 started after the payments-db failover · source: slack://#payments",
        "</memory>",
    ]
    for i, l in enumerate(out):
        s.text(220, 336 + i * 19, l, size=11.5, color="ink", mono=True)
    s.arrow([(884, 248), (884, 312)], color="ink2")
    s.text(32, 332, "What your AI gets:", size=12, weight=600, color="ink")
    s.text(32, 350, "numbered facts with", size=12)
    s.text(32, 368, "dates, entities and", size=12)
    s.text(32, 386, "sources, to quote", size=12)

    # band: filters inside every scan
    s.box(204, 424, 768, 34, kind="warn", rx=8)
    s.text(220, 446, "Inside every scan and hop:", size=12, weight=600, color="ink")
    s.text(380, 446, "visibility (private · team:<id> · company) and time (as_of) are applied by the planner.", size=12)
    return s.render()


# --------------------------------------------------------------------------- memory graph

def memory_graph(t):
    s = Svg(1000, 600, t, "What Bamboo stores",
            "Facts link to the people and services they are about and to where they came from. A change adds a fact; the old one stays.",
            "Memory graph: four facts about an incident. 'checkout-api timeout is 10 seconds' is superseded by 'Alex raised the checkout-api "
            "timeout to 30 seconds after ERR_504'. Facts link with ABOUT edges to the entities Alex, checkout-api and payments-db, and with a "
            "FROM edge to the episode slack://#payments. A private fact records that Alex likes summaries as three bullets. A timeline shows "
            "that recall as of November 10 returns the 10 second timeout and recall now returns 30 seconds.")
    # facts
    FX, FW = 300, 340
    s.text(FX, 100, "FACTS (:Fact)", size=11, weight=600, color="muted")
    s.text(740, 100, "ENTITIES (:Entity)", size=11, weight=600, color="muted")
    s.text(32, 100, "SOURCES (:Episode)", size=11, weight=600, color="muted")

    s.box(FX, 112, FW, 64, "checkout-api timeout is 10 seconds", ["valid Nov 3 → Dec 1 · kept for as_of"], kind="ghost", title_size=13)
    s.chip(FX + FW - 108, 148, "team:payments", kind="plain")
    s.box(FX, 214, FW, 78, "Alex raised the checkout-api timeout", ["to 30 seconds after ERR_504", "valid from Dec 1"], kind="accent", title_size=13)
    s.chip(FX + FW - 108, 270, "team:payments")
    s.box(FX, 330, FW, 64, "ERR_504 started after the", ["payments-db failover"], kind="accent", title_size=13)
    s.chip(FX + FW - 108, 370, "team:payments")
    s.box(FX, 420, FW, 50, "Alex likes summaries as three bullets", kind="plain", title_size=13)
    s.chip(FX + FW - 60, 434, "private", kind="plain")

    # SUPERSEDES
    s.arrow([(FX + 30, 214), (FX + 30, 176)], label="SUPERSEDES", label_dx=8, label_dy=4, label_anchor="start", color="warn")

    # entities
    EX, EW, EH = 740, 150, 34
    s.pill(EX, 150, EW, EH, "Alex", kind="store")
    s.pill(EX, 250, EW, EH, "checkout-api", kind="store", mono=True)
    s.pill(EX, 345, EW, EH, "payments-db", kind="store", mono=True)
    R = FX + FW
    s.arrow([(R, 140), (EX, 260)], color="ink2")                    # old fact → checkout-api
    s.arrow([(R, 236), (EX, 170)], label="ABOUT", label_at=0.45, label_dy=-6)  # F2 → Alex
    s.arrow([(R, 254), (EX, 267)])                                  # F2 → checkout-api
    s.arrow([(R, 352), (EX, 274)])                                  # F3 → checkout-api
    s.arrow([(R, 366), (EX, 362)])                                  # F3 → payments-db
    s.arrow([(R, 445), (EX + 20, 184)])                             # F4 → Alex

    # episode
    s.box(32, 330, 210, 64, "Episode", [("slack://#payments",)], kind="plain", title_size=13)
    s.arrow([(FX, 362), (242, 362)], label="FROM", label_dy=-8)
    s.text(32, 150, "Each memory is one :Fact.", size=12)
    s.text(32, 168, "about: [...] adds :Entity nodes,", size=12)
    s.text(32, 186, "source adds an :Episode.", size=12)
    s.text(32, 212, "Every node and edge has a", size=12)
    s.text(32, 230, "UUIDv7 and valid_from / valid_to.", size=12)
    s.text(32, 256, "Recall crosses shared entities,", size=12)
    s.text(32, 274, "so “Alex” links facts saved", size=12)
    s.text(32, 292, "in different conversations.", size=12)

    # timeline
    y0 = 530
    x_a, x_b = 300, 940
    def X(day):  # Nov 1 .. Dec 7
        return x_a + (x_b - x_a) * (day - 1) / 36
    s.line(x_a, y0, x_b, y0, color="border", width=1.5)
    s.text(32, y0 + 4, "Time travel (as_of)", size=12, weight=600, color="ink")
    for day, lab in [(3, "Nov 3"), (31, "Dec 1"), (37, "Dec 7")]:
        s.line(X(day), y0 - 5, X(day), y0 + 5, color="ink2")
        s.text(X(day), y0 + 22, lab, size=11, anchor="middle")
    s.o.append(f'<rect x="{X(3):.1f}" y="{y0-16}" width="{X(31)-X(3):.1f}" height="8" rx="4" fill="{t["muted"]}"/>')
    s.o.append(f'<rect x="{X(31):.1f}" y="{y0-16}" width="{X(37)-X(31):.1f}" height="8" rx="4" fill="{t["accent"]}"/>')
    s.text(X(3), y0 - 24, "10 seconds", size=11)
    s.text(X(37), y0 - 24, "30 seconds", size=11, color="accent", anchor="end")
    s.line(X(10), y0 - 40, X(10), y0 + 30, color="warn", dashed=True)
    s.text(X(10), y0 + 44, "recall as_of Nov 10 → “10 seconds”", size=11, anchor="middle", color="warn")
    s.text(X(37), y0 + 44, "recall now (Dec 7) → “30 seconds”", size=11, anchor="end", color="accent")
    return s.render()


# --------------------------------------------------------------------------- memory proxy

def proxy(t):
    s = Svg(1000, 436, t, "Memory for an app you already have",
            "bamboo proxy sits between your app and OpenAI or Anthropic. The app changes only its base URL.",
            "Memory proxy sequence: the app sends a chat request to bamboo proxy; the proxy recalls from Bamboo using the latest user message, "
            "adds the memory block as a system message, forwards the request with the app's own API key to the provider, and returns the "
            "answer unchanged with an x-bamboo-memory header. If Bamboo is down or slow the request is forwarded unchanged.")
    cols = [("Your app", "OPENAI_BASE_URL=…:8787/v1"), ("bamboo proxy", "127.0.0.1:8787"),
            ("Bamboo", "127.0.0.1:8080"), ("OpenAI / Anthropic", "or any OpenAI-compatible URL")]
    xs = [120, 380, 640, 880]
    kinds = ["plain", "accent", "store", "plain"]
    for (name, sub), x, k in zip(cols, xs, kinds):
        s.box(x - 100, 90, 200, 56, name, [sub], kind=k, title_size=13, center=True, line_size=11)
        s.line(x, 146, x, 372, color="border", dashed=True)
    msgs = [
        (0, 1, "1  POST /v1/chat/completions (your API key)", "ink2"),
        (1, 2, "2  recall(latest user message)", "accent"),
        (2, 1, "3  <memory> block, ≤ 1,200 tokens", "store"),
        (1, 3, "4  same request + memory as a system message", "accent"),
        (3, 1, "5  answer (streamed or not)", "ink2"),
        (1, 0, "6  answer unchanged · x-bamboo-memory: facts=N", "ink2"),
    ]
    y = 186
    for a, b, label, color in msgs:
        x1, x2 = xs[a], xs[b]
        d = 1 if x2 > x1 else -1
        s.arrow([(x1 + 4 * d, y), (x2 - 4 * d, y)], color=color)
        s.text((x1 + x2) / 2, y - 8, label, size=11.5, anchor="middle", color="ink", halo=True)
        y += 34
    s.box(240, 380, 732, 34, kind="warn", rx=8)
    s.text(256, 402, "Bamboo down, slower than 5 s or nothing found → forwarded unchanged. --remember also saves each message.", size=11.5, color="ink")
    return s.render()


# --------------------------------------------------------------------------- scale out

def scale_out(t):
    s = Svg(1000, 456, t, "Running it for a team",
            "The same binary in roles. Gateways and readers keep no state; one fenced writer per partition; everything lives in the bucket.",
            "Scale-out deployment: agents connect to several stateless gateways. Gateways send reads to readers chosen by rendezvous hashing "
            "and writes to the writer that holds the partition lease. Writers, readers and the compactor work on SlateDB in one bucket, "
            "which also holds leases, hashed tokens and sign-in records.")
    s.box(32, 150, 150, 120, "Agents & people", ["Claude, ChatGPT,", "your agents, SDKs", "one token each"], title_size=13)
    # stacked gateways
    for i in range(3):
        s.box(232 + i * 8, 120 + i * 8, 180, 120, kind="accent" if i == 2 else "plain")
    s.box(248, 136, 180, 120, "bamboo gateway ×N", ["tokens · scopes · OAuth", "rate limits, team quotas", "rendezvous hashing", "(xxh3) picks a reader"], kind="accent", title_size=13, line_size=11.5)
    s.arrow([(182, 210), (232, 210)])
    # readers
    for i in range(2):
        s.box(500 + i * 8, 96 + i * 8, 190, 98, kind="plain")
    s.box(508, 104, 190, 98, "bamboo reader ×N", ["warm foyer cache per", "partition, follows the", "latest commit"], title_size=13, line_size=11.5)
    s.box(500, 228, 198, 98, "bamboo writer", ["one per partition, fenced:", "lease with If-None-Match /", "If-Match conditional puts"], kind="accent", title_size=13, line_size=11.5)
    s.box(500, 344, 198, 60, "bamboo compactor", ["merges SlateDB files"], kind="plain", title_size=13, line_size=11.5)
    s.arrow([(428, 170), (508, 150)], label="reads", label_dy=-8)
    s.arrow([(428, 230), (500, 270)], label="writes", label_dy=14)
    # bucket
    s.box(764, 104, 208, 300, "Bucket (S3 / R2 / …)", [
        ("_catalog/",),
        ("  leases/part-01.json",),
        ("  tokens/<id>.json",),
        ("  oauth/",),
        ("part-01/  (SlateDB)",),
        ("part-02/  …",),
        "",
        "no database servers;",
        "readers and gateways",
        "can come and go",
    ], kind="store", title_size=13, line_size=11.5)
    s.arrow([(698, 152), (764, 172)], color="store")
    s.arrow([(698, 276), (764, 262)], color="store", label="WriteBatch", label_dy=-8)
    s.arrow([(698, 374), (764, 352)], color="store")
    s.text(32, 436, "Commands: bamboo gateway · reader · writer · compactor --config … (see docs/REFERENCE.md, Running in the cloud)", size=11.5)
    return s.render()


DIAGRAMS = {
    "architecture": architecture,
    "recall": recall_pipeline,
    "graph": memory_graph,
    "proxy": proxy,
    "scale": scale_out,
}


def main():
    for name, fn in DIAGRAMS.items():
        for mode, theme in THEMES.items():
            path = os.path.join(OUT_DIR, f"diagram-{name}-{mode}.svg")
            with open(path, "w", encoding="utf-8") as f:
                f.write(fn(theme))
            print("wrote", os.path.relpath(path))


if __name__ == "__main__":
    main()
