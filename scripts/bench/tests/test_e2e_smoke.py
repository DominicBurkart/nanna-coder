import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import support
from benchlib import limits
from benchlib.engine import Engine
from fake_model import FakeModel, edit_turn, finish_turn
from test_checks import git

BIN = os.environ.get("BENCH_E2E_BIN_DIR")
INSTANCES = "django__django-11099,sympy__sympy-13895"
GIB = 2**30


@unittest.skipUnless(
    os.environ.get("BENCH_E2E") == "1" and BIN and (Path(BIN) / "nanna").is_file() and (Path(BIN) / "harness-score").is_file(),
    "set BENCH_E2E=1 and BENCH_E2E_BIN_DIR to a directory holding nanna and harness-score",
)
class Smoke(unittest.TestCase):
    def setUp(self):
        base = Path(os.environ.get("BENCH_E2E_ROOT") or "/var/tmp")
        self.root = Path(tempfile.mkdtemp(prefix="nbsmoke.", dir=base))
        self.addCleanup(self.cleanup)
        origin = self.root / "origin.git"
        self.work = self.root / "work"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(origin)], env=support.scrubbed(), check=True)
        subprocess.run(["git", "clone", "-q", str(origin), str(self.work)], env=support.scrubbed(), check=True, capture_output=True)
        shutil.copytree(
            support.LIB.parent, self.work / "scripts" / "bench",
            ignore=shutil.ignore_patterns("__pycache__", "tests"),
        )
        git(self.work, "checkout", "-q", "-B", "main")
        git(self.work, "add", ".")
        git(self.work, "commit", "-q", "-m", "bench")
        git(self.work, "push", "-q", "origin", "main")
        self.sha = git(self.work, "rev-parse", "HEAD")

    def cleanup(self):
        for run in sorted((self.root / "runs").glob("*")):
            if not (run / "store").exists():
                continue
            engine = Engine(run, self.sha)
            env = engine.environment()
            subprocess.run(["podman", "rm", "-af"], env=env, capture_output=True)
            subprocess.run(["podman", "volume", "rm", "-af"], env=env, capture_output=True)
            subprocess.run(["podman", "unshare", "rm", "-rf", str(run / "store" / "root")], env=env, capture_output=True)
            subprocess.run(["rm", "-rf", f"/dev/shm/nb{os.getuid()}-{self.sha[:8]}"], capture_output=True)
            shutil.rmtree(engine.runtime, ignore_errors=True)
        subprocess.run(["systemctl", "--user", "stop", f"nannabench_{self.sha[:12]}.slice"], capture_output=True)
        shutil.rmtree(self.root, ignore_errors=True)

    def test_two_instances_through_the_whole_pipeline_with_a_fake_model(self):
        cpus, mem = limits.host_facts()
        env = {
            **support.scrubbed(),
            "BENCH_ROOT": str(self.root / "runs"),
            "BENCH_CPU_PERCENT": str(200 / cpus),
            "BENCH_MEM_PERCENT": str(100 * 6 * GIB / mem),
            "BENCH_GPU": "none",
            "BENCH_SEED": "7",
        }
        with FakeModel([edit_turn(), finish_turn()]) as fake:
            result = subprocess.run(
                [str(self.work / "scripts" / "bench" / "lite.sh"), self.sha, "--test-fake-model", fake.url,
                 "--test-prebuilt", BIN, "--test-instances", INSTANCES],
                env=env, cwd=self.work, capture_output=True, text=True, timeout=6 * 3600,
            )
            chats = list(fake.chats)
        self.assertEqual(result.returncode, 0, result.stdout[-3000:] + result.stderr[-3000:])
        run = self.root / "runs" / f"lite-{self.sha[:12]}"
        summary = json.loads((run / "summary" / "summary.json").read_text())
        self.assertEqual(summary["schema"], 1)
        self.assertEqual(summary["nanna_commit"], self.sha)
        self.assertEqual(summary["dataset"]["instances_total"], 2)
        self.assertEqual({i["instance_id"] for i in summary["instances"]}, set(INSTANCES.split(",")))
        self.assertEqual(summary["limits"]["cpus"], 2.0)
        self.assertEqual(summary["params"]["seed"], 7)
        self.assertNotIn("samples", summary["limits"])
        self.assertTrue((run / "summary" / "samples.json").is_file())
        self.assertTrue(chats)
        self.assertTrue(all(c.get("options", {}).get("seed") == 7 for c in chats))
        self.assertTrue((run / "locks.json").is_file())
        self.assertEqual(json.loads((run / "run.json").read_text())["settings"]["model_server"], "external-test")

    def test_self_test_runs_the_scorer_controls_and_the_spoof_tripwire(self):
        cpus, mem = limits.host_facts()
        env = {
            **support.scrubbed(),
            "BENCH_ROOT": str(self.root / "runs"),
            "BENCH_CPU_PERCENT": str(200 / cpus),
            "BENCH_MEM_PERCENT": str(100 * 8 * GIB / mem),
            "BENCH_GPU": "none",
        }
        result = subprocess.run(
            [str(self.work / "scripts" / "bench" / "lite.sh"), "--self-test", self.sha],
            env=env, cwd=self.work, capture_output=True, text=True, timeout=8 * 3600,
        )
        found = sorted((self.root / "runs").glob("selftest-*/selftest.json"))
        report = json.loads(found[-1].read_text()) if found else {}
        self.assertEqual(result.returncode, 0, result.stdout[-3000:] + result.stderr[-3000:] + json.dumps(report))
        self.assertTrue(report["passed"], report)
        self.assertEqual(report["control_instances"], ["django__django-11099", "sympy__sympy-13895"])
        self.assertIn("monkeypatch", report["spoofs"])
        self.assertTrue(report["spoofs"]["atexit"]["flagged"])


if __name__ == "__main__":
    unittest.main()
