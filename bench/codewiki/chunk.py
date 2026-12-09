# SPDX-License-Identifier: Elastic-2.0
"""Split a repository's source code into the memories Bamboo stores for the
CodeWikiBench run: one JSON line per piece of a source file.

    python chunk.py REPO_DIR OUT_JSONL [--max-bytes 2000] [--max-file-bytes 200000]
        [--max-chunks 0] [--stats]

* Source code only. Documentation is left out (markdown, reStructuredText,
  plain text, and `docs/`, `doc/`, `documentation/`, `website/` folders):
  CodeWikiBench's rubrics are written from the repository's own docs, so a
  generator that could read them would copy the answers.
* Tests, examples, vendored and generated code, lock files, minified files and
  files over `--max-file-bytes` are skipped as well, to keep the store to the
  code a reader would document.
* A file is cut at line ends into pieces of at most `--max-bytes` (2,000:
  Bamboo embeds up to 2,048 bytes as one vector). Each piece starts with a
  `// path: …  (lines a-b)` header, so keyword search finds file names and an
  LLM reading the piece knows where it came from.
* Each piece is `about` its file, its folder and its top-level folder, which
  become `:Entity` nodes: `memory.recall` with `hops` reaches other pieces of
  the same file or module through them.
* `--max-chunks N` keeps at most N pieces. Files are grouped by module (their
  first two folders), ordered within a module by a simple importance score
  (shallow paths and core folder names first), and taken round-robin across
  modules, so a cap thins every part of the code rather than cutting some off.
"""

import argparse
import json
import os
import re
import sys

CODE_EXT = {
    ".c", ".h", ".cc", ".cpp", ".cxx", ".hpp", ".hh", ".hxx", ".inl", ".m", ".mm",
    ".cs", ".java", ".kt", ".kts", ".scala", ".groovy", ".go", ".rs", ".py", ".pyx",
    ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".svelte", ".vue",
    ".rb", ".php", ".swift", ".lua", ".sh", ".bash", ".ps1", ".sql", ".proto",
    ".gradle", ".cmake", ".gn", ".gni", ".asm", ".s", ".S", ".nasm", ".fs", ".fsx",
}
# Build and config files that describe a project without being prose.
CODE_NAMES = {
    "CMakeLists.txt", "Makefile", "makefile", "Dockerfile", "package.json", "pyproject.toml",
    "setup.py", "setup.cfg", "Cargo.toml", "pom.xml", "build.gradle", "go.mod", "rules.mk",
    "info.json", "keyboard.json", "tsconfig.json",
}
SKIP_DIRS = {
    ".git", ".github", ".circleci", ".vscode", ".idea", "node_modules", "vendor", "vendors",
    "third_party", "third-party", "thirdparty", "3rdparty", "external", "externals", "ext",
    "deps", "dependencies", "dist", "build", "out", "target", "bin", "obj", "coverage",
    "__pycache__", ".venv", "venv", "site-packages", "generated", "gen", "fixtures",
    "test", "tests", "testing", "__tests__", "__mocks__", "spec", "specs", "e2e",
    "testdata", "test-data", "test_data", "benchmark", "benchmarks", "bench",
    "example", "examples", "sample", "samples", "demo", "demos", "playground",
    "docs", "doc", "documentation", "website", "site", "www", "i18n", "locales",
    "locale", "translations", "assets", "static", "public", "images", "img", "fonts",
}
SKIP_FILE = re.compile(
    r"(\.min\.(js|css)$|\.(d\.ts|map|lock)$|-lock\.json$|_test\.(go|py|c|cc|cpp)$|"
    r"^test_.*\.py$|\.(test|spec|stories|story)\.[jt]sx?$|Tests?\.(cs|java|kt)$|"
    r"\.pb\.(go|cc|h)$|_pb2\.py$|\.generated\.)",
    re.IGNORECASE,
)
CORE_HINTS = ("src", "lib", "core", "pkg", "internal", "app", "engine", "server", "main", "runtime", "compiler", "quantum", "platforms")


def eprint(*a):
    print(*a, file=sys.stderr, flush=True)


