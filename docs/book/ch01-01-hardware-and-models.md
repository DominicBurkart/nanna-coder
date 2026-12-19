# Hardware and models

A GPU is not required. On a CPU, expect a small change to take minutes.

What has been measured, with `gemma4:e4b` (8B) on a 16-thread CPU with no GPU
offload: the audit before a task took 60 to 90 seconds, and a one-function
change finished in 10 minutes on a quiet machine and 25 on a busy one. No GPU
setup has been measured for this book.

## The audit wait

Before a task starts, a model reviews whether the identity may do it. Nanna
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

Other commands have their own defaults, listed in
[Commands](appendix-01-commands.md).

Next: [Installation](ch01-02-installation.md)
