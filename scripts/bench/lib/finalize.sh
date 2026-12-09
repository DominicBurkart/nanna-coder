#!/usr/bin/env bash
set -euo pipefail
. "$BENCH_RUN_DIR/run.env"
here=$(dirname "$(readlink -f "$0")")
FINALIZE_GIT_DIR="$BENCH_GIT_DIR" PATH="$SC/finalize:$PATH" KEEP_IMAGES="${KEEP_IMAGES:-0}" exec "$here/score.sh" --finalize "$@"
