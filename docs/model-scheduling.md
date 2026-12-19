# Model container scheduling

Running a model is expensive, so Nanna should keep no model container up when no agent needs one, and at most one otherwise. `NANNA_MAX_MODEL_CONTAINERS` raises that limit.

**Status:** the admission gate (`harness/src/model_gate.rs`) and its tests exist. Nothing calls it yet: `mcp-serve` still sends every request to Ollama on `localhost:11434`.

## Rules

1. A container starts when the first agent that needs its model is admitted.
2. Agents using the same model share its container.
3. Agents are admitted in the order of their task's request time. A later request for the running model waits behind an earlier request for another model, so no model is starved.
4. A container with no agents stops when nothing queued needs its model, or when the next agent in line needs its slot.
5. If a container cannot be stopped, no other starts over the limit. The waiting agent fails instead.
6. A task that needs another model lends its slot and gets it back ahead of later requests.
7. A start that takes more than 15 minutes is abandoned and its container removed.
8. On shutdown, every container stops, including ones agents are still using.

## Parts, once wired

```mermaid
flowchart LR
    Q["Task queue<br/>oldest first"] -- "reserve(model)" --> G["Admission gate<br/>limit: 1"]
    G -- "start / stop" --> B["Container backend<br/>(Podman, PR #1205)"]
    B --> C["One Ollama container"]
    G -- "permit: endpoint" --> A["Agent loop"]
    A -- "chat" --> C
```

## Two models, one slot

A coding agent is running when a Lean proof task and then another coding task arrive.

```mermaid
sequenceDiagram
    participant G as Gate
    participant B as Backend
    participant C1 as Coding task 1
    participant L as Lean task
    participant C2 as Coding task 2
    C1->>G: reserve gemma4 (request time 1)
    G->>B: start gemma4
    G-->>C1: permit
    L->>G: reserve leanstral
    C2->>G: reserve gemma4
    Note over L,C2: both wait, C2 behind L
    C1->>G: release
    G->>B: stop gemma4
    G->>B: start leanstral
    G-->>L: permit
    L->>G: release
    G->>B: stop leanstral
    G->>B: start gemma4
    G-->>C2: permit
    C2->>G: release
    G->>B: stop gemma4
```

## Life of a container

```mermaid
stateDiagram-v2
    [*] --> Down
    Down --> Starting: agent at head of queue, slot free
    Starting --> Up: ready
    Starting --> Down: start failed, agent fails
    Up --> Up: another agent joins or leaves
    Up --> Stopping: unused and unneeded, slot wanted, or shutdown
    Stopping --> Down: removed
    Stopping --> Up: removal failed
```

## Open decision: how do auditors get a model?

Auditors are models too. The spawn auditor runs inside `assign_task`, before the task is queued. The action auditor runs while a task holds its model, on every action at the `repository` [effect class](../ARCHITECTURE.md#key-invariants) or higher.

With one slot, this deadlocks if a task keeps its model while it waits for an audit: a request for another model can be ahead of the audit in the queue, waiting for the slot the task holds. It happens even when the auditor uses the task's own model. So the gate offers `lend`: it queues the audit and the task's return with the task's request time, then releases the model.

| Option | Cost |
| --- | --- |
| **A. Audits queue at the gate and keep the task's place** (recommended) | When the models differ, each audit unloads and loads twice. Load time is not yet measured. |
| B. The auditor has its own slot, outside the limit | No swaps, but two containers can be up. |
| C. The task's model audits it | No swaps, one container, but a model reviews its own actions. |

Under A:

- The spawn audit moves from submission to dispatch. A refusal then arrives as a failed task (`spawn_refused`) instead of an error from `assign_task`.
- The task lends its slot for each audit. If the auditor uses the task's model and nothing older is waiting, the container keeps running.

```mermaid
sequenceDiagram
    participant T as Lean task
    participant G as Gate
    participant B as Backend
    participant A as Action auditor
    T->>G: lend(auditor model)
    G->>B: stop leanstral, start auditor model
    G-->>A: permit
    A-->>T: verdict
    A->>G: release
    G->>B: stop auditor model, start leanstral
    G-->>T: permit
```

## Still to wire

- Reserve in dispatch order, and switch the queue to oldest first (today half the slots take the newest task).
- A backend over [PR #1205](https://github.com/DominicBurkart/nanna-coder/pull/1205), which runs one Podman container per model and cleans up after crashes.
- Point each task at its permit's endpoint, and start `mcp-serve` without a running Ollama.
- Send audits through the gate (option A).
- Keep an option to use an Ollama you run yourself.

The gate limits one `nanna` process. Holding the limit across several processes on a host is part of [#1206](https://github.com/DominicBurkart/nanna-coder/issues/1206), as is checking that a model fits in memory.
