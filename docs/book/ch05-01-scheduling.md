# Scheduling and global defaults

One `mcp-serve` runs up to 8 tasks at once and queues the rest. Half the slots
take the newest tasks and half take the oldest, so new work starts quickly and
old work is not starved. Neither number can be configured.

Eight tasks on one local model share its throughput. On a slow machine, hand
over fewer tasks at a time: a card's `max_concurrent` is not enforced.

What you can set, for every task a server runs:

| Setting | Flag or variable | Default |
| --- | --- | --- |
| Default and auditor model | `--model`, `NANNA_MODEL` | largest Gemma 4 that fits |
| Auditor model only | `--audit-model` | the default model |
| Audit wait in seconds | `NANNA_AUDIT_TIMEOUT_SECS` | 300 |
| Iterations per task | `--max-iterations` | 100 |
| Task splitting (`plan_task`) | `--planner-model`, `NANNA_PLANNER_MODEL` | off |
| Catalog location | `NANNA_CONFIG_DIR` | `~/.config/nanna` |
| State location | `NANNA_QUEUE_PATH` | `~/.local/state/nanna/queue.jsonl` |

Queued tasks are saved to the queue file and picked up when `mcp-serve` next
starts. Each is audited again, with 20 seconds for all of them unless
`NANNA_AUDIT_TIMEOUT_SECS` is set. On a CPU, set it, or they stay queued.

## Feed the queue from GitHub issues

```console
$ nanna backlog-sync --repo you/demo --repo-path /path/to/demo \
    --identity implementer --model gemma4:e4b --max-per-repo 5
```

This queues open issues labelled `nanna`. If your server has its own
`NANNA_QUEUE_PATH`, pass the same path as `--queue-path`. `--max-per-repo` limits how many wait
in the queue, not how many run.

Next: [Several servers at once](ch05-02-several-servers.md)
