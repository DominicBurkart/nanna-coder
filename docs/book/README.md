# The nanna book

Nanna lets a coding agent hand a piece of work to a smaller model that runs on
your own machine. It is a second execution path beside your frontier agent, not
a replacement for it. Your agent keeps responsibility for the whole job; nanna
does the parts you choose to give it, inside limits you write down.

```mermaid
sequenceDiagram
    participant A as Your agent
    participant N as nanna
    participant U as Auditor model
    participant W as Git worktree
    A->>N: assign_task(description, repo_path, identity)
    N->>U: may this identity do this?
    U-->>N: allowed or refused
    N->>W: create worktree
    N->>W: task model reads and edits, within the card
    N-->>A: result with a patch
```

Three terms carry most of the book:

- An **identity card** is a TOML file saying which model a task runs on and
  what it may touch.
- A **task** is one description, run under one card, in its own git worktree.
- The **result** of a task is a patch. Your checkout is not modified.

`nanna delegate` on the command line and the `assign_task` MCP tool do the same
thing.

## Who this is for

You already use a coding agent and want some of its routine work done by local
models. You are comfortable with git, TOML and a terminal.

## How to read it

Read [Hardware and models](ch01-01-hardware-and-models.md) first, because it
may rule your machine out today. Then install and do the
[quickstart](ch02-00-quickstart.md). You can stop there. Chapters 3 to 5 cover
configuring a real repository, measuring whether a configuration works, and
running many sessions.

Nanna is young. Where something is missing or does not work, the page that
needs it says so.

Next: [Getting started](ch01-00-getting-started.md)
