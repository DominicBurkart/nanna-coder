#!/usr/bin/env bash
set -euo pipefail

nanna=$(realpath "${1:?usage: e2e.sh PATH_TO_NANNA}")
here=$(cd "$(dirname "$0")" && pwd)
fixture="$here/../integration/repo"
base_image=docker.io/library/busybox:1.37.0@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028
sentinels=(
  localhost/nanna-coder-harness:latest
  localhost/nanna-coder-ollama:latest
  ghcr.io/dominicburkart/nanna-coder/harness:latest
  ghcr.io/dominicburkart/nanna-coder/ollama:latest
)

work=$(mktemp -d /var/tmp/nanna-dev-image-e2e.XXXXXX)
created_tags=()
built_tags=()
containers=()
volumes_before=$(podman volume ls --format '{{.Name}}')

cleanup() {
  for c in "${containers[@]}"; do podman rm -f -t 0 "$c" >/dev/null 2>&1 || true; done
  for t in "${built_tags[@]}" "${created_tags[@]}"; do podman rmi "$t" >/dev/null 2>&1 || true; done
  for v in $(podman volume ls --format '{{.Name}}' | grep '^nanna-dev-image-' || true); do
    grep -qxF "$v" <<<"$volumes_before" || podman volume rm "$v" >/dev/null 2>&1 || true
  done
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

commit_all() {
  git -C "$1" init -q
  git -C "$1" add -A
  git -C "$1" -c user.name=e2e -c user.email=e2e@example.invalid -c commit.gpgsign=false \
    commit -q --no-verify -m fixture
}

mkdir -p "$work/fixture" "$work/hostile"
cp -r "$fixture/flake.nix" "$fixture/Cargo.toml" "$fixture/Cargo.lock" "$fixture/src" "$fixture/tests" "$work/fixture/"
cp "$here/flake.lock" "$work/fixture/"
cp "$here/flake.lock" "$work/hostile/"
cp "$here/hostile-flake.nix" "$work/hostile/flake.nix"
commit_all "$work/fixture"
commit_all "$work/hostile"
echo 'this is not nix' >"$work/fixture/flake.nix"

echo "== fixture: build, check the tag, exec"
id=$("$nanna" dev-image build --commit HEAD --repo-path "$work/fixture")
tags=$(podman image inspect "$id" --format '{{join .RepoTags " "}}')
built_tags+=("$tags")
commit=$(git -C "$work/fixture" rev-parse HEAD)
[[ "$tags" =~ ^localhost/nanna-dev/[0-9a-f]{16}:$commit$ ]] || fail "unexpected tags: $tags"
container=$(podman run -d --network=none "$id")
containers+=("$container")
podman exec "$container" cargo --version

echo "== hostile flake: sentinel tags, canary credentials"
podman pull -q "$base_image" >/dev/null
declare -A before
for ref in "${sentinels[@]}"; do
  if ! podman image exists "$ref"; then
    podman tag "$base_image" "$ref"
    created_tags+=("$ref")
  fi
  before[$ref]=$(podman image inspect "$ref" --format '{{.Id}}')
done

GITHUB_TOKEN=canary-secret HTTPS_PROXY=http://canary-secret.invalid:9 \
  "$nanna" dev-image build --commit HEAD --repo-path "$work/hostile" >"$work/hostile.id" &
build=$!
builder=
while [ -z "$builder" ]; do
  builder=$(podman ps -q --filter label=nanna.dev-image)
  kill -0 "$build" 2>/dev/null || break
  sleep 1
done
[ -n "$builder" ] || fail "builder container was never observed"
env=$(podman inspect "$builder" --format '{{json .Config.Env}}')
mounts=$(podman inspect "$builder" --format '{{range .Mounts}}{{println .Destination}}{{end}}' | sed '/^$/d' | sort | tr '\n' ' ')
grep -q canary-secret <<<"$env" && fail "host environment reached the builder"
[ "$mounts" = "/nix /src " ] || fail "unexpected builder mounts: $mounts"
wait "$build"

hostile=$(cat "$work/hostile.id")
tags=$(podman image inspect "$hostile" --format '{{join .RepoTags " "}}')
built_tags+=("$tags")
[[ "$tags" =~ ^localhost/nanna-dev/[0-9a-f]{16}:[0-9a-f]{40}$ ]] || fail "unexpected tags: $tags"
for ref in "${sentinels[@]}"; do
  [ "$(podman image inspect "$ref" --format '{{.Id}}')" = "${before[$ref]}" ] || fail "$ref was overwritten"
done
echo OK
