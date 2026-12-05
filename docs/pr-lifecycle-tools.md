# PR lifecycle tools

Eight tools let an identity-scoped task work a pull request: `git_commit`, `git_push_branch`, `github_pr_open`, `github_pr_comments`, `github_pr_promote`, `github_pr_close`, `github_issue_read` and `github_issue_comment`. All are `Repository` effect class, so every call goes through the action gate.

## Granting the tools

An identity receives one of these tools only if its `[scope] tools` list names it exactly. Globs such as `*`, `git_*` or `github_*` do not grant them. The shipped `rust-implementer` identity (`git_*`) and the `evals/cases/auditor_spawn/catalog` copies of `rust-implementer` and `pr-shepherd` therefore get none of the eight; `harness/tests/fixtures/identities/global/pr-shepherd.toml` shows the explicit form:

```toml
tools = ["read_file", "write_file", "search", "list_directory", "cargo_*", "git_*", "github_pr_status", "git_commit", "git_push_branch", "github_pr_open", "github_pr_comments", "github_pr_promote", "github_pr_close", "github_issue_read", "github_issue_comment"]
```

The identity's `max_effect` must be at least `repository`. Unscoped tasks are read-only and never receive these tools.

## Credentials

Every git subprocess runs with a cleared environment plus an allow-list: PATH, HOME, USERPROFILE, HOMEDRIVE, HOMEPATH, APPDATA, LOCALAPPDATA, SYSTEMROOT, SYSTEMDRIVE, TEMP, TMP, TMPDIR, LANG, LC_ALL, XDG_CONFIG_HOME, SSH_AUTH_SOCK and USER. A push can therefore authenticate only through a credential helper reachable from HOME or XDG_CONFIG_HOME, or through SSH_AUTH_SOCK. `GITHUB_TOKEN`, `GIT_ASKPASS`, `GIT_SSH_COMMAND` and `GIT_CONFIG_*` set in the harness environment are not passed to git. The GitHub API tools read `GITHUB_TOKEN` in the harness process itself.

The credentials must not carry merge scope; no tool merges.

## The credential defines the capability (deferred decision)

Apart from the solo-repository gate below, nanna keeps no per-repository, per-branch or per-operation policy for these tools. The identity card limits which tools exist and the effect ceiling, and the credential limits what those tools can actually do on the forge. To limit a deployment, issue a narrowly scoped key: only the repositories involved, no merge scope.

Consequences operators should know:

- Nanna cannot see what a key allows. A push or PR the key forbids fails when the forge refuses it, after the work is done, and the refusal comes from the forge, not from nanna.
- `repository` is one effect class for branch push, PR open, comments and issue writes alike.
- Separating two identities (for example one that drafts and one that publishes) requires giving them different keys.
- Apart from the solo-repository push gate below, nanna does not protect branches itself; use the forge's branch protection.

This is a deliberate deferral. Granular capabilities (operations, repositories, branch patterns, an intersection with what the key permits) are tracked in issue 1112; the opt-in PR capability for MCP-driven identities is tracked in issue 1107.

## Solo repositories

`.nanna/policy.toml` in the base checkout sets `human_gate = "github"` (the default when the file is missing) or `"solo"`. In `github` mode the tools behave as described above. In `solo` mode `github_pr_promote` always refuses, and `git_push_branch` refuses to push a branch that has an open pull request that is not a draft, and refuses when the pull request state cannot be read, so only a human can mark a Nanna pull request ready for review and the agent cannot add commits afterwards. The harness process needs a `GITHUB_TOKEN` with pull request read access for pushes in a solo repository; without one every push refuses. A checkout without the file has no gate and nothing warns about it. A human click between the draft check and the push is not detected, an `origin` that is a fork (the upstream pull request is not seen) is not covered, and only open pull requests count, so an agent can close a readied pull request, push and open a new draft. The lookup follows at most 5 pages of pull requests and refuses beyond that. A raw GitHub token, a pull request created outside the harness, a workflow the repository allow-lists for `ci_trigger` and a merge bot that acts on comments are out of scope. A malformed, oversized (over 65536 bytes), unreadable, non-UTF-8, directory or symlink policy file, an unknown key or an unknown `human_gate` value makes the task refuse to start.

The API tools always talk to `https://api.github.com`. No configuration file, environment variable, identity field or tool argument changes that base URL, so a task cannot redirect the token-bearing client. A private seam lets this module's own tests drive the production registration against a loopback server; `harness/tests/pr_tools_base_url_structural.rs` fails if any production path passes it anything but the GitHub default.

## Limits

The `Nanna-Identity` trailer and the PR body marker are attribution, not authentication. Repository hooks are disabled for the tools' git calls. GitHub-sourced text returned to the model is escaped, capped and fenced as untrusted data.

`github_pr_comments` returns three lists from the same author allow-list: `reviews` (submitted review summaries with their `state`, one of APPROVED, CHANGES_REQUESTED, COMMENTED, DISMISSED, PENDING, or UNKNOWN for anything else), `review_comments` and `issue_comments`. Reviews come first, share the same per-call item limit and character budget as the comments, and at most the first 1,000 reviews of a pull request are fetched. Items beyond a limit are counted in `omitted_comments`.

## Accepted characters

Tool arguments and GitHub-sourced text are checked character by character against one function (`unprintable_mask`) that validation, escaping and stripping all share. A character passes if it is ASCII graphic or a space, any letter or digit in the generated Unicode 15.1 table, a character in the allowed punctuation, currency, arrow, mathematical, technical, symbol, CJK-punctuation (not U+3000), fullwidth (U+FF01-FF60) and emoji ranges, or one of the context-dependent characters below. Unassigned code points inside the hand-written symbol, punctuation and emoji ranges do pass; letters, digits and marks are checked against exact tables.

Context-dependent characters:
- U+FE0F is accepted after an emoji or symbol base, and after a digit, `#` or `*` only when U+20E3 follows; U+20E3 is accepted after U+FE0F or a bare digit, `#` or `*`.
- U+200D and U+200C are accepted only between two non-ASCII printable characters, and the following character must not be a combining mark. This is a documented limit: a joiner between two non-ASCII characters is invisible and is accepted.
- Combining marks (every Mn, Mc and Me code point of Unicode 15.1 except U+034F, the variation selectors, U+17B4, U+17B5, U+180B-U+180E and U+20E3) are accepted only directly after an alphabetic character or another accepted mark, and at most four in a row. Marks after digits, spaces, punctuation or a stripped character are refused. Letters and digits are likewise taken from a generated table (Unicode 15.1 categories Lu, Ll, Lt, Lm, Lo, Nd, Nl and No, 138,557 code points) rather than from the Rust standard library, so a code point newer than 15.1 (for example U+0897, the Unicode 16 scripts, or anything added later) is refused on every toolchain and CI never depends on the toolchain's Unicode version. Both tables are reproduced by `scripts/gen-unicode-tables.py`. The hand-written symbol, punctuation and emoji ranges are ranges, not assigned-character lists, so unassigned code points inside them pass.
- A carriage return is accepted only as part of CRLF in multi-line fields and is dropped from output.

Everything not accepted is refused in arguments. In output it is removed (git and error text, which are stripped in a single pass before secret redaction) or written as `\u{hex}` (GitHub text). Fenced GitHub text is capped by its escaped length; when a cut falls inside a joiner, selector or mark sequence the unfinished tail is dropped or escaped so no raw invisible character is emitted. Known over-rejections are tracked in the follow-up issue linked from the pull request.
