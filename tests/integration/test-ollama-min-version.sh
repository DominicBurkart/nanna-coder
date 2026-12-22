#!/usr/bin/env bash
set -euo pipefail

MIN_VERSION="${NANNA_MIN_OLLAMA_VERSION:-0.40.0}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
LOCK="${NANNA_FLAKE_LOCK:-$ROOT/flake.lock}"

rev=$(jq -r '.nodes["nixpkgs-ollama"].locked.rev' "$LOCK")

locked=$(nix eval --raw "github:NixOS/nixpkgs/${rev}#ollama.version")

if [[ "$(printf '%s\n%s\n' "$MIN_VERSION" "$locked" | sort -V | head -n1)" != "$MIN_VERSION" ]]; then
  echo "FAIL: flake.lock nixpkgs-ollama ($rev) provides ollama $locked, need >= $MIN_VERSION (older servers reject gemma4 manifests with HTTP 412; issue #615)"
  exit 1
fi

echo "PASS: ollama $locked >= $MIN_VERSION"
