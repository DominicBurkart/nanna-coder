# Dev containers and checks

A task can build and test only inside your repository's dev container. It gets
one when the repository has both:

- a `flake.nix` exposing `devContainerImage`, and
- a `.devcontainer/` directory.

For a pure Cargo project, the `onboard_repo` MCP tool writes both. If you have
your own flake that defines `devContainerImage`, it adds only `.devcontainer/`.
Building the image needs Nix and Podman, and a `nanna`
[built from source](ch01-02-installation.md#build-from-source-instead): the
installed command runs in a container and cannot build one.

To check that your flake builds without installing Nix, run
`nanna dev-image build --commit HEAD`, also from a `nanna` built from source. It
needs only Podman, builds the committed files and prints the image's ID. Tasks
do not use that image yet.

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

| Tools | Also needed |
| --- | --- |
| `cargo_check`, `cargo_build`, `cargo_test`, `cargo_bench`, `cargo_run` | |
| `cargo_deny` | `deny.toml`, `max_effect` of `repository` or higher |
| `cargo_audit` | `audit.toml`, `max_effect` of `repository` or higher |
| `trunk_build` | `Trunk.toml` at the root or in a workspace member |
| `sqlx_migrate` | `migrations/` at the root or in a workspace member |

**The card must set `paths = ["**"]` and leave `read_paths` unset.** Cargo runs
build scripts and tests, which can read and write any file in the worktree, so a
card with narrower paths gets none of these tools, even if it lists them. To
check the work of such a card, apply its patch to a branch and assign that
branch to a [verifier](#a-verifier-that-consults-no-model).

The container has no network at a `workspace` ceiling, so dependencies must
already be in the image. At a `repository` or higher ceiling the container has a
network, and the auditor model [reviews every call](ch03-02-limiting-a-task.md).

## A verifier that consults no model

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
