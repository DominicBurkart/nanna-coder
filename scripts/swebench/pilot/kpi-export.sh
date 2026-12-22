#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$(readlink -f "$0")")/pilot.env"
cd "$PILOT"
args=(--data "$PILOT/kpi" --dataset "$KPI_DATASET" --run-id "$RUNID"
    --archive "$(cat run-dir)" --manifest "$MANIFEST" --state-dir "$PILOT/state"
    --scorer-version swebench-5.0.2)
[ ! -s logs/audit.json ] || args+=(--audit logs/audit.json)
for d in "$ROOT"/runs/"$RUNID"-*; do [ ! -d "$d" ] || args+=(--scorer-dir "$d"); done
[ ! -f "$ROOT/runs/pull_times.tsv" ] || args+=(--pull-times "$ROOT/runs/pull_times.tsv")
for f in report-*/features.jsonl; do [ ! -f "$f" ] || features=$f; done
[ -z "${features:-}" ] || args+=(--features "$features")
[ "${ACCEPT_AMBIGUOUS:-0}" != 1 ] || args+=(--accept-ambiguous)
python3 -I "$KPI" export "${args[@]}" "$@"
python3 -I "$KPI" report --dataset "$KPI_DATASET" --out "kpi-page-$(date +%Y%m%dT%H%M%S)"
