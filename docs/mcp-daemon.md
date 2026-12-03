# The persistent MCP daemon

Status: design. This document is the contract the implementation is tested against.

Nanna runs only in containers. An MCP client that speaks stdio expects a process it can start, talk to and, if it dies, start again. Nanna's tasks take minutes to hours and must survive the client. This document describes one first-class, client-neutral way to get both: one long-lived daemon container that owns the work, and one host command that any stdio MCP client runs to reach it.

Nothing here is specific to a client. Any MCP host that can run a command and talk newline-delimited JSON-RPC over its stdin and stdout uses the same entry point.

## Why this exists

Today there are two ways in, and neither is right:

- `scripts/install.sh` registers a Claude Code MCP entry that runs `podman run --rm -i --pod nanna-coder-pod <image> /bin/nanna mcp-serve`. The server lives and dies with the client session. Every task, queue entry and lease is owned by a process the client can kill by closing its window.
- A client-specific wrapper keeps one long-lived container and copies each session into it with `podman exec -i`, with its own reconnect logic in a script. That works, but it is a second installer path, outside the `nanna` binary, tested only by shell and Python harnesses, and named after one client.

The fix is in nanna: the daemon, its lifecycle and the stdio proxy become subcommands of the one `nanna` binary.

## What must persist

Everything the daemon owns already lives under one state directory (`NANNA_STATE_DIR`, defaulting to the directory of `NANNA_QUEUE_PATH`), which the daemon container mounts as the named volume `nanna-state` at `/state`.

| Data | Where | Survives |
| --- | --- | --- |
| Queue of tasks not yet terminal | `queue.jsonl` (`JsonlQueueStore`) | restart: re-audited and re-run by the restore path |
| Running tasks | queue entry marked running | restart: reported `failed`, `error_type: "DaemonRestarted"`, safe to resubmit |
| Leases | lease log next to the queue | restart |
| Escalations | escalation log next to the queue | restart |
| Terminal task records, patches, changes | `results/<task_id>.json` (0600, atomic rename) | restart, upgrade; pruned after `NANNA_RESULT_RETENTION_DAYS` (14) |
| Telemetry, action audit, budget | `telemetry.jsonl`, `action_audit.jsonl`, budget file | restart |
| `client_ref` idempotency index | queue entry while queued; result record once terminal | restart (gap for finished and interrupted tasks fixed here) |
| Per-connection session state | none; the daemon keeps nothing per connection beyond the MCP handshake | n/a |

Gap and fix: `assign_task` documents `client_ref` as the retry key. Tasks still queued at a restart already rebuilt the index from their queue entry, but a task that had finished, or that was running when the daemon died, lost its key, so a retry after a restart created a duplicate. The implementation writes `client_ref` into the result record's envelope (like `closes`) and rebuilds the index from it on load. A retry after a restart returns the existing task, finished or not.

Decision: interrupted running tasks are not resumed automatically. A half-finished agent loop has partial worktree state and a model conversation that is not checkpointed; reporting it as `DaemonRestarted` with a `retryable` flag is the defined, honest outcome. Resumption is a separate feature.

### Across which events

| Event | Tasks queued/auditing | Tasks running | Finished results | Client session |
| --- | --- | --- | --- | --- |
| Client disconnects | keep running | keep running | readable by the next session | ends; nothing of the daemon stops |
| Daemon crash or `daemon restart` | restored | `failed` (`DaemonRestarted`) | kept | proxy errors in-flight calls, restarts the daemon, re-handshakes |
| Host reboot | restored | `failed` (`DaemonRestarted`) | kept | next client launch starts the daemon (or the installed unit already did) |
| Nanna upgrade (new image) | restored | `failed` if the daemon is replaced while running | kept | clear version error until the daemon is replaced |
| Volume removed by the user | lost | lost | lost | the daemon starts empty; nothing is silently recreated for repository or config volumes |

A running daemon is never replaced silently, because that fails its running tasks. `nanna daemon status` reports a stale image; `nanna daemon restart` replaces it and refuses while tasks are running unless `--force` is given.

## Who owns the lifecycle

Three owners, from weakest to strongest, and nothing happens without one of them being invoked:

