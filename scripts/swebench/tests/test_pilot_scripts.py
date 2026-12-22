import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
NAMES = ("score.sh", "ingest.sh", "kpi-export.sh", "sittings.sh")

SAMPLE = r"""#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
pilot = Path(__file__).resolve().parent
plan = json.loads((pilot / "plan.json").read_text())
calls = pilot / "calls"
number = len(calls.read_text().splitlines()) if calls.is_file() else 0
with open(calls, "a") as handle:
    handle.write(" ".join(sys.argv[1:]) + "\n")
step = plan[min(number, len(plan) - 1)]
if step.get("hang"):
    (pilot / "hanging").write_text(str(os.getpid()))
    time.sleep(120)
if "instance" in step:
    state = pilot / "state" / "state"
    state.mkdir(parents=True, exist_ok=True)
    (state / "a__a-1.json").write_text(json.dumps({"instance_id": "a__a-1", "status": "infra_failure", "infra_failures": step["instance"]}))
print(step.get("say", "working"), file=sys.stderr)
if "ran" in step:
    print(f"score-loop done: {step['ran']} instance(s) run in this invocation, {step.get('infra', 0)} infrastructure failure(s), 0 unreadable state file(s)")
sys.exit(step.get("exit", 0))
"""

INGEST = r"""#!/usr/bin/env bash
here=$(dirname "$(readlink -f "$0")")
echo ingest >>"$here/ingests"
[ ! -e "$here/ingest-fails" ] || { echo "ingest broke" >&2; exit 1; }
"""

CLEAN = {"ran": 1}
DONE = {"ran": 0}
INFRA = {"ran": 1, "infra": 1}


