# MCP API

Reference for the interface summarised in [ARCHITECTURE.md](../ARCHITECTURE.md#usage).

## Tools

Nanna exposes its coding capability as a **task-augmented tool** rather than a bespoke poll/result tool surface. `tools/list` advertises:

- **`assign_task`** — declared with `execution.taskSupport: "optional"`. Submit a coding task (natural-language description, target repo and the required `identity` name); Nanna spawns an agent loop in an isolated worktree under that registered identity's scope. A missing `identity` is rejected with `-32602`. The request is then reviewed by the spawn auditor (`auditor::SpawnGate`): a `Block`, an `Escalate` (the spawn is refused and the escalation goes to the local record and to the GitHub issue and webhook sinks when configured with `NANNA_ESCALATION_REPO` plus a token (`NANNA_ESCALATION_GITHUB_TOKEN` or `GITHUB_TOKEN`), or `NANNA_ESCALATION_WEBHOOK_URL`) or an auditor failure is refused with `-32602` and nothing is queued. Only an `Allowed` proof reaches `TaskManager::submit_spawn`, which runs the task under the audited identity, and refuses a target repository other than the audited one, a repository outside the identity's `scope.repos`, or a model other than the identity's. The card chooses the model; an explicit `model` argument must equal it. The optional `episode_id`, `orchestrator_session_id`, `merge_base_sha`, `merge_ours_sha`, `merge_theirs_sha` and `shadow` arguments are format-checked and copied to the task's delegation record; they never change how the task runs. A `tools/call` augmented with a `task` field (per the Tasks extension) returns a `CreateTaskResult` carrying a `taskId` and initial `working` status. A plain call, which is what Claude Code sends, waits for the task and returns the same result `tasks/result` would. While it waits, a request with a `progressToken` receives `notifications/progress` every 10 seconds, and `notifications/cancelled` or closing the connection cancels the task.
- **`onboard_repo`** — an ordinary synchronous tool (no task augmentation) that generates a `flake.nix` and a minimal `.devcontainer/devcontainer.json` for a pure-Cargo Rust repository that lacks them. A repository with its own `flake.nix` gets only `.devcontainer/`, and only when the flake text names `devContainerImage`.
- **`hub_inbox`** and **`hub_send`** — listed by `mcp-serve` when the message hub is available; see [docs/message-hub.md](message-hub.md).
- **`plan_task`** — task-augmented, listed only with a planner model (`--planner-model` or `NANNA_PLANNER_MODEL`). Its task ids are `plan-<uuid>` and its results carry no `failure_kind`.

## Task lifecycle

The task lifecycle uses the standard Tasks methods instead of custom tools:

- **`tasks/get`** — poll a task's status by `taskId` (`working`, `completed`, `failed`, or `cancelled`) with `createdAt`/`lastUpdatedAt`/`ttl`/`pollInterval` metadata. Non-blocking.
- **`tasks/result`** — retrieve the terminal `CallToolResult` (result summary, patch, tool calls, model). Blocks until the task reaches a terminal state; carries the `io.modelcontextprotocol/related-task` metadata.
- **`tasks/list`** — enumerate all tasks Nanna is tracking with their statuses. The result's `_meta.queue` carries the scheduler's backlog metrics (depth, parked, running, age of the oldest entry, per-side dispatch counts); `_meta.leases` the coordination lease snapshot; `_meta.escalations` the escalation snapshot (tracked keys, live incident holds, repositories whose production work is held).
- **`tasks/cancel`** — request cancellation by `taskId`; the task transitions to `cancelled`. Cancelling an already-terminal task returns `-32602`.

A completed result has `no_cargo_tools`, a sentence saying why, when the installed command could not offer the task the cargo tools of a repository that has a dev container (for example, its commit has no image). The field is absent otherwise. When the agent loop fails, the same sentence ends the `error` message instead.

Terminal results also carry `token_usage`, `wall_time_ms` and `terminal_reason`: in the result JSON when the task completed, and also in `structuredContent` when it failed or was cancelled. `token_usage` is null when no model call reported usage. While serving MCP, each task that reaches a final state appends one record to `delegations.jsonl` (`NANNA_DELEGATIONS_PATH`, else `$XDG_DATA_HOME/nanna/`, else `~/.local/share/nanna/`), described by [the record schema](schemas/delegation-record.v1.schema.json).

The server advertises `capabilities.tasks: { list, cancel, requests: { tools: { call } } }` at `initialize`. Task IDs are UUIDv4 with no authorization-context binding — appropriate for a single-user local stdio server (see the Tasks spec's security considerations). `input_required`/elicitation is out of scope for this revision.

## Failure kinds

A caller can classify a failure without parsing prose. `tasks/result` for a failed task keeps the human-readable text content and adds `structuredContent` with `failure_kind`, the original `error_type` label, the `error` message and the diagnostics (without `tool_call_history` and `conversation_snapshot`, which appear only in the text content); a cancelled task carries `failure_kind = "cancelled"`. A synchronous `assign_task` refusal is a JSON-RPC error whose `data.failure_kind` is `spawn_refused` (the gate or scope refused the spawn) or `invalid_request` (malformed arguments). `failure_kind` is one of `max_iterations`, `wall_clock`, `state_error`, `task_check_failed`, `protected_path_violation`, `scope_error`, `identity_unavailable`, `model_unavailable`, `container_setup_failed`, `workspace_setup_failed`, `impact_error`, `queue_error`, `restore_refused`, `spawn_refused`, `invalid_request`, `cancelled` or `unclassified` (`nanna::failure::FailureKind`). A task refused at submission because its lineage disagrees with its audit proof (`LineageInconsistent`) is `spawn_refused`. A session registry write failure makes `assign_task` refuse with `spawn_refused`; on an already queued entry or at restore (`SessionRegistryFailed`, `RestoreSessionRegistryFailed`) it is `queue_error`, as is a queue persistence failure. A verifier run maps `VerificationFailed` to `task_check_failed`, `VerifierRequiresContainer` and `VerifierExecFailed` to `container_setup_failed`, and `VerifierChecksInvalid` (a missing or malformed `.nanna/verify.toml`) to `workspace_setup_failed`, the kind the other repository-declared `.nanna` files already get when they cannot be loaded (`WorkspaceCreationFailed`); `invalid_request` stays reserved for malformed arguments of a request. A verifier whose card ceiling is not `workspace` fails with `ScopeError` (`scope_error`), a declaration with more checks than the task's `max_iterations` with `MaxIterationsExceeded` (`max_iterations`), and a check the action gate or scope refuses with `ScopeError`. The `error_type` labels are unchanged, and a test fails when `task.rs` gains a label literal, or any `harness/src` module an `ERROR_*` constant, that has no mapping.

## Default model

A default model is required. `mcp-serve` and `delegate` take it from `--model`, else `NANNA_MODEL`; with neither, nanna probes the device and uses the largest Gemma 4 variant that fits (sizes read from the Ollama registry), provided it is already pulled, and otherwise refuses to start with an `ollama pull <tag>` hint. Their spawn and action auditors use the default model unless `--audit-model` is given; an explicit `--audit-model` means the default is not resolved at all. `chat`, `agent` and `backlog-sync` resolve the default the same way. `backlog-sync` queues each task on its identity card's model and refuses an issue when `--model` names a different one. `delegate` and `backlog-sync` no longer fall back to rules-only auditing. See [message-hub.md](message-hub.md) section 8.5.

## Queueing

Submissions beyond the concurrency limit are queued, not rejected. `nanna::scheduler` orders the backlog by submission time and dispatches it with a hybrid FIFO/LIFO policy (half the slots chase the newest work, half serve the oldest); queued entries are persisted to a JSON Lines log (`NANNA_QUEUE_PATH`, default `~/.local/state/nanna/queue.jsonl`) and restored when `mcp-serve` starts. The scheduler also supports a per-repository cap and parked (`not_before`) entries, but no command sets either yet (`backlog-sync --max-per-repo` caps ingestion, not dispatch); availability windows (`nanna::windows`) are not applied by parking queue entries. The `backlog-sync` subcommand pulls open GitHub issues into that log as tasks, skipping issues already queued or already claimed by an open pull request carrying a `Nanna-Identity:` marker.

## Escalation

When a producer (auditor verdict, rollout halt, budget exhaustion, repeated scope denials, incident postmortem) cannot proceed, it hands off through `nanna::escalation`: a deterministic-title GitHub issue labelled `nanna-escalation` (repeats comment on the open issue) and/or a JSON webhook, every body redacted. Occurrences are logged to `escalations.jsonl` beside the queue log (`NANNA_ESCALATION_PATH`) and identical escalations inside a window collapse into a counter. An `incident` escalation records a hold: the rollout executor holds production work for that repository, and task tool registries refuse production-class calls while any hold exists, until a human runs `nanna escalation resolve <id>`; no agent tool can clear it.

## Command surface

The CLI subcommands, and the MCP methods that `mcp-serve` exposes to orchestrators.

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
        agents["agents list"]
        health
        defaultmodel["default-model"]
        backlogsync["backlog-sync"]
        escalation["escalation resolve"]
        hub["hub sessions / quarantine"]
        auditor["auditor record-scorecard / eval"]
        deploy
        effects["effects graph / propose"]
        impact
        swebench["swe-bench-report"]
        chat ~~~ models
        agent ~~~ tools
        health ~~~ defaultmodel
        agents ~~~ backlogsync
        escalation ~~~ hub
        auditor ~~~ deploy
        effects ~~~ impact
        swebench ~~~ mcpserve
        swebench ~~~ delegate
    end
    subgraph MCP["MCP (stdio, via mcp-serve) — Tasks extension"]
        assign_task["assign_task (taskSupport: optional)"]
        onboard_repo
        plan_task["plan_task (only with a planner model)"]
        hub_inbox["hub_inbox, hub_send (when the hub is available)"]
        tget["tasks/get"]
        tresult["tasks/result"]
        tlist["tasks/list"]
        tcancel["tasks/cancel"]
    end
    mcpserve --> MCP
    delegate -.->|in-process client| MCP
    classDef cli stroke:#46EDC8,fill:#DEFFF8,color:#378E7A
    classDef mcp stroke:#FFB703,fill:#FFE8B6,color:#8B4513
    class chat,agent,delegate,mcpserve,models,tools,agents,health,defaultmodel,backlogsync,escalation,hub,auditor,deploy,effects,impact,swebench cli
    class assign_task,onboard_repo,plan_task,hub_inbox,tget,tresult,tlist,tcancel mcp
```
