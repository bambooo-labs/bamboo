# LongMemEval retrieval benchmark

This measures how well `ogm`'s memory procedures find the evidence for [LongMemEval](https://github.com/xiaowu0162/longmemeval) questions (ICLR 2025, MIT licence). It covers the **retrieval** half of the benchmark: no LLM is involved, and the metrics come from LongMemEval's own `eval_utils.py`.

## Results: `LongMemEval_S` (cleaned), keyword retrieval

Each of the 500 questions comes with its own history of about 48 timestamped chat sessions. Every history is loaded into a fresh in-memory `ogm` engine through ordinary Cypher writes, and the question is asked through a memory procedure. As in LongMemEval's own retrieval script, the corpus is the user turns only, and averages cover the **419** scored questions. The 30 abstention questions and 51 questions whose evidence exists only on the assistant side are excluded.

`Recall_all@k` means every evidence session (or turn) is in the top k. `NDCG@k` also rewards ranking the evidence higher.

### One document per session

| System | Recall_all@5 | NDCG@5 | Recall_all@10 | NDCG@10 | Recall_any@5 |
|---|---|---|---|---|---|
| LongMemEval `flat-bm25` (reference) | 0.742 | 0.771 | 0.823 | 0.794 | 0.888 |
| `rank_bm25` with normalised tokens¹ | 0.831 | 0.867 | 0.897 | – | – |
| **ogm `memory.keyword`** | **0.823** | **0.856** | **0.893** | **0.872** | **0.943** |
| ogm `memory.recall`, no vectors² | 0.823 | 0.856 | 0.893 | 0.872 | 0.943 |

### One document per user turn

| System | Session R_all@5 | Session NDCG@5 | Session R_all@10 | Turn R_all@5 | Turn NDCG@5 | Turn R_all@10 | Turn R_all@50 |
|---|---|---|---|---|---|---|---|
| LongMemEval `flat-bm25` (reference) | 0.527 | 0.540 | 0.644 | 0.489 | 0.531 | 0.592 | 0.768 |
| **ogm `memory.keyword`** | **0.666** | **0.654** | **0.764** | **0.582** | **0.637** | **0.718** | **0.857** |
| ogm `memory.recall`, no vectors² | 0.666 | 0.654 | 0.764 | 0.582 | 0.637 | 0.718 | 0.857 |

### By question type (session corpus, Recall_all@5)

| Question type | n | `flat-bm25` | ogm `memory.keyword` | ogm `memory.recall` + `as_of`³ |
|---|---|---|---|---|
| single-session-user | 64 | 0.938 | 1.000 | 1.000 |
| single-session-assistant | 5 | 0.800 | 1.000 | 1.000 |
| single-session-preference | 30 | 0.700 | 0.767 | 0.733 |
| multi-session | 121 | 0.562 | 0.686 | 0.694 |
| knowledge-update | 72 | 0.958 | 0.972 | 0.569 |
| temporal-reasoning | 127 | 0.701 | 0.787 | 0.480 |

**Speed** (release build, 4 vCPUs, 4 questions in parallel): loading a question's history takes about 60 ms for ~48 sessions and about 80 ms for ~245 turns. A `memory.keyword` query takes about 3 ms on sessions and about 10 ms on turns. All 500 questions run in about 20 seconds.

¹ LongMemEval's reference BM25 splits text on spaces only, so `Car`, `car` and `car?` count as different words. Re-running the same `rank_bm25` with lowercase, punctuation-stripped tokens scores about the same as `ogm`. **So `ogm`'s keyword search is on par with a standard BM25; its lead over the reference baseline comes from proper tokenisation**, not from anything unique to `ogm`.

² Without vectors, entity edges or differing confidence, and with recency measured from today (every 2023 session is equally old), `memory.recall` produces exactly the same ranking as `memory.keyword`.

³ The `memory.recall` option `as_of` is set to the question date. See findings 1 and 2.

## Findings for ogm

1. **Recency weighting overrides relevance in `memory.recall`.** With recency anchored at the question date (`as_of`), knowledge-update Recall_all@5 drops from 0.972 to 0.569.
   - **Cause:** RRF turns scores into ranks, so `0.65 × rrf_norm` separates the top 20 candidates by only about 0.16. Meanwhile `0.20 × recency` with a 30-day half-life moves a 20-day-old session by about 0.07. Recency therefore reorders the top results.
   - **Why knowledge-update suffers most:** those questions need both the old and the updated session, and recency pushes the old one out.
   - **Tuning helps:** `w_recency = 0.05` with `half_life_days = 365` recovers to 0.958. This will matter in production, where memories are days old rather than years.
