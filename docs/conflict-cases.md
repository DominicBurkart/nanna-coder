# Merge-conflict eval cases

`scripts/conflicts/build_corpus.py` replays merge commits from local clones and
keeps those whose parents conflict when merged again. The committed resolution
is the gold answer. The script needs only Python 3.9+, `git` 2.38+ and `gh`.

## Commands

Run with `python3 -I scripts/conflicts/build_corpus.py [--local-dir DIR] ...`.

| Command | Effect |
| --- | --- |
| `build CLONE...` | Replay merges and write manifests to the local directory |
| `summary` | Count local cases by tier, class, language and size |
| `materialize ID... [--out DIR]` | Rebuild the files of a case from its source clone |
| `publish --repo-root . [--owner NAME] [--allow-forks] [--max-file-bytes N] [--max-total-bytes N] [--max-outside N]` | Write a balanced set of public cases into the repository |
| `export [--outcomes FILE]` | Print scorecard-safe rows as JSON lines |
| `leak-scan --repo-root .` | Fail if committed artifacts break the privacy rules |

The local directory defaults to `$NANNA_CONFLICTS_DIR`, else
`~/.local/share/nanna-conflicts`. It is created with mode `0700` and must not be
inside a git work tree.

## Replay

Merging happens in a temporary bare repository under the local directory which
borrows the clone's objects. Global and system configuration are out of reach
there, so no hook, merge driver or filter from a source runs. Merges use
`merge.conflictStyle=diff3`. The clones themselves are only read, by `git
config`, `rev-parse` and `for-each-ref` run with hooks and fsmonitor disabled;
those commands do load the clone's repository configuration.

A merge is skipped, and counted by reason, if it has more than two parents, any
conflict other than a content or add/add conflict on regular text files, a
generated file (lockfiles, snapshots, SVG and minified assets), lines of seven
or more `<`, `|`, `=` or `>` characters in a source (the same without `=` in the
resolution, so that underlined headings survive there), a resolution that removed or renamed a
conflicted file, or if it exceeds 10 files, 40 hunks or 200 kB per file. Shallow
clones are skipped. Merges that git cannot replay are counted as
`unrelated-histories` (the parents share no history, typical for subtree and
monorepo imports), `missing-objects` (the clone lacks objects) or `merge-failed`.

Merges are kept once when, per file, the hunks (base and the unordered pair of
ours and theirs) and the gold content repeat an earlier case. This removes
mirrored and parent-swapped replays of the same merge.

## Visibility

A source is public only if every remote of the clone is a `github.com` URL for
which `gh api repos/{owner}/{repo} --jq .private` prints `false`. Remotes are
read from the repository and worktree configuration, including included files.
Anything else is private: errors, clones without remotes, remotes without a URL,
`url.*` rewrites, legacy `remotes/` and `branches/` files, and non-GitHub URLs.

The local merge list is only a candidate list. `publish` makes a case public only
if all of these hold when it runs:

- the source is still public and not a fork (unless `--allow-forks`), and every
  remote owner is in `--owner` when that option is given;
- the merge is an ancestor of a branch or tag in a fresh bare clone of the public
  remote, so stale or local-only remote-tracking refs do not count;
- the merge's tree passes the licence gate below;
- the files stay within `--max-file-bytes` (default 40 kB) and the set within
  `--max-total-bytes` (default 2 MB);
- `git merge-file --diff3` reproduces the recorded conflict from the stored files;
- the leak scan finds nothing in the new case.

### Licence gate

The licence is read from the merge's tree only, never from what the host reports
today. It looks at the root and every directory above a conflicted file.

- Every file or directory whose name contains `license`, `licence` or `copying`
  counts as a licence, and so does every file inside such a directory. `NOTICE`
  files are copied but are not licences.
- Every one of them must be a regular file recognised by its text as one of 0BSD,
  Apache-2.0, BSD-2-Clause, BSD-3-Clause, CC0-1.0, ISC, MIT or Unlicense, with no
  known restriction clause. The root must have at least one.
- In `Cargo.toml`, `package.json` and `pyproject.toml`, the only accepted forms
  are a `license` string of one allowed identifier, or several joined by `OR`,
  and the inherited `license.workspace = true`. Any other licence key, table,
  `license-file` field or licence classifier rejects the case.
- Every `SPDX-License-Identifier` in the base, ours, theirs or gold content must
  be an allowed expression.
