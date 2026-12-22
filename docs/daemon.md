# The Nanna daemon

One long-lived daemon per user and host should own the task queue, the results and the model containers. Each coding-agent session reaches it through its own small proxy process.

**Status:** there is no daemon on `main`, where every MCP client starts its own `mcp-serve`. Draft [PR #1246](https://github.com/DominicBurkart/nanna-coder/pull/1246) implements the daemon and the proxy (`nanna daemon connect`). Sections marked **proposed** are in neither.

## Parts

```mermaid
flowchart LR
    subgraph Host
        S1["Session in ~/code/a"] --> P1["nanna daemon connect"]
        S2["Session in ~/code/b"] --> P2["nanna daemon connect"]
        B["Container broker (proposed)"]
    end
    subgraph D["Daemon container"]
        M["mcp-serve --listen<br/>queue, results<br/>model gate (proposed)"]
    end
    P1 -- "podman exec" --> M
    P2 -- "podman exec" --> M
    B -- "podman exec" --> M
    B -- "start / stop (proposed)" --> O["Model container"]
    M -- "chat" --> O
```

The daemon uses named volumes only, publishes no ports and has no access to Podman. Its socket is a file inside the container, reached through `podman exec`.

## First call and later calls

Each client starts `nanna daemon connect` when it launches, before any tool call. The first proxy finds no daemon and creates it. Later ones attach.

Before the first call, `nanna daemon catalog install` must have filled the config volume and the installer's pod must exist, or creation fails. `nanna daemon repos sync` creates the repository volumes. Volumes are mounted when the container is created, so a new repository needs `nanna daemon restart`.

```mermaid
sequenceDiagram
    participant A as Session A
    participant PA as Proxy A
    participant D as Daemon
    participant B as Session B
    participant PB as Proxy B
    A->>PA: start
    PA->>D: create container
    PA->>D: ping until it answers
    PA->>D: attach
    A->>D: assign_task
    D-->>A: task_id
    B->>PB: start
    PB->>D: inspect: already running
    PB->>D: check version, attach
    B->>D: assign_task
    D-->>B: task_id
```

| Situation | What happens |
| --- | --- |
| No container | Created, then the proxy waits for the socket to answer |
| Stopped container | Started |
| Running | Attached |
| Two sessions create it at once | The loser attaches to the winner's container |
| Daemon from another build, same wire protocol | A warning, and the session continues |
| Different wire protocol | The session fails and names `nanna daemon restart`. A running daemon is never replaced silently |
| Daemon dies mid-session | The proxy restarts it and replays the MCP handshake. Running tasks are reported `failed` (`DaemonRestarted`) |

`assign_task` refuses an unknown repository or identity, or a request that breaks a card's rules, at once. Otherwise it returns as soon as the task is saved, and a refusal by the model auditor appears later as a failed task.

## Sessions in different directories

All sessions share one daemon, one queue and one identity catalog. A session's working directory is never sent.

**In #1246**, the daemon works on its own clones under `/repos`, one volume per repository named in a card's `scope.repos`. A session names a repository: `owner/name`, a URL or a `list_repos` path. An absolute host path is matched by its last segment, with a note in the reply, so passing `~/code/a` expanded gets the clone called `a`, without that directory's local work. This means:

- Clones are anonymous, so private repositories are not available.
- Clones move forward only on `nanna daemon repos sync`.
- Unpushed and uncommitted work is invisible to the agent.
- A task returns changed files and a patch. The calling session applies them.

**Proposed:** on `assign_task`, the proxy, which runs on the host in the session's directory, sends the commits the daemon lacks as a `git bundle` over its existing connection. The agent then starts from the session's `HEAD`, private repositories work without credentials, and no host directory is mounted. Uncommitted changes stay behind. A client that starts the proxy elsewhere gets the #1246 behaviour.

The costs: the proxy stops being a pass-through, private code is stored in the daemon where every session's tasks can reach it, and the bundles need a volume that is already mounted, since adding one restarts the daemon and fails running tasks.

**In #1246**, sessions are not isolated from each other:

- `list_tasks` shows every session's tasks, and any session can cancel any task.
- A retry key (`client_ref`) is matched per identity, not per session or repository. Two sessions that use the same identity and key get the same task.
- Model time is shared. The model gate (**proposed**, not yet wired in) admits agents in the order they asked, whichever session they came from.

## When every session has closed

**In #1246**, closing a session ends only its proxy. Queued and running tasks continue, and results are kept for 14 days. The daemon never stops by itself, and it uses the installer pod's Ollama container, which also stays up.

**Proposed:** tasks still finish. When the last one ends, the model gate stops the model container. The daemon stays up, holding no model.

```mermaid
stateDiagram-v2
    [*] --> Stopped
    Stopped --> Idle: a session connects
    Idle --> Working: assign_task
    Working --> Working: sessions come and go
    Working --> Idle: last task ends, model container stopped
    Idle --> Stopped: nanna daemon stop
    Working --> Stopped: nanna daemon stop, running tasks fail
```

After a reboot the daemon returns on the next call, or at boot if `nanna daemon install` was run with lingering enabled.

## What has to change

| Gap | Change |
| --- | --- |
| The daemon cannot start model containers | A broker on the host connects to the daemon with `podman exec`, and accepts only catalog model names and fixed images |
| The daemon cannot start dev containers | The same broker. Until then the only repository code that runs is `cargo`, sandboxed inside the daemon, after `nanna daemon cargo vendor` |
| `nanna agent`, `chat`, `delegate` and `backlog-sync` are separate processes | Until they go through the daemon, they are outside the one-model limit ([#1206](https://github.com/DominicBurkart/nanna-coder/issues/1206)) |
| #1246 builds on [#1243](https://github.com/DominicBurkart/nanna-coder/pull/1243) and conflicts with `main` | Land #1243, then merge `main` into #1246 |

## Decisions needed

1. **Session commits:** send them to the daemon as proposed, or keep public clones only?
2. **Idle daemon:** stay up (proposed), or exit after some minutes with no sessions and no tasks? Its idle memory use has not been measured.
3. **Broker lifetime:** started by `connect` and stopped with the daemon (proposed), or a second systemd unit? With `nanna daemon install` the daemon comes back at boot and resumes queued tasks before any session connects, so that setup needs the unit.
