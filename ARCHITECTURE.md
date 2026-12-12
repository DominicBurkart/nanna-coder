**Contents**

- [Overview](#overview)
- [Key Invariants](#key-invariants)
- [Primary Use-Case (Background Agents Delegate Tasks to Nanna)](#primary-use-case-background-agents-delegate-tasks-to-nanna)
- [API](#api)
- [Delegation Sequence](#delegation-sequence)
- [Harness Control Flow](#harness-control-flow)
- [Container Topology](#container-topology)
- [Agent Runtime](#agent-runtime)
  - [Identity scope limits](#identity-scope-limits)
  - [Verifier identity](#verifier-identity)

# Overview

Nanna is a parallel execution path beside a frontier agent, not a replacement for it. The frontier agent keeps interaction and orchestration, and decides which work suits a more constrained, specialized environment. That work goes to Nanna; everything else stays on the frontier path. Guardrails belong to the Nanna harness: they are properties of the execution environment, not another agent or model.

```mermaid
flowchart TB
    A["Frontier agent<br/>interaction & orchestration"]
    subgraph N["Nanna · self-hosted"]
        direction TB
        C["Harness"]
        E["Isolated containers"]
        F["Specialized local models"]
        C --> E --> F
    end
    G["Frontier model<br/>provider-hosted"]
    A <-- "delegated work" --> C
    A <-- "everything else" --> G
    classDef frontier fill:#242b50,stroke:#8998ff,color:#fff
    classDef nanna fill:#38243e,stroke:#d69ae9,color:#fff
    class A,G frontier
    class C,E,F nanna
```

# Key Invariants

- **One entry point.** External orchestrators reach Nanna only through the MCP interface served by `mcp-serve` (see [API](#api)). The orchestrator keeps responsibility for global task completion; if Nanna is unavailable its calls fail and the orchestrator falls back to its own subagents.
- **Effects have a total order.** Every tool call is classified by blast radius (`EffectClass`, `harness/src/effects.rs`), from `Workspace` up to `Production`. A tool declares the maximum class it can reach, and role-based access, auditing and scheduling all compare against a single ceiling.
- **Protected paths sit above identities.** Writes to Nanna's own configuration (`.nanna/**`, the Nanna configuration directory) and to `.git/**` are refused to every task run by Nanna. No identity can widen this set, and write-capable tools, dev container mounts and patch extraction all consult it (`harness/src/protected.rs`). Every other repository file, CI workflows included, is an ordinary file reviewed in the pull request.
- **Repository-level actions are audited, fail closed.** Actions that leave the workspace pass through the action auditor (`harness/src/action_auditor/`), and a failure to review is a refusal, not an approval.
- **Agents run in isolated containers.** Agent work happens in dev containers separate from the harness container (see [Container Topology](#container-topology)); a binary built there is a sandbox artifact until it is explicitly promoted.

# Primary Use-Case (Background Agents Delegate Tasks to Nanna)

```mermaid
---
config:
  theme: redux-dark
  layout: elk
---
flowchart TD
    %% Provider side
    subgraph ProviderHosted["Provider-Hosted"]
        subgraph ProviderAgent["Primary Agent"]
            OrchestratorHarness["Orchestrator Harness"]
            OrchestratorModel["Provider's Frontier Model"]
            OrchestratorSecondaryModel["Provider's Specialized Secondary Models"]
            OrchestratorHarness --> OrchestratorModel
            OrchestratorHarness --> OrchestratorSecondaryModel
            ProviderDevEnv["Agent Dev Env"]
        end
        OrchestratorHarness --> ProviderDevEnv
    end

    %% Nanna side (Self-hosted or in Provider)
    subgraph Nanna["Nanna"]
        subgraph NannaDev["Containers (Self-hosted or in Provider)"]
            NannaHarness["Nanna Harness"]
            NannaDevEnv["Agent Dev Container(s)"]
            NannaHarness --> NannaDevEnv
        end
        subgraph GatewayHosted["Local or Secondary Provider"]
            NannaModel["Nanna Model"]
        end
    end

    %% Connections between orchestration layers
    OrchestratorHarness --> NannaHarness

    %% Optional external model provider for Nanna
    NannaHarness --> NannaModel

    %% Classes
    classDef area fill:#202020,stroke:#555,stroke-width:1px,color:#DDD
    classDef orchestrator stroke:#9D4EDD,fill:#E0AAFF,color:#5A189A
    classDef subagent stroke:#46EDC8,fill:#DEFFF8,color:#378E7A
    classDef nanna stroke:#FFB703,fill:#FFE8B6,color:#8B4513
    classDef model stroke:#B5179E,fill:#FFD6F0,color:#7209B7

    class ProviderHosted,NannaDev,GatewayHosted area
    class ProviderAgent orchestrator
    class Nanna nanna
    class NannaModel,OrchestratorModel,OrchestratorSecondaryModel model
```

# API

The `mcp-serve` subcommand starts a JSON-RPC 2.0 server over stdio that implements the Model Context Protocol (protocol revision `2025-11-25`), including the [MCP Tasks extension](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks) for long-running operations. External orchestrators connect to Nanna exclusively through this MCP interface. The `delegate` CLI subcommand is a first-party client of the same interface (it drives an in-process server over an in-memory channel), so the CLI and external orchestrators exercise identical wire semantics.

A caller can classify a failure without parsing prose. `tasks/result` for a failed task keeps the human-readable text content and adds `structuredContent` with `failure_kind`, the original `error_type` label, the `error` message and the diagnostics; a cancelled task carries `failure_kind = "cancelled"`. A synchronous `assign_task` refusal is a JSON-RPC error whose `data.failure_kind` is `spawn_refused` (the gate or scope refused the spawn) or `invalid_request` (malformed arguments). `failure_kind` is one of `max_iterations`, `state_error`, `task_check_failed`, `protected_path_violation`, `scope_error`, `identity_unavailable`, `model_unavailable`, `container_setup_failed`, `workspace_setup_failed`, `impact_error`, `queue_error`, `restore_refused`, `spawn_refused`, `invalid_request`, `cancelled` or `unclassified` (`harness::failure::FailureKind`). A task refused at submission because its lineage disagrees with its audit proof (`LineageInconsistent`) is `spawn_refused`. A session registry write failure at submission or restore (`SessionRegistryFailed`, `RestoreSessionRegistryFailed`) is `queue_error`, as is a queue persistence failure. A verifier run maps `VerificationFailed` to `task_check_failed`, `VerifierRequiresContainer` and `VerifierExecFailed` to `container_setup_failed`, and `VerifierChecksInvalid` (a missing or malformed `.nanna/verify.toml`) to `workspace_setup_failed`, the kind the other repository-declared `.nanna` files already get when they cannot be loaded (`WorkspaceCreationFailed`); `invalid_request` stays reserved for malformed arguments of a request. A verifier whose card ceiling is not `workspace` fails with `ScopeError` (`scope_error`), a declaration with more checks than the task's `max_iterations` with `MaxIterationsExceeded` (`max_iterations`), and a check the action gate or scope refuses with `ScopeError`. The `error_type` labels are unchanged, and a test fails when `task.rs` gains a label literal, or any `harness/src` module an `ERROR_*` constant, that has no mapping.

A default model is required. `mcp-serve`, `delegate` and `backlog-sync` take it from `--model`, else `NANNA_MODEL`; with neither, nanna probes the device and uses the largest Gemma 4 variant that fits (sizes read from the Ollama registry), provided it is already pulled, and otherwise refuses to start with an `ollama pull <tag>` hint. The spawn and action auditors use the default model unless `--audit-model` is given; an explicit `--audit-model` means the default is not resolved at all. `delegate` and `backlog-sync` no longer fall back to rules-only auditing. See `docs/message-hub.md` section 8.5.
Nanna exposes its coding capability as a **task-augmented tool** rather than a bespoke poll/result tool surface. `tools/list` advertises:

- **`assign_task`** — declared with `execution.taskSupport: "required"`. Submit a coding task (natural-language description, target repo and the required `identity` name); Nanna spawns an agent loop in an isolated worktree under that registered identity's scope. A missing `identity` is rejected with `-32602`. The request is then reviewed by the spawn auditor (`auditor::SpawnGate`): a `Block`, an `Escalate` (the spawn is refused and the escalation goes to the local record and to the GitHub issue and webhook sinks when configured; see AGENTS.md) or an auditor failure is refused with `-32602` and nothing is queued. Only an `Allowed` proof reaches `TaskManager::submit_spawn`, which runs the task under the audited identity, and refuses a target repository other than the audited one, a repository outside the identity's `scope.repos`, or a model other than the identity's. The card chooses the model; an explicit `model` argument must equal it. Because task support is *required*, clients MUST augment the `tools/call` with a `task` field (per the Tasks extension); a non-augmented call returns `-32601`. The response is a `CreateTaskResult` carrying a `taskId` and initial `working` status.
- **`onboard_repo`** — an ordinary synchronous tool (no task augmentation) that generates a `flake.nix` for a pure-Cargo Rust repository that lacks one.

The task lifecycle uses the standard Tasks methods instead of custom tools:

- **`tasks/get`** — poll a task's status by `taskId` (`working`, `completed`, `failed`, or `cancelled`) with `createdAt`/`lastUpdatedAt`/`ttl`/`pollInterval` metadata. Non-blocking.
- **`tasks/result`** — retrieve the terminal `CallToolResult` (result summary, patch, tool calls, model). Blocks until the task reaches a terminal state; carries the `io.modelcontextprotocol/related-task` metadata.
- **`tasks/list`** — enumerate all tasks Nanna is tracking with their statuses. The result's `_meta.queue` carries the scheduler's backlog metrics (depth, parked, running, age of the oldest entry, per-side dispatch counts); `_meta.leases` the coordination lease snapshot; `_meta.escalations` the escalation snapshot (tracked keys, live incident holds, repositories whose production work is held).
- **`tasks/cancel`** — request cancellation by `taskId`; the task transitions to `cancelled`. Cancelling an already-terminal task returns `-32602`.

The server advertises `capabilities.tasks: { list, cancel, requests: { tools: { call } } }` at `initialize`. Task IDs are UUIDv4 with no authorization-context binding — appropriate for a single-user local stdio server (see the Tasks spec's security considerations). `input_required`/elicitation is out of scope for this revision.

Submissions beyond the concurrency limit are queued, not rejected. `harness::scheduler` orders the backlog by submission time and dispatches it with a hybrid FIFO/LIFO policy (half the slots chase the newest work, half serve the oldest, with an optional per-repository cap); queued entries are persisted to a JSON Lines log (`NANNA_QUEUE_PATH`, default `~/.local/state/nanna/queue.jsonl`) and restored when `mcp-serve` starts. Entries may be parked until a human-availability window opens (`harness::windows`). The `backlog-sync` subcommand pulls open GitHub issues into that log as tasks, skipping issues already queued or already claimed by an open pull request carrying a `Nanna-Identity:` marker.

When a producer (auditor verdict, rollout halt, budget exhaustion, repeated scope denials, incident postmortem) cannot proceed, it hands off through `harness::escalation`: a deterministic-title GitHub issue labelled `nanna-escalation` (repeats comment on the open issue) and/or a JSON webhook, every body redacted. Occurrences are logged to `escalations.jsonl` beside the queue log (`NANNA_ESCALATION_PATH`) and identical escalations inside a window collapse into a counter. An `incident` escalation records a hold that parks production-class work for the repository until a human runs `nanna escalation resolve <id>`; no agent tool can clear it.

```mermaid
---
config:
  theme: redux-dark
  layout: elk
---
flowchart LR
    subgraph CLI["CLI (harness)"]
        chat
        agent
        delegate
        mcpserve["mcp-serve"]
        models
        tools
        agents
        health
        backlogsync["backlog-sync"]
        escalation["escalation resolve"]
    end
    subgraph MCP["MCP (stdio, via mcp-serve) — Tasks extension"]
        assign_task["assign_task (taskSupport: required)"]
        onboard_repo
        tget["tasks/get"]
        tresult["tasks/result"]
        tlist["tasks/list"]
        tcancel["tasks/cancel"]
    end
    mcpserve --> MCP
    delegate -.->|in-process client| MCP
    classDef cli stroke:#46EDC8,fill:#DEFFF8,color:#378E7A
    classDef mcp stroke:#FFB703,fill:#FFE8B6,color:#8B4513
    class chat,agent,delegate,mcpserve,models,tools,agents,health,backlogsync,escalation cli
    class assign_task,onboard_repo,tget,tresult,tlist,tcancel mcp
```

# Delegation Sequence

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

# Harness Control Flow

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

# Container Topology

See [TESTING.md](TESTING.md) for the test topology and how each layer is exercised.

```mermaid
---
config:
  theme: redux-dark
  layout: elk
---
flowchart TD
    B(["Harness Container"]) -- Modifies --> C(["Dev Container"])
    B -- Queries --> n1(["Model"])
    C -- Can compile binary for --> n2(["Sandbox"])
    n2 -- Can be promoted to --> n3(["Release"])
```

# Agent Runtime

Planned: agents run on pi inside containers, behind a harness-neutral adapter seam and a host-side capability broker. The adapter seam exists, and the host-side binding and broker modules exist unwired; nothing launches pi yet. See [docs/pi-harness.md](docs/pi-harness.md).


### Identity scope limits

A task submitted without an identity (`TaskManager::submit`, or `submit_with_identity` with `None`) fails closed: its registry keeps only `EffectClass::None` tools, its container has no network, and a call to any effectful tool is refused and recorded as a `ScopeDenial` attributed to `unscoped`. Effectful work needs a named, registered identity. The backlog sinks refuse a task whose `identity_hint` is missing or not registered at enqueue time. The `nanna chat` and `nanna agent` direct modes and the eval runner do not go through `TaskManager`; they build their own full registry for local interactive use.

`run_command` executes `sh -c` in the dev container, so `scope.paths` and `scope.read_paths` cannot be applied to it. An identity whose `scope.paths` does not include `**`, or that sets `scope.read_paths` at all, never receives `run_command`, even when `scope.tools` names it. Only an identity with `paths = ["**"]` and no `read_paths` can run shell commands, and it is bounded by its effect ceiling and network policy alone. The network reach of a `repository`-ceiling identity holding `run_command` is tracked in #714.

### Verifier identity

An identity whose only tool is `run_checks` (`harness::verify::is_verifier`; the fixture card is `harness/tests/fixtures/identities/global/verifier.toml`) is a verifier. The task never starts an agent loop and consults no model. The harness reads the checks the repository declares in `.nanna/verify.toml` from the base checkout before the worktree exists, then runs each one as a single `sh -c` argument through `<runtime> exec` in the task's dev container, so the host never runs a repository command. The card should use a `workspace` ceiling (no network) and `paths = []`; `.nanna/**` is protected, so the declaration is mounted read-only and an agent cannot change what the checks are. The ceiling is not configurable: a verifier card whose `max_effect` is anything but `workspace` is refused when the card loads and again before any worktree or container exists, because a higher ceiling would turn the container's network on. The ref to verify is the `branch` argument of `assign_task`; the verifier extracts no patch.

```toml
[[check]]
name = "clippy"
command = "cargo clippy --all-targets -- -D warnings"
timeout_secs = 1800
```

A missing, empty, malformed, oversized (64 KiB, 32 checks) or unknown-key declaration refuses the task with `error_type = "VerifierChecksInvalid"`, so verification never passes vacuously. A repository without the dev container opt-in (`flake.nix` and `.devcontainer/`) fails with `VerifierRequiresContainer`. Each check is one `run_checks` call through the task's gated tool registry (scope, production hold and the action gate), so every executed check leaves a record in `action_audit` and costs one of the task's `max_iterations`; the production gate allows `workspace` calls by rule, with no model. A timeout also force-removes the dev container (`<runtime> rm -f <name>`), because killing the `exec` client does not stop the process inside it. Every check runs even if an earlier one fails; a check that exceeds its timeout stops the run and the rest are reported `skipped`, because its process may still be running.

Result shape. Each check yields `{name, command, status, exit_code, timeout_secs, duration_ms, output, output_truncated}` with `status` one of `passed`, `failed`, `timed_out`, `skipped` and `output` the last 8 KiB of stdout then stderr. When every check passes the task is `completed` with the outcomes in `qa_summary.checks`. When any check fails or times out the task is `failed` with `error_type = "VerificationFailed"`, the error names the first such check (`check \`clippy\` failed with exit code 101`), `diagnostics.last_tool_call` is that check's record and `diagnostics.tool_call_history` holds one `run_check` record per check whose `result` is the outcome as JSON. If a check cannot be launched at all the task fails with `VerifierExecFailed`. Under `--network=none`, checks that need the network (for example a cold `cargo fetch`) fail until the image or mounts provide the dependencies offline (#1027).
