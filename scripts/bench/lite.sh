#!/usr/bin/env bash
set -euo pipefail
here=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
for v in $(env | grep -o '^GIT_[A-Z0-9_]*'); do unset "$v"; done
exec python3 -I -B "$here/lib/main.py" "$@"
