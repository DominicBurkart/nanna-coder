# Quickstart: delegate a change

You will ask a local model to add one function to a small Rust crate, then apply
its patch yourself.

> Note: read [Hardware and models](ch01-01-hardware-and-models.md) first. On a
> CPU-only machine the `delegate` step below is refused.

Run the first command from the root of your nanna-coder clone, and keep the same
terminal open.

```console
$ export NANNA_SRC=$PWD
$ export NANNA_CONFIG_DIR=$HOME/nanna-quickstart/config
$ export NANNA_MODEL=gemma4:e4b
$ mkdir -p $NANNA_CONFIG_DIR/agents/prompts $HOME/nanna-quickstart/demo/src
$ cd $HOME/nanna-quickstart/demo
```

`NANNA_CONFIG_DIR` keeps these practice cards away from your real ones.
`NANNA_MODEL` sets the model that audits the task.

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

## Add two identity cards

Every catalog needs an `auditor`. Take the one in the nanna-coder clone and
point it at your repository:

```console
$ sed 's#github.com/DominicBurkart/nanna-coder#github.com/you/demo#' \
    $NANNA_SRC/.nanna/catalog/auditor.toml > $NANNA_CONFIG_DIR/agents/auditor.toml
$ cp $NANNA_SRC/.nanna/catalog/prompts/auditor.md $NANNA_CONFIG_DIR/agents/prompts/
```

Then write the card the task will run under.

Filename: $HOME/nanna-quickstart/config/agents/implementer.toml

```toml
[identity]
name = "implementer"
description = "Makes one small, scoped code change in the demo Rust crate."
loop = "inner"
model = "gemma4:e4b"
system_prompt = { inline = "Make the smallest change that completes the task." }

[scope]
repos = ["github.com/you/demo"]
paths = ["src/**"]
read_paths = ["src/**", "Cargo.toml"]
max_effect = "workspace"
tools = ["read_file", "write_file", "list_directory", "search", "git_status", "git_diff"]

[limits]
max_iterations = 30
max_wall_clock_secs = 600
max_concurrent = 1
```

This card can read and write source files. It cannot run commands, so it cannot
compile or test its own change. [Dev containers and
checks](ch03-05-containers-and-checks.md) adds that.

Check that both cards load:

```console
$ nanna agents list --repo .
NAME         LOOP   MODEL       MAX_EFFECT
auditor      inner  gemma4:e4b  none
implementer  inner  gemma4:e4b  workspace
```

## Delegate

```console
$ nanna delegate \
    --identity implementer \
    --repo-path "$PWD" \
    --description "Add a public function sub(a: i32, b: i32) -> i32 to src/lib.rs that returns a - b." \
    > ../result.json
```

Expect minutes, not seconds. The run behind this page took 10 minutes on a CPU,
using a build with a longer audit wait.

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
  "iterations": 15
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

Your model may not produce the same edit. `completed` means the model stopped
normally, not that the change is right.

## Summary

You wrote a card, delegated a task under it, and applied the patch. Next,
[let your coding agent do the delegating](ch02-01-from-your-agent.md).

Next: [Delegate from your coding agent](ch02-01-from-your-agent.md)
