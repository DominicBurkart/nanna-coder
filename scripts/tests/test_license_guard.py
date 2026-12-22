import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))

import license_guard


def run(repo, *args):
    env = {
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.invalid",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.invalid",
        "PATH": os.environ["PATH"],
        "HOME": repo,
    }
    subprocess.run(["git", "-C", repo, *args], check=True, capture_output=True, env=env)


WORKFLOW = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"


def workflow_step():
    lines = WORKFLOW.read_text().splitlines()
    start = lines.index("    - name: Detect license changes since the last release")
    run = next(i for i in range(start, len(lines)) if lines[i] == "      run: |")
    body = []
    for line in lines[run + 1 :]:
        if line and not line.startswith(" " * 8):
            break
        body.append(line[8:])
    return "\n".join(body)


WORKSPACE = '[workspace]\nmembers = ["a"]\n[workspace.package]\nversion = "0.1.0"\nlicense = "MIT OR Apache-2.0"\n'
CRATE = '[package]\nname = "a"\nversion.workspace = true\nlicense.workspace = true\n'


class Repo:
    def __init__(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.path = self.tmp.name
        run(self.path, "init", "-q", "-b", "main")
        self.write("Cargo.toml", WORKSPACE)
        self.write("a/Cargo.toml", CRATE)
        self.write("LICENSE-MIT", "MIT text\n")
        self.commit("base")

    def write(self, rel, text):
        full = pathlib.Path(self.path) / rel
        full.parent.mkdir(parents=True, exist_ok=True)
        full.write_text(text)

    def commit(self, msg):
        run(self.path, "add", "-A")
        run(self.path, "-c", "commit.gpgsign=false", "commit", "-q", "-m", msg)

    def tag(self, name):
        run(self.path, "tag", name)

    def cleanup(self):
        self.tmp.cleanup()


class LicenseGuardTests(unittest.TestCase):
    def setUp(self):
        self.repo = Repo()
        self.addCleanup(self.repo.cleanup)

    def verdict(self, base="HEAD~1"):
        return license_guard.check(self.repo.path, base, "HEAD")

    def test_unchanged_license_passes(self):
        self.repo.write("README.md", "hello\n")
        self.repo.commit("docs")
        ok, _ = self.verdict()
        self.assertTrue(ok)

    def test_workspace_license_change_fails(self):
        self.repo.write("Cargo.toml", WORKSPACE.replace("MIT OR Apache-2.0", "GPL-3.0-only"))
        self.repo.commit("relicense")
        ok, lines = self.verdict()
        self.assertFalse(ok)
        self.assertTrue(any("a/Cargo.toml" in line and "license changed" in line for line in lines))

    def test_crate_override_change_fails(self):
        self.repo.write("a/Cargo.toml", CRATE.replace("license.workspace = true", 'license = "MIT"'))
        self.repo.commit("override")
        ok, _ = self.verdict()
        self.assertFalse(ok)

    def test_license_file_edit_fails(self):
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.commit("edit license")
        ok, lines = self.verdict()
        self.assertFalse(ok)
        self.assertTrue(any("LICENSE-MIT" in line for line in lines))

    def test_files_that_merely_start_with_license_are_not_license_files(self):
        self.repo.write("scripts/license_guard.py", "x = 1\n")
        self.repo.write("docs/licenses-overview.md", "notes\n")
        self.repo.commit("unrelated files")
        ok, _ = self.verdict()
        self.assertTrue(ok)

    def test_license_variants_are_license_files(self):
        for name in ("LICENSE", "LICENSE.md", "COPYING", "LICENSE-THIRD-PARTY"):
            snap = license_guard.LICENSE_FILE_RE.match(name)
            self.assertIsNotNone(snap, name)

    def test_license_file_added_and_removed_fail(self):
        self.repo.write("LICENSE-APACHE", "apache\n")
        self.repo.commit("add")
        self.assertFalse(self.verdict()[0])
        run(self.repo.path, "rm", "-q", "LICENSE-MIT")
        self.repo.commit("remove")
        self.assertFalse(self.verdict("HEAD~2")[0])

    def test_new_crate_with_license_fails_without_justification(self):
        self.repo.write("b/Cargo.toml", '[package]\nname = "b"\nversion = "0.1.0"\nlicense = "MIT"\n')
        self.repo.commit("new crate")
        self.assertFalse(self.verdict()[0])

    def test_justification_file_allows_change(self):
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.write("releases/0.2.0/license-change.md", "Updated copyright year.\n")
        self.repo.commit("edit license with justification")
        ok, lines = self.verdict()
        self.assertTrue(ok)
        self.assertTrue(any("justified" in line for line in lines))

    def test_justification_from_an_earlier_change_does_not_cover_a_later_one(self):
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.write("releases/0.2.0/license-change.md", "Updated copyright year.\n")
        self.repo.commit("first change with justification")
        self.repo.write("LICENSE-MIT", "different again\n")
        self.repo.commit("second change without justification")
        self.assertFalse(self.verdict()[0])
        self.assertTrue(self.verdict("HEAD~2")[0])

    def test_new_crate_with_existing_workspace_license_passes(self):
        self.repo.write("b/Cargo.toml", CRATE.replace('name = "a"', 'name = "b"'))
        self.repo.commit("new crate inheriting the workspace license")
        self.assertTrue(self.verdict()[0])

    def test_tagged_head_is_compared_with_the_previous_release(self):
        self.repo.tag("v0.1.0")
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.commit("edit")
        self.repo.tag("v0.2.0")
        self.assertEqual(license_guard.default_base(self.repo.path, "HEAD"), "v0.1.0")

    def test_empty_justification_is_rejected(self):
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.write("releases/0.2.0/license-change.md", "  \n")
        self.repo.commit("empty justification")
        self.assertFalse(self.verdict()[0])

    def test_default_base_prefers_latest_release_tag(self):
        self.repo.tag("v0.1.0")
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.commit("edit")
        self.repo.write("README.md", "x\n")
        self.repo.commit("docs")
        self.assertEqual(license_guard.default_base(self.repo.path, "HEAD"), "v0.1.0")
        self.assertEqual(license_guard.main(["--repo", self.repo.path]), 1)

    def test_default_base_falls_back_to_main_merge_base(self):
        run(self.repo.path, "checkout", "-q", "-b", "feature")
        self.repo.write("README.md", "x\n")
        self.repo.commit("docs")
        base = license_guard.default_base(self.repo.path, "HEAD")
        self.assertEqual(base, subprocess.run(
            ["git", "-C", self.repo.path, "rev-parse", "main"],
            capture_output=True, text=True, check=True).stdout.strip())
        self.assertEqual(license_guard.main(["--repo", self.repo.path]), 0)

    def test_no_baseline_raises(self):
        run(self.repo.path, "branch", "-m", "trunk")
        with self.assertRaises(RuntimeError):
            license_guard.default_base(self.repo.path, "HEAD")

    def move_crate(self):
        self.repo.write("a/LICENSE-MIT", "crate text\n")
        self.repo.write("a/src/lib.rs", "pub fn a() {}\n")
        self.repo.commit("crate with its own license file")
        run(self.repo.path, "mv", "a", "moved")

    def test_corpus_notices_are_not_nanna_license_files(self):
        notice = "evals/conflict-licenses/owner__repo/LICENSE"
        self.repo.write(notice, "their text\n")
        self.repo.commit("add notice")
        self.assertTrue(self.verdict()[0])
        self.repo.write(notice, "their new text\n")
        self.repo.commit("update notice")
        self.assertTrue(self.verdict()[0])
        run(self.repo.path, "rm", "-q", notice)
        self.repo.commit("drop notice")
        self.assertTrue(self.verdict()[0])

    def test_license_files_elsewhere_are_still_checked(self):
        for name in (
            "evals/LICENSE",
            "evals/conflict-licenses-x/LICENSE",
            "a/evals/conflict-licenses/LICENSE",
        ):
            with self.subTest(name=name):
                self.repo.write(name, "text\n")
                self.repo.commit("add")
                self.assertFalse(self.verdict()[0])

    def test_moving_own_license_into_the_corpus_fails(self):
        pathlib.Path(self.repo.path, "evals/conflict-licenses/x").mkdir(parents=True)
        run(self.repo.path, "mv", "LICENSE-MIT", "evals/conflict-licenses/x/LICENSE-MIT")
        self.repo.commit("hide license")
        self.assertFalse(self.verdict()[0])

    def test_license_file_referenced_by_a_crate_is_checked_inside_the_corpus(self):
        notice = "evals/conflict-licenses/x/LICENSE"
        self.repo.write(notice, "ours\n")
        self.repo.write(
            "a/Cargo.toml",
            CRATE.replace("license.workspace = true", f'license-file = "../{notice}"'),
        )
        self.repo.commit("reference")
        self.repo.write(notice, "changed\n")
        self.repo.commit("edit")
        self.assertFalse(self.verdict()[0])

    def add_crate_with_licenses(self, mit):
        self.repo.write("LICENSE-APACHE", "apache\n")
        self.repo.commit("second root license")
        self.repo.write("b/Cargo.toml", CRATE.replace('name = "a"', 'name = "b"'))
        self.repo.write("b/LICENSE-MIT", mit)
        self.repo.write("b/LICENSE-APACHE", "apache\n")
        self.repo.commit("new crate with license files")

    def test_new_crate_with_copies_of_the_root_licenses_passes(self):
        self.add_crate_with_licenses("MIT text\n")
        ok, lines = self.verdict()
        self.assertTrue(ok, lines)

    def test_new_crate_with_a_different_license_text_fails(self):
        self.add_crate_with_licenses("other text\n")
        ok, lines = self.verdict()
        self.assertFalse(ok)
        self.assertIn("b/LICENSE-MIT: license file added", lines)

    def test_root_license_copy_without_a_new_crate_fails(self):
        for name in ("a/LICENSE-MIT", "docs/LICENSE-MIT"):
            with self.subTest(name=name):
                self.repo.write(name, "MIT text\n")
                self.repo.commit("copy")
                self.assertFalse(self.verdict()[0])

    def test_new_crate_license_must_match_the_root_file_of_the_same_name(self):
        self.repo.write("b/Cargo.toml", CRATE.replace('name = "a"', 'name = "b"'))
        self.repo.write("b/LICENSE-APACHE", "MIT text\n")
        self.repo.commit("mislabelled copy")
        self.assertFalse(self.verdict()[0])

    def test_crate_directory_move_passes(self):
        self.move_crate()
        self.repo.commit("move")
        ok, lines = self.verdict()
        self.assertTrue(ok, lines)

    def test_crate_move_with_license_change_fails(self):
        self.move_crate()
        self.repo.write("moved/Cargo.toml", CRATE.replace("license.workspace = true", 'license = "MIT"'))
        self.repo.commit("move and relicense")
        self.assertFalse(self.verdict()[0])

    def test_crate_move_with_edited_license_text_fails(self):
        self.move_crate()
        self.repo.write("moved/LICENSE-MIT", "different\n")
        self.repo.commit("move and edit")
        self.assertFalse(self.verdict()[0])

    def test_crate_move_that_drops_the_license_file_fails(self):
        self.move_crate()
        run(self.repo.path, "rm", "-qf", "moved/LICENSE-MIT")
        self.repo.commit("move and drop")
        self.assertFalse(self.verdict()[0])

    def test_crate_replaced_by_a_differently_named_crate_fails(self):
        self.move_crate()
        self.repo.write("moved/Cargo.toml", CRATE.replace('name = "a"', 'name = "z"'))
        self.repo.commit("rename package")
        self.assertFalse(self.verdict()[0])

    def test_crate_move_that_changes_the_referenced_license_text_fails(self):
        manifest = CRATE.replace("license.workspace = true", 'license-file = "TERMS"')
        self.repo.write("a/Cargo.toml", manifest)
        self.repo.write("a/TERMS", "terms\n")
        self.repo.commit("custom terms")
        run(self.repo.path, "mv", "a", "moved")
        self.repo.commit("plain move")
        self.assertTrue(self.verdict()[0])
        run(self.repo.path, "mv", "moved", "again")
        self.repo.write("again/TERMS", "other terms\n")
        self.repo.commit("move and edit terms")
        self.assertFalse(self.verdict()[0])

    def test_explicit_empty_base_is_an_error(self):
        with self.assertRaises(SystemExit) as raised:
            license_guard.main(["--repo", self.repo.path, "--base", ""])
        self.assertEqual(raised.exception.code, 2)


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.repo = Repo()
        self.addCleanup(self.repo.cleanup)
        script = pathlib.Path(license_guard.__file__).read_text()
        self.repo.write("scripts/license_guard.py", script)
        self.repo.commit("guard")
        self.repo.tag("v0.1.0")
        self.repo.write("LICENSE-MIT", "different\n")
        self.repo.write("releases/0.2.0/license-change.md", "Updated copyright year.\n")
        self.repo.commit("justified change")

    def step(self, event, pr_base="", push_before=""):
        env = {
            "PATH": os.environ["PATH"],
            "HOME": self.repo.path,
            "EVENT_NAME": event,
            "PR_BASE_SHA": pr_base,
            "PUSH_BEFORE": push_before,
        }
        return subprocess.run(
            ["bash", "-c", workflow_step()], cwd=self.repo.path, env=env, capture_output=True
        ).returncode

    def head(self):
        return subprocess.run(
            ["git", "-C", self.repo.path, "rev-parse", "HEAD"],
            capture_output=True, text=True, check=True).stdout.strip()

    def test_earlier_justification_does_not_excuse_a_later_pull_request(self):
        base = self.head()
        self.repo.write("LICENSE-MIT", "different again\n")
        self.repo.commit("unjustified change")
        self.assertEqual(self.step("pull_request", pr_base=base), 1)
        self.assertEqual(self.step("push", push_before=base), 1)

    def test_pull_request_without_a_base_fails(self):
        self.assertNotEqual(self.step("pull_request"), 0)

    def test_workflow_passes_the_pull_request_base_through_the_environment(self):
        text = WORKFLOW.read_text()
        self.assertIn("PR_BASE_SHA: ${{ github.event.pull_request.base.sha }}", text)
        self.assertNotIn("${{", workflow_step())


if __name__ == "__main__":
    unittest.main()
