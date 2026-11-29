#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
[ $# -eq 3 ] || { echo "usage: $0 RUN_ID PREDICTIONS|gold BATCH_FILE" >&2; exit 2; }
run_id=$1 preds=$2 batch=$(readlink -f "$3")
[ "$preds" = gold ] || preds=$(readlink -f "$preds")
ids=()
while read -r key; do ids+=("$(instance_of "$key")"); done <"$batch"
if [ "$preds" != gold ]; then
  selected=$("$VENV/bin/python" -I -c 'import json,sys; have={json.loads(l)["instance_id"] for l in open(sys.argv[1])}; print(*[i for i in sys.argv[2:] if i in have], sep="\n")' "$preds" "${ids[@]}")
  ids=()
  [ -z "$selected" ] || mapfile -t ids <<<"$selected"
fi
if [ ${#ids[@]} -eq 0 ]; then
  echo "no predictions for any instance in $batch; nothing to do"
  exit 0
fi
declare -A key_of
while read -r key; do key_of[$(instance_of "$key")]=$key; done <"$batch"
shared=() isolated=()
for id in "${ids[@]}"; do
  if is_isolated "$id"; then isolated+=("$id"); else shared+=("$id"); fi
done
if [ ${#shared[@]} -gt 0 ]; then
  keys=()
  while read -r key; do
    is_isolated "$(instance_of "$key")" || keys+=("$key")
  done <"$batch"
  mkdir -p "$RUNS"
  listing=$(mktemp "$RUNS/.batch.XXXXXX")
  trap 'rm -f "$listing"' EXIT
  printf '%s\n' "${keys[@]}" >"$listing"
  free=$(df -B1 --output=avail "$ROOT" | tail -1)
  floor=$((free - ${BATCH_BUDGET_BYTES:-35000000000}))
  [ "$floor" -ge 40000000000 ] || floor=40000000000
  OUT=$RUNS/pull_times.tsv BUDGET_BYTES=1000000000000000 MIN_FREE_BYTES=$floor "$SCORER/pull_images.sh" "$listing"
  "$SCORER/evaluate.sh" "$run_id" "$preds" "${shared[@]}"
  if [ "${KEEP_IMAGES:-0}" != 1 ]; then
    for key in "${keys[@]}"; do podman_api rmi "docker.io/$key"; done
  fi
fi
for id in "${isolated[@]}"; do
  name=$run_id
  [ ${#ids[@]} -eq 1 ] || name=$run_id-$id
  KEEP_IMAGES=${KEEP_IMAGES:-0} "$SCORER/isolated.sh" score "$name" "$preds" "${key_of[$id]}" "$id"
done
