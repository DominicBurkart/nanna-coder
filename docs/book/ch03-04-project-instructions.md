# Project instructions

A task reads `AGENTS.md` at the root of the repository, or `CLAUDE.md` if there
is no `AGENTS.md`, and adds it to the model's instructions. This is the place to
change how a model behaves in your repository.

Small models do better with short, concrete instructions. For example:

Filename: AGENTS.md

```markdown
- Library code is in `src/`. Do not edit `migrations/`.
- Return errors with `thiserror`; do not use `unwrap` outside tests.
- Change only what the task asks for.
```

Instructions grant nothing. Permissions come from the
[card](ch03-02-limiting-a-task.md).

A committed `.nanna/prompt.md` is added after `AGENTS.md`, for instructions that
only nanna should see.

Next: [Dev containers and checks](ch03-05-containers-and-checks.md)
