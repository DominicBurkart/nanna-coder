#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
[ -z "${FINALIZE_GIT_DIR:-}" ] || export GIT_DIR=$FINALIZE_GIT_DIR
cd "$RUN"
setsid -w "$SC/service.sh" start >&2
mkdir -p "$RUN/state"
if flock -n "$RUN/state/.lock" true; then
  python3 -I -B "$REC/record.py" recover --shim "$RUN/shim" >&2
fi
cd "$RUN/cwd"
NANNA_HARNESS_BIN="$RUN/shim/nanna" exec "$RUN/bin/harness-score" \
  --dataset "$RUN/data/lite.jsonl" --state-dir "$RUN/state" \
  --category nanna_solo --orchestrator-model "$MODEL" \
  --dataset-name SWE-bench/SWE-bench_Lite --run-id "$RUNID" \
  --ollama-url "$URL" --timeout-secs "$BENCH_TIMEOUT_SECS" --max-iterations "$BENCH_MAX_TURNS" \
  --max-workers 1 "$@"
