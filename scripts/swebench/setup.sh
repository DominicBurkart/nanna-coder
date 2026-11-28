#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
mkdir -p "$DATA" "$RUNS"
[ -x "$VENV/bin/python" ] || uv venv -q --python 3.12.8 "$VENV"
uv pip sync -q --python "$VENV/bin/python" "$SCORER/requirements.lock"
[ -f "$DATASET" ] || "$VENV/bin/python" -I "$SCORER/download_dataset.py" "$DATASET"
echo "faf8fab974e851c5065a84d2a46e6c77ab99143d2f3d0a9922c81105514403dd  $DATASET" | sha256sum -c -
"$VENV/bin/python" -I "$SCORER/image_names.py" "$DATASET" $INSTANCES >"$ROOT/image_manifest.txt"
cat "$ROOT/image_manifest.txt"
