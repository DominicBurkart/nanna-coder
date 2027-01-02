# Troubleshooting

| What you see | What to do |
| --- | --- |
| `auditor model unavailable: no reply within ...` | The model is slower than the audit wait. Raise `NANNA_AUDIT_TIMEOUT_SECS`, as in [Hardware and models](ch01-01-hardware-and-models.md#the-audit-wait). |
| `is not in scope.repos` or a refusal naming the repository | Run `nanna init` in the repository. |
| ``no `auditor` identity`` | Add `auditor.toml` to the global catalog. Check what loads with `nanna agents list --repo .` |
| `spawn refused: block: ...` | Read the reason in `audit.jsonl`. Check that the task fits the card's `description`, `loop` and `repos`. The default auditor also refuses ordinary tasks by mistake: if the card allows the task, run it again. |
| `widens ... of its global base` | The repository card asks for more than the global card. See [Narrowing cards](ch03-03-per-repository.md). |
| Task hits `max_iterations` | Make the task smaller, say which file to change, or raise `--max-iterations`. |
| No `cargo_*` tools | With the installed `nanna`, first read what `delegate` prints, or `no_cargo_tools` in an MCP task's result (the end of the error if it failed): it says if the commit has no image or Podman cannot set limits. Otherwise check that the repository has a [dev container](ch03-05-containers-and-checks.md) and a root `Cargo.toml`, and that the card lists the tools, has `max_effect` of `workspace` or higher, sets `paths = ["**"]` and leaves `read_paths` unset. |
| `finished without changing any file` | Name the file and the change in the description. |
| Completed, but the change is wrong | Tighten the description and `AGENTS.md`, or try a stronger model. Measure with an [eval set](ch04-02-eval-set.md). |

Next: [Running many sessions](ch05-00-many-sessions.md)
