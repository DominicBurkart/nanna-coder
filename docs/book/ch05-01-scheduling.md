# Scheduling and global defaults

One `mcp-serve` runs two tasks at once and queues the rest. Tasks that share one
local model wait for each other, so raise the number only if your machine can
keep up. With several slots, half take the newest tasks and half the oldest, so
new work starts quickly and old work is not starved. A card's `max_concurrent`
limits how many of its tasks one server runs at once. The `implementer` card
that `nanna init` writes sets it to 1.

With the installed command, each running task can use up to 8 GiB for a
[cargo check](ch03-05-containers-and-checks.md), so two can use 16 GiB.

What you can set, for every task a server runs:

| Setting | Flag or variable | Default |
| --- | --- | --- |
| Default and auditor model | `--model`, `NANNA_MODEL` | largest Gemma 4 that fits |
| Auditor model only | `--audit-model` | the default model |
| Audit wait in seconds | `NANNA_AUDIT_TIMEOUT_SECS` | 300 |
| Iterations per task | `--max-iterations` | 100 |
| Tasks at once | `--max-concurrent-tasks`, `NANNA_MAX_CONCURRENT_TASKS` | 2 |
| Share of slots for the newest tasks | `--newest-share`, `NANNA_NEWEST_SHARE` | 0.5, or 0 with one slot |
| Tasks at once per repository | `--max-per-repo`, `NANNA_MAX_PER_REPO` | no cap |
| Task splitting (`plan_task`) | `--planner-model`, `NANNA_PLANNER_MODEL` | off |
| Catalog location | `NANNA_CONFIG_DIR` | `~/.config/nanna` |
| State location | `NANNA_QUEUE_PATH` | `~/.local/state/nanna/queue.jsonl` |

Queued tasks are saved to the queue file and picked up when `mcp-serve` next
starts. It answers your agent at once, audits each saved task again in the
background, and runs none before its audit allows it.

## Feed the queue from GitHub issues

```console
$ nanna backlog-sync --repo you/demo --repo-path /path/to/demo \
    --identity implementer --model gemma4:e4b --max-per-repo 5
```

This queues open issues labelled `nanna`. If your server has its own
`NANNA_QUEUE_PATH`, pass the same path as `--queue-path`. On `backlog-sync`, `--max-per-repo` limits how
many wait in the queue, not how many run. It reads the queues of
[all servers](ch05-02-several-servers.md), both to count waiting issues and to
skip ones already queued.

Next: [Several servers at once](ch05-02-several-servers.md)
