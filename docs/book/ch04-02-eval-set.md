# Building an eval set

Nanna has no command that scores a configuration on your repository. This page
is a recipe: replay changes you have already made and check the results with
your own tests.

## Write cases

Pick five to ten small commits. Each case is a directory with three files:

- `base`: the commit before the change;
- `task`: the request, written as you would have written it then;
- `check`: a script that exits 0 if the work is acceptable.

The check runs code a model wrote, so run it in a container:

Filename: cases/add-sub/check

```bash
podman run --rm --network=none -v "$PWD":/work:Z -w /work \
  docker.io/library/rust:1 cargo test --offline
```

This image works only for crates without external dependencies. Otherwise use
an image that already contains them.

## Run them

Filename: replay.sh

```bash
#!/usr/bin/env bash
set -euo pipefail

repo=$(realpath "$1")
cases=$(realpath "$2")
identity=$3
mkdir -p "$4"
out=$(realpath "$4")

for case in "$cases"/*/; do
  name=$(basename "$case")
  base=$(cat "$case/base")
  verdict=error
  if nanna delegate --identity "$identity" --repo-path "$repo" --branch "$base" \
    --description "$(cat "$case/task")" >"$out/$name.json" 2>"$out/$name.log"; then
    verdict=fail
    jq -r '.content[0].text | fromjson? | .changes_patch // empty' \
      "$out/$name.json" >"$out/$name.patch"
    if [ -s "$out/$name.patch" ]; then
      tree=$(mktemp -d)
      git -C "$repo" worktree add -q --detach "$tree" "$base"
      if git -C "$tree" apply "$out/$name.patch" &&
        (cd "$tree" && bash "$case/check") >>"$out/$name.log" 2>&1; then
        verdict=pass
      fi
      git -C "$repo" worktree remove --force "$tree"
    fi
  fi
  cost=$(jq -r '.content[0].text | fromjson? |
    [.iterations, .token_usage.total_tokens, .wall_time_ms] | @tsv' "$out/$name.json")
  printf '%s\t%s\t%s\n' "$name" "$verdict" "$cost"
done
```

```console
$ bash replay.sh /path/to/repo cases implementer results/baseline
```

Each line is the case, the verdict, iterations, tokens and milliseconds.
`error` means no result came back; read the `.log` file.

## Compare

Run each case at least three times, because the same model can succeed once and
fail the next. Keep the check scripts and the auditor model fixed.

To try another model, copy your config directory, change `model` in the card,
and set `NANNA_CONFIG_DIR` to the copy. `--model` cannot override a card.

## Evaluate the auditor

From a nanna-coder clone, with a `nanna` built from source, this scores a model on the shipped spawn cases. It
exits 1 if the model allows something it should refuse.

```console
$ nanna auditor eval --model gemma4:e4b
```

It runs every case several times, so it takes a long while on slow hardware.

Next: [Troubleshooting](ch04-03-troubleshooting.md)
