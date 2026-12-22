# Commands

`nanna <command> --help` is the authority.

| Command | Purpose | Default model |
| --- | --- | --- |
| `init` | Write the starter cards and allow a repository | `gemma4:e4b` |
| `delegate` | Run one task under a card | see [Hardware and models](ch01-01-hardware-and-models.md#which-model-is-used) |
| `mcp-serve` | Serve tasks to an agent over MCP | same |
| `backlog-sync` | Queue GitHub issues; tasks use the card's model | same, for the auditor |
| `agent` | Run one prompt directly, without a card or its limits | same |
| `chat` | Talk to a model | same |
| `agents list` | Show the catalog | |
| `eval run`, `eval compare` | [Score a card on your own cases](ch04-02-eval-set.md) | the card's, for tasks |
| `models`, `tools`, `health`, `default-model` | Inspect the setup | |
| `auditor eval` | Score an auditor model | |
| `hub`, `escalation` | Human-only controls | |
| `deploy`, `effects`, `impact` | Deployment and change-impact tooling, not covered here | |
| `swe-bench-report` | Format benchmark results | |

Next: [Identity card fields](appendix-02-card-fields.md)
