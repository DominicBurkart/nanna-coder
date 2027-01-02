# Files and environment variables

In your repository:

| File | Purpose |
| --- | --- |
| `.nanna/agents/*.toml` | Narrow global cards |
| `.nanna/verify.toml` | Checks a verifier runs |
| `.nanna/effects.toml` | [Assets and concerns](ch06-00-change-impact.md) |
| `.nanna/deploy.toml` | [Rollout template](ch06-02-deployment.md) |
| `AGENTS.md`, `CLAUDE.md` | Task instructions |
| `flake.nix`, `.devcontainer/` | Dev container |

State sits next to the queue file unless a variable says otherwise:

| Variable | Sets |
| --- | --- |
| `NANNA_CONFIG_DIR` | Config directory holding `agents/` and `windows.toml` |
| `NANNA_QUEUE_PATH` | Queue file |
| `NANNA_LEASE_PATH` | Leases |
| `NANNA_ROLLOUT_PATH` | Rollout log |
| `NANNA_SESSIONS_PATH`, `NANNA_MESSAGES_PATH`, `NANNA_ACTIVITY_PATH` | Message hub journals. Server `N` above 0 puts its file in `hub.server-N/` beside the named one |
| `NANNA_BUDGET_PATH` | Budget counts |
| `NANNA_ESCALATION_PATH` | Escalation log |
| `NANNA_DELEGATIONS_PATH` | Finished-task records (default in `~/.local/share/nanna/`) |
| `NANNA_MODEL`, `NANNA_PLANNER_MODEL` | Models |
| `NANNA_OLLAMA_URL` | Address of the Ollama to use, see [Use a GPU](ch01-01-hardware-and-models.md#use-a-gpu) |
| `NANNA_AUDIT_TIMEOUT_SECS` | Seconds to wait for a model audit (1 to 3600, default 300) |
| `NANNA_MODEL_TIMEOUT_SECS` | Seconds to wait for a model request (10 to 86400, default 300). Below 300 it also shortens audits, unless the audit variable is set |
| `NANNA_NUM_CTX` | Context window requested from Ollama (2048 to 131072, default 16384; `gemma4:e4b` always gets at least 65536) |
| `NANNA_MAX_CONCURRENT_TASKS`, `NANNA_NEWEST_SHARE`, `NANNA_MAX_PER_REPO` | Scheduling, see [Scheduling](ch05-01-scheduling.md) |
| `NANNA_BIN_DIR` | Where the installer writes the `nanna` command |
