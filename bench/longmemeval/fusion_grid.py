# SPDX-License-Identifier: Elastic-2.0
"""Re-tune `memory.recall`'s fusion weights on LongMemEval's tuning questions.

    python fusion_grid.py LONGMEMEVAL_DIR PREPARED_JSONL KEYWORD_RANKS VECTOR_RANKS OUT_JSON
        [--k 1,10,30,60] [--w-vector 0.5,1,1.5,2,3,4] [--w-recency 0,0.1,0.2]
        [--half-life-days 30] [--name NAME]

KEYWORD_RANKS and VECTOR_RANKS are the `*.ranks.jsonl` that `bamboo-bench`
writes with `--mode keyword` and `--mode vector` (each line has `question_id`,
`ranked_ids` and `scores`; use a large `--k`, such as 1000). The script
replays recall's ranking step offline for every combination:

    rrf(u)   = w_keyword / (k + rank_kw(u)) + w_vector / (k + rank_vec(u))
    final(u) = 0.65 * rrf(u) / max rrf + w_recency * 2^(-age_days / half_life)

Tied scores share a rank, as in `weighted_rrf_scored`, and `w_keyword` stays
1 (only the ratio matters). Age is measured from the later of the question's
time and its newest session, as `bamboo-bench --as-of-after-history` does.
Ties break newest session first, as in the engine. Graph expansion is left
out (the LongMemEval corpus has no edges), and so are time phrases (`w_time`,
`w_latest`), so the replay can differ from engine runs on questions that
contain one; confirm a chosen setting with real runs.

The best setting is chosen on the tuning questions only (every fifth in
dataset order, as `bakeoff.py` splits them) by recall_all@5, then
recall_all@10, then ndcg_any@10; the held-out questions give the published
numbers. Every metric goes through `lme_common.score`, LongMemEval's own
`eval_utils.py`. Copy the chosen values into `RankWeights::default()` in
`crates/bamboo-index/src/fusion.rs`, then confirm them with real
`bamboo-bench --mode recall` runs.
"""

import argparse
import itertools
import json
import math
from datetime import datetime, timezone

import lme_common as lc
from bakeoff import split_of

METRICS = ("recall_all@5", "recall_all@10", "ndcg_any@10")
W_RRF = 0.65


def floats(s):
    return [float(x) for x in s.split(",") if x.strip()]


def load(path):
    out = {}
    for r in map(json.loads, open(path)):
        if "scores" not in r:
            raise SystemExit(f"{path}: rows need `scores` (a bamboo-bench *.ranks.jsonl)")
        out[r["question_id"]] = list(zip(r["ranked_ids"], r["scores"]))
    return out


def shared_ranks(lst):
    """1-based competition ranks: equal scores share a rank."""
    ranks, rank = [], 0
    for i, (_, s) in enumerate(lst):
        if i == 0 or lst[i - 1][1] != s:
            rank = i + 1
        ranks.append(rank)
    return ranks


def micros(ts):
    for fmt in ("%Y-%m-%dT%H:%M:%SZ", "%Y-%m-%dT%H:%MZ"):
        try:
            d = datetime.strptime(ts, fmt).replace(tzinfo=timezone.utc)
            return int(d.timestamp() * 1_000_000)
        except ValueError:
            pass
    raise SystemExit(f"unrecognised timestamp {ts!r}")


def rank(kw, vec, k, w_vector, w_recency, half_life, ref, ts):
    fused = {}
    for w, lst in ((1.0, kw), (w_vector, vec)):
        if w <= 0:
            continue
        for (d, _), r in zip(lst, shared_ranks(lst)):
            fused[d] = fused.get(d, 0.0) + w / (k + r)
    top = max(fused.values(), default=0.0) or 1.0
    lam = math.log(2) / half_life
    out = []
    for d, x in fused.items():
        f = W_RRF * x / top
        if w_recency > 0:
            age = max(ref - ts[d], 0) / 86_400_000_000
            f += w_recency * math.exp(-lam * age)
        out.append((f, d))
    # Ties break as in the engine: the newer session first (confidence is
    # the same for every LongMemEval session), then the id.
    out.sort(key=lambda t: (-t[0], -ts.get(t[1], 0), t[1]))
    return [d for _, d in out]


def evaluate(eu, questions, ranking):
    tot = dict.fromkeys(METRICS, 0.0)
    for q in questions:
        ids = [d["id"] for d in q["docs"]]
        m = lc.score(eu, lc.complete_ranking(ranking(q), ids), ids, "session", ks=[5, 10])["session"]
        for key in METRICS:
            tot[key] += m[key]
    n = len(questions)
    return {key: round(100 * v / n, 2) for key, v in tot.items()} | {"n": n}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("longmemeval_dir")
    ap.add_argument("prepared")
    ap.add_argument("keyword_ranks")
    ap.add_argument("vector_ranks")
    ap.add_argument("out")
    ap.add_argument("--k", default="1,10,30,60", type=floats)
    ap.add_argument("--w-vector", default="0.5,1,1.5,2,3,4", type=floats)
    ap.add_argument("--w-recency", default="0,0.1,0.2", type=floats)
    ap.add_argument("--half-life-days", default=30.0, type=float)
    ap.add_argument("--name", default="fusion grid")
    args = ap.parse_args()

    eu = lc.load_eval_utils(args.longmemeval_dir)
    split = split_of(args.prepared)
    kw, vec = load(args.keyword_ranks), load(args.vector_ranks)
    questions = [q for q in map(json.loads, open(args.prepared)) if q["scored"]]
    parts = {p: [q for q in questions if split[q["question_id"]] == p] for p in ("tuning", "heldout")}
    ts, ref = {}, {}
    for q in questions:
        t = {d["id"]: micros(d["ts"]) for d in q["docs"]}
        ts[q["question_id"]] = t
        ref[q["question_id"]] = max([micros(q["query_time"]), *t.values()])

    def ranking_for(k, wv, wr):
        def ranking(q):
            qid = q["question_id"]
            return rank(kw[qid], vec[qid], k, wv, wr, args.half_life_days, ref[qid], ts[qid])

        return ranking

    def single(src):
        return lambda q: [d for d, _ in src[q["question_id"]]]

    grid = []
    for k, wv, wr in itertools.product(args.k, args.w_vector, args.w_recency):
        tuning = evaluate(eu, parts["tuning"], ranking_for(k, wv, wr))
        grid.append({"k": k, "w_keyword": 1.0, "w_vector": wv, "w_recency": wr, "tuning": tuning})
        print(f"k={k:<4g} w_vector={wv:<4g} w_recency={wr:<4g} tuning {tuning}", flush=True)
    best = max(grid, key=lambda g: tuple(g["tuning"][m] for m in METRICS))
    best["heldout"] = evaluate(
        eu, parts["heldout"], ranking_for(best["k"], best["w_vector"], best["w_recency"])
    )
    baselines = {
        name: {p: evaluate(eu, qs, fn) for p, qs in parts.items()}
        for name, fn in (("keyword", single(kw)), ("vector", single(vec)))
    }
    result = {
        "name": args.name,
        "split": "every fifth question in dataset order (index % 5 == 0) is for tuning; the rest are held out",
        "selection": "highest tuning recall_all@5, then recall_all@10, then ndcg_any@10",
        "half_life_days": args.half_life_days,
        "baselines": baselines,
        "best": best,
        "grid": grid,
    }
    lc.dump(args.out, result)
    print("best:", json.dumps(best))
    for name, b in baselines.items():
        print(f"{name}: {b['heldout']}")


if __name__ == "__main__":
    main()
