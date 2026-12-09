# SPDX-License-Identifier: Elastic-2.0
"""Write a repository wiki for CodeWikiBench, page by page, with an LLM that
reads Bamboo's recall over the repository's code (or, as a control, nothing
but the file tree).

    python generate.py plan  --repo NAME --repo-dir DIR --out PLAN_JSON
    python generate.py write --repo NAME --repo-dir DIR --plan PLAN_JSON --out DOCS_DIR
        --mode {bamboo,closed} [--bamboo-url http://127.0.0.1:8080]
        [--k 8] [--token-budget 4000] [--hops 1] [--workers 6]

The LLM is any OpenAI-compatible chat API: `LLM_BASE_URL` (default
https://api.deepseek.com), `LLM_MODEL` (default deepseek-flash), key from
`LLM_API_KEY` or `OPENAI_API_KEY` (a proxy-injected placeholder works),
temperature 0, `reasoning_effort` from `LLM_EFFORT` (default low).

* `plan` sees only the repository's name, URL and source tree (the same file
  list `chunk.py` keeps, so no documentation), and proposes 8-14 pages, some
  with sub-pages, each with a scope and keyword search queries. The plan is
  made once per repository and shared by every mode, so modes differ only in
  what the writer reads.
* `write --mode bamboo` runs `POST /v1/recall` for each of a page's queries
  and its title, merges the facts (code pieces with their file and line
  range), and asks the LLM to write the page from them, citing files.
* `write --mode closed` asks for the same page from the file tree and the
  model's own knowledge: the control that shows what retrieval adds, since
  these are well-known open-source projects.
* Output is CodeWiki's layout, which CodeWikiBench's parser reads:
  `overview.md`, one `<title>.md` per page and `module_tree.json` for the
  hierarchy. `run_meta.json` records the model, settings, token usage and
  served fingerprints.
"""

import argparse
import json
import os
import re
import sys
import threading
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import chunk  # noqa: E402  (file selection rules, shared with the store)

BASE_URL = os.environ.get("LLM_BASE_URL", "https://api.deepseek.com")
MODEL = os.environ.get("LLM_MODEL", "deepseek-flash")
EFFORT = os.environ.get("LLM_EFFORT", "low")
API_KEY = os.environ.get("LLM_API_KEY") or os.environ.get("OPENAI_API_KEY") or "sk-placeholder"

usage_lock = threading.Lock()
USAGE = {"calls": 0, "prompt_tokens": 0, "completion_tokens": 0, "fingerprints": set()}


def eprint(*a):
    print(*a, file=sys.stderr, flush=True)


def chat(prompt, system=None, max_tokens=8000, tries=6):
    msgs = ([{"role": "system", "content": system}] if system else []) + [{"role": "user", "content": prompt}]
    body = {"model": MODEL, "messages": msgs, "temperature": 0, "max_tokens": max_tokens}
    if EFFORT:
        body["reasoning_effort"] = EFFORT
    data = json.dumps(body).encode()
    for i in range(tries):
        try:
            req = urllib.request.Request(
                BASE_URL.rstrip("/") + "/chat/completions",
                data=data,
                headers={"content-type": "application/json", "authorization": f"Bearer {API_KEY}"},
            )
            with urllib.request.urlopen(req, timeout=600) as r:
                res = json.loads(r.read())
            u = res.get("usage", {})
            with usage_lock:
                USAGE["calls"] += 1
                USAGE["prompt_tokens"] += u.get("prompt_tokens", 0)
                USAGE["completion_tokens"] += u.get("completion_tokens", 0)
                USAGE["fingerprints"].add(res.get("system_fingerprint") or "none")
            choice = res["choices"][0]
            if choice.get("finish_reason") == "length":
                eprint("warning: answer hit max_tokens")
            return choice["message"]["content"] or ""
        except Exception as e:  # noqa: BLE001 - retried, then raised
            if i == tries - 1:
                raise
            eprint(f"retry chat: {e}")
            time.sleep(2 + 4 * i)


def source_tree(repo_dir, max_lines=350):
    """Folders with their source-file counts (the files chunk.py keeps), as an
    indented outline; the deepest levels are folded until it fits."""
    counts = {}
    root = os.path.abspath(repo_dir)
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dirpath, root)
        dirnames[:] = sorted(d for d in dirnames if d not in chunk.SKIP_DIRS and not d.startswith("."))
        for f in filenames:
            rel = f if rel_dir == "." else f"{rel_dir}/{f}"
            if chunk.wanted(rel):
                counts[rel] = 1
    for depth in (5, 4, 3, 2, 1):
        folders, top_files = {}, []
        for rel in counts:
            parts = rel.split("/")
            if len(parts) == 1:
                top_files.append(rel)
                continue
            for d in range(1, min(depth, len(parts) - 1) + 1):
                key = "/".join(parts[:d])
                folders[key] = folders.get(key, 0) + 1
        lines = [f"{'  ' * (k.count('/'))}{k.split('/')[-1]}/ ({n} files)" for k, n in sorted(folders.items())]
        lines += sorted(top_files)
        if len(lines) <= max_lines:
            break
    return "\n".join(lines[:max_lines]), len(counts)


