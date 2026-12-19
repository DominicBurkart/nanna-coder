# Delegate from your coding agent

`nanna mcp-serve` offers the same work to an agent over MCP. For Claude Code:

```console
$ claude mcp add nanna -e NANNA_CONFIG_DIR=$HOME/nanna-quickstart/config \
    -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

This serves the quickstart cards. For your own cards in
`~/.config/nanna/agents`, leave out `-e NANNA_CONFIG_DIR=...`.

`assign_task` requires a client that supports
[MCP Tasks](https://github.com/DominicBurkart/nanna-coder/blob/main/docs/mcp-api.md#task-lifecycle).
This has not been verified with Claude Code for this book. If your client cannot
call it, have the agent run `nanna delegate` in a shell.

Then ask your agent, for example:

> Use nanna's `implementer` identity to add doc comments to the public functions
> in the demo repository. Review the patch before applying it.

Say what your agent should keep for itself. It is still responsible for reading
the patch, running the tests and finishing the job.

The tools, task lifecycle and failure kinds are described in the
[MCP API reference](../mcp-api.md).

Next: [Configuring nanna for your repository](ch03-00-configuring.md)
