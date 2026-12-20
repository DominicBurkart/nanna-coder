# Identity card fields

| Field | Required | Meaning |
| --- | --- | --- |
| `identity.name` | yes | Letters, digits, `-`, `_` |
| `identity.description` | yes | Read by the auditor and orchestrators |
| `identity.loop` | yes | `inner`, `middle` or `outer`; a task may not use another |
| `identity.model` | yes | Model the task runs on |
| `identity.system_prompt` | yes | `{ inline = "..." }` or a file path; added to the task's instructions |
| `scope.repos` | yes | Repositories, as `host/owner/name` |
| `scope.paths` | yes | Writable globs |
| `scope.read_paths` | no | Readable globs |
| `scope.max_effect` | yes | `none` to `production` |
| `scope.tools` | yes | Tool names or patterns such as `cargo_*` |
| `scope.message_reach` | no | Whom the task may message |
| `limits.max_iterations` | yes | Upper bound on agent steps |
| `limits.max_wall_clock_secs` | yes | Time limit for a run |
| `limits.max_concurrent` | yes | Tasks of this card one server runs at once |
| `limits.ci`, `limits.sandbox` | no | Enforced budgets: `max_count_per_task`, `max_count_per_day`, `max_minutes_per_task`, `max_minutes_per_day` |

Next: [Files and environment variables](appendix-03-files-and-environment.md)
