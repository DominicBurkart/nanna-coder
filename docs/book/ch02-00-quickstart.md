# Quickstart: delegate a change

You will ask a local model to add one function to a small Rust crate, then apply
its patch yourself. You also need `jq` to read the result.

Install nanna, which pulls the model:

```console
$ curl -fsSL https://dominic.computer/nanna-install.sh | bash
```

[Installation](ch01-02-installation.md) says what that does. Then make an empty
project:

```console
$ mkdir -p ~/nanna-quickstart/demo/src
$ cd ~/nanna-quickstart/demo
```

## Make a repository

Filename: Cargo.toml

```toml
[package]
name = "demo"
version = "0.1.0"
edition = "2021"
```

Filename: src/lib.rs

```rust
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
```

Commit it, with an `origin` remote. Nanna identifies a repository by that
remote; nothing is pushed to it.

```console
$ git init -b main
$ git remote add origin git@github.com:you/demo.git
$ git add -A
$ git commit -m init
```

## Allow tasks in it

```console
$ nanna init
wrote /home/you/.config/nanna/agents/auditor.toml
wrote /home/you/.config/nanna/agents/implementer.toml
tasks may run in github.com/you/demo. Try:
  nanna delegate --identity implementer --repo-path "$PWD" --description "..."
```

This adds the repository to the `auditor` and `implementer` cards. The
`implementer` card can read and write files in the repository. It cannot run
commands, so it cannot compile or test its own change.

## Delegate

```console
$ nanna delegate \
    --identity implementer \
    --repo-path "$PWD" \
    --description "Add a public function sub(a: i32, b: i32) -> i32 to src/lib.rs that returns a - b." \
    > ../result.json
```

Expect minutes, not seconds. The run behind this page took 25 minutes on a busy CPU with no GPU. You can
ignore the warning `no human-facing escalation sink is configured`.

If the command fails with `spawn refused`, see
[Troubleshooting](ch04-03-troubleshooting.md).

## Read the result

The task's report is a JSON string inside `result.json`:

```console
$ jq -r '.content[0].text | fromjson | {terminal_reason, files_modified, iterations}' ../result.json
{
  "terminal_reason": "completed",
  "files_modified": [
    "src/lib.rs"
  ],
  "iterations": 25
}
```

If `jq` reports a parse error, the task failed. See why with
`jq -r .structuredContent.failure_kind ../result.json`.

Your checkout is unchanged. Read the patch, then apply it:

```console
$ jq -r '.content[0].text | fromjson | .changes_patch' ../result.json > ../task.patch
$ cat ../task.patch
$ git apply ../task.patch
$ git diff --stat
 src/lib.rs | 4 ++++
 1 file changed, 4 insertions(+)
$ cargo test
```

The last command needs Rust on your machine.

Your model may not produce the same edit. `completed` means the model stopped
normally, not that the change is right.

## Summary

You allowed a repository, delegated a task in it, and applied the patch. Next,
[let your coding agent do the delegating](ch02-01-from-your-agent.md).

Next: [Delegate from your coding agent](ch02-01-from-your-agent.md)
