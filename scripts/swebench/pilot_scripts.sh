#!/usr/bin/env bash
set -euo pipefail
[ -n "${PILOT:-}" ] && [ -f "$PILOT/pilot.env" ] || { echo "source pilot.env of step 1 first" >&2; exit 2; }
templates=$(dirname "$(readlink -f "$0")")/pilot
for name in score.sh ingest.sh kpi-export.sh sittings.sh; do
    cp "$templates/$name" "$PILOT/$name.new"
    chmod +x "$PILOT/$name.new"
    mv "$PILOT/$name.new" "$PILOT/$name"
    echo "wrote $PILOT/$name"
done
