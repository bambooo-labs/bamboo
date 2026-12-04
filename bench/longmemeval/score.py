# SPDX-License-Identifier: Elastic-2.0
"""Score `bamboo-bench` rankings with LongMemEval's own `eval_utils.py`.

    python score.py LONGMEMEVAL_DIR PREPARED_JSONL RANKINGS_JSONL {turn,session} OUT_PREFIX [LABEL]
        [--split all|tune|heldout]

Writes OUT_PREFIX.jsonl (per-question metrics) and OUT_PREFIX.summary.json
(overall and per question type, abstention / no-target questions excluded as
in the official script).

`--split tune` scores only the questions at positions 0, 5, 10, ... of the
prepared file (every fifth, used to choose parameters); `--split heldout`
scores the other four in five, so a tuned setting is judged on questions it
was not tuned on. The default scores all of them.
"""

import json
import statistics
import sys

import lme_common as lc

SPLITS = ("all", "tune", "heldout")


def in_split(position, split):
    """Every fifth question (0, 5, 10, ...) tunes; the rest are held out."""
    if split == "tune":
        return position % 5 == 0
    if split == "heldout":
        return position % 5 != 0
    return True


def parse_args(argv):
    """Positional arguments and the split; `--split X` and `--split=X` are
    accepted, and any other `--` option is refused rather than taken as a
    positional argument."""
    split, rest, i = None, [], 0
    while i < len(argv):
        a = argv[i]
        if a == "--split" or a.startswith("--split="):
            if split is not None:
                raise SystemExit("--split is given twice")
            if a == "--split":
                i += 1
                value = argv[i] if i < len(argv) else None
            else:
                value = a.partition("=")[2]
            if value not in SPLITS:
                raise SystemExit(f"--split takes one of {', '.join(SPLITS)}")
            split = value
        elif a.startswith("--"):
            raise SystemExit(f"unknown option {a}\n{__doc__}")
        else:
            rest.append(a)
        i += 1
    if len(rest) < 5:
        raise SystemExit(__doc__)
    return rest, split or "all"


def main():
    argv, split = parse_args(sys.argv[1:])
    lme_dir, prepared, rankings, granularity, out_prefix = argv[:5]
    label = argv[5] if len(argv) > 5 else "bamboo"
    eu = lc.load_eval_utils(lme_dir)
    ranked = {}
    for line in open(rankings):
        r = json.loads(line)
        ranked[r["question_id"]] = r
    results = []
    ingest_ms, query_ms = [], []
    with open(out_prefix + ".jsonl", "w") as log:
        for position, line in enumerate(open(prepared)):
            if not in_split(position, split):
                continue
            q = json.loads(line)
            r = ranked.get(q["question_id"])
            if r is None:
                raise SystemExit(f"missing ranking for {q['question_id']}")
            ingest_ms.append(r.get("ingest_ms", 0.0))
            query_ms.append(r.get("query_ms", 0.0))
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
    summary["split"] = split
    n = max(len(query_ms), 1)
    summary["mean_ingest_ms"] = round(sum(ingest_ms) / n, 2)
    summary["mean_query_ms"] = round(sum(query_ms) / n, 2)
    summary["median_query_ms"] = round(statistics.median(query_ms), 2) if query_ms else 0.0
    lc.dump(out_prefix + ".summary.json", summary)
    print(lc.format_percent(summary))


if __name__ == "__main__":
    main()
