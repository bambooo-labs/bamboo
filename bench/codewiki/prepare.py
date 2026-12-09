# SPDX-License-Identifier: Elastic-2.0
"""Fetch CodeWikiBench and the repositories it covers, ready for `run.sh`.

    python prepare.py WORK_DIR [--max-chunks 3000] [--repos NAME ...]

* Downloads `raw_data/benchmark_dataset.json` from the Hugging Face dataset
  `anhnh2002/codewikibench` (22 repositories with their commit, the official
  docs and the rubrics written from them) to WORK_DIR/benchmark_dataset.json.
* Writes WORK_DIR/rubrics/<repo>.json (the rubrics as CodeWikiBench's judge
  reads them) and WORK_DIR/repos.tsv (name, URL, commit).
* Clones each repository at the benchmark's commit (depth 1) into
  WORK_DIR/repos/<repo>.
* Splits its source code into WORK_DIR/chunks/<repo>.jsonl with `chunk.py`
  (`--max-chunks` per repository, 3,000 by default; 0 keeps everything),
  and WORK_DIR/emb/<repo>.jsonl, the same pieces in the input format of
  `../longmemeval/embed_local.py` (for the `hybrid` mode's vectors).
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
import urllib.request

DATASET = "https://huggingface.co/datasets/anhnh2002/codewikibench/resolve/main/raw_data/benchmark_dataset.json"
HERE = os.path.dirname(os.path.abspath(__file__))


def clone(url, commit, dest):
    if os.path.exists(os.path.join(dest, ".cloned")):
        return
    os.makedirs(dest, exist_ok=True)
    git = ["git", "-C", dest]
    subprocess.run(git + ["init", "-q"], check=True)
    subprocess.run(git + ["remote", "add", "origin", url], check=False)
    subprocess.run(git + ["fetch", "-q", "--depth", "1", "origin", commit], check=True)
    subprocess.run(git + ["-c", "advice.detachedHead=false", "checkout", "-q", "FETCH_HEAD"], check=True)
    open(os.path.join(dest, ".cloned"), "w").close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("work")
    ap.add_argument("--max-chunks", type=int, default=3000)
    ap.add_argument("--repos", nargs="*")
    args = ap.parse_args()
    os.makedirs(os.path.join(args.work, "rubrics"), exist_ok=True)
    os.makedirs(os.path.join(args.work, "chunks"), exist_ok=True)
    os.makedirs(os.path.join(args.work, "emb"), exist_ok=True)

    path = os.path.join(args.work, "benchmark_dataset.json")
    if not os.path.exists(path):
        print(f"downloading {DATASET}", file=sys.stderr, flush=True)
        urllib.request.urlretrieve(DATASET, path + ".tmp")
        os.replace(path + ".tmp", path)
    data = json.load(open(path))

    with open(os.path.join(args.work, "repos.tsv"), "w") as tsv:
        for name, entry in data.items():
            meta = entry["metadata"]
            tsv.write(f"{name}\t{meta['repo_url']}\t{meta['commit_id']}\n")
            json.dump(entry["rubrics"], open(os.path.join(args.work, "rubrics", f"{name}.json"), "w"), indent=1)

    for name, entry in data.items():
        if args.repos and name not in args.repos:
            continue
        meta = entry["metadata"]
        dest = os.path.join(args.work, "repos", name)
        clone(meta["repo_url"], meta["commit_id"], dest)
        out = os.path.join(args.work, "chunks", f"{name}.jsonl")
        if not os.path.exists(out):
            subprocess.run(
                [sys.executable, os.path.join(HERE, "chunk.py"), dest, out, "--max-chunks", str(args.max_chunks)],
                check=True,
            )
        emb_in = os.path.join(args.work, "emb", f"{name}.jsonl")
        if not os.path.exists(emb_in):
            sha = lambda t: hashlib.sha1(t.encode("utf-8")).hexdigest()  # noqa: E731
            docs = [json.loads(line) for line in open(out)]
            row = {
                "query": "overview",
                "query_h": sha("overview"),
                "docs": [{"id": d["source"], "text": d["text"], "h": sha(d["text"])} for d in docs],
            }
            with open(emb_in, "w") as f:
                f.write(json.dumps(row) + "\n")


if __name__ == "__main__":
    main()
