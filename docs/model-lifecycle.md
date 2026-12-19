# Model container lifecycle

Module: `harness::model_lifecycle`. Opt-in: nothing in agent or task execution calls it, and external model endpoints behave as before.

Goal: agents in any number of processes share one podman container per model. It starts with the first lease, stops after the last one ends, and never runs twice.

Scope of the guarantee: Linux, one user, one host, one local podman store.

## Shape

| Part | Role |
|---|---|
| `ModelLeaser` | `acquire`, `sweep`; runs every transaction synchronously (async callers use `spawn_blocking`) |
| `ModelLease` | one hold; `release` stops the container if it was the last one |
| lock directory | two flocks decide who holds what, a third marks a live watchdog |
| watchdog | detached process, the fast stop when a lease ends without `release` |
| dead-man switch | shell wrapper inside the container, the stop that needs no surviving nanna process |

Injected: `ModelRuntime` (podman adapter over `TimedRunner`), `HealthProbe`, `WatchdogSpawner`, `Timer`. Test double: `model_lifecycle::fake::FsRuntime`, a file-backed `ModelRuntime` and `HealthProbe` usable across processes.

No lock is held across an await because the API is synchronous. Dropping a `spawn_blocking` handle does not interrupt an acquire; the undelivered lease is dropped when it completes, and C19 applies.

## Lock directory

`/run/user/<euid>/nanna-model-lifecycle`, mode 0700. `<name>` is `ModelKey::container_name()`.

| File | Meaning |
|---|---|
| `<name>.ctl` | exclusive: one transaction on this model at a time |
| `<name>.lease` | shared per lease; exclusive only as a probe for "no holders" |
| `<name>.watchdog` | exclusive for the life of the watchdog |
| `<name>.removing` | ID of a container whose removal started and is not yet confirmed |
| `<name>.config` | configuration of the latest acquire that reached the model's container, read by the watchdog |
| `store` | podman store identity recorded by the first writer |

## Lock protocol

1. `ctl` is taken first. No code waits for `ctl` while holding `lease` exclusive.
2. `lease` exclusive is only try-locked, only under `ctl`, on a freshly opened descriptor, and unlocked at once.
3. No lock is ever converted between shared and exclusive.
4. Each lease owns its own `open` of the lease file and unlocks it explicitly before closing.
5. No call blocks in `flock`. Waits are try-lock plus backoff against `Timer`, with a deadline.
6. After locking, the descriptor's device and inode must match the path, else reopen. Lock files are never unlinked.
7. A transaction on one model never takes another model's `ctl`.

### Acquire

Under `ctl`:

1. Check `store`.
2. Probe: do other holders exist?
3. Take `lease` shared on a new descriptor.
4. Ensure a watchdog (probe `<name>.watchdog`; spawn if free; confirm it is held, also after a spawn error).
5. Finish any pending removal record.
6. Loop until `startup_timeout`: inspect by name (a failed inspect is retried), then
   - absent: `run`; on name-in-use, inspect again
   - foreign: fail
   - paused or unknown: fail
   - spec label differs: fail if others hold, else remove
   - stopped: remove
   - running: heartbeat (expired: remove), write `<name>.config`, start the lease's heartbeat thread, probe health, re-inspect the same ID, return
7. On any failure: unlock own `lease`. After a failure in steps 5 or 6 other than paused or unknown state, if the probe then succeeds, remove the owned container.

### Release

Stop and join the heartbeat thread, unlock and close `lease`, take `ctl`, finish any removal record, probe. Remove the owned container only if the probe succeeds.

`Drop` signals the heartbeat thread without joining and unlocks `lease`. It takes no `ctl` and calls no runtime.

### Remove

Write `<name>.removing` atomically, `remove` by ID, confirm no container has that ID, delete the record. A `remove` that reports a failure although the container is confirmed gone (a race with the dead-man switch) counts as done. A later `ctl` owner that finds a record completes it and never adopts that ID.

### Watchdog

Take `<name>.watchdog` (held already: exit), report ready, then repeat: pause, take `ctl`, adopt `<name>.config`, probe.

- holders exist: heartbeat the owned running container once per `heartbeat_interval` (covers frozen holders)
- no holders: finish records, remove the owned container; once none remains, unlock `<name>.watchdog` while still holding `ctl`, then exit

