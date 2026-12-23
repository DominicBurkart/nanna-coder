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

**Messages.** Tasks on one server can message each other through its hub. You
can inspect the hubs of [all servers](ch05-02-several-servers.md):

```console
$ nanna hub sessions --root <id>
$ nanna hub quarantine list
```

See [Message hub](../message-hub.md).

Next: [Appendix](appendix-00.md)
