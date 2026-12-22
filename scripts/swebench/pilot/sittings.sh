#!/usr/bin/env bash
set -euo pipefail
here=$(dirname "$(readlink -f "$0")")
. "$here/pilot.env"
exec python3 -I "$SC/sittings.py" --pilot "$here"