1. `nanna daemon connect` (what a client runs) ensures the daemon is up: it starts a stopped container or creates a missing one, then waits for readiness. It never replaces a running container and never writes a unit file.
2. The container's restart policy. A container created by `nanna daemon start` uses `--restart=on-failure:5`, so a crash inside a running podman session restarts it. Rootless podman does not restart containers after a host reboot without a unit.
3. A systemd user unit, created only by the explicit command `nanna daemon install`. It writes a Quadlet file (`~/.config/containers/systemd/nanna-daemon.container`) that describes exactly the same container as `daemon start`, runs `systemctl --user daemon-reload` and starts it. It never runs unless the user typed that command. `nanna daemon uninstall` removes the file and reloads. After install, `connect` asks systemd (`systemctl --user start nanna-daemon.service`) instead of creating the container itself, so there is one owner at a time. Surviving logout and reboot needs user lingering; `install` reports whether it is enabled and prints the one command to enable it, and only runs it with `--enable-linger`.

Both creation paths build the container from one function, `DaemonSpec`, so the unit file and the `podman run` arguments cannot drift. `DaemonSpec` rejects at construction (and tests assert it) anything outside the security invariants below.

### Security invariants (unchanged)

- Containers only. The host never runs nanna's agent loop.
- Named volumes only. No host bind mounts, so no host path resolves inside the daemon.
- No published ports. The daemon's socket is a file inside the container (0600 in a 0700 directory) reached only through `podman exec`. The existing pod's own ports are untouched.
- No `--privileged`, no `--security-opt`, no `:z` or `:Z` relabelling, no capability additions.
- No credentials in images, argv or unit files.

## One command for a stdio client

```
nanna daemon connect
```

This is the only command a client is configured with. It is a thin proxy:

1. Ensure the daemon is running (above) and its socket answers, within the readiness timeout.
2. Verify the version (below).
3. Start `podman exec -i <daemon> /bin/nanna mcp-attach --client <name>` and copy the client's stdin to it and its stdout back. `mcp-attach` and `mcp-serve --listen` are unchanged and remain internal to the container. `--client` is a label for the daemon log only and defaults to `unnamed`; it is not authenticated.
4. Keep the client's session alive across daemon loss (next section). It exits only when the client closes stdin (draining pending replies first) or when the container runtime cannot be run at all.

`nanna mcp-serve` keeps its present meaning: the in-container server, in stdio or `--listen` mode. It does not change behaviour depending on where it runs, because a command whose meaning depends on the host/container boundary is a trap. `scripts/install.sh` registers `nanna daemon connect` (through the host `nanna`) instead of the ephemeral `podman run --rm -i ... mcp-serve`.

### Framing

Newline-delimited JSON-RPC, UTF-8, one message per line, nothing else on stdout (logs go to stderr). The proxy reads lines of any length (messages of tens of megabytes are legal; the cap is the daemon's request limit, not a buffer size), reassembles partial reads, and never splits or merges messages. A blank line is ignored. A line that is not valid JSON is forwarded unchanged so the daemon returns its own parse error; the proxy only parses to track request ids.

### Reconnect semantics

The proxy remembers the client's `initialize` request and `notifications/initialized`. When the link to the daemon is lost (child exits, `podman exec` session dies, container restarts, ping times out, host resumes from suspend):

1. Every request still awaiting a response gets a JSON-RPC error, code `-32000`, message `nanna daemon connection was lost; the daemon is being reconnected, retry the call`, with `data: {"retryable": true}`. Notifications in flight are dropped.
2. The proxy re-ensures the daemon with back-off (0.5 s doubling to 5 s) and replays the `initialize` handshake under a private id (`nanna-proxy/...`, reserved: a client request using it gets `-32600`). The handshake response is consumed by the proxy, so the client's session is unaffected. If the replayed `initialize` negotiates a different MCP protocol version than the client's session did, the proxy cannot paper over it: it answers everything outstanding with `-32001` describing the change and exits non-zero so the client reconnects from scratch. A different daemon package version with the same protocol only logs a warning.
3. Requests that arrive while reconnecting are queued for up to the queue window (20 s) and then answered with the same `-32000`.
4. While the link is silent the proxy sends `ping` (private id) and treats a missing reply as a lost link; a wall-clock jump larger than 15 s between ticks (suspend/resume) probes immediately.

Retry safety: read calls are safe to retry. `assign_task` is safe to retry when the client passes a `client_ref`: the same identity and `client_ref` return the existing task, and, with the persistence fix above, this holds across a daemon restart. Without a `client_ref`, a client should call `list_tasks` before retrying.

### Readiness and startup timeouts

| Phase | Default | Override |
| --- | --- | --- |
| Create or start the container, including image presence check | 60 s | `NANNA_DAEMON_START_SECS` |
| Socket answers a `ping` after the container is running | 30 s | `NANNA_DAEMON_WAIT_SECS` |
| Reply to a proxy `ping` | 10 s | `NANNA_PROXY_PING_TIMEOUT_SECS` |
| Queue window while reconnecting | 20 s | `NANNA_PROXY_QUEUE_SECS` |

Readiness is "the socket accepts a connection and answers `ping`", not "the container is running". On timeout or early exit the proxy prints the last 20 container log lines to stderr and the request fails with `-32000`; a second concurrent launcher that loses the create race attaches to the winner.

### Versioning

The client binary (`nanna daemon connect`) and the daemon image can differ after an upgrade. The check is explicit, not implied by luck:

- The daemon container is labelled `io.nanna.version=<CARGO_PKG_VERSION>` and `io.nanna.wire=<n>` at creation (`--label`, not a security option). `wire` is an integer bumped only when the proxy-to-daemon protocol (the preamble, private ping, error codes) changes.
- `connect` compares both against its own build. A different wire number is a hard error. A different version with the same wire is a warning on stderr and proceeds. A daemon without labels (created by something else) is a hard error naming the container.
- A hard error is reported as a `-32001` JSON-RPC response to the client's `initialize` (so the client's UI can show it) and a non-zero exit, with the message: which side is older, what each version is, and the command that fixes it (`nanna daemon restart`, which pulls nothing and replaces only the container). It never replaces a running daemon by itself.