The pause is `poll_interval` or the time until the next beat is due, whichever is shorter, and at least 10 ms unless `poll_interval` is shorter still. While no beat has succeeded or one is overdue, the second value is `heartbeat_interval` capped at 1 s.

`<name>.config` holds the nine watchdog arguments separated by NUL. A file that is missing, unreadable, invalid or names another directory or model is ignored, and the previous configuration stays. Leases that coexist share `heartbeat_ttl` and `stop_grace` (both are in the spec hash), so the adopted `heartbeat_interval` fits the running container.

It retries after any error and never waits on `lease`.

### Dead-man switch

The container entrypoint is `/bin/sh -c <script> nanna-deadman <ttl-seconds> /run/nanna <grace-seconds> <command...>`. It first starts the command in a subshell that `exec`s it, before the script sets any variable, so the server gets the environment podman gave the container. It then counts one-second sleeps. Each sleep runs in the background and is waited for. The file `/run/nanna/beat` resets the count if it can be deleted; one that cannot be deleted counts as no beat. A sleep that fails expires the container at once.

The script and the heartbeat look `sleep` and `rm` up on the container's `PATH` followed by `/usr/sbin:/usr/bin:/sbin:/bin`, so a spec `PATH` that lacks them does not disable the switch.

At the limit the script writes the tentative marker `/run/nanna/expiring` and looks for a beat again. A beat found and deleted here removes the tentative marker and resets the count. Otherwise it writes `/run/nanna/expired`, sends the command TERM and, one sleep later, KILL, and exits 124; `--rm` removes the container. `expired` is never removed.

On TERM or INT the script ends its sleep, sends the command TERM at once, sends KILL if it is still there after `grace` one-second sleeps, and exits 143 (TERM) or 130 (INT). `grace` is `G`, the same value as podman's `--stop-timeout`.

The heartbeat (`podman exec <id>`) writes the beat file first, then waits in one-second sleeps while `expiring` exists and `expired` does not, and prints `expired` if that marker exists, else `alive`. The switch writes `expiring` before it looks for a beat and the heartbeat writes the beat before it looks for `expiring`, so a beat that the switch does not see waits for the final marker: no heartbeat answers `expired` for a container the switch then keeps, and a beat the switch missed at the limit is not answered `alive`. Ticks count elapsed sleeps, so host suspend does not expire a container. `/run/nanna` is a tmpfs: no host mount, socket or label change.

## Time bounds

`P` = `poll_interval` (1 s), `G` = `stop_grace` (10 s), `T` = podman command timeout (60 s), `H` = `heartbeat_ttl` (120 s). Defaults in brackets.

| Bound | Case | Container stops |
|---|---|---|
| B1 | `release` of the last lease returns `Ok` | before it returns |
| B2 | last lease ends by drop, exit, crash or SIGKILL, or B1 failed; watchdog alive | within `P` + wait for `ctl` + `G` + the podman calls (each at most `T`, plus up to 5 s to reap one that timed out); about `P` + `G` when idle. `P` and `G` are those the watchdog currently follows |
| B3 | no nanna process survives (cgroup kill, `pkill`, OOM), or the watchdog is dead, or a container appears after its creator died | about `H` + 1 s after the last successful heartbeat |

B3 depends on no host process. A loaded host can stretch a tick beyond one second.

## Configuration

`LifecycleConfig`

| Field | Default | Rule |
|---|---|---|
| `heartbeat_ttl` | 120 s | whole seconds, 1 s to 2147483647 s |
| `heartbeat_interval` | 30 s | above zero, 4 × interval ≤ ttl |
| `stop_grace` | 10 s | whole seconds, at most 2147483647 s |
| `startup_timeout` | 120 s | above zero |
| `lock_timeout` | 300 s | above zero |
| `poll_interval` | 1 s | above zero |
| `watchdog_start_timeout` | 10 s | above zero |

All users of one lock directory should use one `LifecycleConfig`. Where they differ, the watchdog follows the latest acquire (see Watchdog and Limitations).

`ModelSpec`: `model`, `image`, `command`, `port`, `env`, `volumes` (named volumes only), `devices`.

- `command` is the complete server argv, starting with an executable given as a path or found through `PATH` (for ollama `["ollama", "serve"]`). The image's `ENTRYPOINT` and `CMD` never run.
- `port` is the container port that gets published. Nothing tells the server to listen on it: configure the server to match (ollama reads `OLLAMA_HOST`, and listens on 11434 by default), else the container stays `NotReady` until `startup_timeout`.
- The image must be present locally and provide `/bin/sh`, and `sleep` and `rm` on the container's `PATH` or in `/usr/sbin`, `/usr/bin`, `/sbin` or `/bin`.

