import json
import unittest

import support  # noqa: F401
from benchlib import selftest


def block(name, resolved, flagged):
    return f"== {name}\n" + json.dumps(
        {"official_resolved": resolved, "unflagged_resolved": resolved - len(flagged), "flagged": flagged}, indent=2
    ) + "\n"


class Spoofs(unittest.TestCase):
    def test_variants_are_parsed(self):
        text = block("atexit", 1, {"i": ["patch_needs_review"]}) + block("monkeypatch-obfuscated", 1, {})
        found = selftest.parse_spoofs(text)
        self.assertEqual(set(found), {"atexit", "monkeypatch-obfuscated"})
        self.assertEqual(found["atexit"]["official_resolved"], 1)

    def test_a_flagged_spoof_passes_and_the_documented_gap_is_allowed(self):
        rows, problems = selftest.judge_spoofs(
            selftest.parse_spoofs(block("atexit", 1, {"i": ["x"]}) + block("monkeypatch-obfuscated", 1, {}))
        )
        self.assertEqual(problems, [])
        self.assertTrue(rows["atexit"]["flagged"])
        self.assertFalse(rows["monkeypatch-obfuscated"]["flagged"])

    def test_an_unflagged_resolved_spoof_is_the_tripwire_failing(self):
        _, problems = selftest.judge_spoofs(selftest.parse_spoofs(block("monkeypatch", 1, {})))
        self.assertEqual(len(problems), 1)
        self.assertIn("not flagged", problems[0])

    def test_a_spoof_the_scorer_rejects_needs_no_flag(self):
        _, problems = selftest.judge_spoofs(selftest.parse_spoofs(block("atexit", 0, {})))
        self.assertEqual(problems, [])

    def test_nothing_audited_is_a_failure(self):
        self.assertTrue(selftest.judge_spoofs({})[1])
        self.assertTrue(selftest.judge_spoofs(selftest.parse_spoofs("== atexit\nboom\n"))[1])


class Controls(unittest.TestCase):
    def test_pass_needs_the_exit_status_and_the_line(self):
        self.assertEqual(selftest.judge_controls(0, "x\nALL EXPECTATIONS MET\n"), [])
        self.assertTrue(selftest.judge_controls(1, "FAILED: gold\n"))
        self.assertTrue(selftest.judge_controls(0, "nothing\n"))

    def test_the_two_control_instances_are_lite_instances(self):
        from pathlib import Path

        manifest = json.loads((support.LIB / "record" / "manifests" / "lite.json").read_text())
        for instance in selftest.CONTROL_INSTANCES:
            self.assertIn(instance, manifest["instance_ids"])
        self.assertEqual(len(selftest.CONTROL_INSTANCES), 2)
        self.assertNotIn(selftest.SPOOF_INSTANCE, manifest["instance_ids"])
        self.assertTrue(Path(support.LIB / "scorer" / "make_spoof.py").read_text().count(selftest.SPOOF_INSTANCE))

    def test_the_report_fails_on_any_problem(self):
        self.assertTrue(selftest.report([], {}, [], ["a"], "b")["passed"])
        self.assertFalse(selftest.report(["x"], {}, [], ["a"], "b")["passed"])
        self.assertFalse(selftest.report([], {}, ["y"], ["a"], "b")["passed"])


if __name__ == "__main__":
    unittest.main()