class Case(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.pilot = Path(tmp.name) / "pilot"
        (self.pilot / "logs").mkdir(parents=True)
        (self.pilot / "pilot.env").write_text(
            f"export PILOT={self.pilot}\nexport SC={SCRIPTS}\n"
        )

    def install(self):
        return subprocess.run(
            ["bash", "-c", f'. "{self.pilot}/pilot.env" && "$SC/pilot_scripts.sh"'],
            capture_output=True,
            text=True,
            timeout=60,
        )

    def stubs(self, *plan):
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        for name, body in (("sample.sh", SAMPLE), ("ingest.sh", INGEST)):
            path = self.pilot / name
            path.write_text(body)
            path.chmod(0o755)
        (self.pilot / "plan.json").write_text(json.dumps(plan))

    def environment(self, **extra):
        return {
            "PATH": os.environ["PATH"],
            "SITTINGS_BACKOFF_SECS": "0",
            **extra,
        }

    def sittings(self, *plan, **extra):
        if plan:
            self.stubs(*plan)
        return subprocess.run(
            [str(self.pilot / "sittings.sh")],
            capture_output=True,
            text=True,
            env=self.environment(**extra),
            timeout=120,
        )

    def status(self):
        return json.loads((self.pilot / "sittings.status").read_text())

    def count(self, name):
        path = self.pilot / name
        return len(path.read_text().splitlines()) if path.is_file() else 0


class Install(Case):
    def test_one_command_writes_the_four_scripts(self):
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in NAMES:
            path = self.pilot / name
            self.assertTrue(os.access(path, os.X_OK), name)
            self.assertEqual(path.read_text(), (SCRIPTS / "pilot" / name).read_text())
            subprocess.run(["bash", "-n", str(path)], check=True)
        score = (self.pilot / "score.sh").read_text()
        self.assertIn("--timeout-secs 604800 --max-iterations 200", score)
        self.assertIn("recover", score)

    def test_it_needs_the_pilot_settings(self):
        result = subprocess.run(
            [str(SCRIPTS / "pilot_scripts.sh")],
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"]},
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pilot.env", result.stderr)


class Sittings(Case):
    def test_only_a_sitting_with_nothing_left_finishes_the_run(self):
        result = self.sittings(CLEAN, CLEAN, DONE)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.count("calls"), self.count("ingests")), (3, 3))
        self.assertIn("--max-instances 1", (self.pilot / "calls").read_text())
        self.assertEqual(self.status()["state"], "complete")
        self.assertIn("score-loop done: 0", (self.pilot / "logs" / "score.log").read_text())

    def test_an_infrastructure_failure_is_followed_by_another_sitting(self):
        result = self.sittings(INFRA, {"exit": 2, "say": "model server is not available", "ran": 0}, {"exit": 130}, CLEAN, DONE)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.count("calls"), 5)

    def test_five_consecutive_failures_stop_the_run_with_the_reason(self):
        result = self.sittings({"exit": 2, "say": "::error::refusing to resume"})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(self.count("calls"), 5)
        status = self.status()
        self.assertEqual((status["state"], status["consecutive_failures"], status["last_exit"]), ("stopped", 5, 2))
        self.assertIn("5 consecutive", status["reason"])
        self.assertIn("::error::refusing to resume", status["last_output"])

    def test_a_clean_sitting_resets_the_count(self):
        plan = [INFRA] * 4 + [CLEAN] + [INFRA] * 4 + [DONE]
        result = self.sittings(*plan)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.count("calls"), 10)

    def test_a_missing_summary_is_a_failure(self):
        result = self.sittings({"exit": 0})
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.count("calls"), 5)

    def test_an_instance_with_five_infrastructure_failures_stops_the_run(self):
        result = self.sittings({**INFRA, "instance": 4}, CLEAN, {**INFRA, "instance": 5})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(self.count("calls"), 3)
        self.assertIn("a__a-1", self.status()["reason"])
        again = self.sittings()
        self.assertEqual(again.returncode, 1)
        self.assertEqual(self.count("calls"), 3)
        raised = self.sittings(SITTINGS_MAX_INSTANCE_INFRA_FAILURES="8")
        self.assertGreater(self.count("calls"), 3, raised.stderr)

    def test_a_failing_ingest_is_tolerated_a_limited_number_of_times(self):
        self.stubs(CLEAN, DONE)
        (self.pilot / "ingest-fails").touch()
        result = self.sittings()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ingest", self.status()["reason"])
        (self.pilot / "calls").unlink()
        (self.pilot / "plan.json").write_text(json.dumps([CLEAN]))
        result = self.sittings()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.count("calls"), 5)
        self.assertIn("ingest", self.status()["reason"])

    def test_the_pause_grows_and_is_cut_short_by_a_signal(self):
        self.stubs(INFRA)
        child = subprocess.Popen(
            [str(self.pilot / "sittings.sh")],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            env=self.environment(SITTINGS_BACKOFF_SECS="600"),
        )
        self.addCleanup(child.kill)
        deadline = time.monotonic() + 30
        while not (self.pilot / "sittings.status").is_file() or self.status()["state"] != "waiting":
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        self.assertIn("600 s", self.status()["reason"])
        child.send_signal(signal.SIGTERM)
        child.communicate(timeout=30)
        self.assertEqual(child.returncode, 128 + signal.SIGTERM)
        self.assertEqual(self.status()["state"], "stopped")
        self.assertEqual(self.count("calls"), 1)

    def hanging(self):
        self.stubs({"hang": True})
        child = subprocess.Popen(
            [str(self.pilot / "sittings.sh")],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            env=self.environment(),
            start_new_session=True,
        )
        self.addCleanup(child.kill)
        deadline = time.monotonic() + 30
        while not (self.pilot / "hanging").is_file() or not (self.pilot / "hanging").read_text():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        return child

    def test_a_signal_ends_the_running_sitting_and_starts_no_other(self):
        child = self.hanging()
        sitting = int((self.pilot / "hanging").read_text())
        child.send_signal(signal.SIGINT)
        child.communicate(timeout=60)
        self.assertEqual(child.returncode, 128 + signal.SIGINT)
        self.assertEqual(self.status()["state"], "stopped")
        self.assertEqual(self.count("calls"), 1)
        with self.assertRaises(ProcessLookupError):
            os.kill(sitting, 0)

    def test_a_second_launch_is_refused_and_changes_nothing(self):
        child = self.hanging()
        before = (self.pilot / "sittings.status").read_text()
        second = self.sittings()
        self.assertEqual(second.returncode, 2)
        self.assertEqual((self.pilot / "sittings.status").read_text(), before)
        self.assertEqual(self.count("calls"), 1)
        os.killpg(child.pid, signal.SIGTERM)
        child.communicate(timeout=60)


if __name__ == "__main__":
    unittest.main()
