# Evaluating and improving a configuration

A configuration is good if tasks finish with patches you would merge, at a cost
you accept. You can only know that by running your own tasks.

- [Reading a result](ch04-01-reading-results.md)
- [Building an eval set](ch04-02-eval-set.md)
- [Troubleshooting](ch04-03-troubleshooting.md)

Change one thing at a time: the task description, `AGENTS.md`, the card's
`model`, its `tools` or paths, or `--max-iterations`. Then run the same tasks
again. [`nanna eval`](ch04-02-eval-set.md) does that and compares the results.

Next: [Reading a result](ch04-01-reading-results.md)
