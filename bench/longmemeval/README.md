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

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../docs/assets/bench-recall-dark.svg">
  <img alt="Line chart of Recall@k on LongMemEval-S, Bamboo vs BM25: top 1 21.7% vs 17.9%, top 3 76.4% vs 65.4%, top 5 82.3% vs 74.2%, top 10 89.3% vs 82.3%, top 30 97.4% vs 95.7%, top 50 100% vs 100%." src="../../docs/assets/bench-recall-light.svg">
</picture>

### Stemming and tuned BM25

`memory.keyword` now stems English words (Snowball) and uses BM25 `k1 = 0.6` instead of 1.2. The tables above were measured before this change. To keep the comparison honest, `k1` and `b` were chosen on the tuning questions only (positions 0, 5, 10, …: 100 questions, 83 scored), and the gain is reported on the other 400 (336 scored), which played no part in the choice.

| Held-out questions (336 scored) | Recall_any@1 | Recall_all@3 | Recall_all@5 | Recall_all@10 | NDCG@10 |
|---|---|---|---|---|---|
| Before (no stemming, `k1 = 1.2`) | 81.5% | 76.2% | 81.5% | 89.6% | 87.2% |
| Stemming alone (`k1 = 1.2`) | 85.1% | 78.9% | 85.1% | 92.0% | 89.2% |
| **Stemming, `k1 = 0.6`** | **84.5%** | **78.0%** | **85.1%** | **92.3%** | **89.3%** |