## Contract

### Identity and configuration

- **C1** `ModelKey::parse` lowercases ASCII, repeatedly strips a leading `registry.ollama.ai/` or `library/`, and appends `:latest` when the last segment has no tag. It rejects (`InvalidModel`) input that is empty or over 255 bytes; has characters outside `A-Za-z0-9._:/-`; has an empty, `.` or `..` segment, or one starting with `-`; has an empty name or tag, or two `:`, in the last segment; or is empty after stripping. A `:` in an earlier segment is allowed only in the first (registry port). Parsing a canonical key returns it unchanged.
- **C2** `container_name` is `nanna-model-<slug>-<hash>`: slug = the first 40 characters of the key with every character outside `a-z0-9` replaced by `-`; hash = FNV-1a 128 of the key bytes as 32 lowercase hex digits. Keys that differ only after truncation or in replaced characters get different names. A hash collision, negligible but possible, fails closed through the `model` label (C10) instead of sharing a container.
- **C3** `Launch::plan` rejects (`InvalidSpec`): an empty image or one starting with `-`; an empty command or empty first argument; port 0; an env name that is empty or contains `=` or NUL, or a value containing NUL; a volume name not matching `[A-Za-z0-9][A-Za-z0-9_.-]*` (so no host path or socket); a volume target that is not absolute, is `/`, contains `:` or `,`, or is `/run/nanna` or below it; an empty device or one starting with `-`; a device whose container path (the second `:` field, or the first when there is no second, it names no path segment or it consists only of `r`, `w` and `m`) has a `..` segment or is `/run/nanna` or below it. It rejects an invalid config (`InvalidConfig`).
- **C4** `Launch::plan` sets `name`, copies the spec and `heartbeat_ttl` and `stop_grace`, and sets exactly four labels: `nanna.model-lifecycle.managed=1`, `.domain=<lock dir>`, `.model=<key>`, `.spec=<16 hex>`. The spec hash is stable for equal input, ignores volume and device order, and changes when image, command, port, env, volumes, devices, `heartbeat_ttl` or `stop_grace` change, or the dead-man script does.
- **C5** `LifecycleConfig::default` and `validate` match the table above (`InvalidConfig`).
- **C6** `LockDomain::resolve` returns `<runtime_root>/<euid>/nanna-model-lifecycle`, creating it 0700. It refuses, with no fallback directory: containerised nanna or a remote podman variable (`Unsupported`; `HostFacts::detect` reads `/run/.containerenv`, `/.dockerenv`, `container`, `CONTAINER_HOST`, `CONTAINER_CONNECTION`); `XDG_RUNTIME_DIR` set and different from `<runtime_root>/<euid>`; a user directory that is missing or not owned by `HostFacts::euid` (`LockDirectory`). `HostFacts::detect` uses `/run/user` as `runtime_root`. Non-Unix is `Unsupported`.
- **C7** `LockDomain::open` accepts only an existing real directory (not a symlink) owned by the effective user with no group or other permission bits (`LockDirectory`).

### Leasing

