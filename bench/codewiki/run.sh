#!/usr/bin/env bash
# SPDX-License-Identifier: Elastic-2.0
# Generate and judge CodeWikiBench wikis for one mode and some repositories.
#
#   bench/codewiki/run.sh MODE [REPO ...]      (all 22 when no REPO is given)
#
# MODE: keyword  Bamboo recall over the code, BM25 and graph (no embedder)
#       hybrid   Bamboo recall with EmbeddingGemma (needs embed_server.py on EMBED_URL)
#       closed   no retrieval: the writer sees only the source tree (control)
#
# Environment (defaults in brackets):
#   WORK [bench/codewiki/out]  prepare.py's work dir; outputs go to WORK/<mode>/
#   BAMBOO [target/release/bamboo]   PY [python3]   CWB [codewikibench]
#   LLM_BASE_URL, LLM_MODEL, LLM_EFFORT   writer (generate.py) [DeepSeek, deepseek-flash, low]
#   JUDGE_BASE_URL [LLM_BASE_URL], JUDGE_MODEL [LLM_MODEL]   CodeWikiBench judge
#   LLM_API_KEY / OPENAI_API_KEY   key for both (a proxy-injected placeholder works)
#   EMBED_URL [http://127.0.0.1:11500/v1]   PORT [8300 keyword, 8301 hybrid]
#   JUDGE_BATCH [8]   WRITE_WORKERS [6]
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
MODE=${1:?usage: run.sh keyword|hybrid|closed [REPO ...]}; shift
WORK=${WORK:-$HERE/out}
BAMBOO=${BAMBOO:-$ROOT/target/release/bamboo}
PY=${PY:-python3}
CWB=${CWB:-codewikibench}
export LLM_BASE_URL=${LLM_BASE_URL:-https://api.deepseek.com}
export LLM_MODEL=${LLM_MODEL:-deepseek-flash}
KEY=${LLM_API_KEY:-${OPENAI_API_KEY:-sk-placeholder}}
EMBED_URL=${EMBED_URL:-http://127.0.0.1:11500/v1}
case $MODE in keyword) PORT=${PORT:-8300};; hybrid) PORT=${PORT:-8301};; closed) ;; *) echo "bad mode $MODE"; exit 2;; esac
REPOS=("$@"); [ ${#REPOS[@]} -eq 0 ] && mapfile -t REPOS < <(cut -f1 "$WORK/repos.tsv")
mkdir -p "$WORK/plans" "$WORK/$MODE/docs" "$WORK/$MODE/parsed" "$WORK/$MODE/results" "$WORK/$MODE/logs" "$WORK/stores"

for R in "${REPOS[@]}"; do
  URL=$(awk -F'\t' -v r="$R" '$1==r{print $2}' "$WORK/repos.tsv")
  DOCS=$WORK/$MODE/docs/$R
  LOG=$WORK/$MODE/logs/$R.log
  echo "== $R [$MODE] $(date +%T)"
  # One plan per repository, shared by every mode.
  [ -f "$WORK/plans/$R.json" ] || $PY "$HERE/generate.py" plan --repo "$R" --url "$URL" \
      --repo-dir "$WORK/repos/$R" --out "$WORK/plans/$R.json"
  if [ ! -f "$DOCS/run_meta.json" ]; then
    if [ "$MODE" = closed ]; then
      $PY "$HERE/generate.py" write --mode closed --repo-dir "$WORK/repos/$R" --plan "$WORK/plans/$R.json" \
          --out "$DOCS" --workers "${WRITE_WORKERS:-6}"
    else
      STORE=$WORK/stores/$R-$MODE
      rm -rf "$STORE"
      CONF=()
      if [ "$MODE" = hybrid ]; then
        export BAMBOO_EMBEDDING_URL=$EMBED_URL BAMBOO_EMBEDDING_MODEL=embeddinggemma
        # A CPU-bound local model can be slower than the 10 s default.
        printf '[embedding]\ntimeout_ms = 120000\n' > "$WORK/hybrid/embedding.toml"
        CONF=(--config "$WORK/hybrid/embedding.toml")
      else
        unset BAMBOO_EMBEDDING_URL BAMBOO_EMBEDDING_MODEL
      fi
      "$BAMBOO" serve "${CONF[@]}" --storage "file://$STORE" --http "127.0.0.1:$PORT" --grpc "127.0.0.1:$((PORT + 1000))" > "$LOG" 2>&1 &
      SERVER=$!
      trap 'kill $SERVER 2>/dev/null || true' EXIT
      for _ in $(seq 1 120); do grep -q READY "$LOG" && break; sleep 0.5; done
      $PY "$HERE/load.py" "$WORK/chunks/$R.jsonl" --url "http://127.0.0.1:$PORT"
      $PY "$HERE/generate.py" write --mode bamboo --repo-dir "$WORK/repos/$R" --plan "$WORK/plans/$R.json" \
          --out "$DOCS" --bamboo-url "http://127.0.0.1:$PORT" --workers "${WRITE_WORKERS:-6}"
      kill $SERVER; wait $SERVER 2>/dev/null || true; trap - EXIT
    fi
  fi
  "$CWB" parse --docs-dir "$DOCS" --out "$WORK/$MODE/parsed/$R" --project-name "$R" > /dev/null
  BASE_URL=${JUDGE_BASE_URL:-$LLM_BASE_URL} API_KEY=$KEY "$CWB" judge \
      --rubrics "$WORK/rubrics/$R.json" --docs "$WORK/$MODE/parsed/$R" \
      --out "$WORK/$MODE/results/$R.json" --model "${JUDGE_MODEL:-$LLM_MODEL}" \
      --use-tools --enable-retry --batch-size "${JUDGE_BATCH:-8}" >> "$LOG" 2>&1
  $PY - "$WORK/$MODE/results/$R.json" <<'EOF'
import json, sys
r = json.load(open(sys.argv[1]))
m = r["combination_metadata"]
print(f"   score {m['overall_score']:.4f} ({m['num_leaves']} leaves, {m['num_error_leaves']} errors)")
EOF
done
