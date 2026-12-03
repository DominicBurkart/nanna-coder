#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
here=$(dirname "$(readlink -f "$0")")
cd "$RUN"
if flock -n state/.lock true; then
  { setsid -w "$SC/service.sh" start && python3 -I -B "$REC/record.py" recover --shim "$RUN/shim"; } >&2 ||
    echo "could not remove leftover containers" >&2
fi
args=(--run "$(cat "$RUN/run-dir")" --state-dir "$RUN/state")
for d in "$ROOT"/runs/"$RUNID"-*; do [ ! -d "$d" ] || args+=(--scorer-dir "$d"); done
python3 -I -B "$REC/record.py" ingest "${args[@]}"
if ! flock -n state/.lock true; then
  echo "a sitting is running: ingested only, reports and KPIs not refreshed" >&2
  exit 0
fi
out=reports/report-$(date +%Y%m%dT%H%M%S)-$$
mkdir -p reports
python3 -I -B "$REC/analyze.py" --run "$(cat run-dir)" --dataset data/lite.jsonl \
  --manifest "$MANIFEST" --out "$out"
