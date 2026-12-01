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
| `publish --repo-root . [--owner NAME] [--allow-forks]` | Write a balanced set of public cases into the repository |
| `export [--outcomes FILE]` | Print scorecard-safe rows as JSON lines |
| `leak-scan --repo-root .` | Fail if committed artifacts break the privacy rules |

The local directory defaults to `$NANNA_CONFLICTS_DIR`, else
`~/.local/share/nanna-conflicts`. It is created with mode `0700` and must not be
inside a git work tree.

## Replay

Source clones are only read. Merging happens in a temporary bare repository
under the local directory which borrows the clone's objects, with global, system
and clone configuration out of reach, so no hook, merge driver or other code
from a source runs. Merges use `merge.conflictStyle=diff3`.

A merge is skipped, and counted by reason, if it has more than two parents, any
conflict other than a content or add/add conflict on regular text files, a
generated file (lockfiles, snapshots, SVG and minified assets), marker-like lines in a source or in the resolution, a
resolution that removed or renamed a conflicted file, or if it exceeds
10 files, 40 hunks or 200 kB per file. Shallow clones are skipped. Merges whose
conflicted and resolved contents repeat an earlier case are kept once.

## Visibility

A source is public only if every remote of the clone is a `github.com` URL for
which `gh api repos/{owner}/{repo} --jq .private` prints `false`. Anything else,
including errors and clones without remotes, is private.

A case is public only if its source is public and the merge is reachable from a
remote-tracking ref. `publish` verifies visibility again, requires an accepted
permissive licence, and requires the merge commit to exist on GitHub.
`--owner` restricts publishing to sources whose remotes all belong to the named
owners. Forks are left out unless `--allow-forks` is given. Cases whose language
is `other` are published only when no recognised language has a candidate left.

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
files/<n>/conflicted  diff3 markers labelled ours, base and theirs
files/<n>/gold        content in the merge commit
```

File names are neutral; the real path is in the manifest.

## `case.json`, schema 1

| Field | Meaning |
| --- | --- |
| `schema` | `1` |
| `id` | Directory name |
| `visibility` | `public` for anything committed |
| `language` | Language with the most conflict hunks, `other` only if nothing else |
| `languages` | Every language among the conflicted files |
| `size` | `{"files": n, "hunks": n}` |
| `class` | `trivial` or `semantic` |
| `edits_outside_conflicts` | The merge commit also differs from the automatic merge elsewhere |
| `source` | `repo`, `merge`, `parents`, `license` |
| `files[]` | `path`, `dir`, `language`, `hunks`, `add_add` |

A case is `trivial` if each gold file can be formed from the conflicted file by
choosing, for every hunk, ours, theirs, ours then theirs, or theirs then ours,
ignoring blank lines, trailing whitespace and line endings, and the merge made
no edit elsewhere. Every other case is `semantic`.

A consumer builds the conflict from `base`, `ours` and `theirs` (or reads
`conflicted` directly) and compares its result with `gold`.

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

`cargo test -p harness --test conflict_corpus` runs the script tests and the
leak scan. The scan covers conflict cases, licences, scorecards, this document
and the corpus tooling.

Generic rules always apply: public manifests only, no unexpected files, no
common secret or home-directory patterns, and only the fields above in private
scorecard rows. When the local directory exists, the scan also rejects private
source names, commit shas, longer file paths and distinctive conflict lines,
plus anything listed one per line in `denylist.txt`. A private name that is also
an ordinary word can be listed in `generic_names.txt`; it is then matched only
in qualified forms such as `owner/name`. Findings never repeat the matched term.
