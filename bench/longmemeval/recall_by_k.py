# SPDX-License-Identifier: Elastic-2.0
"""Recall_all@k at every cut-off from 1 to K_MAX, for several rankings of the
same prepared corpus, scored with LongMemEval's own `eval_utils.py`.

    python recall_by_k.py LONGMEMEVAL_DIR PREPARED_JSONL OUT_JSON LABEL=RANKINGS [LABEL=RANKINGS ...]
        [--k-max 30] [--split {all,tuning,heldout}] [--description TEXT]

RANKINGS is any JSONL with `question_id` and `ranked_ids` per line: the
`*.ranks.jsonl` that `bamboo-bench` writes, or the per-question `*.jsonl` that
`score.py` and `baseline_bm25.py` write (their top 100 is enough for k <= 100).
A system that returns fewer than K_MAX documents is completed in corpus
order, as `score.py` does. A `score.py` / `baseline_bm25.py` file, which keeps
only the head of each ranking, is rejected when that head is shorter than
K_MAX, since recall past it would come from corpus order.
Each question goes through `lme_common.score`, the function `score.py` uses,
with the cut-offs 1..K_MAX instead of LongMemEval's 1, 3, 5, 10, 30, 50, so
the values at 1, 3, 5, 10 and 30 equal `score.py`'s summaries. Abstention and
no-target questions are left out, as in LongMemEval's own script.

`--split` keeps only the tuning questions (every fifth in dataset order) or
the held-out ones, the split `bakeoff.py` uses.

Writes {"systems": {LABEL: {"1": pct, ..., "K_MAX": pct}}, ...}, in percent.
"""

import argparse
import json

import lme_common as lc
from bakeoff import split_of


def load(path):
    """question_id -> (ranked_ids, truncated). Rows that carry `metrics` come
    from score.py or baseline_bm25.py, which keep only the head of each
    ranking; a bamboo-bench row holds everything the system returned."""
    return {
        r["question_id"]: (r["ranked_ids"], "metrics" in r)
        for r in map(json.loads, open(path))
    }


def parse_specs(specs):
    out = {}
    for spec in specs:
        label, _, path = spec.partition("=")
        if not label or not path:
            raise SystemExit(f"expected LABEL=RANKINGS, got {spec!r}")
        if label in out:
            raise SystemExit(f"label {label!r} is given twice")
        out[label] = path
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("longmemeval_dir")
    ap.add_argument("prepared")
    ap.add_argument("out")
    ap.add_argument("rankings", nargs="+", help="LABEL=RANKINGS_JSONL")
    ap.add_argument("--k-max", type=int, default=30)
    ap.add_argument("--split", choices=("all", "tuning", "heldout"), default="all")
    ap.add_argument("--description", default="")
    a = ap.parse_args()
    if a.k_max < 1:
        raise SystemExit("--k-max must be at least 1")
    specs = parse_specs(a.rankings)

    eu = lc.load_eval_utils(a.longmemeval_dir)
    split = split_of(a.prepared)
    questions = [
        q
        for q in map(json.loads, open(a.prepared))
        if q["scored"] and a.split in ("all", split[q["question_id"]])
    ]
    if not questions:
        raise SystemExit(f"no scored questions in {a.prepared} for split {a.split!r}")
    ks = list(range(1, a.k_max + 1))
    systems = {}
    for label, path in specs.items():
        ranked = load(path)
        sums = dict.fromkeys(ks, 0.0)
        for q in questions:
            if q["question_id"] not in ranked:
                raise SystemExit(f"{label}: missing ranking for {q['question_id']}")
            ids = [d["id"] for d in q["docs"]]
            given, truncated = ranked[q["question_id"]]
            if truncated and len(given) < min(a.k_max, len(ids)):
                raise SystemExit(
                    f"{label}: {path} keeps only the top {len(given)} ids for "
                    f"{q['question_id']}, fewer than --k-max {a.k_max}; recall past "
                    f"{len(given)} would come from corpus order. Use the *.ranks.jsonl "
                    "or a smaller --k-max."
                )
            ranking = lc.complete_ranking(given, ids)
            metrics = lc.score(eu, ranking, ids, "session", ks=ks)["session"]
            for k in ks:
                sums[k] += metrics[f"recall_all@{k}"]
        systems[label] = {str(k): round(100 * sums[k] / len(questions), 1) for k in ks}
        print(label, " ".join(f"@{k} {v}" for k, v in systems[label].items()))

    out = {
        "description": a.description,
        "metric": "recall_all@k (all evidence sessions in the top k), percent",
        "scoring": "lme_common.score (as score.py), LongMemEval eval_utils.py evaluate_retrieval",
        "split": a.split,
        "scored_questions": len(questions),
        "systems": systems,
    }
    with open(a.out, "w") as f:
        json.dump(out, f, indent=2)
        f.write("\n")


if __name__ == "__main__":
    main()
