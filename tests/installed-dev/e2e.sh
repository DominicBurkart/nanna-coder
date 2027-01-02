#!/usr/bin/env bash
set -euo pipefail

port=18435
url=${1:-http://host.containers.internal:$port}
here=$(cd "$(dirname "$0")" && pwd)
root=$here/../..
work=$(mktemp -d /var/tmp/nanna-installed-dev-e2e.XXXXXX)
repo=$work/demo
export TMPDIR=$work/tmp GITHUB_TOKEN=canary-token
mkdir -p "$repo/.devcontainer" "$TMPDIR"
before=$(podman volume ls -q)
server=

fail() {
  echo "FAIL: $*" >&2
  tail -n 40 "$work"/*.err "$work"/*.json "$work/server.log" "$TMPDIR"/nanna-dev-check.* >&2 || true
  exit 1
}

cleanup() {
  [ -z "$server" ] || kill "$server" || true
  local tag volume
  for tag in $(podman images --format '{{.Repository}}:{{.Tag}}' | grep "^localhost/nanna-dev/$key:" || true); do
    podman rmi "$tag" >/dev/null || true
  done
  for volume in $(podman volume ls -q | grep -- "-$key\$" || true); do
    podman volume rm "$volume" >/dev/null || true
  done
  rm -rf "$work"
}

sessions() {
  podman ps -a --format '{{.Names}}' | grep -E '^nanna-dev-[0-9a-f]{16}' || true
  podman volume ls -q | grep -E '^nanna-dev-[0-9a-f]{16}' | grep -vxF "$before" || true
}

settled() {
  local _
  for _ in $(seq 1 60); do
    [ -n "$(sessions)" ] || return 0
    sleep 1
  done
  fail "$1 left: $(sessions)"
}

step_running() {
  podman ps --format '{{.Names}}' | grep -E "^nanna-dev-[0-9a-f]{16}-$1\$" || true
}

delegate() {
  printf '%s' "$1" >"$work/script.json"
  shift
  : >"$work/model.jsonl"
  NANNA_OLLAMA_URL=$url nanna delegate --identity implementer --repo-path "$repo" \
    --audit-model gemma4:e4b --description "change src/lib.rs" "$@"
}

results() {
  jq -rs 'max_by(.messages | length) | .messages[] | select(.role == "tool") | .content' "$work/model.jsonl"
}

offered() {
  jq -r '.tools // [] | .[].function.name' "$work/model.jsonl" | sort -u
}

cp -R "$root/tests/integration/repo/src" "$root/tests/integration/repo/Cargo.toml" \
  "$root/tests/integration/repo/Cargo.lock" "$root/tests/dev-image/flake.lock" "$repo/"
sed 's/^ *pkgs.cacert$/&\n          pkgs.stdenv.cc/' "$root/tests/integration/repo/flake.nix" >"$repo/flake.nix"
grep -qx ' *pkgs.stdenv.cc' "$repo/flake.nix"
echo '{}' >"$repo/.devcontainer/devcontainer.json"
cd "$repo"
git init -q
git remote add origin git@github.com:you/installed-dev.git
git add -A
git -c commit.gpgsign=false -c user.name=t -c user.email=t@example.invalid commit -qm init
key=$(printf '%s' "$repo/.git" | sha256sum | cut -c 1-16)
trap cleanup EXIT

nanna init
card=${NANNA_CONFIG_DIR:-$HOME/.config/nanna}/agents/implementer.toml
sed -i 's/"write_file"/"write_file", "run_command", "run_checks", "cargo_*"/' "$card"
sed -i 's/^max_concurrent = 1$/max_concurrent = 2/' "$card"
grep -qx 'max_concurrent = 2' "$card"

python3 "$root/scripts/ci/scripted_ollama.py" "$port" "$work/script.json" "$work/model.jsonl" \
  >"$work/server.log" 2>&1 &
server=$!
echo '[]' >"$work/script.json"
for _ in $(seq 1 30); do
  curl -fsS --max-time 2 "http://localhost:$port/api/tags" >/dev/null && break
  sleep 1
done

echo "== without an image the task runs, and is offered no cargo tool"
delegate '[]' >/dev/null 2>"$work/err" || fail "$(cat "$work/err")"
cat "$work/err"
grep -qF 'nanna dev-image build --commit HEAD' "$work/err" || fail "the build command was not named"
grep -qx write_file <<<"$(offered)" || fail "no tools were offered"
! offered | grep -E '^(cargo_|run_)' || fail "a tool was offered that cannot work"

echo "== an interrupted build leaves nothing"
nanna dev-image build --commit HEAD 2>"$work/build.err" &
build=$!
until [ -n "$(step_running build)" ]; do
  kill -0 "$build" || fail "$(cat "$work/build.err")"
  sleep 1
done
container=$(step_running build)
! podman inspect "$container" --format '{{json .Config.Env}}' | grep canary || fail "a token reached the builder"
kill -TERM "$build"
status=0
wait "$build" || status=$?
[ "$status" = 143 ] || fail "the interrupted build exited $status"
[ -z "$(sessions)" ] || fail "the interrupted build left $(sessions)"

echo "== build"
id=$(nanna dev-image build --commit HEAD)
[[ $id =~ ^[0-9a-f]{64}$ ]] || fail "not an image ID: $id"
settled "the build"

echo "== the model gets the real type error, then a passing test and build"
steps=$(jq -n --rawfile lib "$repo/src/lib.rs" --rawfile limits "$here/limits.rs" '
  [["write_file", {path: "src/lib.rs", content: "pub fn fibonacci(_: usize) -> Vec<u64> {\n    let wrong: u64 = \"text\";\n    vec![wrong]\n}\n"}],
   ["cargo_check", {}],
   ["write_file", {path: "src/lib.rs", content: $lib}],
   ["write_file", {path: "tests/limits.rs", content: $limits}],
   ["cargo_test", {test_filter: "a_check_is_confined"}],
   ["cargo_build", {package: "fibonacci-example", release: "true"}],
   ["git_status", {}]]')
delegate "$steps" --patch >"$work/task.patch" 2>"$work/task.err" || fail "the task failed"
results
grep -qF 'error[E0308]: mismatched types' <<<"$(results)" || fail "the type error did not reach the model"
grep -qF 'test a_check_is_confined ... ok' <<<"$(results)" || fail "the test did not run and pass"
[ "$(results | grep -c '"success": *true\|\\"success\\": *true')" -ge 2 ] || fail "cargo_test and cargo_build did not both succeed"
[ "$(offered | grep -E '^(cargo_|run_)' | tr '\n' ' ')" = "cargo_build cargo_check cargo_test " ] \
  || fail "offered: $(offered)"
grep -qF 'tests/limits.rs' "$work/task.patch" || fail "the patch lacks the change"
! grep -E '^diff .*(target/|written-by-a-check)' "$work/task.patch" || fail "a check changed the patch"
settled "the task"

echo "== a forged request is refused, and TERM leaves nothing"
slow='[["write_file", {"path": "tests/slow.rs", "content": "#[test]\nfn slow() { std::thread::sleep(std::time::Duration::from_secs(20)); }\n"}], ["cargo_test", {"test_filter": "slow"}]]'
delegate "$slow" >"$work/slow.json" 2>"$work/slow.err" &
task=$!
until [ -n "$(step_running check)" ]; do
  kill -0 "$task" || fail "$(cat "$work/slow.err")"
  sleep 0.2
done
check=$(step_running check)
session=${check%-check}
podman exec "$session" /bin/sh -c \
  'printf "%s\n" "$1" >/run/nanna-dev/requests' sh \
  "00000000000000000000000000000000 cargo-check x --privileged"
kill -TERM "$(pgrep -P "$task" || echo "$task")"
wait "$task" || true
settled "the signalled task"
grep -rqF 'refused a malformed request' "$TMPDIR" || fail "the forged request was not refused"
grep -qF 'test slow ... ok' <<<"$(results)" || fail "the signalled task did not finish"

echo "== an MCP session"
rm -f "$TMPDIR"/nanna-dev-check.*
NANNA_OLLAMA_URL=$url python3 "$here/mcp_client.py" "$repo" "$work/script.json" \
  "$work/model.jsonl" "$work/mcp.err" || fail "the MCP session failed"
settled "the MCP session"
! cat "$TMPDIR"/nanna-dev-check.* 2>/dev/null | grep . || fail "the checks logged an error"
echo OK
