# SPDX-License-Identifier: Elastic-2.0
"""LongMemEval's `flat-bm25` (rank_bm25 BM25Okapi over whitespace tokens,
exactly as in `run_retrieval.py`) run over a prepared corpus, writing rankings
in `bamboo-bench`'s format so `score.py` scores both systems identically.

    python baseline_bm25_prepared.py PREPARED_JSONL OUT_RANKS_JSONL
"""

import json
import sys
import time

import numpy as np
from rank_bm25 import BM25Okapi


def main():
    prepared, out_file = sys.argv[1:3]
    with open(out_file, "w") as out:
        for line in open(prepared):
            q = json.loads(line)
            ids = [d["id"] for d in q["docs"]]
            t0 = time.perf_counter()
            bm25 = BM25Okapi([d["text"].split(" ") for d in q["docs"]])
            ranking = np.argsort(bm25.get_scores(q["query"].split(" ")))[::-1]
            ms = (time.perf_counter() - t0) * 1e3
            out.write(json.dumps({
                "question_id": q["question_id"],
                "ranked_ids": [ids[i] for i in ranking[:1000]],
                "query_ms": ms,
            }) + "\n")


if __name__ == "__main__":
    main()
