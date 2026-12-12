import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HOOKS = Path(__file__).resolve().parent
ROOT = HOOKS.parents[1]
sys.path.insert(0, str(HOOKS))

import architecture_review as review

STUB_CLAUDE = """#!/usr/bin/env python3
import json, os, sys, time
root = os.environ["STUB_DIR"]
open(os.path.join(root, "argv.json"), "w").write(json.dumps(sys.argv[1:]))
open(os.path.join(root, "stdin.txt"), "w").write(sys.stdin.read())
open(os.path.join(root, "calls"), "a").write("x")
mode = open(os.path.join(root, "mode")).read()
if mode == "crash":
    sys.exit(3)
if mode == "hang":
    time.sleep(30)
if mode == "garbage":
    print("not json")
    sys.exit(0)
finding = {"category": "violation", "severity": "blocking", "title": "second entry point",
           "evidence": "src/core/door.py:1", "fix": "go through the front door"}
out = {"verdict": "pass", "summary": "ok", "findings": []}
if mode == "block":
    out.update(verdict="block", findings=[finding])
if mode == "pass-but-blocking-finding":
    out.update(findings=[finding])
if mode == "advisory":
    out.update(findings=[dict(finding, severity="advisory")])
print(json.dumps({"is_error": mode == "is-error", "structured_output": out}))
"""

STUB_GH = """#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:3] == ["pr", "view"] and os.environ.get("STUB_PR_BASE"):
    print(json.dumps({"title": "PR-TITLE", "body": "PR-BODY", "baseRefName": os.environ["STUB_PR_BASE"]}))
    sys.exit(0)
if sys.argv[1:3] == ["issue", "view"]:
    print(json.dumps({"number": int(sys.argv[3]), "title": "ISSUE-TITLE", "body": "ISSUE-BODY"}))
    sys.exit(0)
sys.exit(1)
"""

ARCHITECTURE = """# Overview

# Key Invariants

- **One entry point.** Everything enters through `src/core/` and `src/door.py`.

# Other

unrelated prose citing `src/other.py`
"""


def git(cwd, *args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
    return subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
        cwd=cwd, env=env, check=True, capture_output=True, text=True,
    ).stdout.strip()


