# Delegate from your coding agent

Add one instruction to your agent's personal instructions file. In Claude Code,
use the [MCP version](#over-mcp); the installer has already registered the
server. For other agents, use the [shell version](#from-the-agents-shell).

Then ask for work as usual:

> Add doc comments to the public functions in this repository.

Your agent decides what to hand over. It is still responsible for reading the
patch, running the tests and finishing the job.

Do not put the instruction in the repository's `AGENTS.md` or `CLAUDE.md`.
Nanna's tasks [read those](ch03-04-project-instructions.md) too, and would be
told to delegate, which they cannot do.

It works in repositories where you have run `nanna init`. Elsewhere, nanna
refuses the task.

## From the agent's shell

Any coding agent that can run commands can delegate. Add this to your personal
instructions file, such as `~/.codex/AGENTS.md` for Codex:

```text
For small, self-contained coding tasks, run
`nanna delegate --identity implementer --repo-path "$PWD" --patch --description "<task>"`
in the background, saving the output to a new file outside the repository. Review
each patch, apply it, then run the tests. If nanna refuses or fails, do the task
yourself.
```

A run can outlast an agent's command timeout, which is why it goes in the
background.

## Over MCP

`nanna mcp-serve` offers the same work as an `assign_task` tool. The installer
registers it with Claude Code. To register it yourself:

```console
$ claude mcp add --scope user nanna-coder -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

The server can see the repository it is started in, and no other.

`assign_task` waits for the task to finish and returns the patch, so expect the
call to take minutes. Use this instruction instead of the shell one:

Filename: ~/.claude/CLAUDE.md

```text
Give small, self-contained coding tasks to the assign_task tool of the
nanna-coder MCP server, with the implementer identity. Review each patch, apply
it, then run the tests. If nanna refuses or fails, do the task yourself.
```

The tools, task lifecycle and failure kinds are described in the
[MCP API reference](../mcp-api.md).

Next: [Configuring nanna for your repository](ch03-00-configuring.md)