## Subcommands: what each is

Everything lives under the one binary. There are no new scripts.

| Command | What it is | Who runs it |
| --- | --- | --- |
| `nanna daemon connect` | The stdio MCP proxy described above. | An MCP client, via its config. |
| `nanna daemon start` | Ensure the container exists, runs and is ready; exit 0 or a clear error. | A user, or `connect` internally. |
| `nanna daemon stop` | Stop and remove the container. State volumes are kept. | A user. |
| `nanna daemon restart` | Stop, remove, start: picks up a new image, new mounts or new volumes. Refuses while tasks run unless `--force`. | A user. |
| `nanna daemon status` | Running state, image freshness, version and wire match, socket, task counts by status, which volumes are mounted, whether a unit is installed. Exit 1 when not running. | A user. |
| `nanna daemon install` / `uninstall` | Create or remove the Quadlet unit. Explicit only. | A user. |
| `nanna daemon repos list\|sync` | List the catalog's repositories and their volumes; clone missing volumes and refresh existing ones (below). | A user. |
| `nanna daemon catalog install` | Copy a directory of identity cards into the config volume (below). | A user. |
| `nanna daemon cargo vendor` | Fill the offline cargo-home volume (below). | A user. |

That is two user entry points beyond the existing `nanna` subcommands: `connect` (clients) and the `daemon` management namespace. `mcp-serve` and `mcp-attach` stay as the in-container pair. The installer, `scripts/install.sh`, is the one installer path: it installs `nanna` on the host, pulls images and registers `nanna daemon connect` where a client is detected; it does not create the daemon (the first `connect` or `daemon start` does, so a failed install leaves nothing running).

### Configuration

Flags with environment fallbacks, one source of truth in `DaemonConfig`: `--name` (`NANNA_DAEMON_NAME`, default `nanna-daemon`), `--image` (`NANNA_HARNESS_IMAGE`, default from `NANNA_REGISTRY`/`NANNA_TAG`), `--pod` (`NANNA_POD`, default `nanna-coder-pod`), `--model` (`NANNA_MODEL`), `--state-volume`, `--config-volume`, `--cargo-volume`, `--repo-volume-prefix` (defaults `nanna-state`, `nanna-config`, `nanna-cargo-home`, `nanna-repo-`). Tests pass a unique prefix for all names.

## What is generic and what dies

