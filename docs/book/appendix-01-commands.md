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
| `dev-image build` | [Build a dev container's image](ch03-05-containers-and-checks.md) without Nix on the host | |
| `models`, `tools`, `health`, `default-model` | Inspect the setup | |
| `auditor eval` | Score an auditor model | |
| `hub`, `escalation` | Human-only controls | |
| `effects` | [Declare a repository's assets](ch06-00-change-impact.md) | |
| `impact` | [Score a change](ch06-01-impact.md) | |
| `deploy` | [Plan and simulate a rollout](ch06-02-deployment.md) | |
| `swe-bench-report` | Format benchmark results | |

Next: [Identity card fields](appendix-02-card-fields.md)
