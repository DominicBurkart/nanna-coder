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


if __name__ == "__main__":
    unittest.main()
