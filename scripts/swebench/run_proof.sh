#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
[ -n "$INSTANCES" ] || { echo "set INSTANCES to the ids to run the controls on" >&2; exit 2; }
tag=${1:-$(date +%Y%m%d-%H%M%S)}
preds=$RUNS/predictions-$tag
"$VENV/bin/python" -I "$SCORER/make_predictions.py" "$DATASET" "$preds" $INSTANCES
check() { "$VENV/bin/python" -I "$SCORER/check_report.py" "$RUNS/$1"/*."$1".json "$2" $INSTANCES; }
failed=()
for kind in gold wrong unappliable empty; do
  run=$kind-$tag
  if [ "$kind" = gold ]; then p=gold; else p=$preds/$kind.jsonl; fi
  "$SCORER/evaluate.sh" "$run" "$p" $INSTANCES
  case $kind in
    gold) expect=resolved ;;
    wrong) expect=unresolved ;;
    unappliable) expect=error ;;
    empty) expect=empty ;;
  esac
  check "$run" "$expect" || failed+=("$kind")
  "$VENV/bin/python" -I "$SCORER/timings.py" "$RUNS/$run" | tee "$RUNS/$run/timings.txt"
done
if [ ${#failed[@]} -gt 0 ]; then echo "FAILED: ${failed[*]}"; exit 1; fi
echo "ALL EXPECTATIONS MET"
