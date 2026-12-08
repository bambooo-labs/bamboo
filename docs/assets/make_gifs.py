#!/usr/bin/env python3
# SPDX-License-Identifier: Elastic-2.0
"""Record the README's terminal GIFs from real `bamboo` runs.

    cargo build --release -p bamboo-cli
    python3 docs/assets/make_gifs.py [--bamboo target/release/bamboo] [--only quickstart]

Each scene runs its commands for real, in a bash shell with a fresh, empty
home folder (so `bamboo` uses its default data folder there) and the binary
copied to ~/.local/bin, as install.sh does. Every line shown is the command's
real output; the only edits are cosmetic: the temporary home folder is shown
as `~`, ANSI colours are dropped, log timestamps are cut to HH:MM:SS and
very long log fields are shortened. Ports 8080 and 9090 must be free.

Needs Pillow, the DejaVu Sans Mono font, bash, jq and curl 7.82 or later (for
`--json`); main() checks for them. A command that exits non-zero, or a step
that would record a wrong result (an empty id), stops the run. Writes
docs/assets/demo-*.gif.
Edit this script and regenerate; never hand-edit the GIFs.
"""
from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import signal
import subprocess
import tempfile
import textwrap
import time

from PIL import Image, ImageDraw, ImageFont

OUT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(OUT_DIR))
FONT_PATHS = ["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
              "/Library/Fonts/DejaVuSansMono.ttf"]
BOLD_PATHS = ["/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
              "/Library/Fonts/DejaVuSansMono-Bold.ttf"]

COLS, ROWS = 100, 26
SIZE, LINE_H, PAD, BAR = 15, 21, 20, 36
BG, BAR_BG, FG, DIM = "#0d1117", "#161b22", "#d1d7e0", "#7d8590"
GREEN, BLUE, CYAN, RED, YELLOW, WHITE = "#3fb950", "#79c0ff", "#56d4dd", "#ff7b72", "#e3b341", "#f0f6fc"

TYPE_CHARS = 3        # characters typed per frame
TYPE_MS = 35          # ms per typing frame
AFTER_CMD_MS = 450    # pause after Enter, before the output
AFTER_OUT_MS = 1600   # pause after the output
COMMENT_MS = 900

ANSI = re.compile(r"\x1b\[[0-9;]*m")
TS = re.compile(r"^\d{4}-\d\d-\d\dT(\d\d:\d\d:\d\d)\.\d+Z\s+")


def font(paths):
    for p in paths:
        if os.path.exists(p):
            return ImageFont.truetype(p, SIZE)
    raise SystemExit("DejaVu Sans Mono not found")


