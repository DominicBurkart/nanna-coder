#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
mkdir -p "$DATA" "$RUNS"
[ -x "$VENV/bin/python" ] || uv venv -q --python 3.12.8 "$VENV"
uv pip sync -q --python "$VENV/bin/python" "$SCORER/requirements.lock"
[ -f "$DATASET" ] || "$VENV/bin/python" -I "$SCORER/download_dataset.py" "$BENCH" "$DATASET"
"$VENV/bin/python" -I "$SCORER/benchmarks.py" verify "$BENCH" "$DATASET"
if [ -n "${MANIFEST:-}" ]; then
  INSTANCES=$("$VENV/bin/python" -I "$SCORER/benchmarks.py" ids "$MANIFEST")
fi
"$VENV/bin/python" -I "$SCORER/image_names.py" "$DATASET" $INSTANCES >"$ROOT/image_manifest.txt"
cat "$ROOT/image_manifest.txt"
