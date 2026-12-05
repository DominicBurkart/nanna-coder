# Running Nanna as a containerised MCP daemon

Nanna exposes its task-delegation tools (`assign_task` and the rest, see [ARCHITECTURE.md](../ARCHITECTURE.md)) through `nanna mcp-serve`. Any MCP client can use them. Besides stdio, `mcp-serve` can run as a long-lived daemon that many short-lived clients attach to.

Nanna only runs inside containers. The daemon is one container with named volumes only: no published ports, no host bind mounts, no `--privileged`, no `--security-opt` and no `:z`/`:Z` relabelling.

## How it fits together

```
MCP client --stdio--> any launcher --podman exec -i--> nanna mcp-attach --unix socket--> nanna mcp-serve --listen
                                                       (in the daemon container, socket /run/nanna/mcp.sock)
```

- `nanna mcp-serve --listen <socket>` owns the task manager, the queue, the leases and the results. There is no network listener: the socket is a file inside the container (mode 0600, in a 0700 directory) and is reachable only through `podman exec`.
- A named volume mounted at `/state` holds `queue.jsonl`, leases, escalations, telemetry and `results/<task_id>.json`.
- `nanna mcp-attach --client <label>` copies stdin to the socket and the socket to stdout (newline-delimited JSON-RPC, nothing else on stdout). A launcher runs it with `podman exec -i` and wires it to the client's stdio.
- A client disconnect ends only its own connection. Running tasks continue, and their results are written to disk when they finish, so a later session (or a restart of the daemon) can read them with `get_task_status`, `get_task_result` and `list_tasks`.

`--client` is a label written to the daemon's log, nothing more. It is not authentication: anyone who can run `podman exec` into the container can claim any name. The security boundary is the container and the identity cards, not that tag.

## Identity cards and repositories

Every `assign_task` names one identity card (optional only when exactly one card is assignable) from the catalog mounted into the daemon (`/etc/nanna/agents`, read-only). The card is the capability envelope: its repositories, paths, effect ceiling, tools and limits. An interface has no identity of its own.

The daemon mounts only named volumes, so no host path resolves inside it. Repositories live in named volumes mounted under `/repos/<name>`, and `repo_path` is that in-container path; a repository name, `owner/name`, `github.com/owner/name` or a GitHub URL is also accepted and resolved to the matching checkout (the result reports `resolved_repo_path`). `assign_task` runs `git worktree add` against `repo_path`, which writes `.git/worktrees/<id>` into the base checkout, so repository volumes are mounted read-write; the worktrees themselves go to the container's temporary directory and the base checkout's files are never edited. The card's `scope.repos` is matched against the checkout's `git remote get-url origin`.

## Calling tools

Clients that send the MCP Tasks `task` field use the Tasks flow and read `tasks/result`. Other clients use plain calls:

1. `assign_task` with `description`, `repo_path` and `identity` (optional when exactly one card is assignable) returns `{"task_id", "status": "working", "next"}` immediately.
2. `get_task_status` with that `task_id` reports `working`, `completed`, `failed` or `cancelled`.
3. `get_task_result` with that `task_id` returns the outcome once terminal. It never blocks; while the task is working it returns the status, so call it again later, from this session or a later one.

`assign_task` acknowledges as soon as the task is registered and persisted; the spawn audit runs afterwards and can take as long as the auditor model needs, so the first status is `working`. A request the audit refuses later reads as `failed` with the refusal reason, and nothing has run. Pass a `client_ref` (1 to 128 printable characters) so a retry is safe within the daemon's lifetime: a second call with the same `identity` and `client_ref` returns the existing task instead of starting another. The `client_ref` index is not part of the persisted task record, so after a daemon restart a finished task is still readable by its `task_id` but a retry with the same `client_ref` starts a new task.

## Results and restarts

