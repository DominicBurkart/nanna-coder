#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
BUDGET_BYTES=${BUDGET_BYTES:-30000000000}
MIN_FREE_BYTES=${MIN_FREE_BYTES:-40000000000}
OUT=${OUT:-$RUNS/pull_times.tsv}
mkdir -p "$(dirname "$OUT")"
[ -f "$OUT" ] || printf 'image\twall_s\tuser_images_bytes_after\n' >"$OUT"
total() { podman_api images --filter 'reference=docker.io/swebench/*' --format json | "$VENV/bin/python" -I -c 'import json,sys; print(sum(i["Size"] for i in json.load(sys.stdin)))'; }
while read -r key; do
  ref=docker.io/$key
  if is_isolated "$(instance_of "$key")"; then
    OUT=$OUT "$SCORER/isolated.sh" fetch "$key" </dev/null
    continue
  fi
  if podman_api image exists "$ref"; then echo "present $ref"; continue; fi
  [ "$(total)" -lt "$BUDGET_BYTES" ] || { echo "image budget reached" >&2; exit 1; }
  [ "$(df -B1 --output=avail "$ROOT" | tail -1)" -gt "$MIN_FREE_BYTES" ] || { echo "free disk below floor" >&2; exit 1; }
  start=$(date +%s.%N)
  podman_api pull -q "$ref"
  end=$(date +%s.%N)
  printf '%s\t%s\t%s\n' "$ref" "$(echo "$end - $start" | bc)" "$(total)" | tee -a "$OUT"
done <"${1:-$ROOT/image_manifest.txt}"
