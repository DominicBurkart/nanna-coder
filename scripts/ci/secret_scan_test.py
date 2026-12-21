import os
import pathlib
import random
import string
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
ZERO = "0" * 40


def scan_script():
    lines = (ROOT / ".github/workflows/ci.yml").read_text().splitlines()
    start = lines.index("    - name: Scan commits introduced by this change")
    run = next(i for i in range(start, len(lines)) if lines[i].startswith("      run:"))
    value = lines[run].split("run:", 1)[1].strip()
    if value != "|":
        return value
    body = []
    for line in lines[run + 1 :]:
        if line and not line.startswith(" " * 8):
            break
        body.append(line[8:])
    return "\n".join(body)


def fake_token():
    alphabet = string.ascii_letters + string.digits
    return "gh" + "p_" + "".join(random.SystemRandom().choice(alphabet) for _ in range(36))


class SecretScanTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = pathlib.Path(tmp.name)
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": tmp.name,
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
        }
        self.git("init", "-q", "-b", "main")
        self.base = self.commit("a.txt", "a\n")

    def git(self, *args, check=True):
        return subprocess.run(
            ["git", "-c", "commit.gpgsign=false", *args],
            cwd=self.repo,
            env=self.env,
            check=check,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def write(self, rel, text):
        full = self.repo / rel
        full.parent.mkdir(parents=True, exist_ok=True)
        full.write_text(text)

    def commit(self, rel, text):
        self.write(rel, text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", rel)
        return self.git("rev-parse", "HEAD")

    def branches(self, *names):
        for name in names:
            self.git("checkout", "-q", "-b", name, self.base)
            self.commit(f"{name}.txt", f"{name}\n")
        self.git("checkout", "-q", "main")

    def merge(self, extra=None, conflict=False):
        if conflict:
            self.git("checkout", "-q", "-b", "side", self.base)
            self.commit("a.txt", "side\n")
            self.git("checkout", "-q", "main")
            self.commit("a.txt", "main\n")
            self.git("merge", "-q", "--no-commit", "side", check=False)
            self.write("a.txt", f"resolved\n{extra or ''}")
        else:
            self.branches("side")
            self.commit("main.txt", "main\n")
            self.git("merge", "-q", "--no-commit", "--no-ff", "side")
            if extra:
                self.write("merged.txt", extra)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "merge")
        return self.git("rev-parse", "HEAD")

    def scan(self, event, before, after):
        env = dict(self.env)
        env.update(
            RUNNER_TEMP=str(pathlib.Path(os.environ["GITLEAKS_BIN"]).resolve().parent),
            EVENT_NAME=event,
            PR_BASE_SHA=before,
            PR_HEAD_SHA=after,
            PUSH_BEFORE=before,
            PUSH_AFTER=after,
        )
        return subprocess.run(
            ["bash", "-c", scan_script()], cwd=self.repo, env=env, capture_output=True, text=True
        )

    def assert_leak(self, result):
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("leaks found", result.stderr)

    def test_secret_added_in_a_merge_commit_is_found(self):
        head = self.merge(extra=f"token = {fake_token()}\n")
        for event in ("pull_request", "push"):
            with self.subTest(event=event):
                self.assert_leak(self.scan(event, self.base, head))

    def test_secret_added_in_a_conflict_resolution_is_found(self):
        head = self.merge(extra=f"token = {fake_token()}\n", conflict=True)
        for event in ("pull_request", "push"):
            with self.subTest(event=event):
                self.assert_leak(self.scan(event, self.base, head))

    def test_secret_in_a_merge_tip_of_a_new_branch_is_found(self):
        head = self.merge(extra=f"token = {fake_token()}\n")
        self.assert_leak(self.scan("push", ZERO, head))

    def test_secret_in_an_ordinary_commit_is_found(self):
        head = self.commit("s.txt", f"token = {fake_token()}\n")
        for event, before in (("pull_request", self.base), ("push", self.base), ("push", ZERO)):
            with self.subTest(event=event, before=before):
                self.assert_leak(self.scan(event, before, head))

    def test_gitattributes_cannot_hide_a_secret_from_the_scan(self):
        self.commit(".gitattributes", "*.env -diff\n")
        head = self.commit("s.env", f"token = {fake_token()}\n")
        for event, before in (("pull_request", self.base), ("push", self.base), ("push", ZERO)):
            with self.subTest(event=event, before=before):
                self.assert_leak(self.scan(event, before, head))

    def test_clean_merges_pass(self):
        head = self.merge(conflict=True)
        for event, before in (("pull_request", self.base), ("push", self.base), ("push", ZERO)):
            with self.subTest(event=event, before=before):
                result = self.scan(event, before, head)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_invalid_range_fails(self):
        head = self.commit("b.txt", "b\n")
        unknown = "1" * 40
        for event in ("pull_request", "push"):
            for before, after in ((unknown, head), (self.base, unknown), ("", head), (self.base, "")):
                with self.subTest(event=event, before=before, after=after):
                    self.assertNotEqual(self.scan(event, before, after).returncode, 0)

    def test_octopus_merge_fails_because_it_cannot_be_scanned(self):
        self.branches("one", "two")
        self.git("merge", "-q", "--no-commit", "one", "two")
        self.write("merged.txt", f"token = {fake_token()}\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "octopus")
        head = self.git("rev-parse", "HEAD")
        self.assertNotEqual(self.scan("pull_request", self.base, head).returncode, 0)


if __name__ == "__main__":
    unittest.main()