Over all 419 scored questions, Recall_all@5 goes from 82.3% to 86.2% and Recall_all@10 from 89.3% to 92.4%. The median query is unchanged on this machine: 1.11–1.20 ms before and 1.17–1.26 ms after (two runs each). The gain comes from stemming: on the held-out questions, stemming with the old `k1 = 1.2` scores the same Recall_all@5 and slightly higher at the top 1 and 3, so the lower `k1` that won on the tuning questions adds nothing measurable there (±0.9 points, within a few questions either way). On the tuning questions, Recall_all@5 stays within two questions (2.4 points) of its best across `k1` 0.4–1.8 and every `b` in the grid, so `k1` was chosen on Recall_all@3 and NDCG. `b` stays at its previous 0.75: at `k1 = 0.6`, `b` from 0.6 to 0.9 ties on Recall_all@3/5/10 and differs by at most 0.0002 in NDCG@10 (one question's rank), so the grid gave no reason to move it. Numbers and the full grid are in `results/p2b-b1-keyword.json`.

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

## With embeddings: plain vector search vs Bamboo

The same 419 questions and session corpus, now with vectors. Every system uses the same embeddings: `BAAI/bge-base-en-v1.5` (768 dimensions), computed locally on CPU with `embed_local.py` (ONNX via fastembed; no API key). Inputs are cut at the model's 512-token limit.

- **Plain vector search** (`baseline_dense.py`): exact float32 cosine similarity against every session, top k by score. Nothing else.
- **Bamboo `memory.vector`**: Bamboo's own vector search, which stores vectors as int8.
- **Bamboo `memory.recall`**: hybrid. Reciprocal-rank fusion of BM25 and vectors, with the recency and confidence weights of the time (equal-weight fusion; for the current weights see [Combining keywords and vectors](#combining-keywords-and-vectors)).

| System | Recall_all@1 | @3 | @5 | @10 | @30 | NDCG@5 | NDCG@10 | Recall_any@5 |
|---|---|---|---|---|---|---|---|---|
| LongMemEval `flat-bm25` | 17.9% | 65.4% | 74.2% | 82.3% | 95.7% | 77.1% | 79.4% | 88.8% |
| Bamboo `memory.keyword` | 21.7% | 76.4% | 82.3% | 89.3% | 97.4% | 85.6% | 87.2% | 94.3% |
| Plain vector search | 23.2% | 80.7% | 90.5% | 95.5% | 99.3% | 90.2% | 91.2% | 96.9% |
| **Bamboo `memory.vector`** | 23.2% | 80.7% | **90.9%** | **95.9%** | 99.3% | 90.3% | 91.2% | **97.1%** |
| **Bamboo `memory.recall` (hybrid)** | **23.9%** | **81.9%** | 88.5% | 94.5% | **99.8%** | **90.4%** | **91.8%** | 95.5% |

Recall_all@5 by question type:

| Question type | n | `flat-bm25` | Bamboo keyword | Plain vector | Bamboo vector | Bamboo hybrid |
|---|---|---|---|---|---|---|
| single-session-user | 64 | 93.8% | 100.0% | 96.9% | 96.9% | 98.4% |
| single-session-assistant | 5 | 80.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| single-session-preference | 30 | 70.0% | 76.7% | 93.3% | 93.3% | 80.0% |
| multi-session | 121 | 56.2% | 68.6% | 88.4% | 89.3% | 82.6% |
| knowledge-update | 72 | 95.8% | 97.2% | 97.2% | 97.2% | 98.6% |
| temporal-reasoning | 127 | 70.1% | 78.7% | 84.2% | 85.0% | 85.0% |

What this shows:

- **Bamboo's vector search is as good as exact vector search.** int8 storage loses nothing measurable (90.9% vs 90.5% at top 5; the small differences are ties broken differently).
- **The hybrid ranks best at the very top** (top 1, top 3, NDCG) **but trails pure vectors at top 5 and top 10.** Fusing in BM25 lifts sessions that share words with the question; that helps knowledge-update and single-session-user, and costs preference (80.0% vs 93.3%) and multi-session (82.6% vs 88.4%) questions, whose evidence is phrased differently from the question. See finding 4.
- **Vectors beat keywords here.** On `LongMemEval_S`, a mid-size embedding model finds the evidence for 8 more questions in 100 than BM25 at top 5.

Median query time per question (~48 sessions, in memory): Bamboo `memory.vector` 0.9 ms, `memory.keyword` 1.6 ms, `memory.recall` 4.3 ms. The plain baseline's 0.1 ms is a NumPy dot product over preloaded vectors, not a database query, so it is not comparable. Embedding the 18,863 distinct texts took 54 minutes on 4 vCPUs. Numbers are in `results/vector_results.json`.

### Local semantic search with Ollama (`nomic-embed-text`)

The same test with a model that runs fully offline: `nomic-embed-text` (768 dimensions) served by [Ollama](https://ollama.com) 0.40.19 on CPU. `embed_endpoint.py` calls Ollama's OpenAI-compatible `POST /v1/embeddings` exactly as Bamboo's server-side embedder does when `BAMBOO_EMBEDDING_URL=ollama`: plain text, without the `search_query:` / `search_document:` prefixes the model was trained with, and long sessions truncated by Ollama to the model's context. So this measures Bamboo with Ollama as it works today.

| System | Recall_all@1 | @3 | @5 | @10 | @30 | NDCG@5 | NDCG@10 | Recall_any@5 |
|---|---|---|---|---|---|---|---|---|
| LongMemEval `flat-bm25` | 17.9% | 65.4% | 74.2% | 82.3% | 95.7% | 77.1% | 79.4% | 88.8% |
| Bamboo `memory.keyword` | 21.7% | 76.4% | 82.3% | 89.3% | 97.4% | 85.6% | 87.2% | 94.3% |
| Plain vector search | 21.5% | 68.7% | 78.8% | 88.3% | 97.4% | 81.5% | 83.5% | 93.1% |
| Bamboo `memory.vector` | 21.5% | 68.7% | 79.0% | 88.3% | 97.1% | 81.5% | 83.5% | 93.1% |
| **Bamboo `memory.recall` (hybrid)** | **23.2%** | **77.8%** | **85.9%** | **93.6%** | **99.3%** | **87.8%** | **89.6%** | **94.8%** |

Recall_all@5 by question type:

| Question type | n | `flat-bm25` | Bamboo keyword | Plain vector | Bamboo vector | Bamboo hybrid |
|---|---|---|---|---|---|---|
| single-session-user | 64 | 93.8% | 100.0% | 87.5% | 87.5% | 96.9% |
| single-session-assistant | 5 | 80.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| single-session-preference | 30 | 70.0% | 76.7% | 90.0% | 90.0% | 83.3% |
| multi-session | 121 | 56.2% | 68.6% | 69.4% | 69.4% | 78.5% |
| knowledge-update | 72 | 95.8% | 97.2% | 91.7% | 93.1% | 95.8% |
| temporal-reasoning | 127 | 70.1% | 78.7% | 72.4% | 72.4% | 81.9% |

What this shows:

- **With nomic, the hybrid is clearly the best Bamboo mode.** It finds all the evidence in the top 10 for **93.6%** of questions (top 5: 85.9%), ahead of keywords alone (89.3% / 82.3%) and nomic vectors alone (88.3% / 79.0%). Unlike with `bge-base`, fusing BM25 with the vectors helps at every cut-off, most on multi-session (78.5% vs 69.4%) and temporal-reasoning (81.9% vs 72.4%) questions.
- **nomic alone is weaker than `bge-base` here** (79.0% vs 90.9% at top 5), and below keywords. The missing task prefixes are a likely cause; adding them to Bamboo's embedder is not yet measured.
- **Query time is unchanged:** median 0.9 ms for `memory.vector` and 4.0 ms for `memory.recall` per question. Embedding the 18,863 distinct texts took 93 minutes on 4 vCPUs (about 3 to 8 sessions a second, slower for longer sessions).

Numbers are in `results/nomic_results.json`.

Recall_all at every cut-off on the 336 held-out questions. All rows but the last were measured before the stemming and `k1` change above; the last is the weighted fusion defaults (see [Combining keywords and vectors](#combining-keywords-and-vectors)), which the README chart (3, 6, 9, 12 and 15) and the top-10 card use. The nomic row is on these questions only, so it differs from the 419-question numbers above:

| Sessions returned | 3 | 6 | 9 | 10 | 12 | 15 | 20 | 25 | 30 |
|---|---|---|---|---|---|---|---|---|---|
| LongMemEval `flat-bm25` | 66.1% | 78.0% | 81.5% | 83.3% | 85.1% | 85.7% | 90.8% | 93.2% | 96.1% |
| Bamboo `memory.keyword` | 76.2% | 83.6% | 87.8% | 89.6% | 91.4% | 92.0% | 93.2% | 95.2% | 97.6% |
| Bamboo `memory.recall` (hybrid, nomic) | 78.9% | 89.0% | 93.2% | 94.6% | 95.8% | 97.0% | 98.5% | 98.8% | 99.4% |
| Bamboo `memory.recall` (hybrid, EmbeddingGemma, previous weights) | 82.1% | 92.9% | 95.5% | 96.1% | 97.3% | 98.8% | 100.0% | 100.0% | 100.0% |
| **Bamboo `memory.recall` (hybrid, EmbeddingGemma, weighted fusion, the default)** | **83.0%** | **95.2%** | **97.9%** | **97.9%** | **98.2%** | **99.4%** | **99.7%** | **100.0%** | **100.0%** |

The README chart plots the EmbeddingGemma hybrid with the weighted fusion defaults. It leads `flat-bm25` by 13.1 to 17.3 points at every cut-off from 2 to 15 sessions and finds every question's evidence from 22 sessions on; the gap then narrows as BM25 approaches 100% (at 50 sessions every session is returned). Its rankings are the `recall_after` rankings behind `results/p2b-b2-fusion.json` (`--as-of-after-history`; held-out top-5 and top-10 values 92.3% and 97.9%). The previous-weights row is the `run recall` rankings behind `results/p2a-embeddinggemma.json` (90.5% and 96.1%), run without `as_of`. Both use EmbeddingGemma as its ONNX build through fastembed (`embed_local.py`); Ollama's build may differ slightly. `results/recall_by_k.json` has every cut-off from 1 to 30, computed by `recall_by_k.py --split heldout` from the same rankings, and `make_charts.py` reads the chart and the card from it.

## Choosing the default local embedding model

Four models that run on a laptop CPU, each with the task prefixes Bamboo adds (`known_prefixes`), documents cut to Bamboo's 2,048-byte piece size, on the session corpus. Each ran as its Hugging Face ONNX build on 4 vCPUs (fastembed 0.9.1; EmbeddingGemma 2's 270M text model through ONNX Runtime, without its vision and audio encoders). Ollama's builds of the same models may differ slightly.

Every fifth question in dataset order (83 scored) was used to choose; the other four in five (336 scored) were held out and give the table below. Recall_all@k: the share of questions whose evidence sessions are all in the top k. "Hybrid" is `memory.recall` with the current defaults (weighted fusion), and "Previous weights" is the same procedure with the weights before it (equal-weight fusion, with recency and confidence in the score: `--w-vector 1 --w-recency 0.2 --w-confidence 0.15 --w-time 0.3 --w-latest 0.05`). Both were run for every model on main at `4913ea7` with `--as-of-after-history`, so only the weights differ; for EmbeddingGemma 1 the previous-weights rankings are identical to the `recall_before` run in `results/p2b-b2-fusion.json`.

| Model | Vector top 5 | Vector top 10 | Hybrid top 5 | Hybrid top 10 | Previous weights top 5 / top 10 | ms per question | Download | Peak memory |
|---|---|---|---|---|---|---|---|---|
| **EmbeddingGemma 1** (`embeddinggemma`, 300M) | **96.1%** | **99.4%** | **92.3%** | **97.9%** | 83.3% / 92.6% | 84.8 | 1,256 MB | 3.0 GB |
| EmbeddingGemma 2 (text, 270M) | 89.9% | 96.7% | 90.2% | 96.4% | 84.5% / 92.0% | 43.2 | 1,117 MB | 6.6 GB |
| `bge-base-en-v1.5` | 91.4% | 96.1% | 91.4% | 96.1% | 82.4% / 92.9% | 25.2 | 219 MB | 2.6 GB |
| `nomic-embed-text-v1.5` | 83.3% | 90.8% | 84.8% | 93.5% | 80.7% / 90.5% | 25.7 | 548 MB | 4.5 GB |

Keywords alone (`memory.keyword`, with stemming) on the same held-out questions: 85.1% at top 5, 92.3% at top 10 (the first runs, before stemming and without `as_of`: 81.5% and 89.6%). "ms per question" is the median time to embed one question on its own; peak memory is the embedding process while it embedded the corpus. Both come from the first, uninterrupted embedding runs (`results/p2a-*.json`); the re-run embedded bge-base again, resumed nomic and EmbeddingGemma 2 after interruptions, and reused EmbeddingGemma 1's vectors from an uninterrupted run of the same `embed_local.py` on 2026-12-05, whose stats are the ones in `p2c-embeddinggemma.json`; each `p2c` file records where its vectors came from (`vectors`). Vector search scores are identical to the first runs for every model.

- **EmbeddingGemma 1 stays the default for `BAMBOO_EMBEDDING_URL=ollama`.** On the tuning questions it leads vector search at top 5 and top 10 (92.8% / 98.8%, next best 89.2% / 95.2%) and the hybrid (95.2% / 98.8%, next best 92.8% / 97.6%). It costs about 85 ms per question on CPU.
- **The current weights raise the hybrid for every model**, by 4 to 9 points at top 5 (EmbeddingGemma 1 83.3% to 92.3%, bge-base 82.4% to 91.4%, EmbeddingGemma 2 84.5% to 90.2%, nomic 80.7% to 84.8%). nomic's hybrid stays about level with keywords alone (84.8% against 85.1%).
- **The first runs are not a like-for-like baseline.** They used the previous weights without `as_of` (EmbeddingGemma 1 90.5% / 96.1%, nomic 87.8% / 93.5%, in `results/p2a-*.json`); with `--as-of-after-history` the same weights score lower, so comparing them with the current hybrid mixes two changes.
- **Vectors alone still lead the hybrid at top 5 for EmbeddingGemma 1** (96.1% against 92.3%); see [Combining keywords and vectors](#combining-keywords-and-vectors).
- **Prefixes help nomic but do not close the gap:** 83.3% at top 5 with them, against 79.0% without in the earlier Ollama run.

Numbers are in `results/p2c-*.json` (one file per model with `vector`, `recall` and `recall_previous_weights` runs, plus `p2c-keyword.json`; the first runs are in `results/p2a-*.json`), each split into `tuning` and `heldout` and scored with LongMemEval's `eval_utils.py`.

## Recall vs conversation length

How does retrieval hold up as history grows? `length_sweep.py` rebuilds every question's history at fixed token budgets. Each budget keeps all evidence sessions and fills the rest with the question's other sessions, in a fixed random order, so each budget is a superset of the smaller ones. The histories are sampled from `LongMemEval_M` (cleaned), whose full histories are about 1M tokens (counted with GPT-4o's tokenizer over every user and assistant message). Results are for one document per session, over the 419 scored questions; raw numbers are in `results/retrieval_results.json`.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../docs/assets/bench-length-dark.svg">
  <img alt="Line chart of Recall@5 against conversation length on LongMemEval-M, Bamboo vs BM25. Bamboo: 99.3% at 7K tokens, 87.8% at 31K, 80.9% at 127K, 75.9% at 511K and 70.9% at 1M. BM25: 99.3%, 84.2%, 72.8%, 64.4% and 57.8%." src="../../docs/assets/bench-length-light.svg">
</picture>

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

## Time phrases in recall

`memory.recall` reads time phrases in the question ("two weeks ago", "last Saturday", "in March", "before the migration", "latest") as a window relative to `as_of`, and ranks facts from that window higher (see [Time phrases in recall](../../docs/REFERENCE.md#time-phrases-in-recall)). Measured with `--mode recall --as-of-query-time`, so `as_of` is each question's date. The weights (`w_time` 0.3, `w_latest` 0.05; since re-tuned with weighted fusion to 0.2 and 0, see [Combining keywords and vectors](#combining-keywords-and-vectors)) were chosen on the tuning questions only (positions 0, 5, 10, …); the tables are the other 400, which played no part in the choice.

| Held-out temporal-reasoning questions (102 scored) | Recall_any@1 | Recall_any@5 | Recall_all@5 | Recall_all@10 | NDCG@10 |
|---|---|---|---|---|---|
| Keyword, before | 64.7% | 75.5% | 47.1% | 59.8% | 62.1% |
| **Keyword, with time phrases** | **66.7%** | **77.5%** | **48.0%** | **61.8%** | **64.2%** |
| Hybrid (bge-base), before | 67.6% | 79.4% | 55.9% | 64.7% | 67.0% |
| **Hybrid (bge-base), with time phrases** | **70.6%** | **82.4%** | **58.8%** | **66.7%** | **69.0%** |

376 of the 500 questions contain no time phrase, and for every one of them the rankings and scores are identical to before, in both runs. The other 124 include questions of every type, and two types lose: over all 336 scored held-out questions, Recall_all@5 goes from 74.1% to 72.6% (hybrid) and from 65.8% to 64.3% (keyword).

* **knowledge-update** (hybrid 69.0% → 62.1% Recall_all@5): these count as found only when both the old and the new session are retrieved, so ranking the newest fact higher ("what is my *current* …") pushes the older session down and lowers the score, although the newest fact is the one that answers the question.
* **multi-session** (hybrid 78.1% → 75.0%): "how many … in December" is often answered by sessions recorded after December, which the window ranks lower. Of the 80 evidence sessions behind the 29 multi-session questions with a window, 18 fall outside the window their question names (`multi_session_evidence_outside_window` in the results file).

The median query time is unchanged within noise (keyword 3.3–3.6 ms before, 2.9–3.8 ms after; hybrid 4.6–4.8 ms before, 4.7–5.1 ms after; two runs each). Numbers, the per-type breakdown and the weight grid are in `results/p2b-b3-time.json`.

## Combining keywords and vectors

`memory.recall` fuses the keyword (BM25) and vector lists with weighted reciprocal rank fusion: a session at rank `r` of a list gains `w / (60 + r)`, with the vector list weighted 3 and the keyword list 1, and sessions with equal scores share a rank. Recency and confidence no longer add to the score; they only break ties. Before, both lists had the same weight and the final score added `0.20 × recency + 0.15 × confidence`, which reordered the top results (finding 1).

Measured on the session corpus with EmbeddingGemma vectors (`google/embeddinggemma-300m`, the default local model), `--mode recall --k 1000 --as-of-after-history` (`as_of` is the later of the question's date and its newest session, so the time-travel filter hides nothing; finding 2. It is also the reference for time phrases, so for a question asked before its newest session, "two weeks ago" counts back from that session). The weights were chosen on the tuning questions only (positions 0, 5, 10, …): the highest Recall_all@5, then Recall_all@10, then NDCG@10. The held-out questions chose nothing.

| System (held-out, 336 scored) | Recall_all@1 | @3 | @5 | @10 | NDCG@10 | Recall_all@5 on tuning (83) |
|---|---|---|---|---|---|---|
| Bamboo `memory.keyword` | 22.3% | 78.0% | 85.1% | 92.3% | 89.3% | 90.4% |
| Bamboo `memory.vector` | 25.3% | 87.2% | 96.1% | 99.4% | 96.0% | 92.8% |
| `memory.recall`, previous weights | 23.8% | 72.3% | 83.3% | 92.6% | 89.4% | 86.8% |
| **`memory.recall`, new weights** | 28.0% | 83.0% | 92.3% | 97.9% | 94.9% | 95.2% |
| `memory.recall`, new weights, no embeddings | 22.6% | 75.9% | 83.9% | 90.8% | 88.8% | 91.6% |

Recall_all@5 by question type:

| Question type (held-out) | n | Keyword | Vector | Recall, previous | Recall, new |
|---|---|---|---|---|---|
| single-session-user | 51 | 100.0% | 100.0% | 98.0% | 98.0% |
| single-session-assistant | 5 | 100.0% | 100.0% | 100.0% | 100.0% |
| single-session-preference | 24 | 70.8% | 95.8% | 87.5% | 95.8% |
| multi-session | 96 | 74.0% | 95.8% | 79.2% | 87.5% |
| knowledge-update | 58 | 98.3% | 100.0% | 60.3% | 91.4% |
| temporal-reasoning | 102 | 83.3% | 92.2% | 91.2% | 93.1% |

What this shows:

- **The new weights fix the old ranking.** Over held-out questions, `memory.recall` goes from 83.3% to 92.3% Recall_all@5 and from 92.6% to 97.9% at top 10. Knowledge-update recovers from 60.3% to 91.4%.
- **Vectors alone still find more at top 5 on held-out questions** (96.1%), so the goal that the hybrid at least matches the better single method is **not met** at top 5: no point in the grid reaches it (best 95.2%). The hybrid leads on the tuning questions (95.2% against 92.8%), and with `w_time` at 0.1 or 0 it edges past vectors at top 10 (99.7% against 99.4%). The two splits disagree by a few questions; with 83 tuning questions one question is 1.2 points.
- **Where the hybrid loses:** multi-session (87.5% against 95.8%), where BM25 brings in sessions that share words with the question but not the evidence, and knowledge-update (91.4% against 100%), where a time phrase such as "currently" or "since I started" ranks the newer session above the older one that the question also needs.
- **Without embeddings**, the new weights cost a little against `memory.keyword` on held-out questions (83.9% against 85.1%), from the time phrases, and gain on the tuning questions (91.6% against 90.4%).

The weight grid (every point run through the engine; bold is the chosen one):

| `w_vector` | `w_time` | `w_latest` | Tuning @5 | Tuning @10 | Tuning NDCG@10 | Held-out @5 | Held-out @10 |
|---|---|---|---|---|---|---|---|
| 1 | 0.3 | 0.05 | 92.8% | 96.4% | 94.2% | 89.9% | 95.5% |
| 1.5 | 0.3 | 0.05 | 92.8% | 98.8% | 95.1% | 89.6% | 96.4% |
| 2 | 0 | 0 | 92.8% | 100.0% | 94.8% | 94.6% | 99.7% |
| 2 | 0 | 0.05 | 92.8% | 100.0% | 94.3% | 94.3% | 99.7% |
| 2 | 0.1 | 0 | 94.0% | 100.0% | 96.2% | 94.3% | 99.7% |
| 2 | 0.1 | 0.05 | 94.0% | 100.0% | 95.7% | 94.0% | 99.7% |
| 2 | 0.2 | 0 | 94.0% | 98.8% | 95.8% | 92.0% | 97.9% |
| 2 | 0.2 | 0.05 | 94.0% | 98.8% | 95.3% | 91.7% | 98.2% |
| 3 | 0 | 0 | 92.8% | 100.0% | 93.8% | 94.9% | 99.7% |
| 3 | 0 | 0.05 | 92.8% | 100.0% | 93.6% | 94.6% | 99.7% |
| 3 | 0.1 | 0 | 94.0% | 100.0% | 95.2% | 94.9% | 99.7% |
| 3 | 0.1 | 0.05 | 94.0% | 100.0% | 95.0% | 94.6% | 99.7% |
| **3** | 0.2 | 0 | 95.2% | 98.8% | 94.8% | 92.3% | 97.9% |
| 3 | 0.2 | 0.05 | 95.2% | 98.8% | 94.6% | 92.0% | 98.2% |
| 4 | 0 | 0 | 92.8% | 100.0% | 93.6% | 95.2% | 99.7% |
| 4 | 0 | 0.05 | 92.8% | 100.0% | 93.4% | 94.9% | 99.7% |
| 4 | 0.1 | 0 | 92.8% | 100.0% | 95.0% | 95.2% | 99.7% |
| 4 | 0.1 | 0.05 | 92.8% | 100.0% | 94.7% | 94.9% | 99.7% |
| 4 | 0.2 | 0 | 94.0% | 98.8% | 94.6% | 92.6% | 97.9% |
| 4 | 0.2 | 0.05 | 94.0% | 98.8% | 94.3% | 92.3% | 98.2% |
| 8 | 0.3 | 0.05 | 94.0% | 97.6% | 93.7% | 92.6% | 97.3% |

`w_time` and `w_latest` were re-tuned together with the vector weight: `w_time` goes from 0.3 to 0.2 and `w_latest` from 0.05 to 0 (off; pass it to rank the newest fact first). Numbers, per-type tables for every system, the grid and an offline replay of the fusion (`fusion_grid.py`) are in `results/p2b-b2-fusion.json`.

## Graph expansion across sessions

`memory.recall` expands its top results through the graph. When a hop from one of the top `entity_seeds` results reaches an `:Entity` (a person, place or product) linked to at most `entity_fanout` facts the caller can see, it goes on to those facts in the same hop, so a session that mentions "Lakeside Mall" can bring in another session about Lakeside Mall that shares no words with the question. Such a fact gains `entity_decay` times the best seed that reaches it.

**This measurement uses extraction.** LongMemEval's transcripts carry no entities, so the harness adds them with its own rule-based step (`bamboo-bench --entities`, `crates/bamboo-bench/src/entities.rs`): a name is a run of up to four capitalised words within a sentence or line, and only names found in at least two sessions of a question are kept. It uses no model and is not part of Bamboo; in use, entities come from whatever writes the memories. Over the 419 scored questions it keeps a median of 11 names and 51 mentions per question, links 67% of sessions (median) and 79.2% of evidence sessions, and links two or more evidence sessions in 90 of the 121 multi-session questions.

Same setup as above (session corpus, EmbeddingGemma vectors, `--mode recall --k 1000 --as-of-after-history`, the fusion defaults). The settings were chosen on the tuning questions only, by the same rule.

| System (held-out, 336 scored) | Recall_all@1 | @3 | @5 | @10 | NDCG@10 | Tuning @5 | Tuning NDCG@10 |
|---|---|---|---|---|---|---|---|
| `memory.recall`, no entities | 28.0% | 83.0% | 92.3% | 97.9% | 94.9% | 95.2% | 94.8% |
| `memory.recall`, with extracted entities | 28.0% | 83.0% | 92.3% | 97.9% | 94.9% | 95.2% | 94.8% |

What this shows:

- **No gain on this data.** With the chosen settings, crossing entities changes no score on either the tuning or the held-out questions, in any question type (multi-session stays at 87.5% Recall_all@5). It reorders the top 5 of 15 questions without changing whether their evidence is there. The goal of a multi-session gain on held-out questions is **not met**.
- **Wider crossing costs.** Crossing busier entities (`entity_fanout` 16) or a larger gain (0.1) scores lower at Recall_all@5 on both splits.
- **Without entities nothing changes.** On the raw transcripts, and with entities written but `entity_fanout: 0`, every question ranks exactly as with the fusion defaults (also covered by tests).
- **Earlier numbers are superseded.** A first run showed one held-out multi-session question gained. It was made before three fixes: an entity's fanout now counts only the facts the caller can see, a fact reached directly gains nothing more through an entity, and the extraction now ends a sentence at a line break. With them, that gain is gone.

The settings grid (bold is the chosen one, now the defaults; it ties crossing off on every metric):

| `entity_seeds` | `entity_fanout` | `entity_decay` | Tuning @5 | Tuning @10 | Tuning NDCG@10 | Held-out @5 | Held-out @10 |
|---|---|---|---|---|---|---|---|
| **2** | **4** | **0.05** | 95.2% | 98.8% | 94.8% | 92.3% | 97.9% |
| 2 | 4 | 0.1 | 95.2% | 98.8% | 94.7% | 92.0% | 97.6% |
| 2 | 8 | 0.05 | 94.0% | 98.8% | 94.8% | 92.3% | 97.9% |
| 2 | 8 | 0.1 | 94.0% | 98.8% | 94.8% | 91.7% | 97.6% |
| 2 | 16 | 0.05 | 94.0% | 98.8% | 94.8% | 92.0% | 97.6% |
| 2 | 16 | 0.1 | 92.8% | 98.8% | 94.7% | 90.2% | 97.3% |
| 3 | 4 | 0.05 | 95.2% | 98.8% | 94.8% | 92.3% | 97.9% |
| 3 | 4 | 0.1 | 95.2% | 98.8% | 94.7% | 92.3% | 97.9% |
| 3 | 8 | 0.05 | 94.0% | 98.8% | 94.8% | 92.3% | 97.9% |
| 3 | 8 | 0.1 | 94.0% | 98.8% | 94.8% | 92.0% | 97.9% |
| 3 | 16 | 0.05 | 94.0% | 98.8% | 94.8% | 92.0% | 97.6% |
| 3 | 16 | 0.1 | 91.6% | 97.6% | 94.5% | 90.5% | 97.3% |

Numbers, per-type tables, the extraction statistics and the grid are in `results/p2b-b4-expansion.json`.

## Answer accuracy: measured with DeepSeek

Bamboo's answer accuracy was measured on **all 500 questions** of `LongMemEval_S`, with **DeepSeek-V4.1-Flash** as both the answering and the grading model (API model `deepseek-flash`, temperature 0, low reasoning effort, an 8,000-token answer budget). The model was confirmed through DeepSeek's `/models` endpoint and the served build fingerprint, which was the same for every request; `run_qa_compat.py` records both in `run_meta.json`. `qa/run_qa_compat.py` reuses LongMemEval's own code for everything else:

- **Prompts:** built by LongMemEval's `prepare_prompt` (Chain-of-Note, the top 10 sessions retrieved by Bamboo).
- **Retrieval:** Bamboo's default `memory.recall` with EmbeddingGemma vectors, as in [Combining keywords and vectors](#combining-keywords-and-vectors) (`bamboo-bench --mode recall --k 1000 --as-of-after-history`, built from main at `4913ea7`).
- **Grading:** uses LongMemEval's `get_anscheck_prompt`, the same yes/no prompt per question type as `evaluate_qa.py`.
- **Ceiling:** the same 500 questions were also run with only the true evidence sessions ("perfect memory", from `longmemeval_oracle.json`), with the same model and settings, on the same days.

| Question type | n | Bamboo, top 10 sessions | Perfect memory |
|---|---|---|---|
| single-session-user | 70 | 95.7% | 97.1% |
| single-session-assistant | 56 | 98.2% | 100.0% |
| single-session-preference | 30 | 70.0% | 70.0% |
| multi-session | 133 | 86.5% | 88.0% |
| knowledge-update | 78 | 89.7% | 94.9% |
| temporal-reasoning | 133 | 95.5% | 98.5% |
| **Overall** | **500** | **91.0%** | **93.4%** |
| Task-averaged | | 89.3% | 91.4% |
| Abstention questions | 30 | 76.7% | 83.3% |

**What it shows:**

- **Bamboo is 2.4 points below perfect memory** (91.0% vs 93.4%) with the same model. It was right on 9 questions where perfect memory was wrong, and wrong on 21 where perfect memory was right.
- **Net gap by question type** (questions only perfect memory answered, minus those only Bamboo answered): knowledge-update 4 (5 − 1), temporal-reasoning 4 (4 − 0), multi-session 2 (5 − 3), single-session 2 (3 − 1), preference 0 (4 − 4).
- **The 500 questions include the 100 tuning questions** on which the fusion weights and the default model were chosen. On the 400 held-out questions alone, Bamboo scores 91.2% against 94.2% for perfect memory (3.0 points below); on the tuning questions both score 90.0%.
- **The margin of error** on 500 questions is about ±2.5 points for Bamboo and ±2.2 for perfect memory.
- **Every answer finished normally.** No answer hit the token budget.
- **Tokens:** 15.3M input tokens for Bamboo and 3.3M for perfect memory.

Per-question grades and Bamboo's answers are in `results/qa_deepseek_flash_500_recall.json`. Answer accuracy depends on the answering and grading model as well as on retrieval, so only compare results measured with the same model, and each run with its own perfect-memory ceiling.

### Earlier run: keyword search

The first measurement (2026-11-27, `results/qa_deepseek_flash_500.json`) gave the reader the top 10 sessions from `memory.keyword`, before Bamboo combined keywords with vectors by default. It scored **84.6%**, against **91.0%** for perfect memory on the same day: 6.4 points below.

| Question type | n | `memory.keyword`, top 10 | Perfect memory (then) |
|---|---|---|---|
| single-session-user | 70 | 98.6% | 97.1% |
| single-session-assistant | 56 | 94.6% | 100.0% |
| single-session-preference | 30 | 60.0% | 53.3% |
| multi-session | 133 | 75.2% | 85.0% |
| knowledge-update | 78 | 88.5% | 93.6% |
| temporal-reasoning | 133 | 85.7% | 97.0% |
| **Overall** | **500** | **84.6%** | **91.0%** |

**Why the two runs are compared through their ceilings:** DeepSeek served the same build fingerprint both times, but at low reasoning effort it now spends some reasoning tokens (about 470 per answer; the first run recorded none), and perfect memory rose from 91.0% to 93.4% with no change on Bamboo's side. So part of the rise from 84.6% to 91.0% is the model. The gap to perfect memory, which uses the same model on the same days, narrowed from 6.4 points to 2.4. Most of that came from multi-session questions (75.2% to 86.5%) and temporal reasoning (85.7% to 95.5%): these need every related session, and keyword search missed sessions that describe the same thing in other words.

## Answer accuracy with GPT-4o

`qa/run_qa.sh` measures answer accuracy with LongMemEval's standard setup, using GPT-4o as both the answering and the grading model. It runs LongMemEval's own scripts unmodified:

- **Retrieval:** Bamboo's `memory.keyword` picks the top 10 sessions for each question.
- **Answers:** LongMemEval's reader (`run_generation.py`, Chain-of-Note) answers from those sessions.
- **Grading:** LongMemEval's judge (`evaluate_qa.py`) grades every answer.

It has been run end to end on all 500 questions against a local stand-in for the OpenAI API (`qa/mock_openai.py`), with no errors and no prompt truncation. That run measured 14.1M reader prompt tokens, so a real run costs about $38 with a GPT-4o reader or about $2.50 with GPT-4o-mini. It needs an OpenAI key with credits.

## Findings for Bamboo

1. **Recency weighting overrode relevance in `memory.recall`** (fixed: recency and confidence now only break ties). With recency anchored at the question date (`as_of`), knowledge-update Recall_all@5 dropped from 97.2% to 56.9%.
   - **Cause:** RRF turns scores into ranks, so `0.65 × rrf_norm` separated the top 20 candidates by only about 0.16, while `0.20 × recency` with a 30-day half-life moved a 20-day-old session by about 0.07. Recency therefore reordered the top results.
   - **Why knowledge-update suffered most:** those questions need both the old and the updated session, and recency pushed the old one out.
   - **Now:** `w_recency` and `w_confidence` default to 0; see [Combining keywords and vectors](#combining-keywords-and-vectors).
2. **`as_of` controls two things at once.** In `memory.recall` it is both a time-travel filter (hide facts with `valid_from` after `as_of`) and the reference time for recency, and they cannot be set separately.
   - **Effect here:** in `LongMemEval_S`, **60 temporal-reasoning questions have 65 evidence sessions dated after the question's own timestamp**, a quirk of the dataset. The filter correctly hides them, so temporal-reasoning drops to 48.0% whatever the recency weight.
   - **Possible fix:** a separate `recency_at` option would allow recency without filtering.
   - **In the harness:** `--as-of-after-history` sets `as_of` to the later of the question's date and its newest session, so nothing is hidden; the measurements since weighted fusion use it. Recency and time phrases are then measured from that later time too.
3. **Keyword retrieval is solid.** `memory.keyword` matches a well-tokenised BM25 and scores 100% on single-session questions. Multi-session (68.6%) and temporal-reasoning (78.7%) are where the remaining misses are; vectors close much of that gap (89.3% and 85.0%).
4. **Equal-weight fusion let BM25 pull the hybrid below pure vectors at top 5.** Weighting the vector list 3 to 1 (chosen on the tuning questions) closes most of the gap but not all of it: on held-out questions the hybrid finds the evidence for 92.3% at top 5 against 96.1% for vectors alone, though it leads on the tuning questions. Fusing scores instead of ranks has not been tried. See [Combining keywords and vectors](#combining-keywords-and-vectors).

## Not yet measured

- **Vectors at turn level and on `LongMemEval_M`.** The session corpus above is measured; turns (~94k texts) and the 1M-token sweep need longer embedding runs. For the benchmark, `embed_local.py` (fastembed), `embed_endpoint.py` (any OpenAI-compatible endpoint, such as Ollama) and `embed_openai.py` (OpenAI API) produce them.
- **`memory.invalidate`, and graph expansion with model-extracted entities.** Raw transcripts contain no supersession links, and graph expansion above is measured with the harness's rule-based entity extraction only. Both need an LLM extraction step.
- **Answer accuracy with GPT-4o**, LongMemEval's standard answering and grading model. `qa/run_qa.sh` is ready and tested end to end; it needs OpenAI credits. Accuracy with DeepSeek has been measured; see above.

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

With embeddings computed locally (no API key). fastembed needs NumPy 2 while LongMemEval's scorer needs NumPy 1, so use a second environment for embedding:

```bash
python -m venv venv-embed && venv-embed/bin/pip install fastembed
HF_HUB_DISABLE_XET=1 venv-embed/bin/python embed_local.py out/emb_bge_base_session.bin out/corpus_session.jsonl --model BAAI/bge-base-en-v1.5
venv-embed/bin/python baseline_dense.py out/corpus_session.jsonl out/emb_bge_base_session.bin out/dense_session.ranks.jsonl
../../target/release/bamboo-bench --input out/corpus_session.jsonl --output out/bamboo_vector_session.ranks.jsonl --mode vector --embeddings out/emb_bge_base_session.bin --k 1000
../../target/release/bamboo-bench --input out/corpus_session.jsonl --output out/bamboo_hybrid_session.ranks.jsonl --mode recall --embeddings out/emb_bge_base_session.bin --k 1000
for s in dense bamboo_vector bamboo_hybrid; do venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/${s}_session.ranks.jsonl session out/${s}_session; done
```

`HF_HUB_DISABLE_XET=1` makes the model download use plain HTTPS, which helps behind restrictive proxies.

With local Ollama embeddings (`nomic-embed-text`, as Bamboo's `BAMBOO_EMBEDDING_URL=ollama` uses them):

```bash
ollama pull nomic-embed-text            # with `ollama serve` running
python embed_endpoint.py out/emb_nomic_session.bin out/corpus_session.jsonl --model nomic-embed-text
```

Then rank with plain vectors, Bamboo's vector mode and the hybrid, under nomic-specific output names so the bge-base and OpenAI steps do not overwrite them, and score all three:

```bash
venv-embed/bin/python baseline_dense.py out/corpus_session.jsonl out/emb_nomic_session.bin out/dense_nomic_session.ranks.jsonl
../../target/release/bamboo-bench --input out/corpus_session.jsonl --output out/bamboo_vector_nomic_session.ranks.jsonl --mode vector --embeddings out/emb_nomic_session.bin --k 1000
../../target/release/bamboo-bench --input out/corpus_session.jsonl --output out/bamboo_hybrid_nomic_session.ranks.jsonl --mode recall --embeddings out/emb_nomic_session.bin --k 1000
for s in dense bamboo_vector bamboo_hybrid; do venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/${s}_nomic_session.ranks.jsonl session out/${s}_nomic_session; done
```

With OpenAI embeddings instead (needs an OpenAI key with credits):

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
venv/bin/python qa/make_retrieval_log.py data/longmemeval_s_cleaned.json out/fuse.ranks.jsonl session out/retrieval_log.jsonl   # memory.recall defaults run
OPENAI_API_KEY=... venv/bin/python qa/run_qa_compat.py --lme /path/to/longmemeval \
  --data data/longmemeval_s_cleaned.json --retrieval-log out/retrieval_log.jsonl \
  --out out/qa_deepseek --base-url https://api.deepseek.com --model deepseek-flash --reader-max-tokens 8000 --workers 8
# perfect-memory ceiling on the same questions
OPENAI_API_KEY=... venv/bin/python qa/run_qa_compat.py --lme /path/to/longmemeval \
  --data data/longmemeval_s_cleaned.json --retrieval-log data/longmemeval_oracle.json --retriever-type oracle-session \
  --out out/qa_deepseek_oracle --base-url https://api.deepseek.com --model deepseek-flash --reader-max-tokens 8000 --workers 8
venv/bin/python qa/summarize_qa.py out/qa_deepseek/eval-results.jsonl data/longmemeval_s_cleaned.json "Bamboo + DeepSeek" out/qa_deepseek/summary.json
```

### Time phrases in recall

```bash
cargo build --release -p bamboo-bench
B=../../target/release/bamboo-bench
for wt in 0 0.1 0.2 0.3 0.5; do for wl in 0 0.05 0.1 0.2; do
  $B --input out/corpus_session.jsonl --output out/time_${wt}_${wl}.ranks.jsonl --mode recall --k 1000 \
    --as-of-query-time --w-time $wt --w-latest $wl
  venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/time_${wt}_${wl}.ranks.jsonl session \
    out/time_${wt}_${wl}_tune --split tune
done; done
# judge the chosen weights (the defaults) on the rest, with and without --embeddings out/emb_bge_base_session.bin:
$B --input out/corpus_session.jsonl --output out/time.ranks.jsonl --mode recall --k 1000 --as-of-query-time
venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/time.ranks.jsonl session out/time_heldout --split heldout
```

`--no-time-phrases` turns the feature off (`time_phrases: false`).

### Combining keywords and vectors

```bash
cargo build --release -p bamboo-bench
B=../../target/release/bamboo-bench
for wv in 2 3 4; do for wt in 0 0.1 0.2; do for wl in 0 0.05; do
  $B --input out/corpus_session.jsonl --output out/fuse_${wv}_${wt}_${wl}.ranks.jsonl --mode recall --k 1000 \
    --embeddings out/emb_gemma.bin --as-of-after-history --w-vector $wv --w-time $wt --w-latest $wl
  venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/fuse_${wv}_${wt}_${wl}.ranks.jsonl session \
    out/fuse_${wv}_${wt}_${wl}_tune --split tune
done; done; done
# the chosen weights are the defaults; judge them on the rest:
$B --input out/corpus_session.jsonl --output out/fuse.ranks.jsonl --mode recall --k 1000 --embeddings out/emb_gemma.bin --as-of-after-history
venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/fuse.ranks.jsonl session out/fuse_heldout --split heldout
```

`out/emb_gemma.bin` comes from `embed_local.py … --model google/embeddinggemma-300m` (see the embedding model comparison below). `--w-keyword`, `--rrf-k`, `--w-recency` and `--w-confidence` set the other weights. `fusion_grid.py` replays the fusion offline on the keyword and vector rankings, to explore `k` and the weights quickly before running them through the engine:

```bash
venv/bin/python fusion_grid.py /path/to/longmemeval out/corpus_session.jsonl out/keyword.ranks.jsonl out/vector.ranks.jsonl out/fusion_grid.json
```

### Graph expansion across sessions

```bash
for es in 2 3; do for f in 4 8 16; do for d in 0.05 0.1; do
  $B --input out/corpus_session.jsonl --output out/ent_${es}_${f}_${d}.ranks.jsonl --mode recall --k 1000 \
    --embeddings out/emb_gemma.bin --as-of-after-history --entities --entity-seeds $es --entity-fanout $f --entity-decay $d
  venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/ent_${es}_${f}_${d}.ranks.jsonl session \
    out/ent_${es}_${f}_${d}_tune --split tune
done; done; done
# the chosen settings are the defaults; judge them on the rest, with and without --entities:
$B --input out/corpus_session.jsonl --output out/ent.ranks.jsonl --mode recall --k 1000 --embeddings out/emb_gemma.bin --as-of-after-history --entities
venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/ent.ranks.jsonl session out/ent_heldout --split heldout
```

With `--entities`, each line of the rankings also carries what the extraction kept for that question (`entities`: names, mentions and the linked sessions). `--entity-fanout 0` writes the entities but turns crossing off.

### Embedding model comparison

```bash
python embed_local.py out/emb_gemma.bin out/corpus_session.jsonl --model google/embeddinggemma-300m \
    --max-bytes 2048 --threads 4 --batch 8 --stats out/stats_gemma.json
```

Then rank and score vector search, the hybrid with the current defaults and the hybrid with the previous weights, and collect the runs. The outputs get their own names, so they do not overwrite `out/gemma_recall.ranks.jsonl` from the first runs (used by `recall_by_k.py` below):

```bash
B=../../target/release/bamboo-bench
OLD="--w-vector 1 --w-recency 0.2 --w-confidence 0.15 --w-time 0.3 --w-latest 0.05"
$B --input out/corpus_session.jsonl --output out/gemma_vec.ranks.jsonl --mode vector --embeddings out/emb_gemma.bin --k 1000 --as-of-after-history
$B --input out/corpus_session.jsonl --output out/gemma_now.ranks.jsonl --mode recall --embeddings out/emb_gemma.bin --k 1000 --as-of-after-history
$B --input out/corpus_session.jsonl --output out/gemma_oldw.ranks.jsonl --mode recall --embeddings out/emb_gemma.bin --k 1000 --as-of-after-history $OLD
for r in vec now oldw; do
  venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/gemma_$r.ranks.jsonl session out/gemma_$r
done
python bakeoff.py out/corpus_session.jsonl results/p2c-embeddinggemma.json --name embeddinggemma --stats out/stats_gemma.json \
    --run vector=out/gemma_vec --run recall=out/gemma_now --run recall_previous_weights=out/gemma_oldw
```

The keyword baseline (`results/p2c-keyword.json`):

```bash
$B --input out/corpus_session.jsonl --output out/keyword_p2c.ranks.jsonl --mode keyword --k 1000 --as-of-after-history
venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/keyword_p2c.ranks.jsonl session out/keyword_p2c
python bakeoff.py out/corpus_session.jsonl results/p2c-keyword.json --name keyword --run keyword=out/keyword_p2c
```

The first runs (`results/p2a-*.json`) used the same commands at commit `fd6ef29`, with `--mode $m` for `vector` and `recall`, no `--as-of-after-history` and that commit's defaults, writing `out/gemma_vector` and `out/gemma_recall`.

Recall_all at every cut-off from 1 to 30 on the held-out questions (the README chart and the top-10 card), for any set of rankings of the same corpus:

```bash
venv/bin/python recall_by_k.py /path/to/longmemeval out/corpus_session.jsonl results/recall_by_k.json --split heldout \
  bm25_longmemeval=out/baseline_bm25_session.jsonl \
  bamboo_memory_keyword=out/bamboo_keyword_session.ranks.jsonl \
  bamboo_memory_recall_hybrid_nomic=out/bamboo_hybrid_nomic_session.ranks.jsonl \
  bamboo_memory_recall_hybrid_embeddinggemma=out/gemma_recall.ranks.jsonl \
  bamboo_memory_recall_weighted_embeddinggemma=out/fuse.ranks.jsonl
```

`out/gemma_recall.ranks.jsonl` is the first run at `fd6ef29` (the "previous weights" row of the per-cut-off table, without `as_of`); check out `fd6ef29` to reproduce it. The current binary does not, even with the previous weights and no `as_of` (485 of 500 top-10 lists differ), because stemming, time phrases and shared ranks were added to recall after that commit. `out/fuse.ranks.jsonl` is the defaults run from [Combining keywords and vectors](#combining-keywords-and-vectors) below, and is the same ranking as `out/gemma_now.ranks.jsonl`.

The other models: `BAAI/bge-base-en-v1.5`, `nomic-ai/nomic-embed-text-v1.5`, `onnx-community/embeddinggemma-2-ONNX`. `embed_local.py` saves progress every 2,000 texts and resumes if it is run again.

### Tuning BM25 `k1` and `b`

```bash
cargo build --release -p bamboo-bench   # also builds target/release/bm25-grid
../../target/release/bm25-grid --input out/corpus_session.jsonl --out-dir out/grid \
  --k1 0.4,0.6,0.9,1.2,1.5,1.8,2.1,2.5 --b 0.2,0.3,0.45,0.6,0.75,0.9,1.0
for f in out/grid/*.ranks.jsonl; do
  venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl "$f" session "${f%.ranks.jsonl}" --split tune
done
# set the chosen pair in Bm25Params::default (crates/bamboo-index/src/bm25.rs), rebuild, then judge it on the rest:
../../target/release/bamboo-bench --input out/corpus_session.jsonl --output out/keyword.ranks.jsonl --mode keyword --k 1000
venv/bin/python score.py /path/to/longmemeval out/corpus_session.jsonl out/keyword.ranks.jsonl session out/keyword_heldout --split heldout
```

`bm25-grid` ranks only the tuning questions, with the engine's own tokenizer and BM25 code, so held-out questions never influence the choice.

## Files

| File | Purpose |
|---|---|
| `prepare.py` | Builds the per-question corpus exactly as LongMemEval's flat index does. Writes generic JSONL with a SHA-1 per text. |
| `../../crates/bamboo-bench` (`bamboo-bench`) | Loads each question into a fresh engine with Cypher `CREATE`, ranks with `memory.keyword`, `memory.vector` or `memory.recall`, and writes the rankings. |
| `score.py` | Scores the rankings with LongMemEval's `eval_utils.py`. Re-scoring the reference baseline's own rankings reproduces its metrics exactly (252 of 252 values). `--split tune` or `--split heldout` scores only the tuning questions (positions 0, 5, 10, …) or the rest. |
| `../../crates/bamboo-bench` (`bm25-grid`) | Ranks the tuning questions with every BM25 `(k1, b)` pair of a grid, using the engine's tokenizer and scoring, for `score.py --split tune`. |
| `baseline_bm25.py` | LongMemEval's `flat-bm25`, reproduced without its torch and multi-GPU harness. |
| `embed_openai.py` | Embedding cache builder with the OpenAI API (de-duplicates texts, resumable, standard library only). |
| `embed_local.py` | The same cache from a local ONNX embedding model (fastembed; default `BAAI/bge-base-en-v1.5`), no API key. |
| `embed_endpoint.py` | The same cache from any OpenAI-compatible embeddings endpoint (Ollama, LM Studio, vLLM), called exactly as Bamboo's server-side embedder calls it. |
| `recall_by_k.py` | Recall_all at every cut-off from 1 to 30 for several rankings, on all, tuning or held-out questions, scored through `score.py`'s own `lme_common.score`. |
| `baseline_dense.py` | Plain vector search: exact float32 cosine top-k, written as rankings for `score.py`. |
| `lme_common.py` | Shared corpus construction and scoring helpers. |
| `length_sweep.py` | Rebuilds each history at nested token budgets, always keeping the evidence sessions. |
| `baseline_bm25_prepared.py` | LongMemEval's `flat-bm25` over any prepared corpus, written as rankings for `score.py`. |
| `make_charts.py`, `results/` | The README's metric cards and length chart, and the Recall@k chart above, generated from the measured results. `results/vector_results.json` and `results/nomic_results.json` hold the vector comparisons, `results/recall_by_k.json` the per-cut-off recall; `results/p2b-b1-keyword.json` holds the stemming and BM25 tuning results, `results/p2b-b2-fusion.json` the fusion weights and `results/p2b-b4-expansion.json` graph expansion. `results/p2a-*.json` are the first embedding model comparison and `results/p2c-*.json` its re-run with the current defaults (plus `p2c-keyword.json`). `results/qa_deepseek_flash_500_recall.json` is answer accuracy with `memory.recall` and `results/qa_deepseek_flash_500.json` the earlier run with `memory.keyword`. |
| `qa/run_qa.sh` | Answer accuracy: retrieval log, then LongMemEval's reader and GPT-4o judge, then a summary. `--mock` runs it for free and estimates the cost. |
| `qa/make_retrieval_log.py` | Converts Bamboo rankings into LongMemEval's retrieval-log format. |
| `qa/summarize_qa.py` | Overall, task-averaged and per-type accuracy (as `print_qa_metrics.py` computes them). |
| `qa/mock_openai.py` | Local stand-in for the OpenAI API, used to test the pipeline and count tokens. |
| `qa/run_qa_compat.py` | Answer accuracy with any OpenAI-compatible API (DeepSeek, vLLM), using LongMemEval's own prompt and grading functions. Also runs the perfect-memory ceiling, a balanced sample, and resumes interrupted runs. |