def parse_json(text):
    m = re.search(r"```(?:json)?\s*(.*?)```", text, re.S)
    text = m.group(1) if m else text
    start = min([i for i in (text.find("{"), text.find("[")) if i >= 0] or [0])
    return json.loads(text[start:])


PLAN_PROMPT = """You are planning a developer wiki for the open-source repository {name} ({url}).
You see only its source tree (folders with their number of source files); documentation is not available.

Source tree:
```
{tree}
```

Plan the wiki that would help a new engineer understand this codebase: its purpose, architecture, the major
subsystems and modules, key data flows and workflows, configuration, public APIs and extension points.
Propose 8 to 14 top-level pages; a page may have 1 to 4 sub-pages for large subsystems (at most 30 pages in total).
For every page give:
- "title": short and unique (no slashes)
- "scope": one sentence on what the page covers
- "queries": 4 to 6 keyword search queries for finding the relevant code (identifiers, file or folder names,
  class or function names you expect, short technical phrases)
- "children": list of sub-pages with the same fields (may be empty)

Answer with JSON only: {{"pages": [ ... ]}}"""

WRITER_SYSTEM = """You write accurate, detailed developer documentation for a code repository's wiki, in Markdown.
Explain what the code does and how it fits together: purpose, architecture, key components (name the real
classes, functions, files and folders), how they interact, data and control flow, configuration options,
public APIs, extension points and important behaviours or edge cases. Use headings (##, ###), lists and tables,
and at most one Mermaid diagram where it clarifies structure or flow. Do not invent APIs."""

WRITE_BAMBOO = """Repository: {name} ({url})
Wiki page: "{title}"
Scope: {scope}
{parent}
Other pages in this wiki: {siblings}

Below are excerpts of the repository's source code retrieved from Bamboo memory for this page (each starts with
its file path and line range). Base the page on this code: name the real files, classes and functions, and cite
files inline as `path/to/file`. Where the excerpts do not show something, say less rather than guess.

{context}

Write the page now, starting with "# {title}". Be thorough: about 800 to 1,500 words."""

WRITE_CLOSED = """Repository: {name} ({url})
Wiki page: "{title}"
Scope: {scope}
{parent}
Other pages in this wiki: {siblings}

Source tree of the repository (folders with their number of source files):
```
{tree}
```

Write the page from your own knowledge of this project and the source tree. Name the real files, classes and
functions where you know them, and cite files inline as `path/to/file`. Do not invent APIs.

Write the page now, starting with "# {title}". Be thorough: about 800 to 1,500 words."""

OVERVIEW = """Repository: {name} ({url})
Write the overview page of this repository's developer wiki: what the project is and does, its architecture
at a high level (one Mermaid diagram of the main components), the main subsystems with one or two sentences
each pointing to the wiki page that covers it, and how a request or typical workflow moves through the system.

The wiki's pages and their opening sections:
{summaries}

Write the page now, starting with "# {name}". About 600 to 1,000 words."""


def safe_title(t, used):
    t = re.sub(r"[\\/:*?\"<>|#\n\r\t]", "-", t).strip().strip(".") or "Page"
    base, i = t, 2
    while t.lower() in used or t.lower() == "overview":
        t = f"{base} {i}"
        i += 1
    used.add(t.lower())
    return t


def recall(url, query, k, budget, hops):
    body = json.dumps({"query": query, "k": k, "token_budget": budget, "hops": hops}).encode()
    for i in range(5):
        try:
            req = urllib.request.Request(url + "/v1/recall", data=body, headers={"content-type": "application/json"})
            with urllib.request.urlopen(req, timeout=120) as r:
                return json.loads(r.read())["facts"]
        except Exception as e:  # noqa: BLE001 - retried, then raised
            if i == 4:
                raise
            eprint(f"retry recall: {e}")
            time.sleep(1 + i)


def cmd_plan(args):
    tree, nfiles = source_tree(args.repo_dir)
    text = chat(PLAN_PROMPT.format(name=args.repo, url=args.url, tree=tree), max_tokens=12000)
    plan = parse_json(text)
    used = set()

    def fix(pages, depth):
        out = []
        for p in pages:
            out.append(
                {
                    "title": safe_title(str(p.get("title", "Page")), used),
                    "scope": str(p.get("scope", "")),
                    "queries": [str(q) for q in p.get("queries", [])][:6],
                    "children": fix(p.get("children", []) or [], depth + 1) if depth == 0 else [],
                }
            )
        return out

    plan = {"repo": args.repo, "url": args.url, "source_files": nfiles, "model": MODEL, "pages": fix(plan["pages"], 0)}
    json.dump(plan, open(args.out, "w"), indent=2)
    n = sum(1 + len(p["children"]) for p in plan["pages"])
    eprint(f"{args.repo}: planned {n} pages from {nfiles} source files")


