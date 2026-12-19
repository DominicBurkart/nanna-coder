# Configuring nanna for your repository

A configuration has two layers. **Global cards** on your machine set the widest
permissions. **Repository cards** can only narrow them.

```mermaid
flowchart LR
    G["~/.config/nanna/agents<br/>global cards"] --> E["card the task runs under"]
    R[".nanna/agents<br/>in the repository"] -- "narrows only" --> E
    I["AGENTS.md"] -- "instructions, no permissions" --> T["task prompt"]
```

To move from the quickstart to your own repository, run
`unset NANNA_CONFIG_DIR`, copy the quickstart's `agents/` directory into
`~/.config/nanna/`, and put your repository in `scope.repos` of both cards.

- [Writing identity cards](ch03-01-identity-cards.md)
- [Limiting what a task can do](ch03-02-limiting-a-task.md)
- [Narrowing cards per repository](ch03-03-per-repository.md)
- [Project instructions](ch03-04-project-instructions.md)
- [Dev containers and checks](ch03-05-containers-and-checks.md)

Next: [Writing identity cards](ch03-01-identity-cards.md)
