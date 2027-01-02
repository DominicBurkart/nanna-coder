# Dev containers and checks

A task can build and test only inside your repository's dev container. The
repository needs both:

- a `flake.nix` exposing `devContainerImage`, and
- a `.devcontainer/` directory.

The installed command also needs an [image of the commit](#build-the-image).

For a pure Cargo project, ask an agent connected to `nanna mcp-serve` to call
`onboard_repo`, which writes both. If you have
your own flake that defines `devContainerImage`, it adds only `.devcontainer/`.

## Build the image

Commit both files, because uncommitted changes are not in the image. Then build
the image of the commit your task starts from:

```console
$ nanna dev-image build --commit HEAD
```

This needs Podman but not Nix. The first build downloads a toolchain and can
take many minutes. It prints the image's ID.

The build runs the repository's flake in a container with network access, without
the Nix sandbox and with no limit on memory, processes or time. Build only
commits you trust.

A task uses only the image of its own commit, so build again after each commit.
Later builds reuse the repository's Nix store volume. For
`delegate --branch feature`, build with `--commit feature`.

The installed command never builds an image when a task starts. Without one, the
task goes ahead without cargo tools, and nanna names the build command:

- `nanna delegate` prints it.
- `nanna mcp-serve` puts it in the task's result, as `no_cargo_tools`, or at the
  end of the error if the task fails. Build the image and start the task again;
  the server can keep running.

A `nanna` [built from source](ch01-02-installation.md#build-from-source-instead)
does not use this image. It builds its own when the task starts, which needs Nix
and Podman.

## Give a card the tools

With a container and a root `Cargo.toml`, a card whose `max_effect` is
`workspace` or higher gets the tools below that it lists in `scope.tools`. This
scope lets a task edit, build and test without a network:

```toml
[scope]
repos = ["github.com/you/your-repo"]
paths = ["**"]
max_effect = "workspace"
tools = ["read_file", "write_file", "list_directory", "search", "cargo_check", "cargo_test"]
```

| Tools | Installed command | Also needed |
| --- | --- | --- |
| `cargo_check`, `cargo_build`, `cargo_test` | yes | |
| `cargo_bench`, `cargo_run`, `run_command` | no | |
| `cargo_deny` | no | `deny.toml`, `max_effect` of `repository` or higher |
| `cargo_audit` | no | `audit.toml`, `max_effect` of `repository` or higher |
| `trunk_build` | no | `Trunk.toml` at the root or in a workspace member |
| `sqlx_migrate` | no | `migrations/` at the root or in a workspace member |

Where the table says no, the task is not offered the tool, even if the card
lists it.

**The card must set `paths = ["**"]` and leave `read_paths` unset.** Cargo runs
build scripts and tests, which can read and write any file in the worktree, so a
card with narrower paths gets none of these tools, even if it lists them. To
check the work of such a card, apply its patch to a branch and assign that
branch to a [verifier](#a-verifier-that-consults-no-model) (source build only).

The container has no network at a `workspace` ceiling, so dependencies must
already be in the image, and not under `/tmp`, which starts empty. At a
`repository` or higher ceiling the auditor model
[reviews every call](ch03-02-limiting-a-task.md), and with a `nanna` built from
source the container has a network.

`cargo_build` and `cargo_test` need a C linker in the image. If an older nanna
wrote your flake, add `pkgs.stdenv.cc` to its `devContainerPackages`.

## Limits of the installed command

- **Only Linux has been tested.** The command has macOS support for these checks,
  but nobody has run them there.
- **Files a check writes are discarded.** A changed `Cargo.lock` never reaches
  the patch, and every check compiles from scratch.
- **Each check is limited** to 8 GiB of memory, 4096 processes and 30 minutes.
  Tasks of one server check at the same time, so two can use 16 GiB. Disk use is
  not limited. The model sees the last 64 KiB of output.
- **A check has no network, no git history and no database** or other service.
  Build scripts that call `git` fail.
- **Podman must run rootless** and be able to limit memory and processes.
  Otherwise the command says so, and the task has no cargo tools.
- **Ctrl-C does not stop a `nanna delegate` task.** It runs to its end, and then
  its containers and volume are removed.
- **`nanna mcp-serve` removes its containers and volumes when it ends**, even
  when the agent using it quits or is killed. They can stay behind if the machine
  stops or the cleanup process itself is killed. Look for leftovers named
  `nanna-dev-` and 16 hexadecimal digits in `podman ps -a` and
  `podman volume ls`.
- **Images and stores stay until you remove them:** one image per built commit,
  under `localhost/nanna-dev/`; one volume per repository, named
  `nanna-dev-image-nix-*`; and one shared volume, named
  `nanna-dev-image-tools-*`.
  To delete the volumes of every repository:

  ```console
  $ podman volume ls -q --filter name=nanna-dev-image | xargs podman volume rm
  ```

## A verifier that consults no model

This needs a `nanna`
[built from source](ch01-02-installation.md#build-from-source-instead); the
installed command refuses such a card.

A card whose only tool is `run_checks` runs the commands your repository
declares. No model runs the checks, but the spawn audit still uses one.

Filename: .nanna/verify.toml

```toml
[[check]]
name = "clippy"
command = "cargo clippy --all-targets -- -D warnings"
timeout_secs = 1800
```

Assign it the branch you want checked. The card needs `max_effect = "workspace"`
and `paths = []`. Details are in
[Identities](../identities.md#verifier-identity).

Next: [Evaluating and improving a configuration](ch04-00-evaluating.md)
