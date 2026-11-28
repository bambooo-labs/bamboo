# SPDX-License-Identifier: Elastic-2.0
"""Embed every distinct document and question text in prepared corpora with a
local ONNX embedding model (fastembed; no API key, no network after the model
download) and write the binary cache `bamboo-bench --embeddings` reads.

    python embed_local.py OUT_CACHE PREPARED_JSONL [PREPARED_JSONL ...]
        [--model BAAI/bge-base-en-v1.5] [--batch 32] [--threads N]

* Texts are de-duplicated by SHA-1, as in embed_openai.py.
* Questions get the model's retrieval instruction (BGE: "Represent this
  sentence for searching relevant passages: "); documents are embedded as is.
* The model truncates inputs at 512 tokens.
* Vectors are L2-normalised, so a dot product is the cosine similarity.

Cache layout (same as embed_openai.py): b"BAMBEMB1", u32 dims, u64 count,
then count x (20-byte SHA-1, dims x f32), little-endian.
"""

import argparse
import json
import struct
import sys
import time

import numpy as np
from fastembed import TextEmbedding

MAGIC = b"BAMBEMB1"
QUERY_PREFIX = {
    "BAAI/bge-small-en-v1.5": "Represent this sentence for searching relevant passages: ",
    "BAAI/bge-base-en-v1.5": "Represent this sentence for searching relevant passages: ",
    "BAAI/bge-large-en-v1.5": "Represent this sentence for searching relevant passages: ",
}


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
    args = ap.parse_args()

    docs, queries = collect(args.prepared)
    model = TextEmbedding(args.model, threads=args.threads)
    prefix = QUERY_PREFIX.get(args.model, "")
    print(f"{args.model}: {len(docs)} documents, {len(queries)} questions", file=sys.stderr, flush=True)

    out = {}
    for kind, items, pre in (("questions", queries, prefix), ("documents", docs, "")):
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


if __name__ == "__main__":
    main()
