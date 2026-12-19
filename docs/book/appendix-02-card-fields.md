# Identity card fields

| Field | Required | Meaning |
| --- | --- | --- |
| `identity.name` | yes | Letters, digits, `-`, `_` |
| `identity.description` | yes | Read by the auditor and orchestrators |
| `identity.loop` | yes | `inner`, `middle` or `outer`; a task may not use another |
| `identity.model` | yes | Model the task runs on |
| `identity.system_prompt` | yes | `{ inline = "..." }` or a file path; not used by tasks yet |
| `scope.repos` | yes | Repositories, as `host/owner/name` |
| `scope.paths` | yes | Writable globs |
| `scope.read_paths` | no | Readable globs |
| `scope.max_effect` | yes | `none` to `production` |
| `scope.tools` | yes | Tool names or patterns such as `cargo_*` |
| `scope.message_reach` | no | Whom the task may message |
| `limits.max_iterations` | yes | Not enforced |
| `limits.max_wall_clock_secs` | yes | Not enforced |
| `limits.max_concurrent` | yes | Not enforced |
| `limits.ci`, `limits.sandbox` | no | Enforced budgets: `max_count_per_task`, `max_count_per_day`, `max_minutes_per_task`, `max_minutes_per_day` |

Next: [Files and environment variables](appendix-03-files-and-environment.md)