When a task reaches a terminal state (completed, failed, cancelled) its `Task` record is written to `/state/results/<task_id>.json` (the state directory is `NANNA_STATE_DIR`, defaulting to the queue file's directory). Files are created mode 0600 in a 0700 directory by writing a temporary file and renaming it; only regular files are read, and symlinks are never followed. At start the daemon reloads them, so `list_tasks`, `get_task_status` and `get_task_result` answer for old tasks. Records older than 14 days (`NANNA_RESULT_RETENTION_DAYS`) are pruned at start and daily. A record is the full task, including its patch, tool-call history and, for a failed task, the conversation snapshot, so treat the state volume as sensitive.

If the daemon dies while a task is running, the task is reported as `failed` with `error_type: "DaemonRestarted"` after the next start. It is safe to resubmit. Tasks that were still queued or being audited are re-audited and run by the existing restore path.

A launcher that keeps the connection alive should treat a lost attach session as retryable: a call in flight when the daemon restarted may not have reached it, so read-only calls are safe to retry, and for `assign_task` check `list_tasks` first if you need to be sure it was not already accepted.

## Cargo tools and the sandbox

Plain-path tasks never execute repository code. The cargo tools (`cargo_check`, `cargo_test`, `cargo_build`) do: `build.rs`, proc macros and test binaries from the repository under test run inside the daemon container. They are therefore offered only when real containment is available, and only to a card that lists the tool by exact name (`*` and `cargo_*` never grant them).

Dependencies must be vendored into a named volume that is mounted read-only at `/cargo`, with `CARGO_HOME=/cargo`, `CARGO_NET_OFFLINE=true` and `NANNA_SANDBOX_HIDE=/repos:/etc/nanna:/state`. Without that volume the daemon starts and the cargo tools are absent; the reason is reported through `ToolRegistry::tools_unavailable()`.

A repository that commits a `Cargo.lock` is built with `--frozen`. One without a lockfile is built with `--offline`, and nanna gives the run an empty `Cargo.lock` owned by the task's uid that is removed afterwards, so it never reaches the patch.

Each cargo run goes through the `nanna-sandbox` helper, which, in order: refuses unless root, sets CPU, file-size and core rlimits, drops all groups and switches to a per-task unprivileged uid, unshares user, net, ipc, uts and mount namespaces, mounts an empty tmpfs over each hidden path, sets `PR_SET_NO_NEW_PRIVS`, changes directory and execs. The parent runs it with a cleared environment, a per-task scratch directory (mode 0700, never inside `/repos`) and a wall-clock timeout (default 900 s) that kills the process group and then every process of the uid.

Residual risks:

- A hostile build script runs as an unprivileged uid. It cannot write the repository volumes, read root-only files, reach the network, or see `/repos`, `/etc/nanna` or `/state`.
- It can still read world-readable files in the daemon container and `/proc/<pid>/cmdline` of daemon processes. It can write its own scratch directory and the ephemeral `Cargo.lock`.
- There is no PID namespace: stray processes are reaped by killing the uid, and uids come from a 40000-wide range, so concurrent tasks could in theory collide.
- Build and test output is untrusted text returned to the model (a prompt-injection surface), and files that `build.rs` or tests generate in the worktree are untrusted.
- Hiding `/repos` breaks build scripts that run `git` on the worktree.
- The host kernel's user-namespace attack surface is exposed to repository code.
- Heavy tiers (kani, aeneas with Lean) are not in the default image; they need a separate per-capability sandbox image.

## Configuration

| Variable | Meaning |
| --- | --- |
| `NANNA_STATE_DIR` | State directory (queue, leases, results); defaults to the queue file's directory |
| `NANNA_RESULT_RETENTION_DAYS` | Result retention, default 14 |
| `NANNA_AUDIT_TIMEOUT_SECS` | Spawn-audit timeout |
| `NANNA_MODEL_TIMEOUT_SECS` | Seconds one model request may take (10 to 86400) |
| `NANNA_NUM_CTX` | Context window requested from Ollama (2048 to 131072), default 16384 |
| `NANNA_MAX_INACTIVITY_SECS` | Inactivity window for the no-progress limit, default 2700; 0 removes it |
| `NANNA_SANDBOX_HIDE` | Colon-separated paths hidden inside the cargo sandbox |

## Troubleshooting

- **A task answers as if it never saw the request ("the provided code", "no specific task is mentioned") and never edits anything**: the model's context window was too small. Ollama gives a CPU-only host 4096 tokens by default (check `context_length` in `curl localhost:11434/api/ps`), and one `read_file` of a source file overflows that, so the oldest messages, including the task, are dropped silently. Nanna asks Ollama for a window on every chat request (`options.num_ctx`): 16384 tokens by default, set with `NANNA_NUM_CTX` on the daemon. `gemma4:e4b` never gets less than 65536 tokens: a lower setting is raised for requests to that model, and the daemon logs it. Other clients of the same Ollama that use the default window make Ollama reload the model when requests alternate; setting `OLLAMA_CONTEXT_LENGTH` in the Ollama service environment to the same value avoids that.
- **A task fails with `model_unavailable` (request timeout)**: the local model took longer than the model timeout to answer one request. On a CPU-only host that is also running builds, reading a few thousand tokens of prompt can take minutes, and reading a full 65536-token prompt can take about 32 minutes. Set `NANNA_MODEL_TIMEOUT_SECS` when starting the daemon to change the limit, and retry the task with a new `client_ref`.
- **`edit_file` reports several matches or none**: when `old_string` matches more than once the error lists the lines where the matches start, and the model passes one of them as `line` (the 1-based line on which the occurrence to replace starts). `line` is refused together with `replace_all`, when no occurrence starts on that line, and when two start on it. When nothing matches because `old_string` carries copied line numbers or literal `\"` or `\n`, the error says so and shows the corrected first line. Arguments are never corrected automatically.
- **A task fails with `no_progress`**: the agent made no successful `edit_file`, `replace` or `write_file` in 32 model turns, or before the inactivity window ended, whichever came first. A failed edit does not count; only one that succeeded restarts both the turn count and the window. The window is checked between model requests, so a slow request finishes first. Until the cutoff, each stop without an edit gets a reminder to call a tool; a one-sentence `CANNOT:` reply ends the task at once. If the same cutoff is reached after the agent has edited files, the task does not fail: it goes on to the completion check. The failure message names the limit that ended the task, the model turns used, the number of failed edits and the last tool error. Partial changes stay available through `get_task_changes`.
- **A tool result ends in `characters cut` or in a bracketed hint, or reads `removed to save context`**: tool results reach the model as plain text and are bounded so they fit its window. `read_file` shows a header and then the file's text without line numbers, at most 200 lines or 12000 characters, followed by a hint naming the next `start_line`. `search` shows `path:line: text`. `list_directory` shows one path per line and stops at 200 entries. When the conversation still exceeds the window, the oldest results are replaced by a placeholder naming the call, keeping the last four; after that whole old turns are dropped and large results are cut.
- **`mcp-attach` says it cannot reach the daemon**: the daemon container is not running or has not opened its socket yet.
- **Tasks vanished after a restart**: they are in `/state/results` for 14 days; check that the state volume still exists. A task that was running when the daemon died shows as `failed` with `DaemonRestarted`.
- **A card lists `cargo_check` but the tool is absent**: the daemon was started without the cargo-home volume, the volume lacks `config.toml`, or containment is unavailable. The reason is in `tools_unavailable`.
- **`assign_task` fails scope or repository checks**: `repo_path` must resolve to a repository under `/repos` and the identity's `scope.repos` must name the repository.

## Tests

`harness/tests/mcp_listen_attach.rs` runs the real binary: `mcp-serve --listen`, `mcp-attach` against it, two simultaneous clients, a client leaving, the daemon dying under a client, SIGTERM removing the socket, and results written before a restart being served afterwards. The unit tests in `harness/src/result_store.rs`, `harness/src/mcp/listen.rs` and `harness/src/mcp/attach.rs` cover the atomic, private result files, retention, socket permissions and stale-socket handling.