- The recorded expression is the root `Cargo.toml` declaration. Without one it is
  the single licence of the root files, or `MIT OR Apache-2.0` for a
  `LICENSE-MIT` and `LICENSE-APACHE` pair. Any other mix is rejected.

New cases are staged first. The existing `conflict-*` directories are replaced
only if the new set is non-empty; otherwise they are left untouched.
Cases whose language is `other` are published only when no recognised language
has a candidate left.

## Case layout

Public cases live in `evals/cases/conflict-<owner>-<repo>-<sha12>/`. They have
no `task.toml`, so the existing eval discovery ignores them. Source licence
files are kept in `evals/conflict-licenses/<owner>__<repo>/`; the case files are
excerpts of those repositories under their own licences.

```text
case.json
files/<n>/base        merge base, empty for add/add conflicts
files/<n>/ours        first parent
files/<n>/theirs      second parent
files/<n>/gold        content in the merge commit
```

File names are neutral; the real path is in the manifest. `.gitattributes`
marks the case files `-text` so line endings stay byte exact.

## `case.json`, schema 1

| Field | Meaning |
| --- | --- |
| `schema` | `1` |
| `id` | Directory name |
| `visibility` | `public` for anything committed |
| `language` | Language with the most conflict hunks, `other` only if nothing else |
| `languages` | Every language among the conflicted files |
| `size` | `{"files": n, "hunks": n}` |
| `class` | `trivial`, `semantic` or `outside` |
| `needs_outside_edits` | The resolution changes something that no hunk resolution can reach |
| `source` | `repo`, `merge`, `parents`, `license` (an SPDX expression) |
| `files[]` | `path`, `dir`, `language`, `hunks`, `add_add` |

`trivial`: every hunk of every gold file equals ours, theirs, ours then theirs,
or theirs then ours, ignoring blank lines, trailing whitespace and line endings.

`semantic`: the lines outside the hunks are unchanged in gold, but at least one
hunk is resolved some other way.

`outside`: the merge commit edited other files, or lines outside the hunks of a
conflicted file. `needs_outside_edits` is true exactly for these cases. Gold of
files without conflicts is not stored, so a resolver limited to the conflicted
hunks cannot reach `outside` cases: report them separately and keep them out of
any gate on `semantic` cases. `publish` leaves them out unless `--max-outside` is given.

A consumer builds the conflict from `base`, `ours` and `theirs` with
`git merge-file -p --diff3 -L ours -L base -L theirs ours base theirs` and
compares its result with `gold`. The leak scan recomputes hunk counts and class
from these files for every committed case.

Committed data is Rust-only for now: the 26 public cases all come from two Rust
projects. Fourteen are Rust files and twelve are Markdown, TOML, Nix or YAML
files of those projects. Conflicts from other projects exist only in the local
corpus.

## Private cases

Private cases have the id `conflict-p-<24 hex>`, an HMAC of the source and merge
sha under `hmac.key` in the local directory. Their manifests are kept in
`private/<id>/case.json` with the clone path under `source.path` and the leak
terms under `terms`. `materialize` writes their files only inside the local
directory. Public manifests found by `build` are in `public/<id>/case.json`.

Committed scorecard rows for private cases carry exactly:

```json
{"id": "conflict-p-...", "language": "rust", "size": {"files": 1, "hunks": 2},
 "class": "trivial", "outcome": "resolved"}
```

`outcome` is `resolved`, `partial`, `refused` or `null`. `export --outcomes`
takes a JSON object mapping ids to outcomes.

## Leak check

`cargo test -p nanna --test conflict_corpus` runs the script tests and the
leak scan. The scan covers everything under `evals/`, this document and the corpus
tooling, and recomputes the integrity of each committed case.

Generic rules always apply: public manifests only, no unexpected files or symlinks, no
common secret, token, email, address or home-directory patterns in committed
cases, and only the fields above in private
scorecard rows. When the local directory exists, the scan also rejects private
source names, commit shas, longer file paths and distinctive lines of any
version of a private case, resolution included,
plus anything listed one per line in `denylist.txt` or
`captures/denylist.txt`. A private name that is also
an ordinary word can be listed in `generic_names.txt`; it is then matched only
in qualified forms such as `owner/name`. Findings never repeat the matched term.
The last line of `leak-scan` says whether it ran with a local denylist: without
one, as in CI, only the generic rules were applied. Every distinctive line of a
private case is checked. Manifests from older builds kept at most 1000 lines;
the scan fails on them until the corpus is rebuilt.