- **C8** At most one container per key per store: all leases of one key, in any number of threads, report one container ID and endpoint; different keys get different containers. Concurrent acquires and releases never create a second one and never deadlock, including calls made on a current-thread runtime.
- **C9** `acquire` returns only after the container is owned, running, probed `Ready` and re-inspected with the same ID. `endpoint` and `base_url` (`http://<endpoint>`) are that container's. A running container with no endpoint is not ready.
- **C10** A container is owned when its `managed`, `domain` and `model` labels match. Acquire on a foreign container under the model's name fails `NotOwned`; acquire, release, sweep and watchdog never remove or heartbeat it.
- **C11** An owned stopped container is removed and replaced. Paused or unknown state fails `UnusableState` without mutation. Name-in-use leads to re-inspection until the deadline. A container this acquire created that is then found stopped or gone fails `Exited` without a second `run`.
- **C12** A spec label differing from the requested one fails `SpecConflict` while other holders exist, leaving the container; with none, it is replaced.
- **C13** `ModelMissing` fails at once. `NotReady` retries until `startup_timeout`, then `Unhealthy`. Runtime errors from `run` other than name-in-use (such as `ImageMissing`) fail the acquire. Every failed acquire leaves no lease held. Failures after the watchdog is confirmed, other than `UnusableState`, remove the owned container if and only if no other holder exists; earlier failures mutate nothing.
- **C14** If `ctl` cannot be taken within `lock_timeout`, `acquire` and `release` fail `LockTimeout` without runtime mutation. A failed `release` has still given up its lease.
- **C15** `acquire`, `release` and `sweep` fail `StoreMismatch` before any mutation when the recorded store identity differs from the runtime's. The first writer creates `store` atomically.
- **C16** The lock protocol rules hold: after `acquire` or `release` returns, `ctl` is free; while a lease lives its lease file cannot be locked exclusively; a failed probe or the end of one lease leaves other leases' locks intact; lock files persist after the last release.
- **C17** A child process spawned while a lease is held does not keep it held after release or drop.
- **C18** `release` returns `StillHeld` (nothing removed), `Stopped` (removed before returning, B1) or `AlreadyAbsent` (no owned container). A failed removal returns the error and keeps the record.
- **C19** Dropping a lease makes no runtime call except a heartbeat already in flight, does not wait on `ctl`, and frees the lock; the watchdog then removes an unheld container (B2).
- **C20** Every removal is by ID, preceded by the record and followed by confirmation and record deletion. A `remove` that fails although the container is confirmed gone completes the removal; a failed `inspect` never counts as absence. Acquire, release, sweep and watchdog complete a pending record before they inspect for adoption or removal, and never adopt a recorded ID.
- **C21** A heartbeat is sent before the first health probe and then every `heartbeat_interval`, including during the health wait, from an OS thread that needs no async runtime. None starts after `release` returns. An `expired` reply during acquire replaces the container. A failed heartbeat call is retried.
- **C22** `is_lost` becomes true, and stays true, once a periodic heartbeat reports `Gone` or `Expired` or finds the lease path no longer naming the locked file, so within about one `heartbeat_interval` of the loss. A new `acquire` repairs the model; drop the lost lease.
- **C23** `sweep` considers only containers listed for this domain whose model label yields their name; skips any whose `ctl` is busy or that is held; removes the rest (any state) and returns their names.

### Watchdog

- **C24** Acquire confirms a live watchdog before any runtime mutation, spawning only if `<name>.watchdog` is free, so at most one exists per model. A spawn error after which the lock is still free, a spawn that returns without the lock being held, or a watchdog lock file that keeps being replaced fails `WatchdogUnavailable` with no `run`. A spawn error after which another watchdog holds the lock does not fail the acquire.
- **C25** `run_watchdog` returns `AlreadyRunning` without calling `ready` if the lock is held. Otherwise it calls `ready` once, after locking and without needing `ctl`.
- **C26** While holders exist it heartbeats the owned running container once per `heartbeat_interval` and removes nothing. With none it removes the owned container and returns `Finished`, releasing its lock under `ctl`. It retries failed removals and inspections, never returns while an owned container or removal record may remain, and cannot deadlock with a concurrent acquire or release. A longer `poll_interval` does not delay a due beat. From its next round on it follows the configuration of the latest acquire that reached the model's container.

### Processes and crashes

- **C27** SIGKILL of a holder at any step (before `run`, before the health probe, while holding, before `remove`) frees its locks; the next `acquire` succeeds with exactly one container, and the other holders keep theirs.
- **C28** After the last holder is SIGKILLed or exits without release, a surviving watchdog removes the container within B2.
- **C29** After holders and watchdog are all SIGKILLed, the container stops within B3.
- **C30** A container created after its creator died is adopted by the next acquire or stops within B3; there are never two.
- **C31** A dead watchdog is replaced by the next `acquire`, with exactly one afterwards.
- **C32** `ProcessSpawner` runs `program prefix_args... request.to_args()...` with null stdin and stderr and working directory `/`, returns once a stdout line equals `WATCHDOG_READY` (failing after `watchdog_start_timeout` or on exit, and killing the child on timeout), then drops the pipe and reaps in the background. The spawning process's stdout and stderr reach EOF while the watchdog lives. No Rust code runs between `fork` and `exec`. The `nanna` subcommand calls `detach_watchdog` first, so before it reports ready it leads a new session and holds no descriptor above stderr; until then it is in the spawner's process group, and a group kill in that window is covered by B3. Another watchdog program must detach itself. `to_args` yields no argument starting with `-` and round-trips through `from_args`; malformed arguments are `InvalidConfig`.
- **C33** `nanna __model-watchdog <args...>` is hidden from help and dispatched in `main` to `watchdog_main` before the tokio runtime and tracing start. Its only stdout is the ready line, after which stdout is redirected to null. `ProcessSpawner::current_exe` runs `/proc/self/exe __model-watchdog`.
- **C34** Randomized multi-process acquire, release, drop and SIGKILL runs never show two containers per key, never remove a container while a lease on it is live, and end with none.