class Repo(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.stub = root / "stub"
        self.stub.mkdir()
        for name, body in [("claude", STUB_CLAUDE), ("gh", STUB_GH)]:
            path = self.stub / name
            path.write_text(body)
            path.chmod(0o755)
        self.repo = root / "repo"
        git(root, "init", "-q", "-b", "main", str(self.repo))
        git(self.repo, "remote", "add", "origin", str(root / "nowhere.git"))
        self.commit("ARCHITECTURE.md", ARCHITECTURE, "docs: base architecture")
        self.commit("AGENTS.md", "AGENT-RULES\n", "docs: base rules")
        git(self.repo, "update-ref", "refs/remotes/origin/main", "main")
        git(self.repo, "checkout", "-qb", "feat")
        self.commit("src/core/door.py", "def door():\n    pass\n", "feat: add door, refs #7")
        self.transcript = root / "session.jsonl"
        self.transcript.write_text("".join(json.dumps(r) + "\n" for r in [
            {"type": "user", "origin": {"kind": "human"}, "message": {"content": "USER-PROMPT"}},
            {"type": "user", "isMeta": True, "message": {"content": "META-NOISE"}},
            {"type": "user", "message": {"content": [{"type": "tool_result", "content": "TOOL-NOISE"}]}},
        ]))
        self.mode("pass")

    def commit(self, name, text, message):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        git(self.repo, "add", name)
        git(self.repo, "commit", "-qm", message)

    def mode(self, mode):
        (self.stub / "mode").write_text(mode)

    def calls(self):
        path = self.stub / "calls"
        return len(path.read_text()) if path.exists() else 0

    def run_hook(self, command="git push -u origin feat", cwd=None, **env):
        payload = {"tool_input": {"command": command}, "cwd": str(cwd or self.repo),
                   "transcript_path": str(self.transcript)}
        full = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "ARCH_REVIEW", "CLAUDE_PROJECT"))}
        full.update(PATH=f"{self.stub}:{os.environ['PATH']}", STUB_DIR=str(self.stub),
                    CLAUDE_PROJECT_DIR=str(self.repo), GIT_CONFIG_GLOBAL="/dev/null",
                    GIT_CONFIG_SYSTEM="/dev/null", **env)
        proc = subprocess.run([sys.executable, "-B", str(HOOKS / "architecture_review.py")],
                              input=json.dumps(payload), env=full, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        return json.loads(proc.stdout) if proc.stdout.strip() else {}

    def decision(self, out):
        return out.get("hookSpecificOutput", {}).get("permissionDecision")

    def section(self, name):
        prompt = (self.stub / "stdin.txt").read_text()
        return prompt.split(f"<{name}>\n")[1].split(f"\n</{name}>")[0]


class Gate(Repo):
    def test_non_push_is_free(self):
        self.assertEqual(self.run_hook("cargo test"), {})
        self.assertEqual(self.calls(), 0)

    def test_recursion_guard(self):
        self.assertEqual(self.run_hook(ARCH_REVIEW_ACTIVE="1"), {})
        self.assertEqual(self.calls(), 0)

    def test_other_repositories_are_not_judged(self):
        other = Path(self.tmp.name) / "other"
        git(self.tmp.name, "init", "-q", "-b", "main", str(other))
        self.assertEqual(self.run_hook("git push", cwd=other), {})
        self.assertEqual(self.run_hook(f"git -C {other} push"), {})
        self.assertEqual(self.calls(), 0)

    def test_worktrees_of_this_repository_are_judged(self):
        tree = Path(self.tmp.name) / "tree"
        git(self.repo, "worktree", "add", "-q", "-b", "side", str(tree), "feat")
        self.run_hook("git push origin side", cwd=tree)
        self.assertEqual(self.calls(), 1)

    def test_block_denies_and_explains(self):
        self.mode("block")
        out = self.run_hook()
        self.assertEqual(self.decision(out), "deny")
        reason = out["hookSpecificOutput"]["permissionDecisionReason"]
        self.assertIn("go through the front door", reason)
        self.assertIn("ARCHITECTURE.md", reason)

    def test_blocking_finding_overrides_pass(self):
        self.mode("pass-but-blocking-finding")
        self.assertEqual(self.decision(self.run_hook()), "deny")

    def test_advisory_surfaces_without_approving_or_blocking(self):
        self.mode("advisory")
        out = self.run_hook()
        self.assertIsNone(self.decision(out))
        self.assertIn("second entry point", out["systemMessage"])

    def test_fails_closed(self):
        for mode in ["crash", "garbage", "is-error", "hang"]:
            with self.subTest(mode=mode):
                self.mode(mode)
                out = self.run_hook(ARCH_REVIEW_TIMEOUT="2")
                self.assertEqual(self.decision(out), "deny")
                self.assertIn("unavailable", out["hookSpecificOutput"]["permissionDecisionReason"])

    def test_reviewer_is_latest_opus_and_read_only(self):
        self.run_hook()
        argv = json.loads((self.stub / "argv.json").read_text())
        self.assertEqual(argv[argv.index("--model") + 1], "opus")
        self.assertEqual(argv[argv.index("--tools") + 1], "Read,Grep,Glob")
        self.assertIn('{"disableAllHooks": true}', argv)

    def test_passes_are_cached_outside_the_worktree_and_blocks_are_not(self):
        self.mode("block")
        self.run_hook()
        self.mode("pass")
        self.run_hook()
        self.run_hook()
        self.assertEqual(self.calls(), 2)
        self.assertEqual(git(self.repo, "status", "--porcelain"), "")

    def test_commit_and_push_in_one_command_is_denied(self):
        self.assertEqual(self.decision(self.run_hook("git commit -am x && git push")), "deny")
        self.assertEqual(self.calls(), 0)

    def test_published_commits_are_skipped(self):
        git(self.repo, "update-ref", "refs/remotes/origin/feat", "feat")
        self.assertEqual(self.run_hook(), {})
        self.assertEqual(self.calls(), 0)

    def test_pr_create_body_file_counts_as_declared_intent(self):
        body = self.repo / "body.md"
        body.write_text("DECLARED-CHANGE")
        self.run_hook("gh pr create --draft --body-file body.md")
        self.assertIn("DECLARED-CHANGE", self.section("declared_intent"))


class Commands(Repo):
    def assert_reviewer_blocked(self, out):
        self.assertEqual(self.decision(out), "deny")
        self.assertIn("go through the front door", out["hookSpecificOutput"]["permissionDecisionReason"])

    def test_every_branch_push_is_refused(self):
        for flag in ["--all", "--branches", "--mirror"]:
            with self.subTest(flag=flag):
                self.assertEqual(self.decision(self.run_hook(f"git push {flag} origin")), "deny")
        self.assertEqual(self.calls(), 0)

    def test_pushes_that_publish_nothing_are_skipped(self):
        for command in ["git push --dry-run", "git push origin --delete old", "git push origin :old",
                        "cat <<EOF\ngit push\nEOF", "git commit -m 'git push later'"]:
            with self.subTest(command=command):
                self.assertEqual(self.run_hook(command), {})
        self.assertEqual(self.calls(), 0)

    def test_indirect_push_forms_are_reviewed(self):
        parent = self.repo.parent
        self.mode("block")
        for command, cwd in [("bash -c 'git push origin feat'", self.repo), ("cd repo && git push origin feat", parent),
                             ("pushd repo; git push origin feat", parent),
                             ("d=repo; git -C $d push origin feat", parent)]:
            with self.subTest(command=command):
                self.assert_reviewer_blocked(self.run_hook(command, cwd=cwd))

    def test_wrappers_and_refspec_forms_are_reviewed(self):
        self.mode("block")
        for command in ["timeout 60 git push origin feat", "FOO=1 env git push origin feat",
                        "nohup git push origin feat", "git push origin feat:other", "git push origin +feat"]:
            with self.subTest(command=command):
                self.assert_reviewer_blocked(self.run_hook(command))

    def test_pr_create_base_flag_narrows_the_diff(self):
        git(self.repo, "update-ref", "refs/remotes/origin/lower", "feat")
        git(self.repo, "checkout", "-qb", "upper")
        self.commit("src/upper.py", "u = 1\n", "feat: upper")
        self.run_hook("gh pr create --draft --base lower")
        self.assertIn("src/upper.py", self.section("diff"))
        self.assertNotIn("def door()", self.section("diff"))

    def test_unresolvable_directory_is_refused(self):
        out = self.run_hook('cd "$ARCH_UNSET" && git push')
        self.assertEqual(self.decision(out), "deny")
        self.assertIn("literal path", out["hookSpecificOutput"]["permissionDecisionReason"])

    def test_oversized_diff_is_truncated_and_offered_as_a_file(self):
        self.commit("big.txt", "x\n" * review.MAX_DIFF, "big")
        self.run_hook()
        diff = self.section("diff")
        self.assertIn("[truncated: Read the full diff at ", diff)
        self.assertLess(len(diff), review.MAX_DIFF + 300)
        scratch = json.loads((self.stub / "argv.json").read_text())
        self.assertIn(scratch[scratch.index("--add-dir") + 1], diff)


class Transcripts(Repo):
    def test_a_session_without_a_saved_transcript_is_still_reviewed(self):
        self.transcript.unlink()
        out = self.run_hook()
        self.assertIsNone(self.decision(out))
        self.assertEqual(self.calls(), 1)
        self.assertEqual(self.section("user_prompts"), "(none recorded)")


class Evidence(Repo):
    def test_reviewer_receives_rules_intent_and_diff(self):
        self.run_hook(STUB_PR_BASE="main")
        self.assertIn("One entry point", self.section("rules_at_base"))
        self.assertIn("AGENT-RULES", self.section("rules_at_base"))
        intent = self.section("declared_intent")
        for needle in ["feat: add door", "PR-BODY", "ISSUE-BODY"]:
            self.assertIn(needle, intent)
        self.assertEqual(self.section("user_prompts"), "USER-PROMPT")
        self.assertIn("def door()", self.section("diff"))

    def test_rewriting_the_invariant_does_not_rewrite_the_rules(self):
        self.commit("ARCHITECTURE.md", ARCHITECTURE.replace("One entry point", "Any entry point"), "docs: tweak")
        self.run_hook()
        self.assertIn("One entry point", self.section("rules_at_base"))
        self.assertNotIn("Any entry point", self.section("rules_at_base"))
        self.assertIn("Any entry point", self.section("invariant_edits"))

    def test_invariant_owned_code_without_docs_is_flagged(self):
        self.run_hook()
        self.assertEqual(self.section("invariant_owned_files_changed"), "src/core/door.py")
        self.assertEqual(self.section("architecture_docs_changed"), "(none)")
        self.assertEqual(self.section("invariant_edits"), "(none)")

    def test_prose_outside_key_invariants_does_not_claim_ownership(self):
        self.commit("src/other.py", "x = 1\n", "other")
        self.run_hook()
        self.assertNotIn("src/other.py", self.section("invariant_owned_files_changed"))

    def test_structural_pins_and_workspace_shape_are_listed(self):
        self.commit("harness/tests/x_structural.rs", "const ALLOWED: &[&str] = &[];\n", "test: pin")
        self.commit("harness/Cargo.toml", "[dependencies]\nnewdep = '1'\n", "build: dep")
        self.run_hook()
        self.assertIn("x_structural.rs", self.section("structural_pins_changed"))
        shape = self.section("shape_changes")
        self.assertIn("harness/Cargo.toml", shape)
        self.assertIn("src/core/door.py", shape)

    def test_stacked_pr_narrows_the_diff_but_keeps_default_branch_rules(self):
        self.commit("ARCHITECTURE.md", ARCHITECTURE.replace("One entry point", "Two entry points"), "docs: lower")
        git(self.repo, "update-ref", "refs/remotes/origin/lower", "feat")
        git(self.repo, "checkout", "-qb", "upper")
        self.commit("src/upper.py", "u = 1\n", "feat: upper")
        self.run_hook("git push origin upper", STUB_PR_BASE="lower")
        self.assertNotIn("def door()", self.section("diff"))
        self.assertIn("One entry point", self.section("rules_at_base"))
        self.assertIn("Two entry points", self.section("rules_changed_by_parent_branch"))


class Checkout(unittest.TestCase):
    def test_settings_register_a_blocking_hook(self):
        settings = json.loads((ROOT / ".claude/settings.json").read_text())
        hooks = [h for entry in settings["hooks"]["PreToolUse"] for h in entry["hooks"]
                 if "architecture_review.py" in h["command"]]
        self.assertEqual(len(hooks), 1)
        self.assertEqual(hooks[0]["onFailure"], "block")
        self.assertGreater(hooks[0]["timeout"], float(review.DEFAULT_TIMEOUT))
        self.assertIn("SessionStart", settings["hooks"])

    def test_every_path_cited_by_a_key_invariant_exists(self):
        cited = review.invariant_paths((ROOT / "ARCHITECTURE.md").read_text())
        self.assertTrue(cited)
        for path in cited:
            if not path.startswith("."):
                with self.subTest(path=path):
                    self.assertTrue((ROOT / path).exists())

    def test_protected_path_invariant_matches_the_code(self):
        code = (ROOT / "harness/src/protected.rs").read_text()
        patterns = re.findall(r'"([^"]+)"', re.search(r"PROTECTED_PATTERNS[^=]*=\s*&\[(.*?)\];", code)[1])
        bullet = next(line for line in review.invariants((ROOT / "ARCHITECTURE.md").read_text()).split("\n")
                      if "Protected paths" in line)
        for pattern in patterns:
            if not pattern.startswith("**/"):
                self.assertIn(f"`{pattern}`", bullet)
        for stale in ["CI workflows,", "`CODEOWNERS`", "coverage config"]:
            self.assertNotIn(stale, bullet)

    def test_agents_file_documents_the_gate(self):
        self.assertIn("architecture_review.py", (ROOT / "AGENTS.md").read_text())


if __name__ == "__main__":
    unittest.main()
