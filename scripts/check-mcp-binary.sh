#!/usr/bin/env bash
set -euo pipefail

claude_json="${HOME}/.claude.json"
server=nanna
repo="$(cd "$(dirname "$0")/.." && pwd)"
paths=(harness image-builder model nanna-effects Cargo.toml Cargo.lock)

while [ $# -gt 0 ]; do
  case "$1" in
    --claude-json) claude_json=$2; shift 2 ;;
    --server) server=$2; shift 2 ;;
    --repo) repo=$2; shift 2 ;;
    *) echo "usage: $0 [--claude-json FILE] [--server NAME] [--repo DIR]" >&2; exit 2 ;;
  esac
done

command=$(jq -r --arg s "$server" '.mcpServers[$s].command // empty' "$claude_json")
if [ -z "$command" ]; then
  echo "check-mcp-binary: no mcpServers.$server.command in $claude_json" >&2
  exit 2
fi
if [ ! -x "$command" ]; then
  echo "check-mcp-binary: $command is not executable or does not exist" >&2
  exit 2
fi

version=$("$command" --version 2>/dev/null) || {
  echo "check-mcp-binary: $command --version failed (binary predates version reporting)" >&2
  exit 2
}
built=$(printf '%s\n' "$version" | sed -n 's/.*(\([0-9a-f]\{40\}\)\(-dirty\)\{0,1\}).*/\1/p')
dirty=0
case "$version" in *-dirty\)*) dirty=1 ;; esac
if [ -z "$built" ]; then
  echo "check-mcp-binary: no git revision embedded in: $version" >&2
  exit 2
fi

if [ "$dirty" = 1 ]; then
  echo "stale: $command was built from a dirty tree at ${built:0:12}; rebuild from a clean checkout" >&2
  exit 1
fi

head=$(git -C "$repo" rev-parse HEAD)
if [ "$built" = "$head" ]; then
  echo "fresh: $command built at HEAD ${head:0:12}"
  exit 0
fi
if ! git -C "$repo" cat-file -e "$built^{commit}" 2>/dev/null; then
  echo "stale: $command built at ${built:0:12}, unknown to $repo" >&2
  exit 1
fi
if git -C "$repo" diff --quiet "$built" HEAD -- "${paths[@]}" 2>/dev/null; then
  echo "fresh: $command built at ${built:0:12}; no build input changed since HEAD ${head:0:12}"
  exit 0
fi
count=$(git -C "$repo" rev-list --count "$built..HEAD" -- "${paths[@]}" 2>/dev/null || echo "?")
echo "stale: $command built at ${built:0:12}, HEAD ${head:0:12}, $count commits touch build inputs since" >&2
exit 1