2. **`as_of` controls two things at once.** In `memory.recall` it is both a time-travel filter (hide facts with `valid_from` after `as_of`) and the reference time for recency, and they cannot be set separately.
   - **Effect here:** in `LongMemEval_S`, **60 temporal-reasoning questions have 65 evidence sessions dated after the question's own timestamp**, a quirk of the dataset. The filter correctly hides them, so temporal-reasoning drops to 0.480 whatever the recency weight.
   - **Possible fix:** a separate `recency_at` option would allow recency without filtering.
3. **Keyword retrieval is solid.** `memory.keyword` matches a well-tokenised BM25 and scores 1.000 on single-session questions. Multi-session (0.686) and temporal-reasoning (0.787) are where the remaining misses are, which is where vectors and LLM-extracted entities should help.

## Not yet measured

- **Vector and hybrid retrieval.** These need embeddings, which `ogm` stores and searches but does not compute. `embed_openai.py` is ready and tested with placeholder vectors (`--fake`). The OpenAI account used in development returned `insufficient_quota`. Embedding `LongMemEval_S` costs about **$0.22**: ~112k distinct texts, ~11M tokens with `text-embedding-3-small` at 768 dimensions.
- **Graph expansion and `memory.invalidate`.** Raw transcripts contain no entities or supersession links. Measuring these needs an LLM extraction step first.
- **Answer accuracy** (LongMemEval's GPT-4o-judged QA). This needs a reader LLM and an OpenAI key.

## Reproducing

```bash
git clone https://github.com/xiaowu0162/longmemeval.git /path/to/longmemeval
mkdir -p data out
curl -L -o data/longmemeval_s_cleaned.json \
  https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/longmemeval_s_cleaned.json
python -m venv venv && venv/bin/pip install 'numpy<2' rank_bm25
cargo build --release -p ogm-bench
```

```bash
cd bench/longmemeval
G=session   # or: turn
venv/bin/python prepare.py data/longmemeval_s_cleaned.json $G out/corpus_$G.jsonl
../../target/release/ogm-bench --input out/corpus_$G.jsonl --output out/ogm_keyword_$G.ranks.jsonl --mode keyword --k 1000
venv/bin/python score.py /path/to/longmemeval out/corpus_$G.jsonl out/ogm_keyword_$G.ranks.jsonl $G out/ogm_keyword_$G
venv/bin/python baseline_bm25.py /path/to/longmemeval data/longmemeval_s_cleaned.json $G out/baseline_bm25_$G
```

`--k 1000` matters at turn level. LongMemEval's turn→session scoring keeps reading down the ranking until it has k distinct sessions, so @30 and @50 need more than 50 turns.

With embeddings (needs an OpenAI key with credits):

```bash
python embed_openai.py out/emb.bin out/corpus_turn.jsonl out/corpus_session.jsonl --dry-run   # cost estimate
python embed_openai.py out/emb.bin out/corpus_turn.jsonl out/corpus_session.jsonl
../../target/release/ogm-bench --input out/corpus_$G.jsonl --output out/ogm_vector_$G.ranks.jsonl --mode vector --embeddings out/emb.bin --k 1000
../../target/release/ogm-bench --input out/corpus_$G.jsonl --output out/ogm_hybrid_$G.ranks.jsonl --mode recall --embeddings out/emb.bin --k 1000
```

`memory.recall` options under test can be set with `--hops`, `--as-of-query-time`, `--w-recency` and `--half-life-days`.

## Files

| File | Purpose |
|---|---|
| `prepare.py` | Builds the per-question corpus exactly as LongMemEval's flat index does. Writes generic JSONL with a SHA-1 per text. |
| `../../crates/ogm-bench` | Loads each question into a fresh engine with Cypher `CREATE`, ranks with `memory.keyword`, `memory.vector` or `memory.recall`, and writes the rankings. |
| `score.py` | Scores the rankings with LongMemEval's `eval_utils.py`. Re-scoring the reference baseline's own rankings reproduces its metrics exactly (252 of 252 values). |
| `baseline_bm25.py` | LongMemEval's `flat-bm25`, reproduced without its torch and multi-GPU harness. |
| `embed_openai.py` | Embedding cache builder (de-duplicates texts, resumable, standard library only). |
| `lme_common.py` | Shared corpus construction and scoring helpers. |
