# Reading a result

Fields worth reading in a completed task's report:

| Field | Tells you |
| --- | --- |
| `terminal_reason` | Why the run ended |
| `changes_patch` | What changed |
| `files_modified` | Whether it stayed where you expected |
| `tool_calls_made` | What it tried, with arguments and results |
| `denials` | What the card stopped it from doing |
| `iterations`, `wall_time_ms`, `token_usage` | What it cost |

A failed task has `isError` set and a `structuredContent.failure_kind` you can
branch on. The kinds are listed in the
[MCP API reference](../mcp-api.md#failure-kinds).

Spawn decisions, including refusals and their reasons, are appended to
`audit.jsonl` next to the queue file, by default in `~/.local/state/nanna/`:

```console
$ jq -c '{identity: .request.identity, verdict: .verdict}' ~/.local/state/nanna/audit.jsonl
```

`delegate` and `mcp-serve` also append one record per finished task to `delegations.jsonl` in
`~/.local/share/nanna/`.

Next: [Building an eval set](ch04-02-eval-set.md)