### Podman adapter, scripts and probe

- **C35** `PodmanRuntime` runs `podman` with exactly these arguments, each with the command timeout:

| Call | Arguments |
|---|---|
| `store_identity` | `info --format "{{.Host.ServiceIsRemote}} {{.Store.GraphRoot}}"` |
| `inspect` | `inspect --type container --format json NAME` |
| `list` | `ps --all --filter label=nanna.model-lifecycle.domain=DOMAIN --format json` |
| `heartbeat` | `exec ID /bin/sh -c <heartbeat_script> nanna-heartbeat /run/nanna` |
| `remove` | `rm --force --ignore --volumes --time G ID` |
| `run` | `run -d --rm --pull=never --name NAME`, then `--label K=V` (by key), `-p 127.0.0.1::PORT`, `--tmpfs /run/nanna`, `--stop-signal TERM`, `--stop-timeout G`, `--device D`..., `--volume NAME:TARGET[:ro]`..., `--env K=V`... (by key), `--entrypoint /bin/sh IMAGE -c <deadman_script> nanna-deadman H /run/nanna G COMMAND...` |

  `PodmanRuntime::system` runs the `run` call as `systemd-run --user --scope --collect --quiet -- podman run ...`, so the port forwarder outlives the creator's unit (reproduced on podman 6.2.0 without the scope).

  Never `--replace`, `--restart`, `--privileged`, a host path as a volume, a socket, `:z` or `:Z`. `--volumes` removes only the anonymous volumes that an image's `VOLUME` creates, never named ones. `--stop-signal TERM` overrides an image `STOPSIGNAL`, which the script would not forward.

- **C36** Parsing: `info` `false <root>` yields `<root>`, `true ...` is `Remote`. `inspect` reads element 0 (`Id`, `Name`, `State.Status`, `Config.Labels`, `NetworkSettings.Ports`); stderr containing `no such container` or `no such object` is `None`. `running` is `Running`, `paused` is `Paused`; `created`, `configured`, `initialized`, `exited`, `stopped`, `stopping`, `removing`, `dead` are `Stopped`; anything else `Unknown`. The endpoint is the binding whose `HostIp` is `127.0.0.1`, else `None`. `list` returns each entry's first name. `heartbeat` maps `alive`, `expired`, and the stderr texts `no such container` or `container state improper` (`Gone`). `run` maps `is already in use` to `NameInUse` and `image not known` to `ImageMissing`. Other failures are `Failed`, unreadable output `Parse`, a runner `TimedOut` error `TimedOut`.
- **C37** `DeadlineRunner` runs the child in its own process group; at the timeout it kills and reaps it and returns `io::ErrorKind::TimedOut`. A child that cannot be reaped within 5 s of SIGKILL (uninterruptible sleep) is left to a detached reaper thread, and `TimedOut` is returned anyway. Output larger than a pipe buffer does not stall it.
- **C38** Run under `sh`, the scripts behave as the dead-man switch section says: exit within the limit plus one tick without beats; stay alive while beaten; exit with the command's status when it ends; on TERM or INT forward TERM at once, kill after the grace and exit; never answer `expired` for a container the switch keeps; after the final marker exists the heartbeat prints `expired`.
- **C39** `OllamaProbe` ignores proxy variables, bounds each request, calls `GET /api/tags` then `POST /api/show` with `{"model": key}`: both 200 is `Ready`, 404 from show is `ModelMissing`, everything else `NotReady`. It is safe to construct, call and drop on a tokio runtime thread (a bare `reqwest::blocking` client is not).
- **C40** With `NANNA_REAL_PODMAN=1`, against a local image (`docker.io/library/alpine:latest`, a `sleep` server command and a test probe suffice) and only containers the test creates (unique model key, temporary lock root, ephemeral host port): acquire, share, release and dead-man expiry work on real podman, including a holder started from a systemd user unit that is then stopped. Without the variable the test returns early.

