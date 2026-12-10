# Hooks

Hooks are deterministic triggers bound to events in a subagent's life. A repository declares its own in `.nanna/hooks.toml`; the two auditors are built-in hooks that no declaration can remove.

## Events

| Event | Fires | Can refuse |
| --- | --- | --- |
| `pre_spawn` | before a subagent is spawned, with its card, subtask and repository | yes |
| `pre_tool` | before every tool call, with the subagent, tool, effect class and arguments | yes |
| `post_tool` | after the call, with whether it succeeded | no |

A hook answers continue, block or escalate. No hook can answer allow, so no hook can override another hook's refusal. Hooks declared in the repository run first, in file order; the built-in audit hooks run last, so a cheap refusal never costs an audit.

## Declaring hooks

```toml
[[hook]]
name = "no-force-push"
event = "pre_tool"
tools = ["run_command"]
args_match = { command = "git push .*--force" }
action = "block"
reason = "force pushes are not allowed"
deny = ["reviewer"]

[[hook]]
name = "fmt-after-write"
event = "post_tool"
tools = ["write_file"]
command = ["cargo", "fmt", "--check"]
timeout_secs = 30

[[hook]]
name = "frozen-releases"
event = "pre_spawn"
subtask_match = "(?i)release"
action = "escalate"
allow = ["rust-*"]
```

A hook is either a rule (`action` = `block`, `escalate` or `record`) or a command (`command`).

Rule fields: `tools` (globs over tool names, default all), `min_effect` (an effect class floor), `args_match` (each named string argument must match its regex; `pre_tool` and `post_tool` only), `subtask_match` (a regex over the subtask; `pre_spawn` only) and `reason`. A `post_tool` rule can only `record`.

Command hooks run only inside the task's dev container, never on the host, and cannot serve `pre_spawn`. The event reaches the program as `NANNA_HOOK_EVENT`, `NANNA_HOOK_SUBAGENT`, `NANNA_HOOK_TOOL`, `NANNA_HOOK_EFFECT`, `NANNA_HOOK_ARGS` (truncated to 16 KiB) and, after a call, `NANNA_HOOK_OUTCOME`, through `env`, never a shell. Exit status zero continues. Anything else, a timeout or a failure to run refuses a `pre_tool` call with `on_failure` (`block`, the default, or `escalate`). Its output is untrusted text and is sanitized and truncated before it is shown.

## Which subagents a hook applies to

Every subagent, unless the hook says otherwise.

- `allow`: if present, only subagents matching one of these patterns.
- `deny`: subagents matching one of these patterns are skipped. Deny wins over allow.

Patterns match the identity name exactly, with `*` for any run of characters and `?` for one character. Only letters, digits, `-`, `_`, `.`, `*` and `?` are accepted. When a repository's hooks are loaded for a spawn, a pattern that matches no card in the catalog is an error, so a typo never silently widens or narrows a hook.

## What a repository cannot change

- The built-in `action-audit` and `spawn-audit` hooks apply to every subagent. Declaring a hook with either name is an error, and `allow` and `deny` only ever apply to hooks the repository declares.
- A missing file declares no hooks. An unreadable, oversized (over 65536 bytes), non-UTF-8, malformed or unknown-key file, an invalid regex or glob, more than 64 hooks or a duplicate name refuses every spawn and every tool call in that repository; it is never read as an empty set.
- `.nanna/**` is not writable by a task, so a task cannot edit the hooks it runs under.
- An effectful call in a registry with no action auditor attached is refused, as before.

## Where this lives

`harness/src/hooks/` holds the event types, the selector, the config and the dispatcher. `ToolRegistry::execute` dispatches `pre_tool` and `post_tool` for every call, and `SpawnGate` dispatches `pre_spawn` before the spawn auditor runs; both stay the only paths to a tool call and to an `Allowed` proof. The action auditor is the `ActionAuditHook` in that dispatcher. The spawn auditor remains inside `Gate::check` because it is what mints the `Allowed` proof, so it is the terminal mandatory stage of `pre_spawn` rather than a handler in the set.
