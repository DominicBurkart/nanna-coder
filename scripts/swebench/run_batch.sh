#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
[ $# -eq 3 ] || { echo "usage: $0 RUN_ID PREDICTIONS|gold BATCH_FILE" >&2; exit 2; }
run_id=$1 preds=$2 batch=$(readlink -f "$3")
[ "$preds" = gold ] || preds=$(readlink -f "$preds")
mapfile -t ids < <(sed -E 's#^.*sweb\.eval\.x86_64\.##; s#:latest$##; s#_1776_#__#' "$batch")
if [ "$preds" != gold ]; then
  selected=$("$VENV/bin/python" -I -c 'import json,sys; have={json.loads(l)["instance_id"] for l in open(sys.argv[1])}; print(*[i for i in sys.argv[2:] if i in have], sep="\n")' "$preds" "${ids[@]}")
  ids=()
  [ -z "$selected" ] || mapfile -t ids <<<"$selected"
fi
if [ ${#ids[@]} -eq 0 ]; then
  echo "no predictions for any instance in $batch; nothing to do"
  exit 0
fi
free=$(df -B1 --output=avail "$ROOT" | tail -1)
floor=$((free - ${BATCH_BUDGET_BYTES:-35000000000}))
[ "$floor" -ge 40000000000 ] || floor=40000000000
OUT=$RUNS/pull_times.tsv BUDGET_BYTES=1000000000000000 MIN_FREE_BYTES=$floor "$SCORER/pull_images.sh" "$batch"
"$SCORER/evaluate.sh" "$run_id" "$preds" "${ids[@]}"
if [ "${KEEP_IMAGES:-0}" != 1 ]; then
  while read -r key; do podman_api rmi "docker.io/$key"; done <"$batch"
fi
