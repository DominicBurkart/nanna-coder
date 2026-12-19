# Installation

You need Linux or macOS, `git`, `jq`, a
[Rust toolchain](https://rustup.rs) and [Ollama](https://ollama.ai) serving a
model on `localhost:11434`. Building also needs a C compiler, `pkg-config` and
the OpenSSL headers. These pages were tested on Linux only.

## Get Ollama and a model

If you already run Ollama, pull the model:

```console
$ ollama pull gemma4:e4b
```

Otherwise the installer sets up Podman, runs Ollama in a pod and pulls the same
model:

```console
$ curl -fsSL https://dominic.computer/nanna-install.sh | bash -s -- --no-claude-mcp
```

It may ask for `sudo`, and it replaces an existing `nanna-coder-pod`.

> Note: keep `--no-claude-mcp`. Without it the installer registers an MCP server
> that runs inside a container with no identity cards and no access to your
> repository. That server exits at startup with ``the identity catalog has no
> `auditor` identity``. Re-running with the flag does not remove an earlier
> entry; `claude mcp remove nanna-coder` does.

## Build the `nanna` command

The installer does not put `nanna` on your `PATH`. Build it from a clone:

```console
$ git clone https://github.com/DominicBurkart/nanna-coder.git
$ cd nanna-coder
$ cargo install --locked --path harness
```

Check it:

```console
$ nanna models
```

The list should include `gemma4:e4b`. Keep the clone: the quickstart copies the
auditor card from it.

## Update

```console
$ git pull
$ cargo install --locked --path harness
```

Next: [Quickstart: delegate a change](ch02-00-quickstart.md)
