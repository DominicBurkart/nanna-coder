# Hardware and models

A GPU is not required, and the installed setup does not use one: its Ollama runs
on the CPU. Expect a small change to take 4 to 12 minutes.

The default model, `gemma4:e4b`, is a 6.6 GB download, and nanna's images add
600 MB. Ollama ran the model within 8 GB of memory and was killed at 6 GB. Plan
for 16 GB in the machine; less was not tested.

## What was measured

The [quickstart](ch02-00-quickstart.md)'s one-function change with `gemma4:e4b`
and Ollama 0.40, on a laptop with an AMD Ryzen AI 7 350 (16 threads) and
54 GB of usable memory, often with other work running:

| | Runs | Whole run | Audit before the task |
| --- | --- | --- | --- |
| CPU | 7 | 4 to 12 minutes | 22 to 98 s |
| Integrated GPU (Radeon 860M) | 7 | 4 to 11 minutes | 18 to 37 s |

All 14 patches passed a test. The integrated GPU did not shorten the whole run,
only the slowest audits. No dedicated GPU was measured. The time depends mostly
on how many steps the model takes: between 10 and 38 model calls for this one
task.

The auditor wrongly refused 9 of 23 attempts, which are not in the table. If you
see `spawn refused` for a task your card allows, run it again.

To measure your own machine after installing, run this from a clone of the nanna
repository. It needs Rust:

```console
$ scripts/bench-quickstart.sh ~/.local/bin/nanna http://localhost:11434 gemma4:e4b
```

## Use a GPU

Run your own Ollama with GPU support on another port than 11434, which the
installed one holds:

```console
$ OLLAMA_HOST=0.0.0.0:11435 ollama serve
```

In a second terminal, pull the model into it and point nanna at it:

```console
$ OLLAMA_HOST=localhost:11435 ollama pull gemma4:e4b
$ export NANNA_OLLAMA_URL=http://host.containers.internal:11435
```

The installed `nanna` runs in a container, where `localhost` is not your
machine, so the address is `host.containers.internal`. `0.0.0.0` lets the
container connect, and opens Ollama to your network too unless a firewall blocks
the port. If you built nanna from source, use `localhost` in all three commands.

## The audit wait

Before a task starts, a model checks it against its
[identity card](ch03-01-identity-cards.md), the file that says what it may do. Nanna
waits up to 300 seconds for the answer, and the same for audits of later
actions. If your machine is slower than that, the task is refused and the error
names the setting to raise:

```console
$ export NANNA_AUDIT_TIMEOUT_SECS=900
```

A smaller auditor is not a safe shortcut: `qwen3:0.6b` answered in seconds and
refused a trivial task for a reason it made up.

## Which model is used

- A task runs on the `model` named in its identity card.
- The auditor is `--audit-model` if given. Otherwise it is `--model` or
  `NANNA_MODEL`. The `nanna` command the installer writes sets `NANNA_MODEL` to
  the model it pulled, unless you set it yourself. A `nanna` built from source
  with neither picks the largest Gemma 4 variant that fits your machine, and
  asks you to pull it if it is missing.

`chat`, `agent` and `backlog-sync` take `--model`, else follow the same rule.

Next: [Installation](ch01-02-installation.md)
