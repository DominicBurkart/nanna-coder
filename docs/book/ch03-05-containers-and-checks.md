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

Use it only on repositories you trust: the flake's build has network access and
runs without the Nix sandbox. It keeps its downloads in Podman volumes for the
next build. To delete them for every repository:

```console
$ podman volume ls -q --filter name=nanna-dev-image | xargs podman volume rm
```

With a container, add the tools your card needs, such as `cargo_check` and
`cargo_test`. The container has no network at a `workspace` ceiling, so
dependencies must already be in the image.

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
