# SPDX-License-Identifier: Elastic-2.0
"""Shared helpers for running LongMemEval retrieval against Bamboo.

The corpus construction (`flat_index`) is a verbatim port of
`process_item_flat_index` from LongMemEval's `src/retrieval/run_retrieval.py`
(MIT, (c) 2024 Di Wu), and scoring imports LongMemEval's own
`src/retrieval/eval_utils.py`, so numbers are directly comparable with the
paper and the official scripts.
"""

import datetime
import importlib.util
import json
import os
import sys

KS = [1, 3, 5, 10, 30, 50]


def load_eval_utils(longmemeval_dir):
    """Import `eval_utils.py` from a LongMemEval checkout."""
    path = os.path.join(longmemeval_dir, "src", "retrieval", "eval_utils.py")
    spec = importlib.util.spec_from_file_location("lme_eval_utils", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def flat_index(session, granularity, sess_id):
    """Port of LongMemEval's `process_item_flat_index`: user turns only."""
    corpus, ids = [], []
    if granularity == "session":
        corpus.append(" ".join(t["content"] for t in session if t["role"] == "user"))
        ids = [sess_id]
        if "answer" in sess_id and all(
            not t["has_answer"] for t in session if t["role"] == "user"
        ):
            ids = [sess_id.replace("answer", "noans")]
    elif granularity == "turn":
        for i_turn, turn in enumerate(session):
            if turn["role"] != "user":
                continue
            corpus.append(turn["content"])
            tid = sess_id + "_" + str(i_turn + 1)
            if "answer" in sess_id and not turn["has_answer"]:
                tid = tid.replace("answer", "noans")
            ids.append(tid)
    else:
        raise ValueError(granularity)
    return corpus, ids


def lme_date_to_rfc3339(s):
    """'2023/05/20 (Sat) 02:21' -> '2023-05-20T02:21:00Z' (dates are naive)."""
    d = datetime.datetime.strptime(s.split(" (")[0] + " " + s.split(") ")[1], "%Y/%m/%d %H:%M")
    return d.strftime("%Y-%m-%dT%H:%M:00Z")


def build_corpus(entry, granularity):
    texts, ids, stamps = [], [], []
    for sid, sess, ts in zip(
        entry["haystack_session_ids"], entry["haystack_sessions"], entry["haystack_dates"]
    ):
        c, i = flat_index(sess, granularity, sid)
        texts += c
        ids += i
        stamps += [lme_date_to_rfc3339(ts)] * len(c)
    return texts, ids, stamps


def is_scored(entry):
    """LongMemEval skips abstention questions and questions whose evidence has
    no user-side `has_answer` turn when averaging retrieval metrics."""
    if "_abs" in entry["question_id"]:
        return False
    return any(
        t.get("has_answer")
        for s in entry["haystack_sessions"]
        for t in s
        if t["role"] == "user"
    )


def score(eu, ranking_idx, corpus_ids, granularity, ks=KS):
    """Metrics for one question, exactly as `run_retrieval.py` records them
    (at LongMemEval's cut-offs `KS` unless `ks` names others)."""
    correct = list({c for c in corpus_ids if "answer" in c})
    out = {"session": {}, "turn": {}}
    for k in ks:
        ra, rl, nd = eu.evaluate_retrieval(ranking_idx, correct, corpus_ids, k=k)
        out[granularity].update(
            {f"recall_any@{k}": ra, f"recall_all@{k}": rl, f"ndcg_any@{k}": nd}
        )
        if granularity == "turn":
            ra, rl, nd = eu.evaluate_retrieval_turn2session(ranking_idx, correct, corpus_ids, k=k)
            out["session"].update(
                {f"recall_any@{k}": ra, f"recall_all@{k}": rl, f"ndcg_any@{k}": nd}
            )
    return out


def complete_ranking(ranked_ids, corpus_ids):
    """Indices for a (possibly partial) ranking of corpus ids; documents the
    system did not return are appended in corpus order."""
    pos = {}
    for i, c in enumerate(corpus_ids):
        pos.setdefault(c, []).append(i)
    used, out = set(), []
    for r in ranked_ids:
        for i in pos.get(r, []):
            if i not in used:
                used.add(i)
                out.append(i)
                break
    out += [i for i in range(len(corpus_ids)) if i not in used]
    return out


def summarize(results):
    """Average metrics overall and per question type (scored questions only)."""
    def avg(rows, level, name):
        vals = [r["metrics"][level][name] for r in rows if name in r["metrics"][level]]
        return round(sum(vals) / len(vals), 4) if vals else None

    scored = [r for r in results if r["scored"]]
    names = sorted({n for r in scored for lvl in r["metrics"] for n in r["metrics"][lvl]})
    summary = {"n_scored": len(scored), "n_total": len(results), "overall": {}, "by_type": {}}
    for level in ("session", "turn"):
        summary["overall"][level] = {n: avg(scored, level, n) for n in names if avg(scored, level, n) is not None}
    for qt in sorted({r["question_type"] for r in scored}):
        rows = [r for r in scored if r["question_type"] == qt]
        summary["by_type"][qt] = {
            "n": len(rows),
            **{
                level: {n: avg(rows, level, n) for n in names if avg(rows, level, n) is not None}
                for level in ("session", "turn")
            },
        }
    return summary


def format_percent(summary):
    """Human-readable overall metrics as percentages (the JSON summary keeps
    LongMemEval's 0-1 fractions)."""
    lines = [f"scored questions: {summary['n_scored']} of {summary['n_total']}"]
    for level, metrics in summary["overall"].items():
        if not metrics:
            continue
        lines.append(f"{level}-level:")
        for k in KS:
            row = [
                f"{name + '@' + str(k):<13} {metrics[f'{name}@{k}'] * 100:5.1f}%"
                for name in ("recall_any", "recall_all", "ndcg_any")
                if f"{name}@{k}" in metrics
            ]
            lines.append("  " + "   ".join(row))
    return "\n".join(lines)


def eprint(*a):
    print(*a, file=sys.stderr, flush=True)


def dump(path, obj):
    with open(path, "w") as f:
        json.dump(obj, f, indent=2)