class Shell:
    """A persistent bash; run() returns a command's combined output."""

    def __init__(self, home: str, binary: str):
        bindir = os.path.join(home, ".local", "bin")
        os.makedirs(bindir)
        shutil.copy2(binary, os.path.join(bindir, "bamboo"))
        env = {"HOME": home, "PATH": f"{bindir}:/usr/local/bin:/usr/bin:/bin", "TERM": "dumb",
               "LANG": "C.UTF-8", "NO_COLOR": "1"}
        self.home = home
        # Its own process group, so close() can stop bash and the background
        # `bamboo serve` together, even when a command hangs.
        self.p = subprocess.Popen(["bash", "--noprofile", "--norc"], cwd=home, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                  start_new_session=True)
        self.buf = b""

    def run(self, cmd: str, timeout: float = 30, check: bool = True) -> str:
        """Run one command; its output, without the trailing blank lines.

        Fails when the command exits non-zero (with check) or takes longer
        than `timeout` seconds, whether or not it prints anything."""
        assert self.p.stdin and self.p.stdout
        self.p.stdin.write((cmd + "\nprintf '\\n__DONE__ %d\\n' $?\n").encode())
        self.p.stdin.flush()
        deadline = time.monotonic() + timeout
        fd = self.p.stdout.fileno()
        while True:
            m = re.search(rb"\n__DONE__ (\d+)\n", self.buf)
            if m:
                out, status = self.buf[: m.start()].decode("utf-8", "replace"), int(m.group(1))
                self.buf = self.buf[m.end():]
                break
            left = deadline - time.monotonic()
            if left <= 0:
                raise SystemExit(f"timed out after {timeout} s: {cmd}")
            ready, _, _ = select.select([fd], [], [], left)
            if ready:
                chunk = os.read(fd, 65536)
                if not chunk:
                    raise SystemExit(f"bash exited during: {cmd}")
                self.buf += chunk
        if check and status != 0:
            raise SystemExit(f"exit {status}: {cmd}\n{out}")
        return out.rstrip("\n ")

    def wait_for(self, path: str, needle: str, timeout: float = 30):
        start = time.time()
        while time.time() - start < timeout:
            if os.path.exists(path) and needle in open(path, encoding="utf-8", errors="replace").read():
                return
            time.sleep(0.1)
        raise SystemExit(f"{needle!r} never appeared in {path}")

    def tidy(self, text: str) -> str:
        text = ANSI.sub("", text).replace(self.home, "~")
        lines = []
        for line in text.splitlines():
            line = TS.sub(lambda m: m.group(1) + " ", line)
            line = re.sub(r" storage=file://\S+", "", line)
            line = line.replace("tiers=MemoryOnly { memory_bytes: 268435456 }", "tiers=memory")
            lines.append(line)
        return "\n".join(lines)

    def close(self):
        try:
            self.run("kill %1 2>/dev/null; wait 2>/dev/null", timeout=10, check=False)
        except SystemExit:
            pass
        finally:
            try:
                os.killpg(self.p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.p.wait()


class Term:
    """Renders a scrolling terminal into GIF frames."""

    def __init__(self, title: str):
        self.title = title
        self.font, self.bold = font(FONT_PATHS), font(BOLD_PATHS)
        self.cw = self.font.getlength("M")
        self.w = int(PAD * 2 + COLS * self.cw)
        self.h = BAR + PAD * 2 + ROWS * LINE_H
        self.lines: list[list[tuple[str, str, bool]]] = []   # [(text, colour, bold)]
        self.frames: list[Image.Image] = []
        self.durations: list[int] = []

    # -- content
    def _wrap(self, text: str, indent: int = 0):
        return textwrap.wrap(text, COLS, subsequent_indent=" " * indent, drop_whitespace=False,
                             break_on_hyphens=False, replace_whitespace=False) or [""]

    def add(self, text: str, colour: str = FG, bold: bool = False):
        for raw in text.split("\n"):
            for piece in self._wrap(raw):
                self.lines.append([(piece, colour_for(piece, colour), bold)])

    def type_cmd(self, cmd: str):
        start = len(self.lines)
        width = COLS - 2
        for i in range(0, len(cmd) + 1, TYPE_CHARS):
            typed = cmd[: i + TYPE_CHARS]
            parts = textwrap.wrap(typed, width, drop_whitespace=False, break_on_hyphens=False,
                                  replace_whitespace=False) or [""]
            self.lines[start:] = [[("$ ", GREEN, True), (parts[0], WHITE, True)]] + \
                [[("  " + p, WHITE, True)] for p in parts[1:]]
            self.snap(TYPE_MS)
        self.snap(AFTER_CMD_MS)

    def comment(self, text: str):
        self.lines.append([(text, DIM, False)])
        self.snap(COMMENT_MS)

    # -- drawing
    def snap(self, ms: int):
        img = Image.new("RGB", (self.w, self.h), BG)
        d = ImageDraw.Draw(img)
        d.rectangle([0, 0, self.w, BAR], fill=BAR_BG)
        for i, c in enumerate(["#ff5f57", "#febc2e", "#28c840"]):
            d.ellipse([PAD + i * 20, BAR / 2 - 6, PAD + i * 20 + 12, BAR / 2 + 6], fill=c)
        tw = self.font.getlength(self.title)
        d.text(((self.w - tw) / 2, BAR / 2 - SIZE / 2 - 1), self.title, font=self.font, fill=DIM)
        visible = self.lines[-ROWS:]
        for r, segs in enumerate(visible):
            x, y = PAD, BAR + PAD + r * LINE_H
            for text, colour, bold in segs:
                d.text((x, y), text, font=self.bold if bold else self.font, fill=colour)
                x += self.cw * len(text)
        self.frames.append(img)
        self.durations.append(ms)

    def save(self, path: str):
        # One shared palette keeps the file small and the colours stable.
        sheet = Image.new("RGB", (self.w, self.h * 2))
        sheet.paste(self.frames[0], (0, 0))
        sheet.paste(self.frames[-1], (0, self.h))
        pal = sheet.quantize(colors=64, method=Image.Quantize.MEDIANCUT)
        frames = [f.quantize(palette=pal, dither=Image.Dither.NONE) for f in self.frames]
        frames[0].save(path, save_all=True, append_images=frames[1:], duration=self.durations,
                       loop=0, optimize=True, disposal=1)


def colour_for(line: str, default: str) -> str:
    s = line.strip()
    if default != FG:
        return default
    if re.match(r"^\[\d+\]", s):
        return BLUE
    if s.startswith("<memory") or s.startswith("</memory"):
        return CYAN
    if " WARN " in line or s.startswith("[WARN]"):
        return YELLOW
    if '"error"' in line or " ERROR " in line or s.startswith("error:"):
        return RED
    if " INFO " in line or s.startswith("READY") or s.startswith("Stored memories"):
        return DIM
    if s.startswith("[ OK ]"):
        return GREEN
    return FG


# --------------------------------------------------------------------------- scenes
# A step is ("cmd", text) – typed and run, ("comment", text) – shown,
# ("serve", flags) – start `bamboo serve <flags> &` and show its startup lines,
# or ("hidden", text) – run without showing (only for setup that a reader's
# machine already has, such as the folders of installed apps).

SCENES = {
    "quickstart": ("bamboo — start, remember, recall", [
        ("comment", "# 1. Start Bamboo. No config file: memory goes to ~/.local/share/bamboo"),
        ("serve", ""),
        ("comment", "# 2. Save two facts from an incident (any AI or script can do this)"),
        ("cmd", "curl -s localhost:8080/v1/remember --json '{\"text\": \"ERR_504 started after the payments-db failover\", "
                "\"about\": [\"checkout-api\", \"payments-db\"], \"source\": \"slack://#payments\"}'"),
        ("cmd", "curl -s localhost:8080/v1/remember --json '{\"text\": \"Alex raised the checkout-api timeout to 30 seconds "
                "after ERR_504\", \"about\": [\"Alex\", \"checkout-api\"]}'"),
        ("comment", "# 3. Ask. The answer is a cited block, ready to put in a prompt"),
        ("cmd", "curl -s localhost:8080/v1/recall --json '{\"query\": \"why did checkout-api return ERR_504?\", \"format\": \"text\"}'"),
    ]),
    "history": ("bamboo — facts change, history stays", [
        ("serve", ""),
        ("comment", "# A fact that was true from Nov 3 ..."),
        ("cmd", "OLD=$(curl -s localhost:8080/v1/remember --json '{\"text\": \"checkout-api timeout is 10 seconds\", "
                "\"valid_from\": \"2026-11-03T09:00:00Z\"}' | jq -r .id)"),
        ("hidden", 'test -n "$OLD" && test "$OLD" != null'),   # an empty id would record no history
        ("comment", "# ... is replaced today. The old fact is closed, not deleted"),
        ("cmd", "curl -s localhost:8080/v1/remember --json '{\"text\": \"Alex raised the checkout-api timeout to 30 seconds "
                "after ERR_504\", \"supersedes\": \"'$OLD'\"}'"),
        ("comment", "# What is true now?"),
        ("cmd", "curl -s localhost:8080/v1/recall --json '{\"query\": \"checkout-api timeout\", \"format\": \"text\"}'"),
        ("comment", "# What was true on Nov 10?"),
        ("cmd", "curl -s localhost:8080/v1/recall --json '{\"query\": \"checkout-api timeout\", \"as_of\": \"2026-11-10T00:00:00Z\", "
                "\"format\": \"text\"}'"),
    ]),
    "teams": ("bamboo — private, team and company memory", [
        ("comment", "# Require a token per person or agent; each token carries its scopes"),
        ("serve", "--require-token"),
        ("cmd", "ALEX=$(bamboo token create alex --team payments 2>/dev/null)"),
        ("cmd", "PRIYA=$(bamboo token create priya --team payments 2>/dev/null)"),
        ("cmd", "SAM=$(bamboo token create sam 2>/dev/null)"),
        ("comment", "# Alex saves one fact for the payments team and one private fact (the default)"),
        ("cmd", "curl -s localhost:8080/v1/remember -H \"authorization: Bearer $ALEX\" --json '{\"text\": "
                "\"checkout-api timeout is 30 seconds\", \"visibility\": \"team:payments\"}' | jq -c '{id, seq}'"),
        ("cmd", "curl -s localhost:8080/v1/remember -H \"authorization: Bearer $ALEX\" --json '{\"text\": "
                "\"Alex likes summaries as three bullets\"}' | jq -c '{id, seq}'"),
        ("comment", "# The same question, three callers"),
        ("cmd", "for t in $ALEX $PRIYA $SAM; do curl -s localhost:8080/v1/recall -H \"authorization: Bearer $t\" "
                "--json '{\"query\": \"checkout-api timeout, summaries\"}' | jq -c '[.facts[].text]'; done"),
        ("comment", "# alex: both · priya (payments): the team fact · sam: nothing. Company memory needs --company:"),
        ("cmd", "curl -s localhost:8080/v1/remember -H \"authorization: Bearer $ALEX\" --json '{\"text\": "
                "\"Release freeze on Dec 24\", \"visibility\": \"company\"}'"),
    ]),
    "setup": ("bamboo — check and connect", [
        ("hidden", "mkdir -p ~/.cursor ~/.config/Claude && echo '{}' > ~/.claude.json"),
        ("comment", "# Is everything set up? (run before starting Bamboo)"),
        ("cmd", "bamboo doctor"),
        ("comment", "# Add Bamboo to the AI apps on this computer (here: Claude Desktop, Claude Code, Cursor)"),
        ("cmd", "bamboo connect 2>/dev/null"),
        ("cmd", "bamboo connect --list"),
        ("comment", "# Undo at any time with: bamboo connect --remove"),
    ]),
}


def record(name: str, binary: str):
    title, steps = SCENES[name]
    home = tempfile.mkdtemp(prefix="bamboo-demo-")
    sh = Shell(home, binary)
    term = Term(title)
    term.snap(500)
    try:
        for kind, arg in steps:
            if kind == "comment":
                term.comment(arg)
            elif kind == "hidden":
                sh.run(arg)
            elif kind == "serve":
                cmd = f"bamboo serve {arg}".strip() + " &"
                term.type_cmd(cmd)
                log = os.path.join(home, ".serve.log")
                sh.run(f"bamboo serve {arg} >{log} 2>&1 &")
                sh.wait_for(log, "READY")
                time.sleep(0.2)
                shown = [l for l in sh.tidy(open(log, encoding="utf-8").read()).splitlines()
                         if "no storage configured" in l or "serve ready" in l or l.startswith("READY")]
                term.add("\n".join(shown))
                term.snap(AFTER_OUT_MS)
            else:
                term.type_cmd(arg)
                out = sh.tidy(sh.run(arg))
                if out:
                    term.add(out)
                term.snap(AFTER_OUT_MS + 25 * min(out.count("\n"), 40))
        term.snap(2500)
    finally:
        sh.close()
        shutil.rmtree(home, ignore_errors=True)
    path = os.path.join(OUT_DIR, f"demo-{name}.gif")
    term.save(path)
    print(f"wrote {os.path.relpath(path, REPO)} ({len(term.frames)} frames, {os.path.getsize(path)//1024} KB)")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--bamboo", default=os.path.join(REPO, "target", "release", "bamboo"))
    ap.add_argument("--only", choices=sorted(SCENES), action="append")
    a = ap.parse_args()
    for tool in ("bash", "jq", "curl"):
        if not shutil.which(tool):
            raise SystemExit(f"{tool} not found: the scenes need bash, jq and curl 7.82+")
    v = re.search(r"curl (\d+)\.(\d+)", subprocess.run(["curl", "--version"], capture_output=True, text=True).stdout)
    if not v or (int(v.group(1)), int(v.group(2))) < (7, 82):
        raise SystemExit("curl 7.82 or later is needed (the scenes use --json)")
    if not os.path.exists(a.bamboo):
        raise SystemExit(f"{a.bamboo} not found: cargo build --release -p bamboo-cli")
    for name in a.only or SCENES:
        record(name, a.bamboo)


if __name__ == "__main__":
    main()
