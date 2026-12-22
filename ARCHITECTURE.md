# Nanna architecture

**Contents**

- [Overview](#overview)
- [Stack](#stack)
- [Model serving](#model-serving)
  - [Which model runs](#which-model-runs)
  - [GPU](#gpu)
- [Usage](#usage)
  - [Connect a calling agent](#connect-a-calling-agent)
  - [Identities](#identities)
  - [Logs and state](#logs-and-state)
- [Running a task](#running-a-task)
- [Harness Control Flow](#harness-control-flow)
- [Dev containers](#dev-containers)
- [Key Invariants](#key-invariants)
- [Known gaps](#known-gaps)

## Overview

Nanna runs software engineering tasks that a coding agent hands off. A calling agent submits a task over the Model Context Protocol (MCP). Nanna runs it on a model served by Ollama, in its own git worktree, with the tools and permissions of a named identity, and returns a summary and a patch. The calling agent decides what to delegate and whether to accept the result.

```mermaid
flowchart TB
    A["Calling agent<br/>decides what to delegate"]
    subgraph N["Nanna · self-hosted"]
        direction TB
        C["nanna mcp-serve<br/>agent loop and file tools"]
        E["Dev container per task<br/>opt-in, runs commands"]
        F["Ollama<br/>localhost:11434"]
        C --> E
        C --> F
    end
    G["Frontier model<br/>provider-hosted"]
    A <-- "MCP over stdio" --> C
    A <-- "everything else" --> G
    classDef frontier fill:#242b50,stroke:#8998ff,color:#fff
    classDef nanna fill:#38243e,stroke:#d69ae9,color:#fff
    class A,G frontier
    class C,E,F nanna
```

## Stack

| Concern | What Nanna uses |
| --- | --- |
| Calling agent's interface | MCP, JSON-RPC 2.0 over stdio (`nanna mcp-serve`) |
| Model server | Ollama. There is no other client ([Model serving](#model-serving)) |
| GPU | Whatever the Ollama process can use. The shipped container is not set up for one ([GPU](#gpu)) |
| Model choice | The identity card for tasks, flags and environment for the rest ([Which model runs](#which-model-runs)) |
| Dev environment | The repository's Nix flake, output `devContainerImage` ([Dev containers](#dev-containers)) |
| Task isolation | Git worktree, plus a container when the repository opts in |
| Container runtime | Podman, else Docker |
| Implementation | Rust; Nix for builds and images |

## Model serving

The harness talks to models through the `ModelProvider` trait (`model/src/provider.rs`): `chat`, `list_models`, `health_check` and `provider_name`. `OllamaProvider` (`model/src/ollama.rs`) is its one production implementation. `flake.nix` also exports scripts that start a vLLM server on port 8000, but nothing in the harness can call it.

- **Endpoint:** `http://localhost:11434`. `nanna agent --ollama-url` and the auditor evaluation commands can override it. `mcp-serve` and `delegate` cannot. `OLLAMA_URL` is not read.
- **Startup:** `chat`, `agent` and `health` try to start Ollama if it is unreachable. `mcp-serve` does not.
- **Sent with each request:** model, messages, tools and temperature (0.7 unless the caller of `ModelProvider` sets one).
- **Not sent:** context length and output limit. `OllamaConfig` has fields for both, which have no effect. Set the context length on the Ollama server (`OLLAMA_CONTEXT_LENGTH`).
- **Timeout:** 300 seconds.

### Which model runs

| Use | Model |
| --- | --- |
| Task submitted with `assign_task` | The identity card's `model`. A different `model` argument is refused |
| Spawn and action auditors in `mcp-serve` and `delegate` | `--audit-model`, else `--model`, else `NANNA_MODEL`, else the largest Gemma 4 variant that fits the device |
| Auditors in `backlog-sync` | `--audit-model`, else its `--model` |
| `plan_task` | `--planner-model` or `NANNA_PLANNER_MODEL`. Without one, the tool is not listed |
| `nanna agent`, `backlog-sync` | `--model`, default `qwen3:0.6b` |
| `nanna chat` | `--model`, default `llama3.1:8b` |
| Installer | Pulls `gemma4:e4b`, or `--model` / `NANNA_MODEL` |

An auto-selected Gemma 4 model must already be pulled, or `mcp-serve` refuses to start and prints the `ollama pull` command.

### GPU

Nanna does not configure GPU access. The installer starts the Ollama container without device flags, and the image is built without CUDA or ROCm enabled. `nix/gpu-support.nix` is not imported by any build. To run inference on a GPU, run your own Ollama with GPU support on `localhost:11434`.

Nanna does inspect the hardware for one purpose: choosing a Gemma 4 variant when no model is configured (`model/src/default_model.rs`). It reads VRAM from `nvidia-smi` or AMD's sysfs entries and RAM from `/proc/meminfo`. It inspects the machine `nanna` runs on, and fails on systems without `/proc/meminfo`, where you must name a model.

## Usage

### Connect a calling agent

Run `nanna` on the host, where it can reach the repository, `git`, `nix` and the container runtime. Do not use the MCP entry that `scripts/install.sh` registers ([Known gaps](#known-gaps)).

1. Build it, and put `target/release/nanna` on `PATH`:

   ```bash
   nix develop --command cargo build --release --bin nanna
   ```

2. Install identity cards, including the required `auditor` card, into `~/.config/nanna/agents/`. [This repository's cards](docs/nanna-agents.md) are a starting point; change `scope.repos` and `scope.paths` for yours.
3. `ollama pull` the model named by each card, and the auditor model.
4. Register the server with an MCP client that supports [MCP Tasks](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks) (protocol revision `2025-11-25`). Here `--model` sets the auditor model, not the model tasks run on:

   ```json
   {
     "mcpServers": {
       "nanna": {
         "command": "nanna",
         "args": ["mcp-serve", "--model", "gemma4:e4b"],
         "env": { "RUST_LOG": "off" }
       }
     }
   }
   ```

`mcp-serve` offers two tools: `assign_task` (description, repository, identity name) and `onboard_repo`. It adds `plan_task` with a planner model, and `hub_inbox` and `hub_send` when the [message hub](docs/message-hub.md) is available. An `assign_task` call is reviewed by the spawn auditor, which can refuse it, and then returns a task ID. Poll it with `tasks/get`, collect the summary and patch with `tasks/result`, and use `tasks/list` or `tasks/cancel` as needed. Up to 8 tasks run at once; the rest are queued on disk. The `delegate` subcommand is a command-line client of the same interface. See the [MCP API reference](docs/mcp-api.md).

### Identities

An identity card (below, "card") is a human-written TOML file. This excerpt shows the fields that limit a task:

```toml
[identity]
model = "gemma4:e4b"

[scope]
repos = ["github.com/DominicBurkart/nanna-coder"]
paths = ["harness/**", "tests/**"]
tools = ["read_file", "write_file", "search", "cargo_test"]
max_effect = "workspace"
```

`max_effect` is the most far-reaching [effect class](#key-invariants) a tool call may have. A card whose `paths` do not include `**`, or that sets `read_paths`, never gets `run_command`.

Cards also require `name`, `description`, `loop`, `system_prompt` and `[limits]`. The built-in agent loop does **not** apply `system_prompt` or `[limits]` ([#733](https://github.com/DominicBurkart/nanna-coder/issues/733)): the prompt is Nanna's default plus the repository's `AGENTS.md` or `CLAUDE.md`, and the iteration cap is the `max_iterations` argument of `assign_task`, else `--max-iterations` (default 100).

Host cards live in `$NANNA_CONFIG_DIR/agents/`, else `$XDG_CONFIG_HOME/nanna/agents/`, else `~/.config/nanna/agents/`. A repository may override a card in `.nanna/agents/`, narrowing what it can reach but never widening it. It cannot add a card or override `auditor`. See [scope limits and the verifier identity](docs/identities.md).

### Logs and state

Logs go to stdout and are filtered by `RUST_LOG`; unset still prints errors. For `mcp-serve`, stdout also carries the protocol ([Known gaps](#known-gaps)).

| File | Location |
| --- | --- |
| Task queue, `queue.jsonl` | `NANNA_QUEUE_PATH`, else `~/.local/state/nanna/` |
| Auditor verdicts, `audit.jsonl` and `action_audit.jsonl`; `telemetry.jsonl` | Beside the queue |
| Escalations, `escalations.jsonl` | `NANNA_ESCALATION_PATH`, else beside the queue |
| Finished tasks, `delegations.jsonl` | `NANNA_DELEGATIONS_PATH`, else `$XDG_DATA_HOME/nanna/`, else `~/.local/share/nanna/` |

## Running a task

```mermaid
flowchart TB
    A["assign_task"] --> B["Spawn auditor and identity scope check"]
    B --> Q["Queue"]
    Q --> D{"flake.nix and .devcontainer/?"}
    D -- yes --> I["Build or reuse the dev image,<br/>start sidecars"]
    D -- no --> W
    I --> W["Create the git worktree,<br/>start the container if opted in"]
    W --> R["Register the identity's tools"]
    R --> L["Agent loop: model call, tool calls, repeat"]
    L --> P["Extract the patch"]
```

The agent loop, file tools and git operations run in the `nanna` process, against the worktree. `run_command` and the cargo tools run inside the dev container. An identity whose only tool is `run_checks` runs no model: it executes the checks in the repository's `.nanna/verify.toml`.

## Harness Control Flow

This state machine is `AgentLoop::run`, used for tasks delegated over MCP when the pi route is off (verifier tasks run no loop). `nanna agent` and the eval runner use `run_tool_loop`, a plain model and tool-call loop that skips these states, and `nanna chat` has its own loop. The entity steps are placeholders: a delegated task starts with an empty in-memory store, Query Entities (keyword search) discards its results, and Update Entities does nothing.

```mermaid
---
config:
  theme: redux-dark
  layout: dagre
---
flowchart TD
    A(["Application State 1"]) --> n6["Entity Enrichment"]
    n10(["User Prompt"]) --> n4["Plan Entity Modification"]
    B{"Task Complete?"} --> C["Yes"] & D["No"]
    D --> n1["Entity Modification Decision"]
    n1 --> n3["Query Entities (RAG)"] & n4
    n4 --> n7["Perform Entity Modification"]
    C --> n9(["Application State 2"])
    n3 --> n1
    n7 --> n11["Update Entities"]
    n11 --> B
    n6 --> n4
    n6@{ shape: rect}
    n4@{ shape: rect}
    n1@{ shape: diam}
    n3@{ shape: rect}
    n7@{ shape: rect}
    n11@{ shape: rect}
     A:::Rose
     A:::Aqua
     n10:::Aqua
     n9:::Aqua
    classDef Rose stroke-width:1px, stroke-dasharray:none, stroke:#FF5978, fill:#FFDFE5, color:#8E2236
    classDef Aqua stroke-width:1px, stroke-dasharray:none, stroke:#46EDC8, fill:#DEFFF8, color:#378E7A
```

## Dev containers

A repository opts in by having both:

- `flake.nix`, exposing `packages.<system>.devContainerImage`.
- `.devcontainer/`. Only its presence is checked. Nanna does not read `devcontainer.json`.

Without both, a delegated task has no way to execute commands. `onboard_repo` generates the `flake.nix` for a pure-Cargo Rust repository; you add `.devcontainer/`.

**Building.** Nanna runs `nix build path:<repo>#devContainerImage` on the host. A [nix2container](https://github.com/nlewo/nix2container) image is loaded with `skopeo copy nix:…`, which needs a skopeo built with the `nix` transport; most distribution packages lack it. Any other output goes to `podman load` or `docker load`. The image reference is cached until `mcp-serve` restarts, so later changes to the flake are not picked up before then.

**The image must** keep running with its default command (for example `sleep infinity`) and contain every tool the task needs, including `sh`.

**At run time** the container gets:

- The worktree at `/workspace`, with protected paths mounted read-only.
- A tmpfs on `/tmp`.
- No network at a `none` or `workspace` effect ceiling, so dependencies must already be available offline ([#1027](https://github.com/DominicBurkart/nanna-coder/issues/1027)).
- `--userns=keep-id` on Podman, so new files belong to the host user.
- A Postgres sidecar and `DATABASE_URL`, only for a Cargo workspace with an actix-web binary, a separate trunk frontend, and either `sqlx` with its `postgres` feature or a migrations directory.

## Key Invariants

- **One entry point.** External orchestrators reach Nanna only through the MCP interface served by `mcp-serve` (see [Usage](#usage)). The orchestrator keeps responsibility for global task completion; if Nanna is unavailable its calls fail and the orchestrator falls back to its own subagents.
  - Base tool list pinned by `test_tools_list_returns_two_tools` (`harness/src/mcp/mod.rs`).
  - Optional additions pinned by `with_a_hub_tools_list_is_the_base_tools_plus_exactly_hub_inbox_and_hub_send` (`harness/src/mcp/hub_tools.rs`), `plan_task_is_listed_and_requires_task_augmentation_with_a_planner_model` (`harness/src/mcp/plan.rs`).
- **Effects have a total order.** Every tool call is classified by blast radius (`EffectClass`, `harness/src/effects.rs`), from `None` (pure read) up to `Production`. A tool declares the maximum class it can reach, and role-based access, auditing and container network policy all compare against a single ceiling.
  - Ordering and network policy tested by `ordering_matches_position_in_all` (`harness/src/effects.rs`), `network_policy_follows_the_effect_ceiling` (`harness/src/container.rs`).
  - Audit threshold tested by `calls_at_or_above_repository_are_reviewed_exactly_once_and_refused_on_a_block` (`harness/src/tools.rs`).
- **Protected paths sit above identities.** Writes to Nanna's own configuration (`.nanna/**` at any depth, and its configuration directory when that lies inside the repository) and to `.git/**` are refused to every agent. No identity can override this set, and write-capable tools, dev container mounts and patch extraction all consult it (`harness/src/protected.rs`).
  - Tested by `every_fixed_pattern_protects_its_example_path` (`harness/src/protected.rs`), `every_write_capable_tool_refuses_every_protected_pattern_under_a_catch_all_scope` (`harness/src/tools.rs`), `test_create_with_container_using_mounts_protected_roots_read_only` (`harness/src/workspace.rs`), `test_extract_changes_refuses_a_short_name_of_a_protected_file` (`harness/src/workspace.rs`).
- **Repository-level actions are audited, fail closed.** Actions that leave the workspace pass through the action auditor (`harness/src/action_auditor/`), and a failure to review is a refusal, not an approval.
  - Tested by `auditor_error_becomes_a_logged_block` (`harness/src/action_auditor/gate.rs`), `a_log_write_failure_downgrades_even_an_allow_to_a_block` (`harness/src/action_auditor/gate.rs`), `calls_at_or_above_repository_are_reviewed_exactly_once_and_refused_on_a_block` (`harness/src/tools.rs`), `an_effectful_call_with_no_action_gate_attached_is_refused_by_default` (`harness/src/tools.rs`).
- **Commands run in a dev container or not at all.** For delegated tasks on repositories with `flake.nix` and `.devcontainer/`, `run_command` and the cargo tools execute in a per-task dev container, while the agent loop and file tools run in the harness process on a per-task git worktree (see [Dev containers](#dev-containers)). Without that opt-in a delegated task has no command execution tool. `nanna chat`, `nanna agent` and the eval runner work directly in the checkout.
  - Tested by `test_build_tool_registry_for_identity_without_container` (`harness/src/workspace.rs`), `test_build_tool_registry_container_path` (`harness/src/workspace.rs`).

## Known gaps

- **The installer's MCP registration cannot run tasks.** It starts `mcp-serve` inside the harness image, which has no `git`, `nix` or `skopeo`, mounts neither the repository nor the identity cards, and sets `RUST_LOG`, which puts log lines into the protocol stream.
- **`mcp-serve` writes non-protocol text to stdout.** `RUST_LOG=off` silences logging, but starting a dev container still prints status lines there. To debug, read the [files above](#logs-and-state).
- **The Postgres sidecar breaks tasks without network.** At a `none` or `workspace` ceiling the container gets both `--network=none` and the sidecar network, which Podman rejects.
- **The pi route is not usable.** `--pi-route` runs audited tasks, verifiers excepted, on [pi](docs/pi-harness.md) instead of the built-in agent loop. It has only been tested against a fake `podman`, and every routed task currently fails closed.

See [TESTING.md](TESTING.md) for how each layer is tested.
