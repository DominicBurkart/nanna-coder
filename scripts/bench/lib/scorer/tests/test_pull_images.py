import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
PLAIN = "swebench/sweb.eval.x86_64.a_1776_a-1:latest"
MPL = "swebench/sweb.eval.x86_64.matplotlib_1776_matplotlib-5:latest"


class PullImages(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        scorer = self.root / "scorer"
        scorer.mkdir()
        for name in ("env.sh", "pull_images.sh", "lockref.py"):
            shutil.copy(SCRIPTS / name, scorer / name)
        self.stub(scorer / "isolated.sh", 'cat >/dev/null; echo "isolated $* $OUT" >>"$CALLS"')
        self.stub(
            self.root / "bin" / "podman",
            'case "$4 $5" in "image exists") exit 1 ;; "images --filter") echo "[]" ;; *) echo "podman ${*: -2}" >>"$CALLS" ;; esac',
        )
        self.stub(self.root / "venv" / "bin" / "python", f'exec "{sys.executable}" "$@"')
        self.script = scorer / "pull_images.sh"
        self.calls = self.root / "calls.log"

    def stub(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)

    def test_isolated_images_are_cached_instead_of_pulled_into_the_default_store(self):
        batch = self.root / "batch.txt"
        batch.write_text(f"{MPL}\n{PLAIN}\n")
        result = subprocess.run(
            [str(self.script), str(batch)],
            capture_output=True,
            text=True,
            env={
                "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
                "ROOT": str(self.root),
                "CALLS": str(self.calls),
                "MIN_FREE_BYTES": "0",
            },
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.calls.read_text().splitlines(),
            [f"isolated fetch {MPL} {self.root}/runs/pull_times.tsv", f"podman -q docker.io/{PLAIN}"],
        )

    def locked(self, digest, present=None):
        import json

        locks = self.root / "locks.json"
        locks.write_text(json.dumps({"scoring_images": {PLAIN: digest}}))
        batch = self.root / "batch.txt"
        batch.write_text(f"{PLAIN}\n")
        podman = (
            f'case "$4 $5" in "image exists") {"exit 0" if present else "exit 1"} ;; '
            '"image inspect") echo "docker.io/x@${INSPECTED:-sha256:aa}" ;; '
            '"images --filter") echo "[]" ;; *) echo "podman $*" >>"$CALLS" ;; esac'
        )
        self.stub(self.root / "bin" / "podman", podman)
        return subprocess.run(
            [str(self.script), str(batch)],
            capture_output=True,
            text=True,
            env={
                "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
                "ROOT": str(self.root),
                "CALLS": str(self.calls),
                "MIN_FREE_BYTES": "0",
                "BENCH_IMAGE_LOCKS": str(locks),
                "INSPECTED": os.environ.get("INSPECTED", "sha256:aa"),
            },
        )

    def test_a_locked_image_is_pulled_by_digest_and_tagged(self):
        result = self.locked("sha256:aa")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.calls.read_text()
        self.assertIn(f"pull -q docker.io/{PLAIN}@sha256:aa", calls)
        self.assertIn(f"tag docker.io/{PLAIN}@sha256:aa docker.io/{PLAIN}", calls)

    def test_a_pulled_image_with_another_digest_is_refused(self):
        os.environ["INSPECTED"] = "sha256:bb"
        self.addCleanup(os.environ.pop, "INSPECTED", None)
        result = self.locked("sha256:aa")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("locked digest", result.stderr)

    def test_a_present_image_with_another_digest_is_refused(self):
        os.environ["INSPECTED"] = "sha256:bb"
        self.addCleanup(os.environ.pop, "INSPECTED", None)
        result = self.locked("sha256:aa", present=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("another digest", result.stderr)

    def test_an_image_missing_from_the_lock_is_refused(self):
        import json

        locks = self.root / "locks.json"
        locks.write_text(json.dumps({"scoring_images": {}}))
        result = subprocess.run(
            [sys.executable, "-I", str(self.script.parent / "lockref.py"), PLAIN],
            capture_output=True, text=True, env={"BENCH_IMAGE_LOCKS": str(locks)},
        )
        self.assertEqual(result.returncode, 3)


if __name__ == "__main__":
    unittest.main()
