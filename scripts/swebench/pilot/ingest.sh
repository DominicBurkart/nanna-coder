#!/usr/bin/env bash
set -euo pipefail
. "$(dirname "$(readlink -f "$0")")/pilot.env"
cd "$PILOT"
if flock -n state/.lock true; then
    { setsid -w "$SC/service.sh" start && python3 -I "$REC/record.py" recover --shim "$PILOT/shim"; } >&2 ||
        echo "could not remove leftover containers" >&2
fi
args=(--run "$(cat "$PILOT/run-dir")" --state-dir "$PILOT/state")
for d in "$ROOT"/runs/"$RUNID"-*; do [ ! -d "$d" ] || args+=(--scorer-dir "$d"); done
python3 -I "$REC/record.py" ingest "${args[@]}"
if ! flock -n state/.lock true; then
    echo "a sitting is running: ingested only, reports and KPIs not refreshed" >&2
    exit 0
fi
out=report-$(date +%Y%m%dT%H%M%S)-$$
python3 -I "$REC/analyze.py" --run "$(cat run-dir)" --dataset data/pilot.jsonl \
    --manifest "$MANIFEST" --out "$out"
sleep 5
./kpi-export.sh || echo "the KPI export failed; the ingest and $out/report.md are complete" >&2
