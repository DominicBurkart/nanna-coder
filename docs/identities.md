# Identities

What an identity card allows a task to do. See [ARCHITECTURE.md](../ARCHITECTURE.md#key-invariants) for the invariants.

## Scope limits

A task that carries no identity fails closed: its registry keeps only `EffectClass::None` tools, its container (if any) has no network, and a call to any effectful tool is refused and recorded as a `ScopeDenial` attributed to `unscoped`. Effectful work needs a named, registered identity. The backlog sinks refuse a task whose `identity_hint` is missing or not registered at enqueue time. The `nanna chat` and `nanna agent` direct modes and the eval runner do not go through `TaskManager`; they build their own unscoped registry.

`run_command` executes `sh -c` in the dev container, so `scope.paths` and `scope.read_paths` cannot be applied to it. An identity whose `scope.paths` does not include `**`, or that sets `scope.read_paths` at all, never receives `run_command`, even when `scope.tools` names it. Only an identity with `paths = ["**"]` and no `read_paths` can run shell commands. Path scope does not bound it; its effect ceiling, network policy, the action auditor and protected paths do. Under a `repository` or higher ceiling the dev container has a network, so after the command rules (a fixed check of the command text) pass, the auditor model must allow every `run_command` call. No window or lease applies. Without an auditor model, or when it errors, times out or answers unparsably, the command does not run. An unreadable reply or an `escalate` verdict halts the task at once; other refusals halt it on the third. Under a `workspace` ceiling there is no network and the command rules alone decide.

## Verifier identity

An identity whose only tool is `run_checks` (`nanna::verify::is_verifier`; the fixture card is `harness/tests/fixtures/identities/global/verifier.toml`) is a verifier. The task never starts an agent loop and consults no model. The harness reads the checks the repository declares in `.nanna/verify.toml` from the base checkout before the worktree exists, then runs each one as a single `sh -c` argument through `<runtime> exec` in the task's dev container, so the host never runs a repository command. The card should use a `workspace` ceiling (no network) and `paths = []`; `.nanna/**` is protected, so the declaration is mounted read-only and an agent cannot change what the checks are. The ceiling is not configurable: a verifier card whose `max_effect` is anything but `workspace` is refused when the card loads and again before any worktree or container exists, because a higher ceiling would turn the container's network on. The ref to verify is the `branch` argument of `assign_task`; the verifier extracts no patch.

```toml
[[check]]
name = "clippy"
command = "cargo clippy --all-targets -- -D warnings"
timeout_secs = 1800
```

A missing, empty, malformed, oversized (64 KiB, 32 checks) or unknown-key declaration refuses the task with `error_type = "VerifierChecksInvalid"`, so verification never passes vacuously. A repository without the dev container opt-in (`flake.nix` and `.devcontainer/`) fails with `VerifierRequiresContainer`. Each check is one `run_checks` call through the task's gated tool registry (scope, production hold and the action gate), so every executed check leaves a record in `action_audit` and costs one of the task's `max_iterations`; the production gate allows `workspace` calls by rule, with no model. A timeout also force-removes the dev container (`<runtime> rm -f <name>`), because killing the `exec` client does not stop the process inside it. Every check runs even if an earlier one fails; a check that exceeds its timeout stops the run and the rest are reported `skipped`, because its process may still be running.

Result shape. Each check yields `{name, command, status, exit_code, timeout_secs, duration_ms, output, output_truncated}` with `status` one of `passed`, `failed`, `timed_out`, `skipped` and `output` the last 8 KiB of stdout then stderr. When every check passes the task is `completed` with the outcomes in `qa_summary.checks`. When any check fails or times out the task is `failed` with `error_type = "VerificationFailed"`, the error names the first such check (`check \`clippy\` failed with exit code 101`), `diagnostics.last_tool_call` is that check's record and `diagnostics.tool_call_history` holds one `run_check` record per check whose `result` is the outcome as JSON. If a check cannot be launched at all the task fails with `VerifierExecFailed`. Under `--network=none`, checks that need the network (for example a cold `cargo fetch`) fail until the image or mounts provide the dependencies offline (#1027).