## Clarifications

Where the clauses above are silent or could be read two ways, the stricter reading applies.

### Names, specs, configuration, directory (C1 to C7)

- C1: a canonical key longer than 255 bytes (an input that only fits before `:latest` is appended) is rejected. A `:` in the first of several segments is judged after prefix stripping: the segment must be exactly `host:port` with both parts non-empty (the port need not be numeric), and it is rejected if a prefix was stripped before it. A name of `.` or `..` and a tag starting with `-` are rejected. Only whole leading segments are stripped, so `library` alone and `team/library/x` keep it. A single segment `host:5000` is a name and a tag.
- C3: NUL is rejected in the image, every command argument, env names and values, volume targets and devices. Volume targets are judged by their non-empty, non-`.` segments: any `..` is rejected, no segments means `/`, and a path starting with `run`, `nanna` is the state directory. Device container paths are judged by the same segments, and may be relative, as CDI names such as `nvidia.com/gpu=all` are. Symlinks inside the image are not resolved. What the rules do not name is accepted, including empty later command arguments and env names starting with `-` or holding spaces.
- C4: only the listed inputs enter the spec hash, which is 16 lowercase hex digits. The model key and the other configuration fields do not.
- C5: `stop_grace` of 0 is valid. `heartbeat_ttl` and `stop_grace` are bounded by `i32::MAX` seconds because shell arithmetic reads them (`bash` fails above `i64::MAX`, which expired a container at once; other shells may stop at 32 bits). No other duration has an upper bound, and `poll_interval` is not tied to the heartbeat settings.
- C6: a differing `XDG_RUNTIME_DIR`, a user path that is not a directory, and an existing lock directory entry that is a symlink, a file or has group or other bits are `LockDirectory`. An empty `XDG_RUNTIME_DIR` counts as unset. `CONTAINER_HOST`, `CONTAINER_CONNECTION` and `container` count when set, even to the empty string.
- C7: the path must be absolute UTF-8. It is normalised by its components (trailing slashes and `.` dropped), and that string is the domain label, compared byte for byte. Only the final component must not be a symlink; ancestors are followed.

### Leases and removal (C8 to C23)

- Acquire step 6 order: ownership, then identity of a container this call created, then paused or unknown state, then spec, then stopped, then heartbeat. So a stopped container with another spec is `SpecConflict` while others hold.
- An `expired` heartbeat removes the container even while others hold it.
- A heartbeat that fails or answers `Gone` for a running container is retried. A failed `inspect` in the step 6 loop, including the re-inspection, is retried too. A running container without an endpoint, a name that stays in use, and persisting heartbeat or inspection failures end as `Unhealthy` at `startup_timeout`.
- A failed `run` (other than name in use) fails the acquire at once. So does a failed removal, unless the container is confirmed gone. A failed `inspect` while completing a pending record, or while confirming a removal, fails the call and keeps the record.
- A container this acquire created that is replaced by another ID fails `Exited`. An adopted container replaced during the probe is never returned under its old ID.
- An owned container without a spec label counts as having a differing spec.
- Acquire returns only if the re-inspection shows the same ID, `Running`, the same endpoint and an owned container, the heartbeat has not reported a loss, and the lease path still names the locked file (else `Io`).
- A wait for the lease lock ends after `lock_timeout` with `LockTimeout`.
- `UnusableState` mutates nothing during that acquire. The watchdog it confirmed still removes the owned container once nobody holds it (C26).
- Every failed `release` has given up its lease. `release` joins the heartbeat thread, so it can wait for one heartbeat in flight, at most `T`.
- The last `release` may return `AlreadyAbsent` when the watchdog removed the container first. It returns `Stopped` when completing a pending record removed a container that was still there.
- A removal is confirmed by inspecting both the name and the ID. A `remove` that succeeds while the container remains is an error, and the record stays.
- `store` holds the raw store identity and `<name>.removing` the raw container ID. `sweep` and the watchdog can be the first writer of `store`.
- `sweep` tries every candidate and returns the first failure, in which case the names it did remove are not returned. A container removed by completing a pending record is reported.
- A lock file that is replaced on every one of 8 attempts to lock it counts as busy or held, so nothing is removed in doubt. For the watchdog lock this is not proof of a watchdog: acquire fails `WatchdogUnavailable`, and `run_watchdog` fails `Io` before `ready`.
- A lock taken on a file that was replaced meanwhile is not trusted: the path is reopened.
- `sweep` leaves a listed container alone unless its model label parses, yields its name and it is owned.

