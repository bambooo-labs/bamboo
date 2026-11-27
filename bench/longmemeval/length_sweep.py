# SPDX-License-Identifier: Elastic-2.0
"""Build prepared corpora at several conversation lengths, for a
"retrieval recall vs context length" curve.

    python length_sweep.py DATA_JSON OUT_DIR BUDGETS [--granularity session]

BUDGETS is a comma-separated list of token budgets (e.g. 8000,32000,full).
For every question, each budget keeps **all evidence sessions** plus the
question's other (filler) sessions in a fixed random order (seeded by the
question id) until the next one would exceed the budget. Budgets are nested -
a larger budget's history is a superset of a smaller one's - so the curve
measures history length and nothing else. Sessions stay in chronological
order. Tokens are counted with o200k_base (GPT-4o) over every user and
assistant message.

The data file is streamed (LongMemEval_M is 2.7 GB). Output per budget:
OUT_DIR/corpus_<budget>.jsonl in `prepare.py`'s format, plus
OUT_DIR/sweep_stats.json with the actual history sizes.
"""

import argparse
import hashlib
import json
import os
import random
import statistics

import ijson
import tiktoken

import lme_common as lc

ENC = tiktoken.get_encoding("o200k_base")


def sha1(s):
    return hashlib.sha1(s.encode("utf-8")).hexdigest()


def session_tokens(sessions):
    texts = [t["content"] for s in sessions for t in s]
    counts = [len(x) for x in ENC.encode_ordinary_batch(texts, num_threads=os.cpu_count() or 4)]
    out, i = [], 0
    for s in sessions:
        out.append(sum(counts[i:i + len(s)]))
        i += len(s)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("out_dir")
    ap.add_argument("budgets")
    ap.add_argument("--granularity", default="session", choices=["session", "turn"])
    args = ap.parse_args()
    os.makedirs(args.out_dir, exist_ok=True)
    budgets = [b.strip() for b in args.budgets.split(",")]
    limit = {b: (float("inf") if b == "full" else int(b)) for b in budgets}
    files = {b: open(os.path.join(args.out_dir, f"corpus_{b}.jsonl"), "w") for b in budgets}
    sizes = {b: [] for b in budgets}
    evidence_over = {b: 0 for b in budgets}

    n = 0
    with open(args.data, "rb") as f:
        for entry in ijson.items(f, "item", use_float=True):
            ids = entry["haystack_session_ids"]
            toks = session_tokens(entry["haystack_sessions"])
            evidence = {i for i, sid in enumerate(ids) if sid in set(entry["answer_session_ids"])}
            filler = [i for i in range(len(ids)) if i not in evidence]
            random.Random(entry["question_id"]).shuffle(filler)
            base = sum(toks[i] for i in evidence)
            for b in budgets:
                keep, total = set(evidence), base
                if total > limit[b]:
                    evidence_over[b] += 1
                for i in filler:
                    if total + toks[i] > limit[b]:
                        break
                    keep.add(i)
                    total += toks[i]
                order = sorted(keep)
                sub = dict(entry)
                for k in ("haystack_session_ids", "haystack_dates", "haystack_sessions"):
                    sub[k] = [entry[k][i] for i in order]
                texts, cids, stamps = lc.build_corpus(sub, args.granularity)
                sizes[b].append(total)
                files[b].write(json.dumps({
                    "question_id": entry["question_id"],
                    "question_type": entry["question_type"],
                    "scored": lc.is_scored(sub),
                    "query": entry["question"],
                    "query_h": sha1(entry["question"]),
                    "query_time": lc.lme_date_to_rfc3339(entry["question_date"]),
                    "history_tokens": total,
                    "docs": [{"id": i, "text": t, "ts": ts, "h": sha1(t)} for i, t, ts in zip(cids, texts, stamps)],
                }) + "\n")
            n += 1
            if n % 50 == 0:
                lc.eprint(f"{n} questions")
    for fh in files.values():
        fh.close()
    stats = {
        b: {
            "budget": None if b == "full" else int(b),
            "questions": len(sizes[b]),
            "mean_tokens": round(statistics.mean(sizes[b])),
            "median_tokens": round(statistics.median(sizes[b])),
            "evidence_alone_over_budget": evidence_over[b],
        }
        for b in budgets
    }
    lc.dump(os.path.join(args.out_dir, "sweep_stats.json"), stats)
    print(json.dumps(stats, indent=2))


if __name__ == "__main__":
    main()
