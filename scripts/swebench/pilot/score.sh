#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$(readlink -f "$0")")/pilot.env"
[ -z "${PILOT_GIT_DIR:-}" ] || export GIT_DIR=$PILOT_GIT_DIR
setsid -w "$SC/service.sh" start >&2
mkdir -p "$PILOT/state"
if flock -n "$PILOT/state/.lock" true; then
    python3 -I "$REC/record.py" recover --shim "$PILOT/shim" >&2
fi
cd "$PILOT/cwd"
NANNA_HARNESS_BIN="$PILOT/shim/nanna" exec "$PILOT/bin/harness-score" \
    --dataset "$PILOT/data/pilot.jsonl" --state-dir "$PILOT/state" \
    --category nanna_solo --orchestrator-model "$MODEL" \
    --dataset-name SWE-bench/SWE-bench_Lite --run-id "$RUNID" \
    --ollama-url "$URL" --timeout-secs 604800 --max-iterations 200 \
    --max-workers 1 "$@"
