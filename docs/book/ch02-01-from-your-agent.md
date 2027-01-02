# Delegate from your coding agent

## From the agent's shell

Any coding agent that can run commands can delegate. Start your agent in the
demo repository and ask, for example:

> Run `nanna delegate --identity implementer --repo-path "$PWD"` with a
> `--description` asking for doc comments on the public functions. Run it in the
> background and save the output. Add `--patch` so the saved output is only the patch.
> Review the patch before applying it.

A run can outlast an agent's command timeout, so ask for it in the background.

Your agent is still responsible for reading the patch, running the tests and
finishing the job.

## Over MCP

`nanna mcp-serve` offers the same work as an `assign_task` tool. The installer
registers it with Claude Code. To register it yourself:

```console
$ claude mcp add --scope user nanna-coder -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

The server can see the repository it is started in, and no other.

`assign_task` waits for the task to finish and returns the patch, so expect the
call to take minutes. Then ask your agent, for example:

> Use nanna's `implementer` identity to add doc comments to the public functions
> in this repository. Review the patch before applying it.

A task can also run `cargo check`, `cargo build` and `cargo test` if the
repository has a [dev container](ch03-05-containers-and-checks.md), the card
lists those tools, and you have built an image of the commit the task starts
from. Build again after each commit.

The tools, task lifecycle and failure kinds are described in the
[MCP API reference](../mcp-api.md).

Next: [Configuring nanna for your repository](ch03-00-configuring.md)
