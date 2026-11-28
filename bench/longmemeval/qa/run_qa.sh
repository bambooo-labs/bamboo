#!/usr/bin/env bash
# SPDX-License-Identifier: Elastic-2.0
#
# LongMemEval answer accuracy for Bamboo, using LongMemEval's own reader
# (run_generation.py, Chain-of-Note "con" reading) and judge (evaluate_qa.py,
# GPT-4o), both unmodified.
#
#   run_qa.sh LONGMEMEVAL_DIR DATA_JSON RANKINGS_JSONL OUT_DIR [READER] [TOPK] [--mock]
#
#   READER  gpt-4o (default, LongMemEval's standard reader) or gpt-4o-mini
#   TOPK    retrieved sessions given to the reader (default 10)
#   --mock  use a local stand-in for the OpenAI API: tests the pipeline and
#           prints the exact token count and cost of a real run, for free
#
# Needs OPENAI_API_KEY with credits for a real run (a proxy that injects the
# key also works; the placeholder below is then replaced in flight).
set -euo pipefail

LME=$(realpath "$1"); DATA=$(realpath "$2"); RANKS=$(realpath "$3"); OUT=$(realpath -m "$4")
READER=${5:-gpt-4o}; TOPK=${6:-10}; MOCK=${7:-}
HERE=$(cd "$(dirname "$0")" && pwd)
PY=${PYTHON:-python3}

case "$READER" in
  gpt-4o) MODEL=gpt-4o-2024-08-06 ;;
  gpt-4o-mini) MODEL=gpt-4o-mini-2024-07-18 ;;
  *) echo "reader must be gpt-4o or gpt-4o-mini" >&2; exit 2 ;;
esac
mkdir -p "$OUT"
export OPENAI_API_KEY=${OPENAI_API_KEY:-proxy-injected}
export PYTHONIOENCODING=utf-8

MOCK_PID=""
if [[ "$MOCK" == "--mock" ]]; then
  PORT=${MOCK_PORT:-18087}
  "$PY" "$HERE/mock_openai.py" "$PORT" "$OUT/usage.json" > "$OUT/mock.log" 2>&1 &
  MOCK_PID=$!
  trap '[[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null || true' EXIT
  export OPENAI_BASE_URL="http://127.0.0.1:$PORT/v1"
  for _ in $(seq 1 50); do grep -q 'mock OpenAI' "$OUT/mock.log" 2>/dev/null && break; sleep 0.2; done
  echo "using mock OpenAI API at $OPENAI_BASE_URL"
fi

echo "[1/3] retrieval log from Bamboo rankings"
"$PY" "$HERE/make_retrieval_log.py" "$DATA" "$RANKS" session "$OUT/retrieval_log.jsonl"

echo "[2/3] reader: $MODEL, top-$TOPK sessions, Chain-of-Note (LongMemEval run_generation.py)"
rm -f "$OUT"/retrieval_log.jsonl_testlog_*
# The key stays in OPENAI_API_KEY: run_generation_env.py keeps it off the
# command line and out of generation.log.
( cd "$LME/src/generation" && "$PY" "$HERE/run_generation_env.py" "$LME/src/generation/run_generation.py" \
    --in_file "$OUT/retrieval_log.jsonl" --out_dir "$OUT" \
    --model_name "$MODEL" --model_alias "$READER" \
    --retriever_type flat-session --topk_context "$TOPK" \
    --history_format json --useronly false --cot true ) > "$OUT/generation.log" 2>&1
HYP=$(ls -t "$OUT"/retrieval_log.jsonl_testlog_* | grep -v 'eval-results' | head -1)
echo "      $(wc -l < "$HYP") answers -> $HYP"

echo "[3/3] judge: gpt-4o (LongMemEval evaluate_qa.py)"
( cd "$LME/src/evaluation" && "$PY" evaluate_qa.py gpt-4o "$HYP" "$DATA" ) > "$OUT/judge.log" 2>&1

if [[ -n "$MOCK_PID" ]]; then kill "$MOCK_PID"; wait "$MOCK_PID" 2>/dev/null || true; MOCK_PID=""; fi
USAGE_ARG=(); [[ -f "$OUT/usage.json" ]] && USAGE_ARG=("$OUT/usage.json")
"$PY" "$HERE/summarize_qa.py" "$HYP.eval-results-gpt-4o" "$DATA" \
  "Bamboo memory.keyword + $READER reader (top-$TOPK sessions)" "$OUT/summary.json" "${USAGE_ARG[@]}" $MOCK
