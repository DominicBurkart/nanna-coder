# Writing identity cards

Cards are the `*.toml` files directly inside the global catalog:
`$NANNA_CONFIG_DIR/agents`, else `$XDG_CONFIG_HOME/nanna/agents`, else
`~/.config/nanna/agents`. The [quickstart](ch02-00-quickstart.md) has a
complete card, and [Identity card fields](appendix-02-card-fields.md) lists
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

## Fields that do not change behaviour yet

`system_prompt`, `max_iterations`, `max_wall_clock_secs` and `max_concurrent`
are required and checked when the card loads, but a running task ignores them
([#733](https://github.com/DominicBurkart/nanna-coder/issues/733)). To instruct
the model, use [`AGENTS.md`](ch03-04-project-instructions.md). To bound
iterations, use `--max-iterations`. The `[limits.ci]` and `[limits.sandbox]`
budgets are enforced.

Next: [Limiting what a task can do](ch03-02-limiting-a-task.md)
