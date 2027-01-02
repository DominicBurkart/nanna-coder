#!/usr/bin/env bash
set -euo pipefail

out=${1:?usage: render_wrapper.sh OUTPUT}
installer=$(cd "$(dirname "$0")/.." && pwd)/install.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/shim" "$work/home"
printf '#!/bin/sh\nexit 0\n' >"$work/shim/podman"
chmod +x "$work/shim/podman"
(cd / && env -i PATH="$work/shim:/usr/bin:/bin" HOME="$work/home" NANNA_SKIP_PODMAN_MACHINE=1 \
  bash "$installer" --no-pull --no-start --yes --no-claude-mcp </dev/null >/dev/null)
cp "$work/home/.local/bin/nanna" "$out"
