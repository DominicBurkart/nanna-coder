# Release process

How nanna is released, for maintainers and coding agents who build the release
tool or run a release.

**You cannot run a release with the tool yet.** `cargo xtask release` can print
a release's state, run some of the gates and publish an approved release.
Nothing creates or approves a release yet, so there is nothing to publish.
There is no manual procedure either: do not release until everything under
[Before 0.1.0](#before-010) is done. Everything else on this page is design
unless it says it exists. Status is as of 2026-12-21; update this page in the
pull request that changes it.

## Rules

- At most one non-patch release in any 28 days. Patch releases are exempt, and
  are not benchmarked: their page carries over the result of `x.y.0` and says
  so.
- Before 1.0, a regular release bumps the minor version. The first is `0.1.0`.
  `cargo-semver-checks` informs the choice (planned).
- Each release is a GitHub release, a crates.io publish and a page at
  `dominic.computer/nanna/release/<version>`.
- Four crates are published, all at the workspace version: `nanna` (executable
  and library), `nanna-model`, `nanna-image-builder` and `nanna-effects`.
  [`publish_contract.rs`](../harness/tests/publish_contract.rs) enforces this.
  `xtask` is never published.
- The benchmarked, tagged and published commit is the same commit on `main`.
- A license change needs an extraordinary reason and is announced on the page.
- A fixed vulnerability is mentioned only if the maintainer approved disclosing
  it. Security text is never generated.
- The maintainer approves the release page before anything is published, and
  confirms again before `cargo publish`, which cannot be undone.

## Commands

`cargo xtask release <command>` is the only entry point.

| Command | State | What it does |
|---|---|---|
| `status <version> [--root DIR]` | exists | prints phase, candidate tag and commit, approval, crates marked published, next step |
| `gates` | exists, partial | runs the four gates below; exits 1 if any fails |
| `start [--patch]` | planned | checks the 28-day rule, picks the version, tags `origin/main` as `v<version>-rc.N`, runs all gates, prints the benchmark command, opens a draft PR from `release/v<version>` |
| `report` | planned | turns the benchmark summary into `report.json` and `release.md`, with slots for prose |
| `check` | planned | validates `release.md` |
| `preview` | planned | builds the page in a fresh worktree of the website and takes screenshots |
| `approve` | planned | records the approver, the sha256 of `release.md` and the candidate commit |
| `publish <version> [--root DIR] [--checkout DIR] [--dry-run]` | exists, never run against real services | runs the publish steps below |

A `/nanna-release` agent skill (planned) runs `start` and `report`, writes the
prose slots, runs `check` and `preview`, then stops for the maintainer. It does
not start the benchmark without the maintainer's go-ahead.

## State

Each release has a directory, `releases/<version>/`, committed on the release
branch. `status` and `publish` read `state.toml` there, relative to `--root`
(default `.`). Only `publish` writes it, to advance the phase and record each
crate it has published; it never commits the file. `main` has no `releases/`
directory, and no command creates one yet, so `status` currently reports a
missing file.

The library code behind it exists in [`xtask/src`](../xtask/src):

- `state.rs`: phases `started`, `benched`, `reported`, `approved`, `publishing`,
  `published`, in that order. An approval is accepted only for the candidate
  commit. Per-crate flags let an interrupted publish resume. New state always
  gets the tag `-rc.1`.
- `cadence.rs`: the 28-day rule. No command calls it yet.
- `version.rs`: version parsing and minor or patch bumps.

## Gates

`cargo xtask release gates` runs every gate even after one fails:

| Gate | Command |
|---|---|
| `deny` | `cargo deny --locked check advisories bans licenses sources` |
| `audit` | `cargo audit --db <fresh temporary directory>` |
| `publish-contract` | `cargo test --locked -p nanna --test publish_contract` |
| `package` | `cargo package --workspace --locked` |

`deny` passes on `main` since
[#1254](https://github.com/DominicBurkart/nanna-coder/pull/1254), which also
added it to the required `All Checks Passed` check. A passing `audit` alone
does not mean that `deny` will pass, because `audit` only warns about some
advisories that `deny` rejects.

Still to be added:

- **License.** Compare each crate's `license` field and license files with the
  previous release tag. Any change blocks the release unless the maintainer has
  written `releases/<version>/license-change.md`; the change is then the first
  highlight. List new dependency license identifiers in `report.json`.
- **Secrets.** Scan the release commit.
- **Package contents in `gates`.** `publish` already checks that each crate
  ships both license files; `gates` does not.

## Benchmark

Not on `main` yet. The script, `scripts/bench/lite.sh <40-hex-sha>`, is in draft
[#1251](https://github.com/DominicBurkart/nanna-coder/pull/1251). According to
that PR, no `main` commit can be benchmarked until
[#1243](https://github.com/DominicBurkart/nanna-coder/pull/1243) merges.

- `0.1.0` runs the whole of SWE-bench Lite (300 instances) on the candidate
  commit. Call the result "SWE-bench Lite", never "Verified".
- `xtask` never starts a run unattended.
- For `0.1.0`, set `BENCH_CPU_PERCENT=50` and `BENCH_MEM_PERCENT=50`. The
  script defaults to 100.
- The run's `summary.json` (schema 1, written by
  `scripts/bench/lib/kpi/summary.py` in #1251) goes to
  `releases/<version>/bench/`.

## Report and page

All planned.

The page has, in order:

1. Callouts for first-time contributors, if any. Bots, agent-authored PRs and
   the maintainer do not count.
2. Two Mermaid bar charts, benchmark score and median task time, each with a
   one-sentence takeaway. Task time has 95% error bars.
3. At most 10 highlights, each tied to merged PRs.
4. From the second release, a Mermaid `gitGraph` of all changes, with highlights
   colour-coded.
5. Security: the `cargo audit` result, any ignored advisories with their
   justification, known limitations and approved fixes, taken from
   `releases/<version>/security.md`.

Statistics:

- Score is official `resolved` results divided by scorable instances. Instances
  listed in `gold_unscorable` are excluded, the same way for every release.
- Task time is the median `agent_wall_s` over attempted instances, including
  unresolved ones.
- Intervals are 95% bootstrap intervals, 10,000 resamples, seeded from the
  version. Differences between releases use a paired bootstrap on the shared
  instances.
- A caption says a number changed only if the interval of the difference
  excludes zero. The first release is the baseline, with one bar per chart.
- If the two runs used different hosts, the time caption says the timings are
  not comparable.
- The `audit_flagged` field of `summary.json` marks instances where the
  scorer's audit found the patch or test output suspicious. It stays in the
  data and is not shown.

`check` rejects a page with a missing section, more than 10 highlights, a
caption longer than one sentence or at odds with its interval, a private
repository name, methodology text, security text that is not from
`security.md`, a license highlight that does not match a real license change, or
Markdown that the pinned Mermaid CLI cannot render. Caps, host and other run
settings go in the release PR description, not on the page.

The website also needs the release route with a `?format=md` variant, the social
title "Nanna `<version>` Release", a summary of the latest release on `/nanna`,
crates.io and docs.rs badges once the crates exist, and a pinned Mermaid CLI.
Until Mermaid supports error bars
([mermaid#8984](https://github.com/mermaid-js/mermaid/pull/8984)), the site
build draws them.

## Publish

`publish <version>` exists and is covered by tests that use fake command
runners. It has never run against crates.io, GitHub or the maintainer's signing
key, including with `--dry-run`. A release that is already published exits 0
with "already published". Otherwise the phase must be `approved` or
`publishing`, and it aborts on any mismatch in these checks:

- `state.toml` is for this version and has a `v<version>-rc.` candidate tag.
- `HEAD`, the candidate tag, `rc_commit` in `state.toml`, `nanna_commit` in
  `bench/summary.json` and the approved commit are identical.
- `release.md` still has the approved sha256.
- Nothing outside `releases/` is uncommitted.

Then it works through these steps:

1. Run all gates again on that commit, including the workspace-wide packaging
   check. Checking `nanna` on its own fails until the other three crates are on
   crates.io.
2. Order the crates from `cargo metadata`, not a hard-coded list. Today that is
   the three library dependencies, then `nanna`. Abort unless the `crates` in
   `state.toml` are exactly the workspace's publishable crates, and check that
   each crate ships both license files.
3. Check that `v<version>` is absent from the remote or already points at the
   candidate commit, and that `gh` is logged in. Then print the plan: which
   crates it will publish and which are already on crates.io.
4. With `--dry-run`, stop here. A dry run still runs the gates (which fetch the
   advisory database and package the crates) and queries crates.io, the remote
   and `gh`. It creates no tag, publishes nothing, creates no GitHub release,
   writes no state and does not ask for confirmation.
5. Create the signed tag `v<version>` locally and verify it. Do not push it. A
   signing failure here leaves nothing published. (Tag first, push last was
   decided on 2026-12-19.)
6. Ask the maintainer to type `publish <version>`. Declining leaves the signed
   local tag in place; remove it with `git tag -d`.
7. Check the identity again and move the phase to `publishing`. For each crate
   in order: skip it if that version is already on crates.io, otherwise
   `cargo publish -p <crate>` and poll the index until the version appears,
   for at most 10 minutes. Record the crate in `state.toml` either way. If the
   poll times out, `publish` fails; running it again resumes where it stopped.
8. Once all crates are up, push the tag and create the GitHub release from
   `release.md`, unless that release already exists, then move the phase to
   `published`. Opening the website draft PR is not part of `publish`.

Publishing the GitHub release should also trigger the existing `release` job in
[`ci.yml`](../.github/workflows/ci.yml), which builds binaries and attaches them
as `harness-<target>`.

## Before 0.1.0

- #1243 and #1251 are merged.
- The tool work and website changes below exist.
- The maintainer approves the benchmark run.

Remaining tool work, in order:

1. The license-change and secrets gates, if they are to block `0.1.0`. `publish`
   already checks that each crate ships both license files.
2. `start` and `approve`, which write `state.toml`; `start` applies the 28-day
   rule. `publish` cannot run in the normal flow until they exist.
3. `report` and `check`.
4. The website changes.
5. `preview` and the skill.

Additional CI checks are open as drafts:
[#1247](https://github.com/DominicBurkart/nanna-coder/pull/1247) (dependency
review),
[#1248](https://github.com/DominicBurkart/nanna-coder/pull/1248) (secrets),
[#1249](https://github.com/DominicBurkart/nanna-coder/pull/1249) (license),
[#1252](https://github.com/DominicBurkart/nanna-coder/pull/1252) (actions)
and
[#1255](https://github.com/DominicBurkart/nanna-coder/pull/1255) (image
scanning).

## Open questions

- When does the SWE-bench Lite run for `0.1.0` happen?
- Which work gets a large multi-agent implementation effort: the unmerged
  prerequisites, the release tool or the M1.1 backlog?
- Does `start` push the `-rc.N` tag, or keep it local? `publish` only reads it
  locally.
- How are task times kept comparable when other work loads the benchmark host?
- Which benchmark do releases after `0.1.0` run?
- `publish` reads and writes `state.toml` under `--root` and requires that
  nothing outside `releases/` is uncommitted. Does the maintainer commit the
  updated file afterwards, and where?
- A version bump has to be on `main` before the candidate is tagged. Does
  `start` open that PR first?
