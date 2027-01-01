# Installation

You need `git` and Linux or macOS. The published images cover amd64 and arm64.

CI installs nanna and delegates a task, with a stand-in model, on:

- Linux, amd64 and arm64
- macOS, Intel only; Apple Silicon is untested

On an Intel Mac, install podman from the
[5.8.11 release package](https://github.com/containers/podman/releases/tag/v5.8.11)
first, because Homebrew cannot install it there.

## Install in your repository

Run the installer from inside the repository you want help with. For an
existing Rust project, start at its root. It needs an `origin` remote, which is
how nanna names the repository.

```console
$ cd ~/code/your-project
$ curl -fsSL https://dominic.computer/nanna-install.sh | bash
```

It shows what it found and its plan, then goes ahead without asking:

```text
Nanna Coder installer
  detected:       linux/x86_64
  registry:       ghcr.io/dominicburkart/nanna-coder
  tag:            latest
  model:          gemma4:e4b
  pod name:       nanna-coder-pod

Current state:
  ✓ podman version 5.6.0

Plan:
  · podman already installed — skipping install
  1. Pull harness + ollama images from ghcr.io/dominicburkart/nanna-coder
  2. Create pod nanna-coder-pod publishing :8080 and :11434
  3. Run ollama-service inside the pod
  4. Wait for ollama API at http://localhost:11434/api/tags (120s timeout)
  5. Pull model gemma4:e4b (multi-GB, the slow step)
  · write the nanna command to /home/you/.local/bin/nanna and run nanna init
```

Add `-s -- --dry-run` after `bash` to see the plan and stop there. The install
may ask for `sudo`, and it replaces an existing `nanna-coder-pod`. It needs
ports 8080 and 11434, so stop an Ollama you already run on your host.

If you use Claude Code, it also registers `nanna-coder` as an
MCP server. Add `-s -- --no-claude-mcp` after `bash` to skip that.

## What you get

- A `nanna` command in `~/.local/bin`. It runs nanna in a container, with the
  repository you are in mounted. Add the directory to your `PATH` if the
  installer says so. It does not overwrite a `nanna` you installed yourself.
- Two identity cards in `~/.config/nanna/agents`: `auditor` and `implementer`.
- Permission for tasks to run in the repository you installed from.

For another repository, run `nanna init` inside it. Nanna names a repository by
its `origin` remote, so it needs one.

```console
$ cd ~/code/another-project
$ nanna init
```

Then delegate a first task:

```console
$ nanna delegate --identity implementer --repo-path "$PWD" --patch \
    --description "Add a doc comment to each public function in src/lib.rs." \
    > ../task.patch
```

[Read the result](ch02-00-quickstart.md#read-the-result) before applying it.

## Build from source instead

The installed `nanna` can run `cargo check`, `cargo build` and `cargo test` in a
repository's [dev container](ch03-05-containers-and-checks.md), but only for
`nanna delegate`. Build from source if you are on Windows, or need:

- the other tools listed there;
- a verifier card;
- [`nanna eval`](ch04-02-eval-set.md).

You need a [Rust toolchain](https://rustup.rs), a C compiler, `pkg-config` and
the OpenSSL headers:

```console
$ git clone https://github.com/DominicBurkart/nanna-coder.git
$ cd nanna-coder
$ cargo install --locked --path harness
```

For a repository with a dev container, this `nanna` builds the image itself when
a task starts, which needs Nix and Podman.

## Update

Run the installer again. It pulls the newest images, rewrites the `nanna`
command and keeps your cards. Pass the same flags as before, such as `--model`
or `--tag`. It replaces the running pod, so let running tasks finish first.

Next: [Quickstart: delegate a change](ch02-00-quickstart.md)
