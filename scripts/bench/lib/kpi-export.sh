#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
cd "$RUN"
shopt -s nullglob
args=(--data "$RUN/kpi" --dataset "$KPI_DATASET" --run-id "$RUNID"
  --archive "$(cat run-dir)" --manifest "$MANIFEST" --state-dir "$RUN/state"
  --scorer-version swebench-5.0.2 --limits "$RUN/limits.json")
[ ! -s logs/audit.json ] || args+=(--audit logs/audit.json)
for d in "$ROOT"/runs/"$RUNID"-*; do args+=(--scorer-dir "$d"); done
[ ! -f "$ROOT/runs/pull_times.tsv" ] || args+=(--pull-times "$ROOT/runs/pull_times.tsv")
for f in reports/report-*/features.jsonl; do features=$f; done
[ -z "${features:-}" ] || args+=(--features "$features")
[ "${ACCEPT_AMBIGUOUS:-0}" != 1 ] || args+=(--accept-ambiguous)
mode=${1:-export}
[ $# -eq 0 ] || shift
exec python3 -I -B "$KPI" "$mode" "${args[@]}" "$@"
