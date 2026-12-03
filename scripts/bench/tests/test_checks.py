import subprocess
import tempfile
import unittest
from pathlib import Path

from support import scrubbed
from benchlib import checks


def git(cwd, *args):
    return subprocess.run(
        ["git", "-C", str(cwd), "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", *args],
        capture_output=True, text=True, env=scrubbed(), check=True,
    ).stdout.strip()


class Repo(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.origin = root / "origin.git"
        self.work = root / "work"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.origin)], env=scrubbed(), check=True)
        subprocess.run(["git", "clone", "-q", str(self.origin), str(self.work)], env=scrubbed(), check=True, capture_output=True)
        (self.work / "scripts" / "bench").mkdir(parents=True)
        (self.work / "scripts" / "bench" / "lite.sh").write_text("#!/bin/sh\n")
        git(self.work, "checkout", "-q", "-B", "main")
        git(self.work, "add", ".")
        git(self.work, "commit", "-q", "-m", "one")
        self.first = git(self.work, "rev-parse", "HEAD")
        git(self.work, "push", "-q", "origin", "main")
        git(self.work, "fetch", "-q", "origin")

    def advance(self, name="two"):
        (self.work / "f.txt").write_text(name)
        git(self.work, "add", ".")
        git(self.work, "commit", "-q", "-m", name)
        return git(self.work, "rev-parse", "HEAD")


class Commit(Repo):
    def test_the_head_of_main_is_accepted(self):
        found = checks.check_commit(self.work, self.first)
        self.assertEqual(found["commit"], self.first)
        self.assertEqual(found["origin_main"], self.first)

    def test_tags_branches_and_short_shas_are_refused(self):
        git(self.work, "tag", "v1")
        for bad in ("v1", "main", "HEAD", self.first[:12], self.first.upper(), "", self.first + "0"):
            with self.subTest(bad=bad), self.assertRaisesRegex(checks.CheckError, "40-digit"):
                checks.check_commit(self.work, bad, fetch=False)

    def test_a_checkout_at_another_commit_is_refused(self):
        second = self.advance()
        git(self.work, "push", "-q", "origin", "main")
        git(self.work, "checkout", "-q", "--detach", self.first)
        with self.assertRaisesRegex(checks.CheckError, "not at"):
            checks.check_commit(self.work, second)

    def test_a_dirty_tree_is_refused(self):
        (self.work / "scripts" / "bench" / "lite.sh").write_text("changed\n")
        with self.assertRaisesRegex(checks.CheckError, "not clean"):
            checks.check_commit(self.work, self.first)

    def test_an_untracked_file_is_refused(self):
        (self.work / "stray.txt").write_text("x")
        with self.assertRaisesRegex(checks.CheckError, "not clean"):
            checks.check_commit(self.work, self.first)

    def test_a_commit_that_is_not_on_main_is_refused(self):
        git(self.work, "checkout", "-q", "-b", "side")
        side = self.advance("side")
        with self.assertRaisesRegex(checks.CheckError, "not an ancestor"):
            checks.check_commit(self.work, side)

    def test_an_unpushed_commit_on_local_main_is_refused(self):
        local = self.advance()
        with self.assertRaisesRegex(checks.CheckError, "not an ancestor"):
            checks.check_commit(self.work, local)

    def test_an_ancestor_of_main_is_accepted_when_main_moved_on(self):
        self.advance()
        git(self.work, "push", "-q", "origin", "main")
        git(self.work, "checkout", "-q", "--detach", self.first)
        found = checks.check_commit(self.work, self.first)
        self.assertNotEqual(found["origin_main"], self.first)

    def test_the_fetch_makes_a_stale_remote_ref_current(self):
        other = Path(self.work.parent / "other")
        subprocess.run(["git", "clone", "-q", str(self.origin), str(other)], env=scrubbed(), check=True, capture_output=True)
        (other / "g.txt").write_text("g")
        git(other, "add", ".")
        git(other, "commit", "-q", "-m", "g")
        git(other, "push", "-q", "origin", "main")
        found = checks.check_commit(self.work, self.first)
        self.assertEqual(found["origin_main"], git(other, "rev-parse", "HEAD"))


BTRFS = """Overall:
    Device size:		 929.91GiB
    Device unallocated:		   {unallocated}
Metadata,DUP: Size:20.51GiB, Used:{used}GiB ({percent}%)
"""


class Disk(unittest.TestCase):
    def check(self, unallocated="1.00MiB", percent="43.83", free=200 * 10**9):
        text = BTRFS.format(unallocated=unallocated, used="8.99", percent=percent)
        return checks.check_disk(tempfile.gettempdir(), btrfs_text=text, free_bytes=free)

    def test_the_parser_reads_unallocated_and_metadata(self):
        found = checks.parse_btrfs(BTRFS.format(unallocated="1.00MiB", used="8", percent="43.83"))
        self.assertEqual(found["metadata_percent"], 43.83)
        self.assertEqual(found["unallocated"], 2**20)

    def test_healthy_metadata_passes_even_with_nothing_unallocated(self):
        self.assertEqual(self.check(), 200 * 10**9)

    def test_full_metadata_with_little_unallocated_stops(self):
        with self.assertRaisesRegex(checks.CheckError, "metadata"):
            self.check(percent="93.0")

    def test_full_metadata_with_room_to_grow_passes(self):
        self.check(unallocated="10.00GiB", percent="95.0")

    def test_too_little_free_space_stops(self):
        with self.assertRaisesRegex(checks.CheckError, "free"):
            self.check(free=50 * 10**9)


if __name__ == "__main__":
    unittest.main()
