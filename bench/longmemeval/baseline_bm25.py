# SPDX-License-Identifier: Elastic-2.0
"""LongMemEval's own `flat-bm25` retriever, reproduced outside its
multi-GPU harness (which imports torch even for BM25).

Ranking is identical to `run_retrieval.py`: `rank_bm25.BM25Okapi` over the
whitespace-split corpus, `np.argsort(scores)[::-1]`.

    python baseline_bm25.py LONGMEMEVAL_DIR DATA_JSON {turn,session} OUT_PREFIX
"""

import json
import sys

import numpy as np
from rank_bm25 import BM25Okapi

import lme_common as lc


def main():
    lme_dir, data_file, granularity, out_prefix = sys.argv[1:5]
    eu = lc.load_eval_utils(lme_dir)
    data = json.load(open(data_file))
    results = []
    with open(out_prefix + ".jsonl", "w") as log:
        for n, entry in enumerate(data):
            texts, ids, _ = lc.build_corpus(entry, granularity)
            bm25 = BM25Okapi([doc.split(" ") for doc in texts])
            ranking = np.argsort(bm25.get_scores(entry["question"].split(" ")))[::-1]
            row = {
                "question_id": entry["question_id"],
                "question_type": entry["question_type"],
                "scored": lc.is_scored(entry),
                # Full ranking: turn->session scoring at @30/@50 reads past
                # the top 50 turns until it has k distinct sessions.
                "ranked_ids": [ids[i] for i in ranking],
                "metrics": lc.score(eu, ranking, ids, granularity),
            }
            results.append(row)
            log.write(json.dumps(row) + "\n")
            if (n + 1) % 50 == 0:
                lc.eprint(f"{granularity}: {n + 1}/{len(data)}")
    summary = lc.summarize(results)
    summary["system"] = "LongMemEval flat-bm25 (rank_bm25 BM25Okapi)"
    summary["granularity"] = granularity
    lc.dump(out_prefix + ".summary.json", summary)
    print(json.dumps(summary["overall"], indent=2))


if __name__ == "__main__":
    main()
