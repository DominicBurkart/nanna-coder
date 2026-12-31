# macOS podman-machine bring-up in CI

## The short version

CI runs a podman machine on Intel Macs only. The `macos-intel-bringup` job in
`.github/workflows/install-test.yml` uses `macos-15-intel`. There it installs
podman 5.8.11 from the upstream `.pkg`, runs `scripts/install.sh` piped into
`/bin/bash` (3.2), loads the harness and ollama images built from the commit,
runs `nanna init`, delegates a task to a fake Ollama on the Mac
(`scripts/ci/fake_ollama.py`, reached through `host.containers.internal`) and
applies the patch. It uses a fake model and `--no-claude-mcp`, so it tests
neither real inference nor Claude Code registration.

The job passed in
[run 51129621416](https://github.com/DominicBurkart/nanna-coder/actions/runs/51129621416)
(2026-12-22, commit `27eaa100`), including delegation from a repository under
`$HOME` and one under `$TMPDIR`. `/var` is a symlink to `/private/var`, so the
second covers a logical working directory that differs from the physical one.

The podman VM on these runners is slow. Times from that run:

| Step | Time |
| --- | --- |
| One-line install with the published images | 34.5 min |
| Load the images built from the commit | 6 min |
| Whole job | 43 min |

The harness image used to include the Rust toolchain: 2.36 GB of layers, against
387 MB without it. The flake overrode `installPhase`, which skipped the crane
hooks that strip references to the toolchain. In
[run 50631853607](https://github.com/DominicBurkart/nanna-coder/actions/runs/50631853607),
loading the large images was still running after 25 minutes when the 45-minute
limit cancelled the job. `disallowedReferences` in `flake.nix` now fails the
image build if the toolchain returns.

As of 2026-12-22, the first step in the table pulls the large harness image, so
the job's limit is 60 minutes. Once a build from `main` has published the small
image, lower the limit to 45.

`scripts/install.sh` cannot install podman on an Intel Mac, because Homebrew's
formula requires arm64. The job records this as a warning and installs the
`.pkg` itself. Podman 6 ships no Intel package, hence the 5.8 pin.

The published `ghcr.io` images have no `nanna init` yet. The installer only
warns when `nanna init` fails, so it still reports success. The job fails if
`nanna init` fails with the commit's images. It does not check the published
ones.

The job is not part of `install-test-gate`, because Intel runners can queue for
a long time. A failure shows as its own check.

GitHub-hosted `arm64` macOS runners cannot run a podman machine, because they
expose no Hypervisor.framework to the guest. There, `macos-smoke` only checks
that the installer gets as far as starting the machine.

## What was actually broken

The `macos-smoke` job's failure was masking three separate problems:

1. **A typo'd formula name.** `brew install podman libkrun` failed in
   ~30 seconds because no Homebrew formula named `libkrun` has ever
   existed.
2. **A real, but narrower than it first looked, gap for the `libkrun`
   opt-in path.** Upstream podman 6 briefly changed the *default* macOS
   machine provider to `libkrun`, which broke installs missing the
   separate `krunkit` binary
   ([Homebrew/homebrew-core#291552](https://github.com/homebrew/homebrew-core/issues/291552)).
   That issue is **closed/completed**, not open — Homebrew's maintainers
   explicitly rejected bundling `krunkit` ("We will not accept a
   non-core dependency (krunkit) on a core formula (podman)") and
   instead reverted the default back to `applehv`
   ([homebrew-core#292238](https://github.com/Homebrew/homebrew-core/pull/292238)).
   Confirmed independently by two real runs: an Intel runner
   build log shows Homebrew downloading
   `Patches/podman/revert-libkrun-default.patch`, and a `macos-smoke`
   run's `podman machine list --format '{{.Name}} {{.VMType}}'` reports
   `podman-machine-default* applehv` for a bare `podman machine init`
   with no provider flag. So **`scripts/install.sh` never actually hit
   this on a default install** — it only affects someone who explicitly
   opts into `--provider libkrun`, or inherits an old machine already
   configured that way. `scripts/install.sh`'s `ensure_krunkit_macos()`
   now installs `krunkit` only when `CONTAINERS_MACHINE_PROVIDER=libkrun`
   is set or an existing machine's `VMType` is already `libkrun` — not
   unconditionally on every Apple Silicon install, which would have
   meant tapping a third-party repo, auto-running `brew trust` (a
   decision Homebrew 6 deliberately puts in the user's hands), and
   pulling ~140MB of dependencies for a provider the script never
   actually selects.
3. **A third, previously-unreachable bug**, found by the first real
   `macos-smoke` run against this fix: `scripts/install.sh`'s
   `port_in_use_by()` uses `lsof -nP -iTCP:"$port" -sTCP:LISTEN`, which
   exits `1` (not just empty output) when nothing is listening on that
   port. Under `set -euo pipefail`, `AUDIT_PORT_8080_HOLDER="$(port_in_use_by
   8080)"` then kills the whole script instantly and silently on any
   clean macOS host — including this CI runner, which is why the first
   real run produced a completely empty log before `install_status: 1`.
   Linux never hit this because `port_in_use_by` prefers `ss`, whose
   `awk` filter exits `0` even with no match; macOS has no `ss`, so it
   always took the `lsof` branch. Fixed by appending `|| true`.

Fixing (1)-(3) does **not** make `macos-smoke` a full bring-up test
again. It makes the job fail for the right reason.

## What the fixed job actually shows (real `macos-15` runs)

With (1) and (3) fixed, `macos-smoke` passes. The run that pinned this
down installed `podman` (6.1.1) and (under the since-corrected
unconditional `ensure_krunkit_macos()`) `krunkit` (1.3.2, plus its 7
dependencies) cleanly from Homebrew bottles in seconds, then
`podman machine init` succeeded, and then:

```
==> starting podman machine...
Starting machine "podman-machine-default"
Error: vfkit exited unexpectedly with exit code 1
```

This is *exactly* the failure this job's predecessor's own comments
described before this job started dying on the formula typo first
("applehv/vfkit aborts on start ... verified rounds 7/8") — now
independently reconfirmed with real evidence instead of institutional
memory. `podman machine list --format '{{.Name}} {{.VMType}}'` reported
`podman-machine-default* applehv`, matching finding (2) above. (Later
runs, after `ensure_krunkit_macos()` was gated on actually wanting
`libkrun`, don't install `krunkit` at all on this path — consistent
with `VMType: applehv` being what actually gets used.)

## Why no provider works on GitHub-hosted arm64 runners

From GitHub's own docs
([docs.github.com/en/actions/reference/runners/github-hosted-runners](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)):

> Nested-virtualization is not supported due to the limitation of
> Apple's Virtualization Framework.

This is stated to apply specifically to `arm64` macOS runners.
[actions/runner-images#13505](https://github.com/actions/runner-images/issues/13505),
opened January 2026 and asking GitHub to expose Hypervisor.framework
passthrough on Apple Silicon runners, was **closed as "not planned."**
An earlier request from March 2024
([actions/runner-images#9460](https://github.com/actions/runner-images/issues/9460))
was closed for the same reason. This is a current, dated, first-party
statement — not outdated forum chatter — and it is the load-bearing
fact behind this whole document: every podman machine provider
(`applehv`/vfkit, `qemu`, `libkrun`/krunkit) needs exactly the
Hypervisor.framework access these runners don't expose, so trying
"yet another provider" cannot fix this.

`krunkit` is additionally `arm64`-only by its own Homebrew formula
(`depends_on arch: :arm64`, "libkrun ... only supports
Hypervisor.framework on arm64"), so it was never going to be usable on
an Intel runner regardless of the above.

## Intel-hosted runners

`sysctl kern.hv_support` returns `1` on `macos-15-intel`, and `podman machine`
starts there. Homebrew's `podman` formula fails with `The arm64 architecture is
required for this software`, so Intel Mac users need the upstream `.pkg` from
[podman 5.8.11](https://github.com/containers/podman/releases/tag/v5.8.11)
(podman 6 ships no Intel package).

## What would actually give a real signal on Apple Silicon

### Option A: the maintainer's own Apple Silicon hardware

Run `scripts/install.sh` itself, on a Mac with no existing podman
machine, exactly as a real user would — this exercises the script's own
`install_podman_macos()`/`ensure_podman_machine_macos()` path (and
`wants_libkrun_macos()`'s decision), not a hand-rolled substitute for it:

```
bash scripts/install.sh --no-pull --skip-model-pull --yes \
  --harness-image <ref> --ollama-image <ref>
```

This is the fastest, lowest-risk way to confirm the real macOS install
path works, since it needs no GitHub configuration and carries none of
the security exposure of Option B. It's a one-time manual check, not
something that needs to become recurring CI — but it *is* worth
re-running after any Homebrew-side change to podman: this investigation
found three unannounced Homebrew packaging changes in 2026 alone (the
libkrun-default flip and its revert, Intel macOS support dropping from
the `podman` formula, and third-party-tap trust becoming mandatory in
Homebrew 6.0), so "doesn't change" is not a safe assumption here.

### Option B: a self-hosted runner on real Apple Silicon hardware

This would let a real `macos-full-bringup` job run in CI, on every PR,
on real hardware. It requires the repo owner's own Mac and GitHub admin
access on the repo — this cannot be set up by an agent working in this
sandbox.

**Setup**, if the maintainer chooses to do this: register the runner on
a separate private repo, not `nanna-coder` itself — see the security
section below for why that's the one option that actually closes the
exposure, not just reduces it.

1. On that private repo: Settings → Actions → Runners → "New
   self-hosted runner", choose macOS, follow the generated `config.sh`
   steps on the Mac. Label it (e.g. `nanna-macos-arm64`) in addition to
   the default `self-hosted`/`macOS`/`ARM64` labels GitHub assigns
   automatically.
2. That private repo's workflow checks out `nanna-coder`'s `main` (via
   `actions/checkout` with `repository: DominicBurkart/nanna-coder`,
   `ref: main`) on a schedule or `workflow_dispatch`, then targets the
   runner with:
   ```yaml
   runs-on: [self-hosted, macOS, ARM64, nanna-macos-arm64]
   ```

**The security problem, and why it changes the design, not just the
label.** GitHub's own guidance
([docs.github.com/en/actions/reference/security/secure-use](https://docs.github.com/en/actions/reference/security/secure-use))
is blunt:

> Self-hosted runners should almost never be used for public
> repositories... anyone who can fork the repository and open a pull
> request ... are able to compromise the self-hosted runner
> environment, including gaining access to secrets and the
> `GITHUB_TOKEN`.

`nanna-coder` is public, so this applies directly, and one mitigation
that sounds plausible **must not be used**:

- **`pull_request_target` with a required-reviewer-approval gate**,
  which the original scoping of this task suggested as a mitigation.
  This is the wrong tool here, for a specific, citable reason: GitHub's
  own docs on fork-workflow approval state that "workflows triggered by
  `pull_request_target` events are run in the context of the base
  branch... [they] will always run, regardless of approval settings"
  ([github/docs: approve-runs-from-forks](https://github.com/github/docs/blob/main/content/actions/how-tos/manage-workflow-runs/approve-runs-from-forks.md)).
  A `pull_request_target` job also runs with the base repo's
  `GITHUB_TOKEN` and secrets while still being able to check out
  attacker-controlled PR head code if the workflow does so — the
  well-known "pwn request" pattern. It should never gate a self-hosted
  job on a public repo, approval setting or not.

Restricting *this specific job's* `on:` trigger to `push`/`workflow_dispatch`
only is **necessary but not sufficient**, and it's important to be
precise about why: a self-hosted runner registered on this repo will
pick up *any* queued job whose labels match, from *any* workflow file
in the repo — including one a fork PR adds itself. A contributor can
open a PR that adds a brand-new `.github/workflows/evil.yml` with its
own `on: pull_request` trigger and `runs-on: [self-hosted, macOS, ...]`.
Restricting the *existing* macOS job's trigger does nothing to stop
that new file from targeting the same runner. There is no workflow-YAML
setting that closes this by itself — it's why GitHub's guidance is "use
GitHub-hosted runners for public repos," not "restrict your triggers."
The option that actually removes the exposure, plus two that reduce it:

- **Register the runner on a separate private repo, not `nanna-coder`
  itself.** A self-hosted runner registered at the repository level is
  scoped to that one repository — it cannot pick up jobs queued by any
  other repo, including `nanna-coder`
  ([docs.github.com/en/actions/reference/runners/self-hosted-runners](https://docs.github.com/en/actions/reference/runners/self-hosted-runners)).
  So: register the runner on a small private repo the maintainer
  controls, whose only workflow checks out `nanna-coder`'s `main` (via
  `actions/checkout` with `repository: DominicBurkart/nanna-coder`,
  `ref: main`) on a schedule or `workflow_dispatch`. No `nanna-coder`
  fork PR can ever queue a job against that runner, because the runner
  was never registered on `nanna-coder` in the first place — this is
  the one option here that isn't "reduce the odds," it structurally
  can't be reached by a fork PR at all.
- **The repo-level "Approval for running fork pull request workflows
  from contributors" setting** (Settings → Actions → General), set to
  "Require approval for all external contributors", adds a required
  human-approval step before *any* workflow runs code from a fork PR —
  but GitHub's own docs explicitly warn this is **not sufficient by
  itself for self-hosted runners**: "If you are using self-hosted
  runners, potentially malicious user-controlled workflow code will
  execute automatically if the user is allowed to bypass approval...
  or if the pull request is approved. You must consider the risk...
  and should review and follow the self-hosted runner security
  recommendations regardless of the approval settings utilized."
  ([same source](https://github.com/github/docs/blob/main/content/actions/how-tos/manage-workflow-runs/approve-runs-from-forks.md)).
  Only relevant at all if the runner is registered directly on
  `nanna-coder`, which the option above avoids doing.
- **Treat the runner host as untrusted-adjacent regardless**: a
  dedicated macOS user account with no stored credentials/secrets
  beyond what the specific job needs, and prefer ephemeral/JIT runner
  registration (re-registers per job, wiped after) over a persistent
  always-on runner, so a compromise doesn't persist across runs. This
  is a persistence control, not a targeting control — it doesn't stop a
  job from being queued against the runner, only limits what survives
  if one runs.

Runner groups with repository/workflow restrictions are a GitHub
*organization*-level feature; `DominicBurkart/nanna-coder` is a
personal-account repository, so that control isn't available here
unless the repo is transferred into an org — the private-repo option
above is the personal-account equivalent.

None of this is set up by this PR. It's documented here as a
well-specified option for the maintainer to decide on, not attempted.

## If arm64 runners gain virtualization

`macos-smoke` (see the job's comments in `install-test.yml`) emits a
`::warning::` and exits 0 if podman machine bring-up succeeds on arm64. That is
the signal to run the full bring-up there too.
