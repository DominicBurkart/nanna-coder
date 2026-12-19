# Several servers at once

Each agent session that uses MCP starts its own `mcp-serve`. **Give each
concurrent server its own state directory.**

```console
$ claude mcp add nanna -e NANNA_QUEUE_PATH=$HOME/.local/state/nanna/project-a/queue.jsonl \
    -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

When two servers share a state directory:

- the second cannot open the message hub, so its message tools are off;
- the second cannot open the budget file, so it denies CI and sandbox actions;
- its error messages for both go to standard output, where the MCP client
  expects protocol messages;
- the queue file is not locked, and each server restores queued tasks from it
  when it starts.

All sessions of one registration share its directory, so run one nanna session
per registration. To change a registration, run `claude mcp remove nanna` first.

Separate directories avoid all four. The cost is that the servers no longer see
each other's leases, which normally stop two tasks from pushing the same branch.
Do not assign the same branch to two servers.

> Note: leave `RUST_LOG` unset for `mcp-serve`. Log lines go to standard output.

Next: [Budgets, escalations and messages](ch05-03-budgets-and-escalations.md)
