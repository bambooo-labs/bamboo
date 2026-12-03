# SPDX-License-Identifier: Elastic-2.0
"""Collect one embedding model's scored runs into a result file, split into
tuning and held-out questions.

    python bakeoff.py PREPARED_JSONL OUT_JSON --name NAME [--stats STATS_JSON]
        --run MODE=SCORE_PREFIX [--run MODE=SCORE_PREFIX ...]

* SCORE_PREFIX is what `score.py` wrote (SCORE_PREFIX.jsonl per question,
  SCORE_PREFIX.summary.json overall), so every metric comes from
  LongMemEval's own `eval_utils.py`.
* Every fifth question in dataset order (index 0, 5, 10, ...) is for tuning:
  choosing the model looks only at those. The other four in five are held
  out and give the published numbers.
* STATS_JSON is what `embed_local.py --stats` wrote (model size, memory,
  time per question).
"""

import argparse
import json

import lme_common as lc


def split_of(prepared):
    order = [json.loads(line)["question_id"] for line in open(prepared)]
    return {qid: ("tuning" if i % 5 == 0 else "heldout") for i, qid in enumerate(order)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("prepared")
    ap.add_argument("out")
    ap.add_argument("--name", required=True)
    ap.add_argument("--stats")
    ap.add_argument("--run", action="append", required=True, metavar="MODE=SCORE_PREFIX")
    args = ap.parse_args()

    split = split_of(args.prepared)
    result = {
        "name": args.name,
        "split": "every fifth question in dataset order (index % 5 == 0) is for tuning; the rest are held out",
        "stats": json.load(open(args.stats)) if args.stats else None,
        "runs": {},
    }
    for spec in args.run:
        mode, prefix = spec.split("=", 1)
        rows = [json.loads(line) for line in open(prefix + ".jsonl")]
        overall = json.load(open(prefix + ".summary.json"))
        run = {"mean_query_ms": overall.get("mean_query_ms")}
        for part in ("tuning", "heldout"):
            run[part] = lc.summarize([r for r in rows if split[r["question_id"]] == part])
        run["all"] = lc.summarize(rows)
        result["runs"][mode] = run
    lc.dump(args.out, result)

    for mode, run in result["runs"].items():
        for part in ("tuning", "heldout"):
            s = run[part]["overall"]["session"]
            print(
                f"{args.name:<12} {mode:<8} {part:<8} n={run[part]['n_scored']:<4}"
                f" R_all@5 {s['recall_all@5'] * 100:5.1f}%  R_all@10 {s['recall_all@10'] * 100:5.1f}%"
                f"  NDCG@5 {s['ndcg_any@5'] * 100:5.1f}%"
            )


if __name__ == "__main__":
    main()
