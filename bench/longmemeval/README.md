# LongMemEval retrieval benchmark for Bamboo

This measures how well Bamboo's memory procedures find the evidence for [LongMemEval](https://github.com/xiaowu0162/longmemeval) questions (ICLR 2025, MIT licence). It covers the **retrieval** half of the benchmark: no LLM is involved, and the metrics come from LongMemEval's own `eval_utils.py`.

## Results: `LongMemEval_S` (cleaned), keyword retrieval

Each of the 500 questions comes with its own history of about 48 timestamped chat sessions. Every history is loaded into a fresh in-memory Bamboo engine through ordinary Cypher writes, and the question is asked through a memory procedure. As in LongMemEval's own retrieval script, the corpus is the user turns only, and averages cover the **419** scored questions. The 30 abstention questions and 51 questions whose evidence exists only on the assistant side are excluded.

`Recall_all@k` is the share of questions where every evidence session (or turn) is in the top k. `NDCG@k` also rewards ranking the evidence higher; it is a 0–1 score, shown here on the same 0–100% scale. LongMemEval's tools report both as fractions (0.823 = 82.3%).

### One document per session

| System | Recall_all@5 | NDCG@5 | Recall_all@10 | NDCG@10 | Recall_any@5 |
|---|---|---|---|---|---|
| LongMemEval `flat-bm25` (reference) | 74.2% | 77.1% | 82.3% | 79.4% | 88.8% |
| `rank_bm25` with normalised tokens¹ | 83.1% | 86.7% | 89.7% | – | – |
| **Bamboo `memory.keyword`** | **82.3%** | **85.6%** | **89.3%** | **87.2%** | **94.3%** |
| Bamboo `memory.recall`, no vectors² | 82.3% | 85.6% | 89.3% | 87.2% | 94.3% |

### One document per user turn

| System | Session R_all@5 | Session NDCG@5 | Session R_all@10 | Turn R_all@5 | Turn NDCG@5 | Turn R_all@10 | Turn R_all@50 |
|---|---|---|---|---|---|---|---|
| LongMemEval `flat-bm25` (reference) | 52.7% | 54.0% | 64.4% | 48.9% | 53.1% | 59.2% | 76.8% |
| **Bamboo `memory.keyword`** | **66.6%** | **65.4%** | **76.4%** | **58.2%** | **63.7%** | **71.8%** | **85.7%** |
| Bamboo `memory.recall`, no vectors² | 66.6% | 65.4% | 76.4% | 58.2% | 63.7% | 71.8% | 85.7% |

### By question type (session corpus, Recall_all@5)

| Question type | n | `flat-bm25` | Bamboo `memory.keyword` | Bamboo `memory.recall` + `as_of`³ |
|---|---|---|---|---|
| single-session-user | 64 | 93.8% | 100.0% | 100.0% |
| single-session-assistant | 5 | 80.0% | 100.0% | 100.0% |
| single-session-preference | 30 | 70.0% | 76.7% | 73.3% |
| multi-session | 121 | 56.2% | 68.6% | 69.4% |
| knowledge-update | 72 | 95.8% | 97.2% | 56.9% |
| temporal-reasoning | 127 | 70.1% | 78.7% | 48.0% |

**Speed** (release build, 4 vCPUs, 4 questions in parallel): loading a question's history takes about 60 ms for ~48 sessions and about 80 ms for ~245 turns. A `memory.keyword` query takes about 3 ms on sessions and about 10 ms on turns. All 500 questions run in about 20 seconds.

¹ LongMemEval's reference BM25 splits text on spaces only, so `Car`, `car` and `car?` count as different words. Re-running the same `rank_bm25` with lowercase, punctuation-stripped tokens scores about the same as Bamboo. **So Bamboo's keyword search is on par with a standard BM25; its lead over the reference baseline comes from proper tokenisation**, not from anything unique to Bamboo.

² Without vectors, entity edges or differing confidence, and with recency measured from today (every 2023 session is equally old), `memory.recall` produces exactly the same ranking as `memory.keyword`.

³ The `memory.recall` option `as_of` is set to the question date. See findings 1 and 2.

## Recall vs conversation length

