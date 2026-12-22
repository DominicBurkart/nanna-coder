# Model container scheduling

With managed model containers on, `mcp-serve` keeps no model container up while no agent needs one, and at most one otherwise.

## Turning it on

Managed model containers are off by default. With them off, `mcp-serve` uses the Ollama on `localhost:11434` as before.

You need Podman and `XDG_RUNTIME_DIR` set (services and CI jobs may not have it).

```bash
NANNA_MANAGED_MODELS=1 nanna mcp-serve --model gemma4:e4b
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `NANNA_MANAGED_MODELS` | unset | `1` or `true` turns this on |
| `NANNA_MAX_MODEL_CONTAINERS` | `1` | How many model containers may be up |
| `NANNA_OLLAMA_IMAGE` | `docker.io/ollama/ollama:latest` | Image to run; it must already be pulled |
| `NANNA_OLLAMA_VOLUME` | `ollama-data` | Volume holding the models |

Auditors use `--audit-model`, else `--model` or `NANNA_MODEL`. Every model a card or auditor names must already be in the volume; a missing one fails the task instead of downloading it. On a host set up by `scripts/install.sh`, add one with `podman exec ollama-service ollama pull <model>`. Otherwise run that command in any Ollama container that mounts the volume. Containers listen on a random loopback port and get no GPU devices. One `nanna` process per user may manage them, and at startup it removes any leftover `nanna-model-*` container. A crash or `SIGKILL` leaves its container running until then; remove it with `podman rm -f`.

If tasks are waiting in the queue at startup, `mcp-serve` loads the auditor model before serving, and does not start if that fails.

The installer's `ollama-service` container runs outside the limit and can hold a model in memory. Stop it if you want the limit to cover the host; `delegate` and other commands that use `localhost:11434` then need another Ollama.

Not supported while on: `--pi-route`, `--planner-model` or `NANNA_PLANNER_MODEL`, and automatic model selection (name the model). `delegate` and the other commands do not use managed containers.

## One model on llama-server

One model name can be served by llama-server on the GPU instead of Ollama, for weights Ollama cannot run. Cards use that name as their `model`; every other name still goes to Ollama.

```bash
NANNA_MANAGED_MODELS=1 NANNA_MAX_MODEL_CONTAINERS=2 \
NANNA_LLAMA_SERVER_MODEL=nemochonk-nano=NemoChonk-Nano-95B-A7B-Preview-UD-IQ2_XXS.gguf \
  nanna mcp-serve --model gemma4:e4b
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `NANNA_LLAMA_SERVER_MODEL` | unset | `<model name>=<GGUF file in the volume>` |
| `NANNA_LLAMA_SERVER_IMAGE` | llama.cpp Vulkan image, pinned by digest | Image to run; it must already be pulled |
| `NANNA_LLAMA_SERVER_VOLUME` | `nanna-models` | Volume holding the GGUF |
| `NANNA_LLAMA_SERVER_DEVICE` | `/dev/dri/renderD128` | GPU render node passed to the container |
| `NANNA_LLAMA_SERVER_CONTEXT` | `262144` | Context size in tokens |

llama-server is asked for `low` reasoning effort, whichever model it serves. Keep the limit at 2 or more: with 1, each audit on another model unloads this one and its prompt cache, so the next turn reads the whole conversation again. A pinned Nano at 256K takes about 29 GiB.

## Rules

1. A container starts when an agent that needs its model reaches the head of the queue and a slot is free.
2. Agents using the same model share its container.
3. Agents are admitted in the order of their task's request time. A later request for the running model waits behind an earlier request for another model, so no model is starved.
4. A container with no agents stops when nothing queued needs its model, or when the next agent in line needs its slot.
5. If a container cannot be stopped, no other starts over the limit. The waiting agent fails instead.
6. A task that needs another model lends its slot and gets it back ahead of later requests.
7. A start that takes more than 15 minutes is abandoned and its container removed.
8. On shutdown, every container stops, including ones agents are still using.

## Parts

```mermaid
flowchart LR
    Q["Task queue<br/>oldest first"] -- "reserve(model)" --> G["Admission gate<br/>limit: 1"]
    G -- "start / stop" --> B["Podman backend"]
    B --> C["One Ollama container"]
    G -- "permit: endpoint" --> A["Agent loop and auditors"]
    A -- "chat" --> C
```

The gate is `harness/src/model_gate.rs`, the slot a task holds is `managed_models.rs`, and the container commands are `podman_backend.rs`.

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

## Auditors

Auditors use a model too, so they queue at the same gate. A task that kept its model while waiting for an audit could deadlock: a request for another model can be ahead of the audit, waiting for the slot the task holds. Instead the task lends its slot, and gets it back ahead of later requests. When the auditor uses the task's model, the container keeps running. When the models differ and the limit is 1, switching to the auditor and back costs two model loads.

The slot is lent before the audit's timeout starts, so loading a model does not count against it.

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
    T->>G: next model call
    G->>B: stop auditor model, start leanstral
    G-->>T: permit
```

## Limits today

- The spawn audit still runs inside `assign_task`. While a different model is in use or queued, the call does not return until the auditor gets the slot, which can outlast a client's timeout. Moving it to dispatch is not done.
- The spawn audit releases its container before the task is queued, so a task on the auditor's model restarts it.
- A verifier task, which calls no model, still waits for its card's model.
- The limit covers one `nanna` process. A host-wide limit and a check that a model fits in memory are [#1206](https://github.com/DominicBurkart/nanna-coder/issues/1206).
