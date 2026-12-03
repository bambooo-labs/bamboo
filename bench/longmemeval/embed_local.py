# SPDX-License-Identifier: Elastic-2.0
"""Embed every distinct document and question text in prepared corpora with a
local ONNX embedding model (fastembed; no API key, no network after the model
download) and write the binary cache `bamboo-bench --embeddings` reads.

    python embed_local.py OUT_CACHE PREPARED_JSONL [PREPARED_JSONL ...]
        [--model BAAI/bge-base-en-v1.5] [--batch 32] [--threads N]
        [--max-bytes N] [--stats STATS_JSON]

* Texts are de-duplicated by SHA-1, as in embed_openai.py.
* Questions and documents get the model's task prefixes, the same ones
  Bamboo's embedder adds (BGE: a retrieval instruction on questions only;
  nomic: `search_query: ` / `search_document: `; EmbeddingGemma:
  `task: search result | query: ` / `title: none | text: `).
* `--max-bytes` keeps the first N bytes of each document (cut at a word):
  2048 is Bamboo's piece size, the most it embeds as one vector. The model
  also truncates at its own context.
* `--stats` writes the model's download size, the peak memory of this
  process, the time to embed everything, and the median time to embed one
  question on its own.
* Vectors are L2-normalised, so a dot product is the cosine similarity.

Cache layout (same as embed_openai.py): b"BAMBEMB1", u32 dims, u64 count,
then count x (20-byte SHA-1, dims x f32), little-endian.
"""

import argparse
import json
import os
import resource
import statistics
import struct
import sys
import time

import numpy as np
from fastembed import TextEmbedding

MAGIC = b"BAMBEMB1"
BGE = "Represent this sentence for searching relevant passages: "
# (question prefix, document prefix), as in Bamboo's model profiles.
PREFIXES = {
    "BAAI/bge-small-en-v1.5": (BGE, ""),
    "BAAI/bge-base-en-v1.5": (BGE, ""),
    "BAAI/bge-large-en-v1.5": (BGE, ""),
    "nomic-ai/nomic-embed-text-v1.5": ("search_query: ", "search_document: "),
    "nomic-ai/nomic-embed-text-v1.5-Q": ("search_query: ", "search_document: "),
    "google/embeddinggemma-300m": ("task: search result | query: ", "title: none | text: "),
}


def cut(text, max_bytes):
    """The first `max_bytes` bytes of `text`, ending at a space if possible."""
    b = text.encode()
    if not max_bytes or len(b) <= max_bytes:
        return text
    head = b[:max_bytes].decode(errors="ignore")
    space = head.rfind(" ")
    return head[:space] if space > max_bytes // 2 else head


def dir_size(path):
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            p = os.path.join(root, f)
            if not os.path.islink(p):  # the Hugging Face cache links to its blobs
                total += os.path.getsize(p)
    return total


def collect(paths):
    docs, queries = {}, {}
    for p in paths:
        for line in open(p):
            q = json.loads(line)
            queries[q["query_h"]] = q["query"]
            for d in q["docs"]:
                docs[d["h"]] = d["text"]
    for h in queries:  # a text used both ways is embedded as a document
        docs.pop(h, None)
    return docs, queries


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("prepared", nargs="+")
    ap.add_argument("--model", default="BAAI/bge-base-en-v1.5")
    ap.add_argument("--batch", type=int, default=32)
    ap.add_argument("--threads", type=int)
    ap.add_argument("--max-bytes", type=int, default=0)
    ap.add_argument("--stats")
    args = ap.parse_args()

    docs, queries = collect(args.prepared)
    docs = {h: cut(t, args.max_bytes) for h, t in docs.items()}
    cache = os.path.abspath(os.environ.get("FASTEMBED_CACHE_PATH", "fastembed_cache"))
    model = TextEmbedding(args.model, threads=args.threads, cache_dir=cache)
    qpre, dpre = PREFIXES.get(args.model, ("", ""))
    print(f"{args.model}: {len(docs)} documents, {len(queries)} questions", file=sys.stderr, flush=True)

    # One question at a time, as a server embeds a recall query.
    sample = sorted(queries.values())[:200]
    one = []
    for q in sample:
        t = time.perf_counter()
        list(model.embed([qpre + q], batch_size=1))
        one.append((time.perf_counter() - t) * 1000)

    out = {}
    started = time.time()
    for kind, items, pre in (("questions", queries, qpre), ("documents", docs, dpre)):
        hs = list(items)
        # Similar lengths per batch: much less padding, same vectors.
        hs.sort(key=lambda h: len(items[h]))
        t0 = time.time()
        for i, v in enumerate(model.embed([pre + items[h] for h in hs], batch_size=args.batch)):
            out[hs[i]] = v / (np.linalg.norm(v) or 1.0)
            if (i + 1) % 2000 == 0:
                rate = (i + 1) / (time.time() - t0)
                print(f"  {kind}: {i+1}/{len(hs)} ({rate:.0f}/s)", file=sys.stderr, flush=True)
        print(f"  {kind}: {len(hs)} in {time.time()-t0:.0f}s", file=sys.stderr, flush=True)

    dims = len(next(iter(out.values())))
    with open(args.out, "wb") as f:
        f.write(MAGIC + struct.pack("<IQ", dims, len(out)))
        for h, v in out.items():
            f.write(bytes.fromhex(h) + np.asarray(v, dtype="<f4").tobytes())
    print(f"wrote {len(out)} x {dims} vectors to {args.out}", file=sys.stderr)
    if args.stats:
        stats = {
            "model": args.model,
            "dims": dims,
            "query_prefix": qpre,
            "document_prefix": dpre,
            "max_bytes": args.max_bytes,
            "texts": len(out),
            "embed_seconds": round(time.time() - started),
            "query_ms_median": round(statistics.median(one), 1),
            "download_mb": round(dir_size(cache) / 1e6),
            # ru_maxrss is in kilobytes on Linux.
            "peak_memory_mb": round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024),
            "threads": args.threads or os.cpu_count(),
        }
        with open(args.stats, "w") as f:
            json.dump(stats, f, indent=2)


if __name__ == "__main__":
    main()