| Capability of the old wrapper | Verdict | Where it goes |
| --- | --- | --- |
| Long-lived daemon container, start/stop/restart/status | generic | `nanna daemon start\|stop\|restart\|status` |
| stdio proxy with reconnect, queueing, re-handshake, ping, suspend detection | generic | `nanna daemon connect` (Rust, in the binary) |
| Stale image detection, no silent replacement | generic | `status`, `restart` |
| Prune stale `git worktree` records after a fresh start | generic | `ensure` runs `git worktree prune` in each mounted repository after it created or started the container (best effort) |
| Identity catalog into a named volume | generic | `nanna daemon catalog install` (source: `--from`, `NANNA_CATALOG_SRC`, `$XDG_CONFIG_HOME/nanna/agents`, `~/.config/nanna/agents`; must contain `auditor.toml`) |
| Repository volumes: one named volume per repo in the catalog's `scope.repos`, anonymous clone, fetch on re-run, no credentials | generic | `nanna daemon repos list\|sync`; the clone runs in a short-lived container with only named volumes and the network, never in the daemon |
| Offline cargo-home volume filled by a throwaway networked `cargo vendor` container, mounted read-only | generic | `nanna daemon cargo vendor`; mounted by `start` when the volume exists |
| Fail closed when the config or a repo volume is missing | generic | `start` |
| A client name baked in as the connection label and doc | dies | `--client` is a free label, default `unnamed` |
| The client-specific "what X may do" and "calling tools from X" sections, the register-in-X instructions | die | replaced by one generic "register a stdio MCP server" section whose command is `nanna daemon connect` |
| Python and bash wrappers, their shell and Python tests | die | replaced by Rust tests below |

The old wrapper's environment variables map one-to-one onto the table above; nothing generic is lost.

## Test plan

All of it in Rust inside the `nanna` crate, test first.

1. `DaemonSpec`: argument generation, and property tests that no generated argument list contains `-p`, `--publish`, `--privileged`, `--security-opt`, `--cap-add`, a host-path `-v` source or a `:z`/`:Z`/`:U` suffix.
2. A fake `podman` executable on `PATH` (a test helper that implements `run`, `start`, `stop`, `rm`, `inspect`, `container exists`, `volume exists`, `exec`, `logs`, `image inspect` over a state directory) drives integration tests: start, already running, stopped then started, crash and restart mid-session, label/version mismatch, create race, readiness timeout, runtime missing.
3. Proxy framing: large messages (tens of MB), partial lines, interleaved responses, blank lines, a client that closes stdin with replies pending, a client that vanishes, an unparsable line.
4. Reconnect: in-flight request gets `-32000`, queued request is delivered after reconnect, queued request expires, re-handshake is invisible to the client, private ids rejected, suspend detection with an injectable clock.
5. Client disconnect leaves tasks running and results readable from a second session (an in-process daemon over a real unix socket).
6. MCP conformance: a minimal stdio client does `initialize`, `tools/list`, `assign_task` (with `client_ref`) and `get_task_result` across a daemon restart, and the retry with the same `client_ref` returns the original task.
7. Real podman, gated by `NANNA_REAL_PODMAN_TESTS=1` (not in CI, like the model-lifecycle tests): tiny image, unique name and volume prefix, removed afterwards, no user-namespace wrappers.
8. Doctests on every public type and function.

## Decisions

All four were settled by the owner.

1. Host binary. The host-side `nanna` is a normally built release artifact (cargo-built, as the release process publishes it; also `cargo install`). It is not extracted from the harness image: the image's `/bin/nanna` is a dynamically linked PIE whose interpreter is a Nix store path (`/nix/store/...-glibc-2.40-.../ld-linux-x86-64.so.2`), so it does not run on a host without that store path. The image's `nanna` stays the in-container side only. The installer (`scripts/install.sh`, the one installer path) is to fetch the release artifact that matches the image tag and register `nanna daemon connect` in place of the ephemeral `podman run --rm -i ... mcp-serve` entry. That change belongs with the release pipeline that publishes the artifact and is a follow-up to this PR, which contains the binary side only; the version-label check above is what catches a client and an image that drifted apart. Nothing here is a bash or Python launcher: every behaviour is in the binary and works whichever way the host binary was obtained.
2. Entry point. `nanna daemon connect` is the client command. `mcp-serve` and `mcp-attach` remain the in-container pair and do not change meaning.
3. Lifecycle. A Quadlet unit, created only by the explicit `nanna daemon install`.
4. Interrupted tasks. A task running when the daemon dies stays `failed` with `DaemonRestarted`; the persisted `client_ref` makes a retry idempotent across the restart.
