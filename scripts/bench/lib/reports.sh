#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
cd "$RUN"
mkdir -p logs
shopt -s nullglob
dirs=("$ROOT"/runs/"$RUNID"-*)
[ ${#dirs[@]} -gt 0 ] || { echo "no scorer runs to report" >&2; exit 1; }
"$ROOT/venv/bin/python" -I "$SC/merge_reports.py" --bench lite --manifest "$MANIFEST" \
  "$ROOT/data/swebench_lite_test.jsonl" "${dirs[@]}" | tee logs/merged.json
"$ROOT/venv/bin/python" -I "$SC/audit.py" "$ROOT/data/swebench_lite_test.jsonl" \
  "${dirs[@]}" | tee logs/audit.json