How does retrieval hold up as history grows? `length_sweep.py` rebuilds every question's history at fixed token budgets. Each budget keeps all evidence sessions and fills the rest with the question's other sessions, in a fixed random order, so each budget is a superset of the smaller ones. The histories are sampled from `LongMemEval_M` (cleaned), whose full histories are about 1M tokens (counted with GPT-4o's tokenizer over every user and assistant message). Results are for one document per session, over the 419 scored questions; raw numbers are in `results/retrieval_results.json`.

| History (mean tokens) | Bamboo Recall@5 | BM25 Recall@5 | Bamboo NDCG@5 | BM25 NDCG@5 | Bamboo median query |
|---|---|---|---|---|---|
| 7K | 99.3% | 99.3% | 99.1% | 98.0% | 0.3 ms |
| 15K | 97.6% | 96.4% | 95.7% | 92.2% | 0.4 ms |
| 31K | 87.8% | 84.2% | 90.6% | 85.1% | 0.5 ms |
| 63K | 85.4% | 78.8% | 88.0% | 80.4% | 0.8 ms |
| 127K | 80.9% | 72.8% | 84.5% | 76.2% | 1.9 ms |
| 255K | 78.3% | 69.5% | 82.4% | 71.5% | 5.0 ms |
| 511K | 75.9% | 64.4% | 79.3% | 67.3% | 14 ms |
| **1.0M (full `LongMemEval_M`)** | **70.9%** | **57.8%** | **74.8%** | **61.4%** | **45 ms** |

Bamboo's lead over BM25 grows with history length, from 0 points at 7K tokens to 13.1 points at 1M. On `LongMemEval_S` itself (about 100K tokens of history), the median query takes 1.6 ms (95th percentile 11 ms). Loading a 1M-token history into a fresh engine takes about 0.8 s. Timings are from a release build on 4 vCPUs, with 4 questions in parallel.

The README's images (`docs/assets/bench-*.svg`) are generated by `make_charts.py` from `results/charts_input.json`.

## Answer accuracy: measured with DeepSeek

Bamboo's answer accuracy was measured on **all 500 questions** of `LongMemEval_S`, with **DeepSeek-V4.1-Flash**, DeepSeek's latest Flash model, as both the answering and the grading model (API model `deepseek-flash`, temperature 0, low reasoning effort, an 8,000-token answer budget). The model was confirmed through DeepSeek's `/models` endpoint and the served build fingerprint, which was the same for all 2,000 requests; `run_qa_compat.py` records both in `run_meta.json`. `qa/run_qa_compat.py` reuses LongMemEval's own code for everything else:

- **Prompts:** built by LongMemEval's `prepare_prompt` (Chain-of-Note, top 10 sessions retrieved by Bamboo's `memory.keyword`).
- **Grading:** uses LongMemEval's `get_anscheck_prompt`, the same yes/no prompt per question type as `evaluate_qa.py`.
- **Ceiling:** the same 500 questions were also run with only the true evidence sessions ("perfect memory", from `longmemeval_oracle.json`), with the same model and settings.

| Question type | n | Bamboo, top 10 sessions | Perfect memory |
|---|---|---|---|
| single-session-user | 70 | 98.6% | 97.1% |
| single-session-assistant | 56 | 94.6% | 100.0% |
| single-session-preference | 30 | 60.0% | 53.3% |
| multi-session | 133 | 75.2% | 85.0% |
| knowledge-update | 78 | 88.5% | 93.6% |
| temporal-reasoning | 133 | 85.7% | 97.0% |
| **Overall** | **500** | **84.6%** | **91.0%** |
| Task-averaged | | 83.8% | 87.7% |
| Abstention questions | 30 | 76.7% | 80.0% |

**What it shows:**

- **Bamboo reaches 93% of perfect-memory accuracy** with the same model. It was right on 17 questions where perfect memory was wrong, and wrong on 49 where perfect memory was right.
- **The gap is in multi-session and temporal-reasoning questions.** These need every related session, and keyword search misses sessions that describe the same thing in other words: for "order of my trips", two of three trip sessions can rank outside the top 10. Hybrid (keyword + vector) retrieval targets exactly this.
- **Preference questions** score higher with Bamboo than with perfect memory (60.0% vs 53.3%), and the model finds them hard either way.
- **The margin of error** on 500 questions is about ±3.2 points for Bamboo and ±2.5 for perfect memory.
- **Every answer finished normally.** No answer hit the token budget; an earlier 200-question sample with a 2,000-token budget had 4 blank answers.
- **Cost and time:** 14.5M input tokens for Bamboo and 3.3M for perfect memory, about $3 together, each taking a few minutes with 8 parallel requests.

Per-question grades and Bamboo's answers are in `results/qa_deepseek_flash_500.json`. These numbers use a different answering and grading model from Zep's GPT-4o results below, so they are not directly comparable. A newer, stronger answering model raises accuracy on its own.

