# Hardware and models

**In short:** on a CPU alone, released nanna does not work yet. With a GPU it
is untested: install, then [time one audit](#time-one-audit).

**Your model must answer an audit in under 60 seconds.** Before a task starts,
a model reviews whether the identity may do it. If no answer arrives in 60
seconds, nanna refuses the task. The same limit applies to audits of later
actions. It cannot be configured
([#1241](https://github.com/DominicBurkart/nanna-coder/issues/1241)).

What has been measured, with `gemma4:e4b` (8B) on a CPU with no GPU offload:

| Setup | Outcome |
| --- | --- |
| `main` at `efd102dc` | Every task refused: `no reply within 60s` |
| Local build with a 20 minute audit wait | A one-function change completed in 10 minutes |

No GPU setup has been measured for this book. A smaller auditor is not a safe
shortcut: `qwen3:0.6b` answered in seconds and refused a trivial task for a
reason it made up.

## Time one audit

After [installing](ch01-02-installation.md), you can time a single audit case
from the root of your nanna-coder clone:

```console
$ time nanna auditor eval --model gemma4:e4b --max-cases 1 --runs 1
```

On the CPU machine above this took 83 seconds. If yours takes more than 60,
expect refusals. It is a rough check: audit prompts differ in length.

## Which model is used

- A task runs on the `model` named in its identity card.
- The auditor is `--audit-model` if given. Otherwise it is `--model` or
  `NANNA_MODEL`. With neither, nanna picks the largest Gemma 4 variant that fits
  your machine, and asks you to pull it if it is missing.

Other commands have their own defaults, listed in
[Commands](appendix-01-commands.md).

Next: [Installation](ch01-02-installation.md)