def cmd_write(args):
    plan = json.load(open(args.plan))
    os.makedirs(args.out, exist_ok=True)
    tree, _ = source_tree(args.repo_dir)
    jobs = []
    for p in plan["pages"]:
        jobs.append((p, None, [q["title"] for q in plan["pages"] if q is not p]))
        for c in p["children"]:
            jobs.append((c, p, [q["title"] for q in p["children"] if q is not c]))
    retrieval = {}

    def write_page(job):
        page, parent, siblings = job
        parent_line = f'Parent page: "{parent["title"]}" ({parent["scope"]})' if parent else ""
        fmt = dict(
            name=plan["repo"],
            url=plan["url"],
            title=page["title"],
            scope=page["scope"],
            parent=parent_line,
            siblings=", ".join(siblings[:20]),
        )
        if args.mode == "bamboo":
            queries = [f'{page["title"]}: {page["scope"]}'] + page["queries"]
            lists = [recall(args.bamboo_url, q, args.k, args.token_budget, args.hops) for q in queries]
            # Round-robin over the queries' ranked lists, so each query contributes its best first.
            seen, facts = set(), []
            for rank in range(max(map(len, lists), default=0)):
                for lst in lists:
                    if rank < len(lst) and lst[rank]["id"] not in seen:
                        seen.add(lst[rank]["id"])
                        facts.append(lst[rank])
            # Keep the page's context under --max-context-bytes.
            ctx, used_bytes = [], 0
            for f in facts:
                b = len(f["text"].encode())
                if used_bytes + b > args.max_context_bytes:
                    break
                ctx.append(f["text"])
                used_bytes += b
            retrieval[page["title"]] = [f["sources"] for f in facts[: len(ctx)]]
            prompt = WRITE_BAMBOO.format(context="\n\n---\n\n".join(ctx), **fmt)
        else:
            prompt = WRITE_CLOSED.format(tree=tree, **fmt)
        text = chat(prompt, system=WRITER_SYSTEM, max_tokens=8000).strip()
        if not text.startswith("#"):
            text = f"# {page['title']}\n\n{text}"
        open(os.path.join(args.out, page["title"] + ".md"), "w").write(text + "\n")
        return page["title"], text

    t0 = time.time()
    with ThreadPoolExecutor(args.workers) as ex:
        written = dict(ex.map(write_page, jobs))

    summaries = "\n\n".join(f"## {t}\n{written[t][:700]}" for t, _ in ((j[0]["title"], 0) for j in jobs))
    overview = chat(OVERVIEW.format(name=plan["repo"], url=plan["url"], summaries=summaries), system=WRITER_SYSTEM)
    open(os.path.join(args.out, "overview.md"), "w").write(overview.strip() + "\n")

    tree_json = {p["title"]: {"children": {c["title"]: {} for c in p["children"]}} for p in plan["pages"]}
    json.dump(tree_json, open(os.path.join(args.out, "module_tree.json"), "w"), indent=2)
    meta = {
        "repo": plan["repo"],
        "mode": args.mode,
        "model": MODEL,
        "base_url": BASE_URL,
        "effort": EFFORT,
        "pages": len(jobs) + 1,
        "k": args.k,
        "token_budget": args.token_budget,
        "hops": args.hops,
        "max_context_bytes": args.max_context_bytes,
        "seconds": round(time.time() - t0),
        "calls": USAGE["calls"],
        "prompt_tokens": USAGE["prompt_tokens"],
        "completion_tokens": USAGE["completion_tokens"],
        "fingerprints": sorted(USAGE["fingerprints"]),
        "words": sum(len(t.split()) for t in written.values()),
    }
    json.dump(meta, open(os.path.join(args.out, "run_meta.json"), "w"), indent=2)
    if retrieval:
        json.dump(retrieval, open(os.path.join(args.out, "retrieval.json"), "w"), indent=1)
    eprint(f"{plan['repo']} [{args.mode}]: {len(jobs) + 1} pages, {meta['words']} words, {meta['seconds']}s, "
           f"{meta['prompt_tokens']} in / {meta['completion_tokens']} out tokens")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--repo", required=True)
    p.add_argument("--url", required=True)
    p.add_argument("--repo-dir", required=True)
    p.add_argument("--out", required=True)
    w = sub.add_parser("write")
    w.add_argument("--repo-dir", required=True)
    w.add_argument("--plan", required=True)
    w.add_argument("--out", required=True)
    w.add_argument("--mode", choices=["bamboo", "closed"], required=True)
    w.add_argument("--bamboo-url", default="http://127.0.0.1:8080")
    w.add_argument("--k", type=int, default=8)
    w.add_argument("--token-budget", type=int, default=4000)
    w.add_argument("--hops", type=int, default=1)
    w.add_argument("--max-context-bytes", type=int, default=96_000)
    w.add_argument("--workers", type=int, default=6)
    args = ap.parse_args()
    cmd_plan(args) if args.cmd == "plan" else cmd_write(args)


if __name__ == "__main__":
    main()