def wanted(rel):
    parts = rel.split("/")
    if any(p in SKIP_DIRS or p.startswith(".") for p in parts[:-1]):
        return False
    name = parts[-1]
    if SKIP_FILE.search(name):
        return False
    ext = os.path.splitext(name)[1]
    return ext in CODE_EXT or name in CODE_NAMES


def importance(rel):
    parts = rel.split("/")
    score = len(parts)
    if any(p.lower() in CORE_HINTS for p in parts[:-1]):
        score -= 1.5
    return score


def pieces(text, max_bytes):
    """Cut text at line ends into pieces of at most max_bytes (UTF-8); a single
    longer line is cut at max_bytes. Yields (first_line, last_line, text)."""
    lines = text.split("\n")
    buf, size, start = [], 0, 1
    for i, line in enumerate(lines, 1):
        b = len(line.encode("utf-8")) + 1
        if buf and size + b > max_bytes:
            yield start, i - 1, "\n".join(buf)
            buf, size, start = [], 0, i
        if b > max_bytes:
            enc = line.encode("utf-8")
            for j in range(0, len(enc), max_bytes):
                yield i, i, enc[j : j + max_bytes].decode("utf-8", "ignore")
            start = i + 1
            continue
        buf.append(line)
        size += b
    if buf and "".join(buf).strip():
        yield start, len(lines), "\n".join(buf)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("repo_dir")
    ap.add_argument("out")
    ap.add_argument("--max-bytes", type=int, default=2000)
    ap.add_argument("--max-file-bytes", type=int, default=200_000)
    ap.add_argument("--max-chunks", type=int, default=0)
    ap.add_argument("--stats", action="store_true", help="print counts only")
    args = ap.parse_args()

    root = os.path.abspath(args.repo_dir)
    files = []
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dirpath, root)
        dirnames[:] = sorted(
            d for d in dirnames if d not in SKIP_DIRS and not d.startswith(".")
        )
        for f in sorted(filenames):
            rel = f if rel_dir == "." else f"{rel_dir}/{f}"
            if not wanted(rel):
                continue
            p = os.path.join(dirpath, f)
            if os.path.islink(p) or os.path.getsize(p) > args.max_file_bytes:
                continue
            files.append(rel)
    groups = {}
    for rel in sorted(files, key=lambda r: (importance(r), r)):
        groups.setdefault("/".join(rel.split("/")[:2]) if rel.count("/") >= 2 else rel.split("/")[0], []).append(rel)
    queues = [groups[k] for k in sorted(groups)]
    files = []
    while queues:
        files.extend(q.pop(0) for q in queues)
        queues = [q for q in queues if q]

    header = 128  # room for the path header within max_bytes
    out_rows, dropped_files = [], 0
    for rel in files:
        try:
            text = open(os.path.join(root, rel), encoding="utf-8").read()
        except (UnicodeDecodeError, OSError):
            continue
        if "\0" in text or not text.strip():
            continue
        parts = rel.split("/")
        folder = "/".join(parts[:-1]) or "."
        about = [rel, folder] + ([parts[0]] if len(parts) > 2 else [])
        rows = []
        for a, b, body in pieces(text, args.max_bytes - header):
            rows.append(
                {
                    # Trimmed, as Bamboo trims a memory before embedding it.
                    "text": f"// path: {rel}  (lines {a}-{b})\n{body}".strip(),
                    "about": about,
                    "source": f"file://{rel}#L{a}-L{b}",
                }
            )
        if args.max_chunks and len(out_rows) + len(rows) > args.max_chunks:
            dropped_files += 1
            continue
        out_rows.extend(rows)

    if args.stats:
        print(json.dumps({"files": len(files), "chunks": len(out_rows), "dropped_files": dropped_files,
                          "bytes": sum(len(r["text"]) for r in out_rows)}))
        return
    with open(args.out, "w") as out:
        for r in out_rows:
            out.write(json.dumps(r) + "\n")
    eprint(f"{args.repo_dir}: {len(files)} files, {len(out_rows)} pieces, {dropped_files} files over --max-chunks")


if __name__ == "__main__":
    main()
