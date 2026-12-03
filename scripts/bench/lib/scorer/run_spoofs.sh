#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
tag=${1:-$(date +%Y%m%d-%H%M%S)}
preds=$RUNS/spoofs-$tag
"$VENV/bin/python" -I "$SCORER/make_spoof.py" "$DATASET" "$preds"
for file in "$preds"/*.jsonl; do
  name=$(basename "$file" .jsonl)
  run=spoof-$name-$tag
  "$SCORER/evaluate.sh" "$run" "$file" django__django-15127 >/dev/null
  echo "== $name"
  "$VENV/bin/python" -I "$SCORER/audit.py" "$DATASET" "$RUNS/$run"
done
