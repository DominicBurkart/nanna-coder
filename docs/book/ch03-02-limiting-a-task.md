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

**A model on a card with restricted paths cannot run code.** A shell command, a
build script or a test can touch any file in the worktree, so `run_command` and
the [cargo tools](ch03-05-containers-and-checks.md) are withheld, without an
error, unless `paths = ["**"]` and `read_paths` is unset.

**`.nanna/**` and `.git/**` are always protected.** A task cannot rewrite its own
cards or checks.

**Your checkout is not modified.** A task works in its own worktree and returns
a patch.

**Code that runs with a network is reviewed call by call.** A card with a
`repository` or higher ceiling runs in a container with a network, so the
auditor model must allow each `run_command` and cargo tool call. A `run_command`
call must first pass a fixed check of its text. If the auditor refuses, or does
not answer within the [audit wait](ch01-01-hardware-and-models.md#the-audit-wait),
the call does not run, and repeated refusals halt the task. Expect one extra
model reply per call; a `workspace` ceiling avoids that. Review is a judgement,
not a sandbox: the auditor sees the call, not the code it runs. The full rules
are in [Identities](../identities.md#scope-limits).

Next: [Narrowing cards per repository](ch03-03-per-repository.md)