## Answer accuracy and other memory systems

Graph-memory products report LongMemEval **answer accuracy**. An LLM answers each question from the memory it retrieved, and GPT-4o judges the answer. The tables above are **retrieval** scores instead (did the evidence come back in the top k?), so they can't be compared with those products directly.

To compare like with like, `qa/run_qa.sh` measures Bamboo's answer accuracy the same way:

- **Retrieval:** Bamboo's `memory.keyword` picks the top 10 sessions for each question.
- **Answers:** LongMemEval's own reader (`run_generation.py`, Chain-of-Note) answers from those sessions with GPT-4o.
- **Grading:** LongMemEval's own judge (`evaluate_qa.py`, GPT-4o) grades every answer.

Both LongMemEval scripts run **unmodified**. This is the setup Zep used for its published result.

| System | Reader | `LongMemEval_S` answer accuracy | Source |
|---|---|---|---|
| **Bamboo `memory.keyword`, top 10 sessions** | DeepSeek-V4.1-Flash (also judge) | **84.6%** on all 500 | this benchmark (`qa/run_qa_compat.py`) |
| Perfect memory (true evidence only) | DeepSeek-V4.1-Flash (also judge) | 91.0% on all 500 | this benchmark |
| Bamboo `memory.keyword`, top 10 sessions | GPT-4o | not run yet: about $38 in OpenAI credits | `qa/run_qa.sh` |
| Zep (built on Graphiti, a temporal knowledge graph) | GPT-4o | 71.2% | [Zep paper, Rasmussen et al. 2025](https://arxiv.org/abs/2501.13956) |
| Zep | GPT-4o-mini | 63.8% | [Zep paper](https://arxiv.org/abs/2501.13956) |
| Full chat history in the prompt (no memory system) | GPT-4o | 60.2% | [Zep paper](https://arxiv.org/abs/2501.13956) |
| Full chat history in the prompt (no memory system) | GPT-4o-mini | 55.4% | [Zep paper](https://arxiv.org/abs/2501.13956) |
| Mem0, 2026 "token-efficient" algorithm | not stated | 94.4% (about 6,800 tokens per question), self-reported | [Mem0 research](https://mem0.ai/research), [announcement](https://mem0.ai/blog/mem0-the-token-efficient-memory-algorithm) |
| Mem0, previous algorithm | not stated | 67.8%, self-reported | [Mem0 announcement](https://mem0.ai/blog/mem0-the-token-efficient-memory-algorithm) |
| Mem0, independent run | not stated | 66.4% | MemOS leaderboard, as cited in [MemReader (arXiv 2604.07877)](https://arxiv.org/pdf/2604.07877) |

The pipeline has been run end to end on all 500 questions against a local stand-in for the OpenAI API (`qa/mock_openai.py`), with no errors and no prompt truncation. That run measured 14.1M reader prompt tokens, which sets the cost estimates above.

**Caveats when reading the comparison:**

- Zep evaluated the original `LongMemEval_S`; this benchmark uses the 2025 cleaned release.
- Retrieval depth and prompt format differ between systems, so a gap of a few points is not meaningful.
- **Mem0's numbers can't be compared directly with Zep's or Bamboo's.** Mem0's 94.4% is self-reported, and the reader and judge models are not stated on Mem0's pages. Independent re-runs of Mem0 land much lower (66.4%), close to Mem0's own figure for its previous algorithm (67.8%). Some of the gap may also come from its retrieval budget: about 6,800 tokens per question, against about 28,000 for Bamboo's top 10 sessions.
- Other vendors (Supermemory and others) publish self-reported accuracies that independent re-runs do not reproduce. Their reader, judge and retrieval depth all differ ([overview](https://agentsystems.blog/agent-memory-benchmark)), so they are not listed.
- **A true head-to-head with Mem0** would run Mem0's open-source library through the same LongMemEval reader and judge as Bamboo. Mem0 calls an LLM to extract memories from every session, so ingesting all 500 histories (about 57M tokens) costs roughly $15 with GPT-4o-mini or about $180 with GPT-4o, on top of the answer and grading cost.

## Findings for Bamboo

1. **Recency weighting overrides relevance in `memory.recall`.** With recency anchored at the question date (`as_of`), knowledge-update Recall_all@5 drops from 97.2% to 56.9%.
   - **Cause:** RRF turns scores into ranks, so `0.65 × rrf_norm` separates the top 20 candidates by only about 0.16. Meanwhile `0.20 × recency` with a 30-day half-life moves a 20-day-old session by about 0.07. Recency therefore reorders the top results.
   - **Why knowledge-update suffers most:** those questions need both the old and the updated session, and recency pushes the old one out.
   - **Tuning helps:** `w_recency = 0.05` with `half_life_days = 365` recovers to 95.8%. This will matter in production, where memories are days old rather than years.
2. **`as_of` controls two things at once.** In `memory.recall` it is both a time-travel filter (hide facts with `valid_from` after `as_of`) and the reference time for recency, and they cannot be set separately.
   - **Effect here:** in `LongMemEval_S`, **60 temporal-reasoning questions have 65 evidence sessions dated after the question's own timestamp**, a quirk of the dataset. The filter correctly hides them, so temporal-reasoning drops to 48.0% whatever the recency weight.
   - **Possible fix:** a separate `recency_at` option would allow recency without filtering.
3. **Keyword retrieval is solid.** `memory.keyword` matches a well-tokenised BM25 and scores 100% on single-session questions. Multi-session (68.6%) and temporal-reasoning (78.7%) are where the remaining misses are, which is where vectors and LLM-extracted entities should help.

## Not yet measured

- **Vector and hybrid retrieval.** These need embeddings, which Bamboo stores and searches but does not compute. `embed_openai.py` is ready and tested with placeholder vectors (`--fake`). The OpenAI account used in development returned `insufficient_quota`. Embedding `LongMemEval_S` costs about **$0.22**: ~112k distinct texts, ~11M tokens with `text-embedding-3-small` at 768 dimensions.
- **Graph expansion and `memory.invalidate`.** Raw transcripts contain no entities or supersession links. Measuring these needs an LLM extraction step first.
- **Answer accuracy with GPT-4o**, which would allow a like-for-like comparison with Zep's published 71.2%. `qa/run_qa.sh` is ready and tested end to end; it needs OpenAI credits. Accuracy with DeepSeek has been measured; see above.

## Reproducing

```bash
git clone https://github.com/xiaowu0162/longmemeval.git /path/to/longmemeval
mkdir -p data out
curl -L -o data/longmemeval_s_cleaned.json \
  https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/longmemeval_s_cleaned.json
python -m venv venv && venv/bin/pip install 'numpy<2' rank_bm25
cargo build --release -p bamboo-bench   # builds target/release/bamboo-bench
```

```bash
cd bench/longmemeval
G=session   # or: turn
venv/bin/python prepare.py data/longmemeval_s_cleaned.json $G out/corpus_$G.jsonl
../../target/release/bamboo-bench --input out/corpus_$G.jsonl --output out/bamboo_keyword_$G.ranks.jsonl --mode keyword --k 1000
venv/bin/python score.py /path/to/longmemeval out/corpus_$G.jsonl out/bamboo_keyword_$G.ranks.jsonl $G out/bamboo_keyword_$G
venv/bin/python baseline_bm25.py /path/to/longmemeval data/longmemeval_s_cleaned.json $G out/baseline_bm25_$G
```

`--k 1000` matters at turn level. LongMemEval's turn→session scoring keeps reading down the ranking until it has k distinct sessions, so @30 and @50 need more than 50 turns.

With embeddings (needs an OpenAI key with credits):

```bash
python embed_openai.py out/emb.bin out/corpus_turn.jsonl out/corpus_session.jsonl --dry-run   # cost estimate
python embed_openai.py out/emb.bin out/corpus_turn.jsonl out/corpus_session.jsonl
../../target/release/bamboo-bench --input out/corpus_$G.jsonl --output out/bamboo_vector_$G.ranks.jsonl --mode vector --embeddings out/emb.bin --k 1000
../../target/release/bamboo-bench --input out/corpus_$G.jsonl --output out/bamboo_hybrid_$G.ranks.jsonl --mode recall --embeddings out/emb.bin --k 1000
```

`memory.recall` options under test can be set with `--hops`, `--as-of-query-time`, `--w-recency` and `--half-life-days`.

Recall vs conversation length (`LongMemEval_M` is 2.7 GB and is streamed):

```bash
curl -L -o data/longmemeval_m_cleaned.json \
  https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/longmemeval_m_cleaned.json
venv/bin/pip install ijson tiktoken
venv/bin/python length_sweep.py data/longmemeval_m_cleaned.json out/sweep_m 8000,16000,32000,64000,128000,256000,512000,full
for b in 8000 16000 32000 64000 128000 256000 512000 full; do
  ../../target/release/bamboo-bench --input out/sweep_m/corpus_$b.jsonl --output out/sweep_m/bamboo_$b.ranks.jsonl --mode keyword --k 1000
  venv/bin/python baseline_bm25_prepared.py out/sweep_m/corpus_$b.jsonl out/sweep_m/bm25_$b.ranks.jsonl
  for s in bamboo bm25; do venv/bin/python score.py /path/to/longmemeval out/sweep_m/corpus_$b.jsonl out/sweep_m/${s}_$b.ranks.jsonl session out/sweep_m/${s}_$b; done
done
```

Answer accuracy (LongMemEval's reader and GPT-4o judge, run on Bamboo's session rankings):

```bash
pip install 'openai==1.35.1' 'httpx<0.28' backoff tiktoken transformers
qa/run_qa.sh /path/to/longmemeval data/longmemeval_s_cleaned.json out/bamboo_keyword_session.ranks.jsonl out/qa_gpt4o gpt-4o 10
qa/run_qa.sh /path/to/longmemeval data/longmemeval_s_cleaned.json out/bamboo_keyword_session.ranks.jsonl out/qa_mock gpt-4o 10 --mock   # free dry run + cost estimate
```

With DeepSeek or any other OpenAI-compatible API:

```bash
venv/bin/python qa/make_retrieval_log.py data/longmemeval_s_cleaned.json out/bamboo_keyword_session.ranks.jsonl session out/retrieval_log.jsonl
OPENAI_API_KEY=... venv/bin/python qa/run_qa_compat.py --lme /path/to/longmemeval \
  --data data/longmemeval_s_cleaned.json --retrieval-log out/retrieval_log.jsonl \
  --out out/qa_deepseek --base-url https://api.deepseek.com --model deepseek-flash --reader-max-tokens 8000 --workers 8
# perfect-memory ceiling on the same questions
OPENAI_API_KEY=... venv/bin/python qa/run_qa_compat.py --lme /path/to/longmemeval \
  --data data/longmemeval_s_cleaned.json --retrieval-log data/longmemeval_oracle.json --retriever-type oracle-session \
  --out out/qa_deepseek_oracle --base-url https://api.deepseek.com --model deepseek-flash --reader-max-tokens 8000 --workers 8
venv/bin/python qa/summarize_qa.py out/qa_deepseek/eval-results.jsonl data/longmemeval_s_cleaned.json "Bamboo + DeepSeek" out/qa_deepseek/summary.json
```

## Files

| File | Purpose |
|---|---|
| `prepare.py` | Builds the per-question corpus exactly as LongMemEval's flat index does. Writes generic JSONL with a SHA-1 per text. |
| `../../crates/bamboo-bench` (`bamboo-bench`) | Loads each question into a fresh engine with Cypher `CREATE`, ranks with `memory.keyword`, `memory.vector` or `memory.recall`, and writes the rankings. |
| `score.py` | Scores the rankings with LongMemEval's `eval_utils.py`. Re-scoring the reference baseline's own rankings reproduces its metrics exactly (252 of 252 values). |
| `baseline_bm25.py` | LongMemEval's `flat-bm25`, reproduced without its torch and multi-GPU harness. |
| `embed_openai.py` | Embedding cache builder (de-duplicates texts, resumable, standard library only). |
| `lme_common.py` | Shared corpus construction and scoring helpers. |
| `length_sweep.py` | Rebuilds each history at nested token budgets, always keeping the evidence sessions. |
| `baseline_bm25_prepared.py` | LongMemEval's `flat-bm25` over any prepared corpus, written as rankings for `score.py`. |
| `make_charts.py`, `results/` | The README's metric cards and length chart, generated from the measured results. |
| `qa/run_qa.sh` | Answer accuracy: retrieval log, then LongMemEval's reader and GPT-4o judge, then a summary. `--mock` runs it for free and estimates the cost. |
| `qa/make_retrieval_log.py` | Converts Bamboo rankings into LongMemEval's retrieval-log format. |
| `qa/summarize_qa.py` | Overall, task-averaged and per-type accuracy (as `print_qa_metrics.py` computes them), shown next to published results. |
| `qa/mock_openai.py` | Local stand-in for the OpenAI API, used to test the pipeline and count tokens. |
| `qa/run_qa_compat.py` | Answer accuracy with any OpenAI-compatible API (DeepSeek, vLLM), using LongMemEval's own prompt and grading functions. Also runs the perfect-memory ceiling, a balanced sample, and resumes interrupted runs. |
