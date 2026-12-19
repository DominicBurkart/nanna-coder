# Delegate from your coding agent

## From the agent's shell

Any coding agent that can run commands can delegate. In the terminal where you
did the quickstart, start your agent in the demo repository and ask, for
example:

> Run `nanna delegate --identity implementer --repo-path "$PWD"` with a
> `--description` asking for doc comments on the public functions. Run it in the
> background and save the output. Review the patch before applying it.

The agent inherits `NANNA_CONFIG_DIR` and `NANNA_MODEL` from that terminal. A
run can outlast an agent's command timeout, so ask for it in the background.

Your agent is still responsible for reading the patch, running the tests and
finishing the job.

## Over MCP

`nanna mcp-serve` offers the same work as an `assign_task` tool. For Claude
Code:

```console
$ claude mcp add nanna -e NANNA_CONFIG_DIR=$HOME/nanna-quickstart/config \
    -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

This serves the quickstart cards. For your own cards in
`~/.config/nanna/agents`, leave out `-e NANNA_CONFIG_DIR=...`.

> Note: this route is unverified. `assign_task` requires
> [MCP Tasks](https://github.com/DominicBurkart/nanna-coder/blob/main/docs/mcp-api.md#task-lifecycle)
> as defined in protocol revision `2025-11-25`, and Claude Code documents tasks
> under a later revision. If the call fails, use the shell route above.

The tools, task lifecycle and failure kinds are described in the
[MCP API reference](../mcp-api.md).

Next: [Configuring nanna for your repository](ch03-00-configuring.md)
