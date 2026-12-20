# Writing identity cards

Cards are the `*.toml` files directly inside the global catalog:
`$NANNA_CONFIG_DIR/agents`, else `$XDG_CONFIG_HOME/nanna/agents`, else
`~/.config/nanna/agents`. `nanna init` writes two to start from, and [Identity card fields](appendix-02-card-fields.md) lists
every field.

Two cards matter from the start:

- `auditor` must exist. Without it `mcp-serve` does not start. It has
  `max_effect = "none"` and no tools.
- At least one card for the work you delegate. `assign_task` has no default
  identity.

Write one card per kind of work, such as implementing, reviewing or writing
docs, and give each only what that work needs. The `description` matters: the
auditor reads it to decide whether a task fits the card, and an orchestrating
agent reads it to choose one.

List each repository the card may work on in `scope.repos`, as
`host/owner/name`, matching the repository's `origin` remote. Both your card and
the auditor's list repositories.

```console
$ nanna agents list --repo /path/to/your/repo
```

## Instructions and limits

A task runs under its card. `system_prompt` is added to the model's
instructions before [`AGENTS.md`](ch03-04-project-instructions.md), and a
repository card's prompt replaces the global one. `max_iterations` caps
`--max-iterations`, a run longer than `max_wall_clock_secs` fails, and
`max_concurrent` caps how many of the card's tasks one server runs at once. The
`[limits.ci]` and `[limits.sandbox]` budgets are enforced too.

Next: [Limiting what a task can do](ch03-02-limiting-a-task.md)
