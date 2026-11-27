# SPDX-License-Identifier: Elastic-2.0
"""Score `ogm-bench` rankings with LongMemEval's own `eval_utils.py`.

    python score.py LONGMEMEVAL_DIR PREPARED_JSONL RANKINGS_JSONL {turn,session} OUT_PREFIX [LABEL]

Writes OUT_PREFIX.jsonl (per-question metrics) and OUT_PREFIX.summary.json
(overall and per question type, abstention / no-target questions excluded as
in the official script).
"""

import json
import sys

import lme_common as lc


def main():
    lme_dir, prepared, rankings, granularity, out_prefix = sys.argv[1:6]
    label = sys.argv[6] if len(sys.argv) > 6 else "ogm"
    eu = lc.load_eval_utils(lme_dir)
    ranked = {}
    timing = {"ingest_ms": 0.0, "query_ms": 0.0}
    for line in open(rankings):
        r = json.loads(line)
        ranked[r["question_id"]] = r
        timing["ingest_ms"] += r.get("ingest_ms", 0.0)
        timing["query_ms"] += r.get("query_ms", 0.0)
    results = []
    with open(out_prefix + ".jsonl", "w") as log:
        for line in open(prepared):
            q = json.loads(line)
            r = ranked.get(q["question_id"])
            if r is None:
                raise SystemExit(f"missing ranking for {q['question_id']}")
            corpus_ids = [d["id"] for d in q["docs"]]
            ranking = lc.complete_ranking(r["ranked_ids"], corpus_ids)
            row = {
                "question_id": q["question_id"],
                "question_type": q["question_type"],
                "scored": q["scored"],
                "ranked_ids": r["ranked_ids"][:100],
                "metrics": lc.score(eu, ranking, corpus_ids, granularity),
            }
            results.append(row)
            log.write(json.dumps(row) + "\n")
    summary = lc.summarize(results)
    summary["system"] = label
    summary["granularity"] = granularity
    n = max(len(ranked), 1)
    summary["mean_ingest_ms"] = round(timing["ingest_ms"] / n, 2)
    summary["mean_query_ms"] = round(timing["query_ms"] / n, 2)
    lc.dump(out_prefix + ".summary.json", summary)
    print(json.dumps(summary["overall"], indent=2))


if __name__ == "__main__":
    main()
