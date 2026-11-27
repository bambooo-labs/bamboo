# SPDX-License-Identifier: Elastic-2.0
"""Summarise a LongMemEval QA evaluation log (written by LongMemEval's
`evaluate_qa.py`) the same way `print_qa_metrics.py` does, as percentages,
next to published results for other memory systems.

    python summarize_qa.py EVAL_RESULTS DATA_JSON LABEL OUT_JSON [USAGE_JSON [--mock]]

With --mock (a run against `mock_openai.py`) the accuracy is meaningless and
is not printed; instead the measured prompt tokens are turned into a cost
estimate for real runs with each reader.

Published numbers below are quoted from their sources for context only: the
reader model, judge, dataset revision and retrieval settings differ between
systems, so differences of a few points are not meaningful.
"""

import json
import sys

TYPES = [
    "single-session-user",
    "single-session-assistant",
    "single-session-preference",
    "multi-session",
    "knowledge-update",
    "temporal-reasoning",
]

# Answer accuracy on LongMemEval_S, GPT-4o reader and GPT-4o judge.
PUBLISHED = [
    {
        "system": "Zep (Graphiti temporal knowledge graph)",
        "reader": "gpt-4o",
        "overall": 71.2,
        "source": "https://arxiv.org/abs/2501.13956",
    },
    {
        "system": "Full chat history in context (no memory system)",
        "reader": "gpt-4o",
        "overall": 60.2,
        "source": "https://arxiv.org/abs/2501.13956",
    },
    {
        "system": "Zep (Graphiti temporal knowledge graph)",
        "reader": "gpt-4o-mini",
        "overall": 63.8,
        "source": "https://arxiv.org/abs/2501.13956",
    },
    {
        "system": "Full chat history in context (no memory system)",
        "reader": "gpt-4o-mini",
        "overall": 55.4,
        "source": "https://arxiv.org/abs/2501.13956",
    },
]

# Per 1M tokens, USD (OpenAI list prices for the pinned snapshots).
PRICES = {"gpt-4o-2024-08-06": (2.50, 10.00), "gpt-4o-mini-2024-07-18": (0.15, 0.60)}
# Typical Chain-of-Note answer length (run_generation.py caps it at 800).
EST_ANSWER_TOKENS = 400


def estimate(usage_file):
    """Real-run cost for each reader from a mock run's measured prompt tokens
    (the judge is always gpt-4o)."""
    usage = json.load(open(usage_file))
    reader = next(u for k, u in usage.items() if k.startswith("reader:"))
    judge = next(u for k, u in usage.items() if k.startswith("judge:"))
    jin, jout = PRICES["gpt-4o-2024-08-06"]
    judge_usd = judge["prompt_tokens"] / 1e6 * jin + judge["requests"] * 5 / 1e6 * jout
    out = {}
    for model, (pin, pout) in PRICES.items():
        r = reader["prompt_tokens"] / 1e6 * pin + reader["requests"] * EST_ANSWER_TOKENS / 1e6 * pout
        out[model] = round(r + judge_usd, 2)
    return {"reader_prompt_tokens": reader["prompt_tokens"], "estimated_usd_by_reader": out}


def pct(xs):
    return round(100.0 * sum(xs) / len(xs), 1) if xs else None


def cost(usage_file):
    usage = json.load(open(usage_file))
    total, rows = 0.0, {}
    for key, u in usage.items():
        model = key.split(":", 1)[1]
        pin, pout = PRICES.get(model, (0.0, 0.0))
        c = u["prompt_tokens"] / 1e6 * pin + u["completion_tokens"] / 1e6 * pout
        rows[key] = {**u, "usd": round(c, 2)}
        total += c
    return {"by_call": rows, "total_usd": round(total, 2)}


def main():
    eval_file, data_file, label, out_file = sys.argv[1:5]
    usage_file = sys.argv[5] if len(sys.argv) > 5 else None
    mock = "--mock" in sys.argv[6:]
    ref = {e["question_id"]: e for e in json.load(open(data_file))}
    by_type = {t: [] for t in TYPES}
    abstention, judge_models = [], set()
    for line in open(eval_file):
        e = json.loads(line)
        ok = 1 if e["autoeval_label"]["label"] else 0
        judge_models.add(e["autoeval_label"]["model"])
        by_type[ref[e["question_id"]]["question_type"]].append(ok)
        if "_abs" in e["question_id"]:
            abstention.append(ok)
    every = [x for v in by_type.values() for x in v]
    task_avg = [pct(v) for v in by_type.values() if v]
    summary = {
        "system": label,
        "questions": len(every),
        "judge": sorted(judge_models),
        "overall_accuracy": pct(every),
        "task_averaged_accuracy": round(sum(task_avg) / len(task_avg), 1) if task_avg else None,
        "abstention_accuracy": pct(abstention),
        "by_type": {t: {"n": len(v), "accuracy": pct(v)} for t, v in by_type.items()},
        "published_for_comparison": PUBLISHED,
    }
    if usage_file:
        summary["cost"] = cost(usage_file)
    if mock:
        for k in ("overall_accuracy", "task_averaged_accuracy", "abstention_accuracy", "by_type"):
            summary.pop(k)
        summary["mock"] = True
        summary["estimate"] = estimate(usage_file)
        with open(out_file, "w") as f:
            json.dump(summary, f, indent=2)
        e = summary["estimate"]
        print(f"MOCK RUN: pipeline OK for {len(every)} questions; accuracy not meaningful.")
        print(f"reader prompt tokens: {e['reader_prompt_tokens']:,}")
        for model, usd in e["estimated_usd_by_reader"].items():
            print(f"  estimated cost of a real run with {model} reader: ${usd}")
        return
    with open(out_file, "w") as f:
        json.dump(summary, f, indent=2)

    print(f"{label}: {len(every)} questions, judge {', '.join(sorted(judge_models))}")
    print(f"  overall accuracy        {summary['overall_accuracy']:5.1f}%")
    print(f"  task-averaged accuracy  {summary['task_averaged_accuracy']:5.1f}%")
    if abstention:
        print(f"  abstention accuracy     {summary['abstention_accuracy']:5.1f}%  ({len(abstention)})")
    for t, v in by_type.items():
        if v:
            print(f"    {t:27s} {pct(v):5.1f}%  ({len(v)})")
    print("published (LongMemEval_S, GPT-4o judge):")
    for p in PUBLISHED:
        print(f"  {p['system']:50s} {p['reader']:12s} {p['overall']:5.1f}%")
    if usage_file:
        print(f"API cost of this run: ${summary['cost']['total_usd']}")


if __name__ == "__main__":
    main()
