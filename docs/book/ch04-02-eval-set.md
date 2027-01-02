# Building an eval set

`nanna eval` replays changes you have already made under one of your identity
cards, checks each patch with your own tests and records what it cost.

You need:

- Podman or Docker, and a `nanna`
  [built from source](ch01-02-installation.md#build-from-source-instead). The
  installed command can start containers only for
  [`delegate`, `mcp-serve` and `dev-image build`](ch03-05-containers-and-checks.md).
- A card with `max_effect = "workspace"` or lower. Every case runs several
  times, so a card that may push or open pull requests is refused.

## Write cases

Pick five to ten small commits. Each case is a directory with three files:

- `base`: the commit before the change;
- `task`: the request, written as you would have written it then;
- `check`: a script that exits 0 if the work is acceptable.

For a case called `add-sub`, made from a commit of yours:

```console
$ mkdir -p cases/add-sub
$ git -C /path/to/repo rev-parse <commit>^ > cases/add-sub/base
$ echo 'Add a sub function to src/lib.rs.' > cases/add-sub/task
```

The check has to bring its own test, because the tests your commit added are
not in `base`. Write one that fails without the change:

Filename: cases/add-sub/check

```bash
#!/bin/sh
mkdir -p tests
cat > tests/eval_sub.rs <<'END'
#[test]
fn subtracts() {
    assert_eq!(your_crate::sub(5, 3), 2);
}
END
cargo test --offline
```

Only `check` is copied into the container. It runs from the root of a fresh
clone of the repository at `base`, with the task's patch applied. The container
has no network, and checks never run on your host.

The image must hold `sleep` and everything the check needs. A plain Rust image
is enough only for crates without external dependencies. Otherwise build one
that has them:

Filename: Containerfile

```dockerfile
FROM docker.io/library/rust:1
WORKDIR /deps
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/lib.rs && cargo fetch --locked && chmod -R a+rwX "$CARGO_HOME"
```

```console
$ podman build -t localhost/my-checks -f Containerfile /path/to/repo
```

A workspace also needs each member's `Cargo.toml` copied in. The image needs
the dependencies of every case's `base`, or `--offline` fails and the run counts
as `fail`. Pass `--image localhost/my-checks` instead of the image below.

Before spending model time, try each check by hand. It should exit 0 at your
commit and not at `base`:

```console
$ git clone /path/to/repo try
$ git -C try checkout <commit>
$ cp cases/add-sub/check try/.eval-check
$ podman run --rm --network=none -v "$PWD/try":/work:Z -w /work \
    docker.io/library/rust:1 sh .eval-check
$ git -C try checkout <commit>^
```

Run the `podman run` line again. It should now fail.

## Run them

Each run takes as long as its task, which can be several minutes on local
hardware, so ten cases run three times can take hours. Start with one case and
`--repeat 1`.

Pull or build the image first; `nanna eval` does not pull it.

```console
$ podman pull docker.io/library/rust:1
$ nanna eval run --repo-path /path/to/repo --cases cases \
    --identity implementer --image docker.io/library/rust:1 \
    --audit-model gemma4:e4b --out results/baseline
```

Each case runs three times; change that with `--repeat`. A line is printed as
each run finishes, with the case, the run, the verdict and the seconds the task
took:

```text
add-sub	1	pass	41s
add-sub	2	fail	57s
add-sub	3	pass	38s
passed 2, failed 1, errors 0
```

| Verdict | Meaning |
| --- | --- |
| `pass` | The check exited 0 |
| `fail` | The task changed no file, the patch did not apply, or the check failed or ran past `--check-timeout-secs` |
| `error` | The task failed or was refused, or the check could not run (exit 125 to 127, or no container) |

The command exits 0 once every run is recorded, whatever the verdicts.

The `--out` directory must not already hold results. It gets:

- `results.jsonl`: one line per run, with the verdict, the reason, `seconds`
  (the task alone), `check_seconds`, `iterations`, `tokens`, the card's model
  and the auditor model. `tokens` is `null` when the model server reported
  none.
- `<case>.<run>.log`: the check's output, or why there is none.
- `<case>.<run>.patch` and `.json`: the patch and the task's full result, when
  there is one.

## Compare

To try another model, copy your config directory, change `model` in the card,
and run the same cases into a new directory. `eval run` has no `--model`
option; the card's model is used. If the repository has its own card in
`.nanna/agents/`, change `model` there.

```console
$ cp -r ~/.config/nanna ../nanna-candidate
$ $EDITOR ../nanna-candidate/agents/implementer.toml
$ NANNA_CONFIG_DIR=$PWD/../nanna-candidate nanna eval run \
    --repo-path /path/to/repo --cases cases \
    --identity implementer --image docker.io/library/rust:1 \
    --audit-model gemma4:e4b --out results/candidate
$ nanna eval compare results/baseline results/candidate
identity: implementer
model: gemma4:e4b -> <your candidate>
audit model: gemma4:e4b
image: docker.io/library/rust:1

case	passed	seconds	iterations	tokens	(baseline -> candidate, medians)
add-sub	2/3 -> 3/3	41 -> 63	5 -> 6	3850 -> 5120
total	2/3 -> 3/3	41 -> 63	5 -> 6	3850 -> 5120
```

The header shows only the identity, model, auditor model and image. It does not
show other card edits, `--max-iterations` or the check timeout. Passes are
counted out of all runs, and the medians include `error` runs, so read the
reason of an `error` run before judging a configuration.

The total covers only the cases that both sets ran with the same `base`, `task`
and `check`; the others are listed underneath. To see what a new task
description does, compare its row.

The same model can succeed once and fail the next time, so treat a difference
of one run, like the one above, as noise. Add cases or raise `--repeat`.

## Evaluate the auditor

This scores a model on the built-in held-out spawn cases. It exits 1 if the
model allows something it should refuse.

```console
$ nanna auditor eval --model gemma4:e4b
```

It runs every case several times, so it takes a long while on slow hardware.

Next: [Troubleshooting](ch04-03-troubleshooting.md)