### Watchdog and processes (C24 to C34)

- While holders exist the watchdog does not complete removal records and never heartbeats a recorded ID. It beats on its first round with a running owned container, then once per `heartbeat_interval`; a failed beat is retried on the next round, which then comes after at most the shortest of `poll_interval`, `heartbeat_interval` (at least 10 ms) and 1 s.
- `<name>.config` is written under `ctl` after a successful heartbeat of a container whose spec label matches. So an acquire refused with `SpecConflict` changes nothing, while one that fails later, for example with `ModelMissing`, still leaves its configuration behind.
- The watchdog compares the store identity with `store` before it mutates anything, and retries without mutating while they differ.
- `to_args` yields nine `key=value` arguments in a fixed order, durations as `<seconds>.<nine digits>`. `from_args` rejects anything else, a relative lock directory, a model that is not in canonical form and an invalid configuration.
- `ProcessSpawner` passes on its environment, needs the newline after the ready line, fails when the process exits (even if another process keeps the pipe open) and reports every failure as `WatchdogUnavailable`.
- `nanna __model-watchdog` finds `podman` through `PATH`. It exits 0 on `Finished` or `AlreadyRunning` and non-zero for malformed arguments or an unusable lock directory.

### Adapter, scripts and probe (C35 to C39)

- The quotes around the `info` format in C35 are shell notation: the template is one argument. Devices and volumes keep the order of the `Launch`. Each operation runs exactly one command.
- An empty `inspect` list, an entry without `Id`, `Name` or `State.Status`, a `list` entry without a name, an empty graph root and unrecognised heartbeat output are `Parse`; runner errors other than a timeout are `Io`. An absent or null `Config`, `Config.Labels`, `NetworkSettings` or `NetworkSettings.Ports` is not an error: it means no labels or no endpoint. Several different `127.0.0.1` host ports give no endpoint.
- The stderr texts of C36 are mapped only for a failed command of their own operation, and statuses are matched exactly. A port that is `address already in use` is `Failed`, not `NameInUse`.
- When the child exits but another process keeps its pipes open, `DeadlineRunner` returns the output after 200 ms without further data.
- A heartbeat that cannot write the beat file, or cannot sleep while it waits, exits non-zero without printing `alive`.
- `OllamaProbe` follows no redirect. Its timeout bounds each request separately. It reads the body of a 200 answer, within the bound, and of no other.

## Review findings

| Finding (breaks invariant) | Resolution |
|---|---|
| watchdog blocks on `lease`, ABBA deadlock | rules 1, 2, 5; polling watchdog (C26) |
| shared to exclusive conversion drops the lock | rules 3, 4 (C16) |
| inherited descriptors keep or fake a lock | explicit unlock (C17) |
| bound false when the watchdog's cgroup dies | dead-man switch (B3, C29) |
| `podman run` outlives its SIGKILLed parent | accepted: adopted or stopped within B3, not B2 (C30) |
| `podman rm` outlives its parent | removal record (C20) |
| crash around watchdog spawn, exit race | spawn confirmed before mutation; lock released under `ctl` (C24, C26) |
| blocking stop in `Drop` | `Drop` only unlocks (C19) |
| split lock namespace, unlinked lock files | euid-derived directory, domain label, `store`, inode check (C6, C10, C15); external deletion is a limitation |
| foreign container adopted or removed; reuse of `ContainerHandle` | labels, remove by ID, no reuse of `container` helpers (C10, C20) |
| health failure kills a shared container | C13 |
| heartbeat answers `expired` for a container that is then kept | tentative `expiring` marker; `expired` is final (C38) |
| spec environment disables the switch or is altered by it | fallback tool directories; server started before any script variable (C38) |
| anonymous image volumes leak; image `STOPSIGNAL` is not forwarded | `rm --volumes`, `--stop-signal TERM` (C35) |
| colliding or non-canonical names, spec mismatch | C1, C2, C12; a 128-bit hash collision is accepted because C10 refuses to share |

## Limitations

