# SPDX-License-Identifier: Elastic-2.0
"""LongMemEval answer accuracy with any OpenAI-compatible API (DeepSeek,
local vLLM, ...), when GPT-4o is not available.

Prompts are built by LongMemEval's own `prepare_prompt` (run_generation.py,
Chain-of-Note reading over the top-k retrieved sessions) and answers are
graded with LongMemEval's own `get_anscheck_prompt` (evaluate_qa.py). Both
functions are imported unmodified; only the model and endpoint change.
Results are written in LongMemEval's formats, so `summarize_qa.py` and
`print_qa_metrics.py`-style aggregation work unchanged.

    python run_qa_compat.py --lme LONGMEMEVAL_DIR --data DATA_JSON \\
        --retrieval-log retrieval_log.jsonl --out OUT_DIR \\
        --base-url https://api.deepseek.com --model deepseek-flash \\
        [--judge-model deepseek-flash] [--topk 10] [--limit N] [--workers 8] \\
        [--effort low] [--retriever-type oracle-session]

--retriever-type oracle-session with --retrieval-log longmemeval_oracle.json
gives the reader only the true evidence sessions: the "perfect memory"
ceiling for the same reader and judge.

--limit N picks a sample stratified by question type (seeded), so a partial
run keeps LongMemEval's mix of question types. Runs resume: answers and
judgements already in OUT_DIR are kept.

The key is read from OPENAI_API_KEY (a placeholder works behind a proxy that
injects it).
"""

import argparse
import concurrent.futures as cf
import importlib.util
import json
import os
import random
import sys
import threading
import time

import tiktoken
from openai import OpenAI


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def stratified(entries, n, seed=0):
    """n entries keeping the question-type mix (largest-remainder rounding)."""
    if n >= len(entries):
        return entries
    by = {}
    for e in entries:
        by.setdefault(e["question_type"], []).append(e)
    quota = {t: n * len(v) / len(entries) for t, v in by.items()}
    take = {t: int(q) for t, q in quota.items()}
    for t in sorted(quota, key=lambda t: quota[t] - take[t], reverse=True)[: n - sum(take.values())]:
        take[t] += 1
    out = []
    for t, v in by.items():
        # A fixed shuffle per type, then a prefix: a larger --limit is a
        # superset of a smaller one, so a run can be extended with --limit.
        v = sorted(v, key=lambda e: e["question_id"])
        random.Random(f"{seed}:{t}").shuffle(v)
        out += v[: take[t]]
    keep = {e["question_id"] for e in out}
    return [e for e in entries if e["question_id"] in keep]


