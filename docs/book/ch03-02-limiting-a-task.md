# Limiting what a task can do

Four settings in `[scope]` decide what a task can touch.

| Setting | Limits |
| --- | --- |
| `tools` | Which tools the model is offered |
| `paths` | Which files the file tools may write |
| `read_paths` | Which files the file tools may read; unset means the whole worktree |
| `max_effect` | How far any tool call may reach |

`max_effect` is one of, from narrowest: `none`, `workspace`, `repository`, `ci`,
`sandbox`, `production`. Editing code needs `workspace`. Pushing a branch or
opening a pull request needs `repository`.

**A card with restricted paths gets no shell.** `run_command` cannot be confined
to globs, so it is withheld unless `paths = ["**"]` and `read_paths` is unset.

**`.nanna/**` and `.git/**` are always protected.** A task cannot rewrite its own
cards or checks.

**Your checkout is not modified.** A task works in its own worktree and returns
a patch.

**A shell with a network is reviewed command by command.** A card with a
`repository` or higher ceiling runs in a container with a network, so after the
command rules pass, the auditor model must also allow each `run_command` call.
If the call fails or no answer arrives within the audit wait, the command does
not run. Expect one extra model reply per command. Review is a judgement, not a
sandbox: `paths` still does not limit what an allowed command can reach. The
full rules are in [Identities](../identities.md).

Next: [Narrowing cards per repository](ch03-03-per-repository.md)
