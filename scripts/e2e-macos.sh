#!/usr/bin/env bash
set -euo pipefail

model_bytes=6583656264
root=$(cd "$(dirname "$0")/.." && pwd)
current="preflight"
pid=""
work=""
tmp=""

step() { current=$1; printf '\n=== %s\n' "$current"; }
fail() { printf 'FAIL [%s] %s\n' "$current" "$*" >&2; exit 1; }
cleanup() {
  status=$?
  [[ $status -eq 0 ]] || printf 'FAIL [%s] exit %s\n' "$current" "$status" >&2
  [[ -z "$pid" ]] || kill "$pid" 2>/dev/null || true
  [[ -z "$work" ]] || rm -rf "$work"
  [[ -z "$tmp" ]] || rm -rf "$tmp"
}
trap cleanup EXIT

step "preflight"
[[ $(uname -s) == Darwin ]] || fail "this script runs on macOS only"
[[ ${NANNA_E2E_DISPOSABLE_HOST:-} == 1 ]] \
  || fail "it replaces nanna-coder-pod; set NANNA_E2E_DISPOSABLE_HOST=1 to allow that"
command -v python3 >/dev/null || fail "python3 is required for the fake Ollama"
git --version >/dev/null || fail "git is required (xcode-select --install)"

work=$(mktemp -d "$HOME/nanna e2e.XXXXXX")
tmp=$(mktemp -d)
export NANNA_BIN_DIR="$work/bin" NANNA_CONFIG_DIR="$work/config"
nanna="$NANNA_BIN_DIR/nanna"

step "install"
/bin/bash "$root/scripts/install.sh" --yes --skip-model-pull --no-claude-mcp "$@" </dev/null 2>&1 \
  | tee "$tmp/install.log" || fail "install.sh exited non-zero"
! grep -q 'nanna init failed' "$tmp/install.log" || fail "install.sh could not run nanna init"
[[ -n $(ls -A "$NANNA_CONFIG_DIR" 2>/dev/null) ]] || fail "install left $NANNA_CONFIG_DIR empty"
[[ -x "$nanna" ]] || fail "no nanna command at $nanna"

step "podman machine"
command -v podman >/dev/null || fail "podman is not on PATH"
podman info >/dev/null || fail "podman info failed; the machine is not usable"
memory=$(podman machine inspect --format '{{.Resources.Memory}}')
[[ $((memory * 1048576)) -gt $model_bytes ]] \
  || fail "machine has $memory MiB; the default model's weights need more than $((model_bytes / 1048576))"

step "images match the machine architecture"
host_arch=$(podman info --format '{{.Host.Arch}}')
harness=$(sed -n 's/^image=//p' "$nanna")
ollama=$(podman inspect ollama-service --format '{{.Image}}')
for image in "$harness" "$ollama"; do
  arch=$(podman image inspect "$image" --format '{{.Architecture}}')
  [[ "$arch" == "$host_arch" ]] || fail "$image is $arch but the machine is $host_arch"
done

step "ollama answers on the Mac"
curl -fsS --max-time 10 http://localhost:11434/api/tags >/dev/null || fail "no answer on localhost:11434"

step "fake ollama"
mkdir "$tmp/fake"
cat >"$tmp/fake/ollama.py" <<'PY'
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def answer(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.answer({"models": []})

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not request.get("tools"):
            message = {"role": "assistant", "content": '{"verdict":"allow"}'}
        elif any(m["role"] == "tool" for m in request["messages"]):
            message = {"role": "assistant", "content": "done"}
        else:
            call = {"name": "write_file", "arguments": {"path": "src/lib.rs", "content": "pub fn add() {}\npub fn sub() {}\n"}}
            message = {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}
        self.answer({"model": request.get("model"), "message": message, "done": True})


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(sys.argv[1], "w") as out:
    out.write(str(server.server_address[1]))
server.serve_forever()
PY
python3 -I "$tmp/fake/ollama.py" "$tmp/fake/port" >"$tmp/fake/log" 2>&1 &
pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
  [[ -s "$tmp/fake/port" ]] && break
  sleep 1
done
[[ -s "$tmp/fake/port" ]] || fail "the fake Ollama did not start"
port=$(cat "$tmp/fake/port")

step "a container reaches the Mac"
podman run --rm --pod nanna-coder-pod "$harness" /bin/bash -c "exec 3<>/dev/tcp/host.containers.internal/$port" \
  || fail "host.containers.internal:$port is unreachable from a container"
podman run --rm --network=host "$harness" /bin/bash -c "exec 3<>/dev/tcp/host.containers.internal/$port" \
  || fail "host.containers.internal:$port is unreachable without a pod"

make_repo() {
  mkdir -p "$1/src"
  printf 'pub fn add() {}\n' >"$1/src/lib.rs"
  git -C "$1" init -q
  git -C "$1" remote add origin git@github.com:you/demo.git
  git -C "$1" add -A
  git -C "$1" -c commit.gpgsign=false -c user.name=t -c user.email=t@example.invalid commit -qm init
}

for repo in "$work/demo repo" "$tmp/demo"; do
  step "nanna init in $repo"
  make_repo "$repo"
  cd "$repo"
  rm -rf "$NANNA_CONFIG_DIR"
  /bin/bash "$nanna" init </dev/null || fail "nanna init exited non-zero"
  [[ -n $(ls -A "$NANNA_CONFIG_DIR" 2>/dev/null) ]] \
    || fail "init wrote nothing to $NANNA_CONFIG_DIR on the Mac"

  step "delegate from $repo"
  NANNA_OLLAMA_URL="http://localhost:$port" /bin/bash "$nanna" delegate \
    --identity implementer --repo-path "$repo" --audit-model gemma4:e4b --patch \
    --description "add a sub function to src/lib.rs" </dev/null >"$tmp/task.patch" \
    || fail "delegate exited non-zero"
  head -1 "$tmp/task.patch" | grep -q '^diff --git ' || fail "delegate did not print a patch"

  step "git apply in $repo"
  git -C "$repo" apply --check "$tmp/task.patch" || fail "the patch does not apply"
  git -C "$repo" apply "$tmp/task.patch" || fail "git apply failed"
  grep -q 'pub fn sub' "$repo/src/lib.rs" || fail "the change is missing after git apply"
  cd "$root"
done

printf '\nPASS macOS end to end\n'
