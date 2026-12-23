# Narrowing cards per repository

Put a file in `.nanna/agents/` to tighten a global card for one repository. It
must use the same `name`, be a complete card, and ask for no more than the
global one:

- `max_effect` and every limit at or below the global value;
- `repos`, `paths`, `tools` and `read_paths` drawn from the global lists,
  compared as exact strings.

With the quickstart's global `implementer`, a repository card that adds
`tests/**` is rejected:

```text
repo-local identity `implementer` widens `scope.paths` of its global base: `tests/**` is not in the base scope.paths
```

So make global cards as wide as your widest repository needs, and narrow from
there. `auditor` cannot be overridden.

Repository cards are read from your working tree, not from a commit. Review
changes to `.nanna/` like any other change to permissions.

Next: [Project instructions](ch03-04-project-instructions.md)
