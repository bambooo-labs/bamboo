# SPDX-License-Identifier: Elastic-2.0
"""Plain vector search: exact float32 cosine similarity between the question
and every document, top-k by score. No keywords, no graph, no recency.
Rankings are written in `bamboo-bench`'s format so `score.py` scores every
system identically.

    python baseline_dense.py PREPARED_JSONL EMBEDDINGS_BIN OUT_RANKS_JSONL

EMBEDDINGS_BIN is the cache written by embed_local.py / embed_openai.py.
"""

import json
import struct
import sys
import time

import numpy as np

MAGIC = b"BAMBEMB1"


def load(path):
    with open(path, "rb") as f:
        assert f.read(8) == MAGIC, "not a BAMBEMB1 cache"
        dims, count = struct.unpack("<IQ", f.read(12))
        rec = np.dtype([("h", "V20"), ("v", "<f4", (dims,))])
        arr = np.fromfile(f, dtype=rec, count=count)
    index = {bytes(h).hex(): i for i, h in enumerate(arr["h"])}
    vecs = arr["v"]
    vecs = vecs / np.maximum(np.linalg.norm(vecs, axis=1, keepdims=True), 1e-12)
    return index, vecs


def main():
    prepared, emb_file, out_file = sys.argv[1:4]
    index, vecs = load(emb_file)
    missing = 0
    with open(out_file, "w") as out:
        for line in open(prepared):
            q = json.loads(line)
            ids = [d["id"] for d in q["docs"]]
            t0 = time.perf_counter()
            rows = [index.get(d["h"]) for d in q["docs"]]
            missing += sum(r is None for r in rows)
            docs = np.stack([vecs[r] if r is not None else np.zeros(vecs.shape[1], "f4") for r in rows])
            scores = docs @ vecs[index[q["query_h"]]]
            ranking = np.argsort(-scores, kind="stable")
            ms = (time.perf_counter() - t0) * 1e3
            out.write(json.dumps({
                "question_id": q["question_id"],
                "ranked_ids": [ids[i] for i in ranking[:1000]],
                "query_ms": ms,
            }) + "\n")
    if missing:
        print(f"warning: {missing} documents had no embedding", file=sys.stderr)


if __name__ == "__main__":
    main()
