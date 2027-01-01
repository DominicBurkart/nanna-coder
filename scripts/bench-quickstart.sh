#!/usr/bin/env bash
set -euo pipefail

usage="usage: bench-quickstart.sh NANNA OLLAMA_URL MODEL [RUNS]"
nanna=$(realpath "${1:?$usage}")
url=${2:?$usage}
model=${3:?$usage}
runs=${4:-3}
if ! command -v cargo >/dev/null; then
  echo "bench-quickstart.sh: cargo is needed to test the patches" >&2
  exit 1
fi

work=$(mktemp -d "${TMPDIR:-/var/tmp}/nanna-bench.XXXXXX")
trap 'rm -rf "$work"' EXIT

export NANNA_OLLAMA_URL=$url NANNA_MODEL=$model
export NANNA_CONFIG_DIR=$work/config
export NANNA_QUEUE_PATH=$work/state/queue.jsonl
export NANNA_DELEGATIONS_PATH=$work/state/delegations.jsonl

demo=$work/demo
mkdir -p "$demo/src"
printf '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n' >"$demo/Cargo.toml"
printf 'pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n' >"$demo/src/lib.rs"
git -C "$demo" init -q -b main
git -C "$demo" remote add origin git@github.com:you/demo.git
git -C "$demo" add -A
git -C "$demo" -c user.name=bench -c user.email=bench@example.invalid -c commit.gpgsign=false \
  commit -q -m init
(cd "$demo" && "$nanna" init >/dev/null)

printf 'run\tverdict\ttotal_secs\ttask_secs\tbefore_task_secs\n'
for run in $(seq "$runs"); do
  rm -f "$NANNA_DELEGATIONS_PATH"
  verdict=error
  start=$SECONDS
  if "$nanna" delegate --identity implementer --repo-path "$demo" --patch \
    --description "Add a public function sub(a: i32, b: i32) -> i32 to src/lib.rs that returns a - b." \
    >"$work/patch" 2>"$work/run.log"; then
    verdict=fail
  fi
  total_ms=$(((SECONDS - start) * 1000))
  if [ "$verdict" = fail ]; then
    rm -rf "$work/check"
    git clone -q "$demo" "$work/check"
    if git -C "$work/check" apply "$work/patch" 2>>"$work/run.log"; then
      printf '\n#[test]\nfn bench_sub() {\n    assert_eq!(demo::sub(7, 9), -2);\n}\n' >"$work/bench_sub.rs"
      mkdir -p "$work/check/tests"
      cp "$work/bench_sub.rs" "$work/check/tests/"
      if (cd "$work/check" && cargo test -q >>"$work/run.log" 2>&1); then
        verdict=pass
      fi
    fi
    if [ "$verdict" = fail ]; then
      tail -n 15 "$work/run.log" >&2
    fi
  else
    tail -n 5 "$work/run.log" >&2
    if grep -q 'spawn refused' "$work/run.log"; then
      verdict=refused
    fi
  fi
  task_ms=
  if [ -f "$NANNA_DELEGATIONS_PATH" ]; then
    task_ms=$(sed -n 's/.*"wall_time_ms":\([0-9]*\).*/\1/p' "$NANNA_DELEGATIONS_PATH" | tail -n 1)
  fi
  if [ -n "$task_ms" ]; then
    printf '%s\t%s\t%s\t%s\t%s\n' "$run" "$verdict" \
      $((total_ms / 1000)) $((task_ms / 1000)) $(((total_ms - task_ms) / 1000))
  else
    printf '%s\t%s\t%s\t-\t-\n' "$run" "$verdict" $((total_ms / 1000))
  fi
done
