#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
[ $# -ge 3 ] || { echo "usage: $0 RUN_ID PREDICTIONS|gold INSTANCE_ID..." >&2; exit 2; }
run_id=$1 preds=$2
shift 2
[ "$preds" = gold ] || preds=$(readlink -f "$preds")
mkdir -p "$RUNS"
mkdir "$RUNS/$run_id"
cd "$RUNS/$run_id"
start=$(date +%s.%N)
PATH="$SCORER/bin:$PATH" "$VENV/bin/python" -I "$SCORER/run_evaluation_podman.py" \
  --dataset_name "$DATASET" --split test \
  --predictions_path "$preds" --instance_ids "$@" \
  --max_workers "${MAX_WORKERS:-1}" --timeout "${TIMEOUT:-1800}" \
  --run_id "$run_id" --report_dir . 2>&1 | tee harness.log
echo "run_wall_s=$(echo "$(date +%s.%N) - $start" | bc)" | tee -a harness.log
