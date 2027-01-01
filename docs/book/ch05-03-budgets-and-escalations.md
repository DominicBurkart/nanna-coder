# Budgets, escalations and messages

These matter once cards can reach beyond the worktree.

**Budgets.** CI and sandbox actions are counted per task and per day. Ceilings
are set in the card's `[limits.ci]` and `[limits.sandbox]`.

**Windows.** `windows.toml` in the config directory sets when sandbox and
production actions may happen.

**Escalations.** When nanna cannot proceed, it records the reason in
`escalations.jsonl`. To be told about it, set `NANNA_ESCALATION_REPO` with
`NANNA_ESCALATION_GITHUB_TOKEN`, or `NANNA_ESCALATION_WEBHOOK_URL`. An incident
holds production work until you run `nanna escalation resolve <id>`.

When the model server is up, `nanna health` lists the live holds and their ids.
Run the resolve command yourself in a terminal, without pipes or redirects. With
the installed `nanna`, that includes `2>`. It is also refused while
`NANNA_AGENT_SESSION` is set. If the installed `nanna` still refuses it,
[update nanna](ch01-02-installation.md#update).

**Messages.** Tasks on one server can message each other through its hub. You
can inspect the hubs of [all servers](ch05-02-several-servers.md):

```console
$ nanna hub sessions --root <id>
$ nanna hub quarantine list
```

See [Message hub](../message-hub.md).

Next: [What a change touches](ch06-00-change-impact.md)
