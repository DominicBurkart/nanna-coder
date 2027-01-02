# Nanna architecture

**Contents**

- [Overview](#overview)
- [Key Invariants](#key-invariants)
- [Usage](#usage)
  - [Connect an orchestrator](#connect-an-orchestrator)
  - [Delegation Sequence](#delegation-sequence)
  - [Configuration and state](#configuration-and-state)
- [Harness Control Flow](#harness-control-flow)
- [Container Topology](#container-topology)
- [Agent Runtime](#agent-runtime)

## Overview

Nanna is a parallel execution path beside a frontier agent, not a replacement for it. The frontier agent keeps interaction and orchestration, and decides which work suits a more constrained, specialized environment. That work goes to Nanna; everything else stays on the frontier path. Guardrails belong to the Nanna harness: deterministic checks in the execution environment, plus auditors, some of them model-backed, that fail closed.

```mermaid
flowchart TB
    A["Frontier agent<br/>interaction & orchestration"]
    subgraph N["Nanna · self-hosted"]
        direction TB
        C["Harness"]
        E["Isolated containers"]
        F["Specialized local models"]
        C --> E
        C --> F
    end
    G["Frontier model<br/>provider-hosted"]
    A <-- "delegated work" --> C
    A <-- "everything else" --> G
    classDef frontier fill:#242b50,stroke:#8998ff,color:#fff
    classDef nanna fill:#38243e,stroke:#d69ae9,color:#fff
    class A,G frontier
    class C,E,F nanna
```

Delegated work reaches the harness over MCP on your machine; the harness calls local models served by Ollama on `localhost:11434`. Everything the frontier agent keeps never passes through Nanna.

## Key Invariants

- **One entry point.** External orchestrators reach Nanna only through the MCP interface served by `mcp-serve` (see [Usage](#usage)). The orchestrator keeps responsibility for global task completion; if Nanna is unavailable its calls fail and the orchestrator falls back to its own subagents.
  - Base tool list pinned by `test_tools_list_returns_two_tools` (`harness/src/mcp/mod.rs`).
  - Optional additions pinned by `with_a_hub_tools_list_is_the_base_tools_plus_exactly_hub_inbox_and_hub_send` (`harness/src/mcp/hub_tools.rs`), `plan_task_is_listed_and_requires_task_augmentation_with_a_planner_model` (`harness/src/mcp/plan.rs`).
- **Effects have a total order.** Every tool call is classified by blast radius (`EffectClass`, `harness/src/effects.rs`), from `None` (pure read) up to `Production`. A tool declares the maximum class it can reach, and role-based access, auditing and container network policy all compare against a single ceiling.
  - Ordering and network policy tested by `ordering_matches_position_in_all` (`harness/src/effects.rs`), `network_policy_follows_the_effect_ceiling` (`harness/src/container.rs`).
  - Audit threshold tested by `calls_at_or_above_repository_are_reviewed_exactly_once_and_refused_on_a_block` (`harness/src/tools.rs`).
- **Protected paths sit above identities.** Writes to Nanna's own configuration (`.nanna/**` at any depth, and its configuration directory when that lies inside the repository) and to `.git/**` are refused to every agent. No identity can override this set, and write-capable tools, dev container mounts and patch extraction all consult it (`harness/src/protected.rs`).
  - Tested by `every_fixed_pattern_protects_its_example_path` (`harness/src/protected.rs`), `every_write_capable_tool_refuses_every_protected_pattern_under_a_catch_all_scope` (`harness/src/tools.rs`), `test_create_with_container_using_mounts_protected_roots_read_only` (`harness/src/workspace.rs`), `test_extract_changes_refuses_a_short_name_of_a_protected_file` (`harness/src/workspace.rs`).
- **Repository-level actions are audited, fail closed.** Actions that leave the workspace pass through the action auditor (`harness/src/action_auditor/`), and a failure to review is a refusal, not an approval. Under an identity whose container has a network, the auditor model must also allow every call to `run_command` and to the cargo and capability tools, whatever their effect class (`is_networked_command` in `harness/src/action_auditor/rules.rs`).
  - Tested by `auditor_error_becomes_a_logged_block` (`harness/src/action_auditor/gate.rs`), `a_log_write_failure_downgrades_even_an_allow_to_a_block` (`harness/src/action_auditor/gate.rs`), `calls_at_or_above_repository_are_reviewed_exactly_once_and_refused_on_a_block` (`harness/src/tools.rs`), `an_effectful_call_with_no_action_gate_attached_is_refused_by_default` (`harness/src/tools.rs`), `a_networked_shell_runs_only_when_the_review_succeeds_and_allows` (`harness/src/action_auditor/llm.rs`), `a_networked_card_has_every_container_tool_call_reviewed` (`harness/src/tools.rs`).
- **Commands run in a dev container or not at all.** For delegated tasks on repositories with `flake.nix` and `.devcontainer/`, `run_command` and the cargo tools execute in a per-task dev container, while the agent loop and file tools run in the harness process on a per-task git worktree (see [Container Topology](#container-topology)). The command `scripts/install.sh` writes runs nanna in a container, which cannot start another, so that command, on the host, runs `cargo_check`, `cargo_build` and `cargo_test` for it: one offline container per call, with the worktree volume as a discarded overlay (`harness/src/dev_check.rs`). For `nanna delegate` the image is frozen before the task starts. `nanna mcp-serve` gets one volume, called a slot, for each task it can run at once. Each of its requests names a slot and a full commit, and the host looks up that commit's image under this repository's own tag. A slot is reused only after its check has stopped and the finished task's worktree is gone. Without `flake.nix` and `.devcontainer/` a delegated task has no command execution tool. A task whose identity restricts paths has none either, except a verifier, whose `run_checks` runs the repository's declared checks in the dev container. `nanna chat`, `nanna agent` and the eval runner work directly in the checkout.
  - Tested by `test_build_tool_registry_for_identity_without_container` (`harness/src/workspace.rs`), `test_build_tool_registry_for_identity_with_container` (`harness/src/workspace.rs`), `a_path_restricted_card_gets_no_tool_that_runs_in_the_container` (`harness/src/tools.rs`), `a_slot_is_reused_only_once_its_check_has_stopped` and `a_slot_that_is_not_empty_or_cannot_be_stopped_is_never_reused` (`harness/src/dev_check/tests.rs`), `two_tasks_of_a_server_are_checked_at_once_in_their_own_volume_and_image` and `a_server_refuses_a_hostile_slot_or_commit` (`harness/tests/installed_dev_containers.rs`), `the_host_runs_cargo_only_for_the_commit_it_has_an_image_of` (`harness/src/workspace.rs`), `a_well_formed_request_runs_cargo_in_the_frozen_image_and_is_answered` and `hostile_lines_are_refused_and_start_nothing` (`harness/tests/installed_dev_containers.rs`).

## Usage

### Connect an orchestrator

The `mcp-serve` subcommand starts a JSON-RPC 2.0 server over stdio that implements the Model Context Protocol (protocol revision `2025-11-25`), including the [MCP Tasks extension](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks) for long-running operations. External orchestrators connect to Nanna exclusively through this MCP interface; those without MCP Tasks call `assign_task` plainly and wait for the result. The `delegate` CLI subcommand is a first-party client of the same interface (it drives an in-process server over an in-memory channel), so the CLI and external orchestrators exercise identical wire semantics.

Before the first run, install with `scripts/install.sh`, or put a `nanna` binary on `PATH`, pull a model and run `nanna init`. Identity cards, including the required `auditor` card, live in `~/.config/nanna/agents/` ([setup](docs/book/ch01-02-installation.md)). Then register the server with any MCP client:

```json
{
  "mcpServers": {
    "nanna": { "command": "nanna", "args": ["mcp-serve"] }
  }
}
```

Each task names an `identity`: a card that sets its model, tools, paths and effect ceiling. A repository may override a card in `.nanna/agents/`, narrowing what it can reach but never widening it. See [scope limits and the verifier identity](docs/identities.md).

### Delegation Sequence

The orchestrator submits a task with `assign_task`, keeps working, polls `tasks/get`, and collects the summary and patch with `tasks/result`. `tasks/list` and `tasks/cancel` complete the lifecycle. Tools, failure kinds, queueing and escalation are specified in the [MCP API reference](docs/mcp-api.md).

```mermaid
sequenceDiagram
    participant O as Orchestrator (Requestor)
    participant N as Nanna (Receiver)
    O->>N: tools/call assign_task (task: {ttl})
    N-->>O: CreateTaskResult (taskId, status: working)
    Note over O: continues other tasks
    Note over N: agent loop in worktree
    O->>N: tasks/get(taskId)
    N-->>O: working
    O->>N: tasks/get(taskId)
    N-->>O: completed
    O->>N: tasks/result(taskId)
    N-->>O: CallToolResult (summary, patch, ...)
```

### Configuration and state

- `--model` or `NANNA_MODEL`: the default model, used by the auditors unless `--audit-model` is given. Tasks use their identity card's model. Without either, Nanna selects the largest Gemma 4 variant that fits the device and refuses to start unless it is already pulled.
- `--planner-model` or `NANNA_PLANNER_MODEL`: enables `plan_task`.
- `NANNA_CONFIG_DIR`: the host configuration directory, else `$XDG_CONFIG_HOME/nanna`, else `~/.config/nanna`.
- `NANNA_QUEUE_PATH`: the task queue log, `~/.local/state/nanna/queue.jsonl` by default.
- `NANNA_ESCALATION_PATH`: the escalation log, `escalations.jsonl` beside the queue log by default.
- `NANNA_AUDIT_TIMEOUT_SECS`: how long a model audit may take, 1 to 3600 seconds, 300 by default. The re-audit of queued tasks at startup uses 20 seconds unless it is set.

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

## Container Topology

For delegated tasks that opt in, the harness edits a per-task git worktree and runs agent-issued commands in the dev container that mounts it; the harness's own `git` and `nix build` calls run on the host. See [TESTING.md](TESTING.md) for the test topology and how each layer is exercised.

```mermaid
---
config:
  theme: redux-dark
  layout: elk
---
flowchart TD
    H(["Harness process<br/>agent loop and file tools"]) -- Queries --> M(["Model"])
    H -- Edits --> W(["Per-task git worktree"])
    H -- "Runs commands in" --> C(["Dev Container<br/>only with flake.nix and .devcontainer/"])
    W -- "Mounted at /workspace" --> C
    C -- "Shares a task network with" --> S(["Sidecars (optional)"])
    H -. "pi route, off by default" .-> P(["pi agent container"])
```

## Agent Runtime

Delegated tasks use the in-process agent loop by default. A pi path is wired but opt-in: with `--pi-route`, `mcp-serve` and `delegate` run audited tasks (verifiers excepted) on pi in a container, behind a harness-neutral adapter seam and a host-side capability broker. It is not usable yet: it has only been tested against a fake `podman`, and until a pi image and a model path exist every routed task fails closed. See [docs/pi-harness.md](docs/pi-harness.md).