def read_jsonl(path):
    if not os.path.exists(path):
        return {}
    out = {}
    for line in open(path):
        if line.strip():
            r = json.loads(line)
            out[r["question_id"]] = r
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lme", required=True)
    ap.add_argument("--data", required=True)
    ap.add_argument("--retrieval-log", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--judge-model")
    ap.add_argument("--topk", type=int, default=10)
    ap.add_argument("--retriever-type", default="flat-session", choices=["flat-session", "oracle-session"])
    ap.add_argument("--limit", type=int)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--effort", default="low")
    ap.add_argument("--max-context", type=int, default=128000,
                    help="history budget like LongMemEval's model2maxlength (GPT-4o: 128000)")
    ap.add_argument("--reader-max-tokens", type=int, default=2000,
                    help="includes reasoning tokens for reasoning models")
    ap.add_argument("--judge-max-tokens", type=int, default=200)
    args = ap.parse_args()
    judge_model = args.judge_model or args.model
    os.makedirs(args.out, exist_ok=True)

    gen = load(os.path.join(args.lme, "src", "generation", "run_generation.py"), "lme_generation")
    evq = load(os.path.join(args.lme, "src", "evaluation", "evaluate_qa.py"), "lme_evaluate_qa")
    enc = tiktoken.get_encoding("o200k_base")
    client = OpenAI(api_key=os.environ.get("OPENAI_API_KEY") or "proxy-injected",
                    base_url=args.base_url, max_retries=8, timeout=600)

    # Provenance: which model the endpoint says it is serving.
    meta_file = os.path.join(args.out, "run_meta.json")
    meta = json.load(open(meta_file)) if os.path.exists(meta_file) else {}
    try:
        names = {m.id: (m.model_extra or {}).get("name", m.id) for m in client.models.list().data}
    except Exception:  # e.g. a mock server without /models
        names = {}
    meta.update({"base_url": args.base_url, "reader_model_id": args.model, "judge_model_id": judge_model,
                 "reader_model_name": names.get(args.model), "judge_model_name": names.get(judge_model),
                 "effort": args.effort, "retriever_type": args.retriever_type, "topk": args.topk})
    meta.setdefault("served", {})
    print(f"model {args.model} = {names.get(args.model, 'unknown name')}", flush=True)

    with open(args.retrieval_log) as f:
        head = f.read(1)
        f.seek(0)
        entries = json.load(f) if head == "[" else [json.loads(l) for l in f if l.strip()]
    if args.limit:
        entries = stratified(entries, args.limit, args.seed)
    hyp_file = os.path.join(args.out, "hypotheses.jsonl")
    eval_file = os.path.join(args.out, "eval-results.jsonl")
    usage_file = os.path.join(args.out, "usage.json")
    done_h, done_e = read_jsonl(hyp_file), read_jsonl(eval_file)
    usage = json.load(open(usage_file)) if os.path.exists(usage_file) else {}
    lock = threading.Lock()

    def account(role, model, u):
        with lock:
            k = f"{role}:{model}"
            a = usage.setdefault(k, {"requests": 0, "prompt_tokens": 0, "completion_tokens": 0,
                                     "reasoning_tokens": 0, "cache_hit_tokens": 0})
            a["requests"] += 1
            a["prompt_tokens"] += u.prompt_tokens
            a["completion_tokens"] += u.completion_tokens
            d = getattr(u, "completion_tokens_details", None)
            a["reasoning_tokens"] += (getattr(d, "reasoning_tokens", 0) or 0) if d else 0
            a["cache_hit_tokens"] += getattr(u, "prompt_cache_hit_tokens", 0) or 0

    def chat(model, prompt, max_tokens, role):
        r = client.chat.completions.create(
            model=model, messages=[{"role": "user", "content": prompt}], temperature=0,
            max_tokens=max_tokens, n=1, extra_body={"reasoning_effort": args.effort})
        account(role, model, r.usage)
        with lock:
            fp = getattr(r, "system_fingerprint", None) or "none"
            meta["served"].setdefault(f"{role}:{r.model}", {})
            meta["served"][f"{role}:{r.model}"][fp] = meta["served"][f"{role}:{r.model}"].get(fp, 0) + 1
        return (r.choices[0].message.content or "").strip(), r.choices[0].finish_reason

    gen_len = 800  # LongMemEval's Chain-of-Note answer budget
    max_retrieval = args.max_context - gen_len - 1000

    def work(entry):
        qid = entry["question_id"]
        hyp = done_h.get(qid, {}).get("hypothesis")
        if hyp is None:
            prompt = gen.prepare_prompt(entry, args.retriever_type, args.topk, False, "json", True,
                                        tokenizer=enc, tokenizer_backend="openai",
                                        max_retrieval_length=max_retrieval,
                                        merge_key_expansion_into_value="none")
            hyp, finish = chat(args.model, prompt, args.reader_max_tokens, "reader")
            if finish == "length":
                # The budget ran out (for reasoning models, often before any
                # answer text): raise --reader-max-tokens.
                print(f"warning: {qid} hit --reader-max-tokens ({args.reader_max_tokens})", flush=True)
            with lock, open(hyp_file, "a") as f:
                f.write(json.dumps({"question_id": qid, "hypothesis": hyp, "finish_reason": finish}) + "\n")
        if qid not in done_e:
            jp = evq.get_anscheck_prompt(entry["question_type"], entry["question"], entry["answer"],
                                         hyp, abstention="_abs" in qid)
            verdict, _ = chat(judge_model, jp, args.judge_max_tokens, "judge")
            row = {"question_id": qid, "hypothesis": hyp,
                   "autoeval_label": {"model": judge_model, "label": "yes" in verdict.lower()}}
            with lock, open(eval_file, "a") as f:
                f.write(json.dumps(row) + "\n")
        return qid

    todo = [e for e in entries if e["question_id"] not in done_e]
    print(f"{len(entries)} questions, {len(todo)} to run, reader {args.model}, judge {judge_model}, "
          f"{args.retriever_type} top-{args.topk}, effort {args.effort}", flush=True)
    t0, n = time.time(), 0
    errors = []
    with cf.ThreadPoolExecutor(args.workers) as ex:
        futs = {ex.submit(work, e): e["question_id"] for e in todo}
        for fut in cf.as_completed(futs):
            try:
                fut.result()
            except Exception as err:  # keep going; report at the end
                errors.append((futs[fut], repr(err)[:300]))
            n += 1
            if n % 10 == 0 or n == len(todo):
                with lock:
                    json.dump(usage, open(usage_file, "w"), indent=2)
                print(f"{n}/{len(todo)} done ({time.time() - t0:.0f}s), {len(errors)} errors", flush=True)
    json.dump(usage, open(usage_file, "w"), indent=2)
    json.dump(meta, open(meta_file, "w"), indent=2)
    if errors:
        print("errors:", json.dumps(errors[:5], indent=1))
        sys.exit(1)


if __name__ == "__main__":
    main()
