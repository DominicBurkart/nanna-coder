# Commands

`nanna <command> --help` is the authority.

| Command | Purpose | Default model |
| --- | --- | --- |
| `init` | Write the starter cards and allow a repository | `gemma4:e4b` |
| `delegate` | Run one task under a card | see [Hardware and models](ch01-01-hardware-and-models.md#which-model-is-used) |
| `mcp-serve` | Serve tasks to an agent over MCP | same |
| `backlog-sync` | Queue GitHub issues | `qwen3:0.6b` |
| `agent` | Run one prompt directly, without a card or its limits | `qwen3:0.6b` |
| `chat` | Talk to a model | `llama3.1:8b` |
| `agents list` | Show the catalog | |
| `models`, `tools`, `health`, `default-model` | Inspect the setup | |
| `auditor eval` | Score an auditor model | |
| `hub`, `escalation` | Human-only controls | |
| `deploy`, `effects`, `impact` | Deployment and change-impact tooling, not covered here | |
| `swe-bench-report` | Format benchmark results | |

Next: [Identity card fields](appendix-02-card-fields.md)
