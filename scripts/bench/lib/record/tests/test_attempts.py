import json
import os
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import TempCase
from test_analyze import RunCase

import analyze
import archive
import ingest

IID = "repo__repo-1"
NO_LOG = dict.fromkeys(("agent_events", "model_retries", "truncated_replies", "run_ended"))


class SameMetrics(TempCase):
    def setUp(self):
        super().setUp()
        self.run_dir = self.root / "run"
        self.run_dir.mkdir()
        (self.run_dir / "run.json").write_text("{}")
        self.state_dir = self.root / "st"
        (self.state_dir / "state").mkdir(parents=True)
        (self.state_dir / "predictions").mkdir()
        self.began = time.time() - 100000

    def attempt(self, number, offset):
        path = self.run_dir / IID / f"attempt-{number:03d}"
        path.mkdir(parents=True)
        (path / "attempt.json").write_text(json.dumps({"started_at": self.began + offset}))
        return path

    def state(self, status, offset, diff=None, **counters):
        value = {
            "instance_id": IID,
            "status": status,
            "terminal_reason": "infra_failure" if status == "infra_failure" else "timeout",
            "diff_path": "x" if diff else None,
            "agent_metrics": {"iterations": 0, "wall_secs": 1801},
            **counters,
        }
        path = self.state_dir / "state" / f"{IID}.json"
        path.write_text(json.dumps(value))
        os.utime(path, (self.began + offset, self.began + offset))
        if diff:
            (self.state_dir / "predictions" / f"{IID}.diff").write_text(diff)

    def ingest(self):
        return ingest.ingest(self.run_dir, [self.state_dir], [])

    def check(self, counters):
        first = self.attempt(1, 1000)
        self.state("infra_failure", 2801, **counters[0])
        self.ingest()
        second = self.attempt(2, 3000)
        self.state("completed_diff", 4801, diff="diff --git a/a b/a\n+attempt two\n", **counters[1])
        self.ingest()
        self.assertFalse((first / "patch.diff").exists())
        self.assertEqual([p.name for p in (first / "harness").iterdir()], ["state.json"])
        self.assertIn("attempt two", (second / "patch.diff").read_text())
        self.assertIn("completed_diff", (second / "harness" / "state.json").read_text())

    def test_a_later_state_with_equal_metrics_goes_to_the_later_attempt(self):
        self.check(({}, {}))

    def test_attempt_counters_distinguish_states_with_equal_metrics(self):
        self.check(({"agent_attempts": 0, "infra_failures": 1}, {"agent_attempts": 1, "infra_failures": 1}))

    def test_a_rewrite_by_finalize_stays_with_its_attempt_despite_a_later_unseen_one(self):
        first = self.attempt(1, 1000)
        counters = {"agent_attempts": 1, "infra_failures": 0}
        self.state("completed_diff", 2801, diff="diff --git a/a b/a\n+one\n", **counters)
        self.ingest()
        self.state("verified", 90000, diff="diff --git a/a b/a\n+one\n", **counters)
        self.ingest()
        self.assertIn("verified", (first / "harness" / "state-2.json").read_text())

    def test_every_unsubmitted_attempt_diff_is_archived(self):
        self.attempt(1, 1000)
        second = self.attempt(2, 3000)
        for number in (1, 2):
            (self.state_dir / "predictions" / f"{IID}.attempt-{number}.diff").write_text(f"+partial {number}\n")
        self.state("infra_failure", 4801, agent_attempts=0, infra_failures=2)
        self.ingest()
        kept = self.run_dir / IID / "harness" / "attempt-diffs"
        self.assertEqual(
            {p.name: p.read_text() for p in kept.iterdir()},
            {f"{IID}.attempt-{n}.diff": f"+partial {n}\n" for n in (1, 2)},
        )
        self.assertEqual((second / "unsubmitted.diff").read_text(), "+partial 2\n")
        self.assertFalse((second / "patch.diff").exists())
        before = sorted(self.run_dir.rglob("*"))
        self.ingest()
        self.assertEqual(sorted(self.run_dir.rglob("*")), before)


class History(RunCase):
    def test_earlier_attempts_are_kept_in_the_features_and_the_report(self):
        first = self.attempt("r__r-1", number=1, finish="model_unreachable")
        (first / "finish.json").write_text(
            json.dumps({"terminal_reason": "model_unreachable", "infrastructure_failure": True, "wall_s": 3})
        )
        (first / "unsubmitted.diff").write_text("+partial\n")
        self.attempt("r__r-1", number=2, finish="completed", patch="")
        self.attempt("r__r-2", number=1, finish="completed", patch="")
        found = {f["instance_id"]: f for f in analyze.collect(self.run_dir, self.rows)}
        self.assertEqual(
            found["r__r-1"]["history"],
            [
                {"attempt": "attempt-001", "terminal_reason": "model_unreachable", "infrastructure_failure": True, "wall_s": 3, "unsubmitted_patch": True, **NO_LOG},
                {"attempt": "attempt-002", "terminal_reason": "completed", "infrastructure_failure": None, "wall_s": 9, "unsubmitted_patch": False, **NO_LOG},
            ],
        )
        text = analyze.render(list(found.values()), self.run_dir, [])
        self.assertIn("attempts: 3, infrastructure failures: 1", text)
        section = text.split("## Earlier attempts")[1]
        self.assertIn("r__r-1", section)
        self.assertIn("model_unreachable", section)
        self.assertNotIn("r__r-2", section.split("\n## ")[0])


def load_tests(loader, tests, pattern):
    suite = unittest.TestSuite()
    for case in (SameMetrics, History):
        inherited = set(loader.getTestCaseNames(RunCase)) if case is History else set()
        suite.addTests(case(n) for n in loader.getTestCaseNames(case) if n not in inherited)
    return suite


if __name__ == "__main__":
    unittest.main()
