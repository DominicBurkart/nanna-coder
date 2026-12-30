# Delegate from your coding agent

Nanna works with any coding agent that can run a command or call an MCP tool.
Three are set up here: Claude Code, Codex and pi. Pick yours. Your
agent is still responsible for reading the patch, running the tests and
finishing the job.

First run `nanna init` in each repository you want to delegate in. It needs an
`origin` remote. A running MCP server sees the repositories allowed when it
started, so restart your agent after adding one.

## Claude Code

The installer registers nanna with Claude Code. If it did not, register it
yourself:

```console
$ claude mcp add --scope user nanna-coder -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

Then ask:

> Use nanna's `implementer` identity to add doc comments to the public functions
> in this repository. Review the patch before applying it.

`assign_task` waits for the task to finish and returns the patch, so expect the
call to take minutes. Claude Code keeps waiting while nanna reports progress.

## Codex

The installer adds nanna to `~/.codex/config.toml` when it finds Codex. Codex's
documentation says the desktop app, the command line and the IDE extension share
that file. These steps were run with the command line, using a `nanna` built
from source. The desktop app was not run.

If that file has no `nanna-coder` entry, add this one. If it has one, make sure
it sets `tool_timeout_sec`:

```toml
[mcp_servers.nanna-coder]
command = "/home/you/.local/bin/nanna"
args = ["mcp-serve", "--model", "gemma4:e4b"]
tool_timeout_sec = 3600
```

Use the path `command -v nanna` prints. This command writes the same entry
without the timeout, so add that line by hand afterwards:

```console
$ codex mcp add nanna-coder -- "$(command -v nanna)" mcp-serve --model gemma4:e4b
```

**Keep `tool_timeout_sec`.** Codex gives up on a tool call after 60 seconds by
default, and it does not count nanna's progress reports. Any real task takes
longer.

Then ask, as above.

## pi

Pi runs commands, so give it the command. Add this to `~/.pi/agent/AGENTS.md`
for every repository, or to `AGENTS.md` in one repository:

```console
$ mkdir -p ~/.pi/agent
$ cat >> ~/.pi/agent/AGENTS.md <<'EOF'
## Delegating to nanna

To hand a coding task to nanna, run this from the repository root, replacing the
description with the task:

nanna delegate --identity implementer --repo-path "$PWD" --patch --description "<task>" > task.patch

It takes minutes. Run it in the foreground and do not pass a bash timeout.
stdout is only the patch and progress goes to stderr. When it exits, read
task.patch, run `git apply --check task.patch`, apply it, then run the tests.
EOF
```

Pi's command tool has no time limit unless the model sets one, which is why the
instruction says not to.

Pi can also call nanna as an MCP tool. Put this in `~/.pi/agent/mcp.json`:

```json
{
  "mcpServers": {
    "nanna": {
      "command": "nanna",
      "args": ["mcp-serve", "--model", "gemma4:e4b"],
      "timeout": 3600,
      "exposure": "direct",
      "description": "Delegates a coding task to a local model and returns a patch"
    }
  }
}
```

Keep `"exposure": "direct"`, or pi hides the tool from the model. Pi does not
pass its own environment to the server, so list any `NANNA_*` variables under
`"env"`.

## Any other agent

If it can run a command, give it the pi instruction above. If it speaks MCP,
register `nanna mcp-serve --model gemma4:e4b` as a stdio server and raise its
tool timeout to an hour.

The tools, task lifecycle and failure kinds are described in the
[MCP API reference](../mcp-api.md).

Next: [Configuring nanna for your repository](ch03-00-configuring.md)
