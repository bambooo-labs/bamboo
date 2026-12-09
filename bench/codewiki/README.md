# CodeWikiBench for Bamboo

[CodeWikiBench](https://github.com/FSoft-AI4Code/CodeWikiBench) ([paper](https://arxiv.org/abs/2510.24428), [data](https://huggingface.co/datasets/anhnh2002/codewikibench)) measures how well a system documents a whole repository. It holds 22 open-source repositories in seven languages, each pinned to a commit, with 1,508 leaf requirements in weighted rubric trees written from each project's own documentation. A judge model searches the generated wiki for every leaf and scores it 0 or 1; scores are combined up the tree by weight.

Bamboo is a memory, not a documentation generator. Here it is the memory an LLM writer reads: the repository's code is stored in Bamboo, and the writer drafts each wiki page from what `memory.recall` returns for that page. The wiki is then scored by CodeWikiBench's own parser and judge (`codewikibench parse` and `codewikibench judge --use-tools`), unchanged.

## Status

**No scores yet.** The pipeline runs end to end, checked with a mock LLM (`mock_llm.py`), but the LLM runs are waiting on API credit: the DeepSeek account had no balance and the OpenAI key had expired when this was set up. No number may be published until it comes from a result file in `results/`, scored by CodeWikiBench's judge.

## Method

1. **Store** (`prepare.py`, `chunk.py`, `load.py`). Each repository is cloned at the benchmark's commit. Its source code, and nothing else, is cut at line ends into pieces of at most 2,000 bytes, each headed by its file path and line range, and saved through `POST /v1/remember` with `about` naming its file, folder and top-level folder (so recall can hop between pieces of the same file or module). Documentation is left out (markdown, reStructuredText, text, `docs/` and similar folders), since the rubrics are written from it; tests, examples, vendored and generated code are left out too. Each repository is capped at 3,000 pieces, taken round-robin across modules so every part of the code keeps some coverage: 13 of the 22 fit whole, and the cap thins qmk_firmware (48,801 pieces), trino (24,397), wazuh, sumatrapdf, libsql, storybook, material-components-android, electron and OpenHands. 42,552 pieces in all.
2. **Plan** (`generate.py plan`). From the repository's name, URL and source tree alone (folders and file counts), the LLM proposes 8 to 14 pages, some with sub-pages, each with a scope and 4 to 6 keyword queries. One plan per repository is shared by every mode, so modes differ only in what the writer reads.
3. **Write** (`generate.py write`). For each page, Bamboo is asked its title and scope and each query (`/v1/recall`, `k` 8, 4,000-token budget, 1 hop); the results are merged round-robin, up to 96 KB of code, and the LLM writes the page from them, citing files. Then an overview page. Output is CodeWiki's layout (`overview.md`, a file per page, `module_tree.json`).
4. **Judge**. CodeWikiBench's parser and tool-using judge, with the same model, 8 leaves at a time, errored leaves retried.

Modes (`run.sh MODE`):

| Mode | Writer reads |
|---|---|
| `keyword` | Bamboo recall with no embedder: BM25 and graph expansion |
| `hybrid` | Bamboo recall with local EmbeddingGemma: BM25 and vectors fused, and graph expansion |
| `closed` | No retrieval: the source tree and the model's own knowledge (control) |

The `closed` control matters: these are well-known projects, so a model can write plausible wikis about them from memory. What Bamboo adds is the gap between `closed` and the retrieval modes, judged by the same model.

Scores are not directly comparable to the paper's (68.79% for its own CodeWiki generator, with its judges): the judge model differs, and so does the generator. Compare modes run with the same models.

### Embeddings

`hybrid` uses EmbeddingGemma (`google/embeddinggemma-300m`, ONNX through fastembed, on the CPU), Bamboo's default local model, behind `embed_server.py`, a local OpenAI-compatible `/v1/embeddings` endpoint that Bamboo calls as it would Ollama (`BAMBOO_EMBEDDING_URL`, model `embeddinggemma`, so Bamboo adds the model's task prefixes). On 4 CPU cores it embeds about 2 code pieces a second (code is token-dense), so the pieces are embedded ahead of time with `../longmemeval/embed_local.py` and the endpoint answers stored pieces from that cache with the same vectors; questions are embedded live. Pieces are trimmed before both, as Bamboo trims a memory before embedding it, so every stored piece is a cache hit.

## Reproducing

```bash
cargo build --release -p bamboo-cli
cd bench/codewiki
git clone https://github.com/FSoft-AI4Code/CodeWikiBench out/CodeWikiBench
python3 -m venv venv && venv/bin/pip install -e out/CodeWikiBench      # codewikibench CLI (parse, judge)
python3 -m venv venv_emb && venv_emb/bin/pip install fastembed numpy    # EmbeddingGemma, for hybrid only
venv/bin/python prepare.py out                                         # dataset, rubrics, clones, chunks, embedding inputs
```

Writer and judge (any OpenAI-compatible API; the key is read from the environment, never written to a file):

```bash
export LLM_BASE_URL=https://api.deepseek.com LLM_MODEL=deepseek-flash LLM_EFFORT=low
export PY=venv/bin/python CWB=venv/bin/codewikibench WORK=out
./run.sh closed                 # all 22 repositories; or name some: ./run.sh closed svelte json
./run.sh keyword
```

`hybrid` needs the vectors first (hours on a small CPU; `HF_HUB_DISABLE_XET=1` if the Xet host is blocked), then the endpoint:

```bash
for f in out/emb/*.jsonl; do
  venv_emb/bin/python ../longmemeval/embed_local.py ${f%.jsonl}.bin $f --model google/embeddinggemma-300m --batch 16
done
venv_emb/bin/python embed_server.py --port 11500 --cache out/emb/*.bin &
./run.sh hybrid
```

Dry run without credits (mock answers; scores meaningless, token counts real):

```bash
venv/bin/python mock_llm.py 11600 out/mock_usage.json &
LLM_BASE_URL=http://127.0.0.1:11600 LLM_MODEL=mock WORK=out ./run.sh keyword Chart.js
```

Outputs per mode under `out/<mode>/`: `docs/<repo>/` (the wiki, `run_meta.json` with model, settings, token use and served fingerprints, and `retrieval.json` with the sources each page read), `parsed/<repo>/`, `results/<repo>.json` (CodeWikiBench's scored rubric tree; `combination_metadata.overall_score`), and `logs/`.

## Files

| File | Purpose |
|---|---|
| `prepare.py` | Download the dataset, write rubrics, clone repositories at their commits, chunk them |
| `chunk.py` | Source code to Bamboo memories (pieces with file, folder and module entities) |
| `load.py` | Store pieces through `/v1/remember` |
| `generate.py` | Plan a wiki and write its pages from Bamboo recall (or, as a control, without) |
| `embed_server.py` | Local OpenAI-compatible EmbeddingGemma endpoint, with a cache of precomputed vectors |
| `mock_llm.py` | Stand-in chat API for dry runs and token counts |
| `run.sh` | One mode, some or all repositories: store, plan, write, parse, judge |
