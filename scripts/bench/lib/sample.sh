#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
kind=$1
shift
args=(--data "$RUN/kpi" --run-id "$RUNID" --kind "$kind" --model "$MODEL"
  --ollama-url "$URL" --agent-bin "$RUN/bin/nanna" --archive "$RUN/state"
  --agent-container 'nanna-swe-*' --podman "podman --remote --url unix://$SOCK")
[ ! -s "$RUN/run-dir" ] || args+=(--archive "$(cat "$RUN/run-dir")")
[ ! -s "$RUN/ollama.cgroup" ] || args+=(--ollama-cgroup "$(cat "$RUN/ollama.cgroup")")
exec python3 -I -B "$KPI" sit "${args[@]}" -- "$@"