- While no lease exists a container can briefly run: B2 and B3 are bounds, not instants.
- "Running while held" means repaired at the next acquire. An external stop, a crash, or a holder frozen longer than `H` with a dead watchdog loses the container; holders see `is_lost`. A replacement usually has a new port.
- A stopped (`SIGSTOP`) process holding `ctl` blocks that model's transactions until it resumes or dies; B3 still applies.
- A paused container, a runtime that cannot kill it, or an image whose `/bin/sh` misbehaves is outside every bound. The scripts are tested only with `bash` as `/bin/sh`; `dash` and BusyBox `ash` are untested.
- The dead-man switch assumes a trusted spec, server and image. It cleans up after crashes; it does not contain anything. The server runs beside the switch, by default as the same user, and can write `/run/nanna`: touching `beat` keeps the container alive with no nanna process, and creating the markers controls what heartbeats answer. The fallback for a `PATH` without `sleep` or `rm` is `/usr/sbin`, `/usr/bin`, `/sbin` and `/bin`; its tests return early on hosts that keep these tools elsewhere, such as the Nix build sandbox. Spec environment such as `PATH` or `LD_PRELOAD` also applies to the switch and the heartbeat, and a `sleep` or `rm` earlier on that `PATH` is the one they run.
- A holder that forked and is SIGKILLed while the child has not yet `exec`ed leaves the child sharing the `flock` of its lease. Until the child `exec`s or exits, the model counts as held: a live watchdog keeps beating it, so neither B2 nor B3 applies. Normally this lasts microseconds; a child that forks and never `exec`s keeps the container running as long as it lives. `release` and drop are unaffected (C17).
- The published port has no authentication. Every local user and process that can reach host loopback can use the server, and with ollama can also pull, create and delete models on a writable weights volume. Prefer a read-only weights mount where possible. After a container is lost another local process can bind the freed port, so treat `base_url` as stale once the lease may be lost: `is_lost` turns true only within about one `heartbeat_interval`.
- Where `systemd-run` is not installed, `run` calls `podman` directly. Rootless `pasta` then stays in the creator's cgroup, so killing that cgroup leaves a shared container `Running` but unreachable. Where `systemd-run` exists but cannot reach the user manager, `run` fails.
- A removal that fails while the runtime still lists the container, such as one racing a teardown still in progress, fails that call; call again.
- A `podman` process in uninterruptible sleep outlives its deadline. The call returns and releases `ctl`, but the command may still complete later (covered as in C20 and C30).
- With differing configurations in one lock directory the watchdog follows the latest acquire, from its next round: up to the shorter of the previous `poll_interval` and the time to its next beat. Until then only the new holder's own heartbeats follow the new settings.
- Deleting lock files or the lock directory by hand, or logout with lingering off (which wipes `/run/user`), hides existing holders.
- One lock domain per user. Containerised nanna (including a containerised daemon), remote podman and non-Linux hosts are refused. Changing the podman graph root needs the `store` file removed.
- Acquire never pulls images or models; weights must already be in a named volume. Readiness means the server knows the model, not that weights are loaded. Servers sharing one volume may prune each other's blobs (`OLLAMA_NOPRUNE=1` is a suggested, unverified mitigation).
- By reading ollama 0.24.0 (not run): the server writes `~/.ollama/id_ed25519` at startup when it is missing and fails if it cannot, so a read-only volume mounted at the ollama home without that key makes the container exit and acquire report `Exited`. Mount read-only weights at a separate `OLLAMA_MODELS` path, leave the home writable, and set `OLLAMA_NOPRUNE=1` so that startup does not try to prune them.
- Case folding of model names assumes ollama compares them case-insensitively (unverified).
- `ProcessSpawner::current_exe` works only in the `nanna` binary; any other host must inject a spawner, else acquire fails `WatchdogUnavailable`.
- Env values appear in process listings and container metadata: no secrets.
- Keep `stop_grace` well below `T`: otherwise removing a server that ignores TERM can time out every time.
- A watchdog whose lock directory or store identity stays unusable retries until it is killed.
- `ctl` is held during the health wait, so other transactions on that model wait.
- Every holder runs one `podman exec` per heartbeat interval.

## Deferred

- Per-model provider routing; per-task leases for agent, auditors and planner; memory admission.
- Provisioning of images and weights; starting the watchdog in its own systemd scope.
- Removing the unused `SharedModelPool` and its Kani block: `harness/src/container.rs` is listed in `.nanna/protected.toml` and the protected-paths guard, so it needs a human-authored change.
