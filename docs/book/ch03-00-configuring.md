# Configuring nanna for your repository

A configuration has two layers. **Global cards** on your machine set the widest
permissions. **Repository cards** can only narrow them.

```mermaid
flowchart LR
    G["~/.config/nanna/agents<br/>global cards"] --> E["card the task runs under"]
    R[".nanna/agents<br/>in the repository"] -- "narrows only" --> E
    I["card system_prompt,<br/>AGENTS.md,<br/>.nanna/prompt.md"] -- "instructions,<br/>no permissions" --> T["task prompt"]
```

Run `nanna init` in each repository you want tasks to run in. It allows that
repository on the `auditor` and `implementer` cards, writing them if missing, and
keeps your edits.

- [Writing identity cards](ch03-01-identity-cards.md)
- [Limiting what a task can do](ch03-02-limiting-a-task.md)
- [Narrowing cards per repository](ch03-03-per-repository.md)
- [Project instructions](ch03-04-project-instructions.md)
- [Dev containers and checks](ch03-05-containers-and-checks.md)

Next: [Writing identity cards](ch03-01-identity-cards.md)
