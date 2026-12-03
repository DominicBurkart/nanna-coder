import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import TempCase

import turns


def response(iteration):
    return {"event": "model_response", "iteration": iteration}


def tool(iteration, name, ok=True, changed=None):
    data = None if changed is None else {"changed": changed}
    return {
        "event": "tool_call",
        "iteration": iteration,
        "name": name,
        "ok": ok,
        "outcome": {"ok": ok, "data": data},
    }


class Attempt(TempCase):
    def make(self, report=None, finish=None, events=None, state=None, limit=200):
        path = self.root / "attempt-001"
        path.mkdir()
        argv_limit = {} if limit is None else {"max_iterations": limit}
        (path / "attempt.json").write_text(json.dumps({"limits": argv_limit}))
        if report is not None:
            (path / "agent_report.json").write_text(json.dumps(report))
        if finish is not None:
            (path / "finish.json").write_text(json.dumps(finish))
        if events is not None:
            (path / "agent_transcript.jsonl").write_text(
                "".join(json.dumps(e) + "\n" for e in events) + '{"torn'
            )
        if state is not None:
            (path / "harness").mkdir()
            (path / "harness" / "state.json").write_text(json.dumps(state))
        return turns.attempt_facts(path)

    def test_a_hit_reports_turns_limit_wall_time_and_last_edit(self):
        facts = self.make(
            report={
                "schema_version": 2,
                "iterations": 200,
                "terminal_reason": "max_iterations",
                "limits": {"max_iterations": 200},
                "wall_time_ms": 90000,
            },
            finish={"terminal_reason": "max_iterations", "wall_s": 91.5},
            events=[
                response(1),
                tool(3, "edit_file"),
                tool(7, "write_file", changed=True),
                tool(9, "edit_file", ok=False),
                tool(11, "replace", changed=False),
                tool(13, "run_command"),
                response(200),
            ],
        )
        self.assertEqual(
            facts,
            {
                "terminal_reason": "max_iterations",
                "turns_used": 200,
                "turn_limit": 200,
                "hit_turn_limit": True,
                "turn_limit_wall_s": 91.5,
                "ended_by_time": False,
                "last_edit_turn": 7,
            },
        )

    def test_a_completed_run_is_not_a_hit_and_has_no_wall_time_at_the_limit(self):
        facts = self.make(
            report={"iterations": 4, "terminal_reason": "completed"},
            finish={"terminal_reason": "completed", "wall_s": 3},
            events=[response(4)],
        )
        self.assertEqual(
            (facts["turns_used"], facts["turn_limit"], facts["hit_turn_limit"]),
            (4, 200, False),
        )
        self.assertIsNone(facts["turn_limit_wall_s"])
        self.assertEqual(facts["last_edit_turn"], 0)

    def test_the_limit_the_agent_reports_wins_over_the_command_line(self):
        facts = self.make(
            report={"iterations": 1, "limits": {"max_iterations": 50}}, limit=200
        )
        self.assertEqual(facts["turn_limit"], 50)

    def test_a_harness_timeout_ends_by_time_and_counts_turns_from_the_transcript(self):
        facts = self.make(
            events=[response(1), response(2), tool(2, "edit_file"), response(3)],
            state={"terminal_reason": "timeout"},
        )
        self.assertEqual(facts["terminal_reason"], "timeout")
        self.assertTrue(facts["ended_by_time"])
        self.assertFalse(facts["hit_turn_limit"])
        self.assertEqual((facts["turns_used"], facts["last_edit_turn"]), (3, 2))

    def test_a_timeout_error_without_a_finished_agent_ends_by_time(self):
        facts = self.make(
            state={"terminal_reason": "infra_failure", "error": "agent timeout after 5s"}
        )
        self.assertTrue(facts["ended_by_time"])

    def test_each_time_limit_of_the_agent_ends_by_time(self):
        for number, reason in enumerate(
            ("wall_clock_exceeded", "inactivity_timeout", "model_request_timeout")
        ):
            with self.subTest(reason=reason):
                self.root = Path(self.root) / str(number)
                self.root.mkdir()
                facts = self.make(report={"iterations": 1, "terminal_reason": reason})
                self.assertTrue(facts["ended_by_time"])

    def test_without_any_evidence_nothing_is_invented(self):
        facts = self.make(limit=None)
        self.assertEqual(facts["terminal_reason"], "killed_before_finish")
        for key in ("turns_used", "turn_limit", "last_edit_turn", "turn_limit_wall_s"):
            self.assertIsNone(facts[key], key)
        self.assertFalse(facts["hit_turn_limit"])
        self.assertFalse(facts["ended_by_time"])


def item(turns_used, hit=False, resolved=None, patch_empty=False, **more):
    return {
        "turns_used": turns_used,
        "turn_limit": 200,
        "hit_turn_limit": hit,
        "resolved": resolved,
        "patch_empty": patch_empty,
        "ended_by_time": False,
        "infrastructure_failure": False,
        **more,
    }


class Summary(unittest.TestCase):
    def test_shares_split_hits_from_the_others(self):
        found = turns.summarize(
            [
                item(200, True, True),
                item(200, True, False, patch_empty=True),
                item(200, True, None),
                item(10, resolved=True),
                item(30, resolved=False),
                item(50, resolved=False),
                item(70, resolved=False),
                item(None),
                item(3, infrastructure_failure=True, ended_by_time=True),
            ]
        )
        self.assertEqual(found["turn_limit"], 200)
        self.assertEqual(found["instances_turns_measured"], 7)
        self.assertEqual(found["instances_hit_turn_limit"], 3)
        self.assertAlmostEqual(found["turn_limit_hit_share_pct"], 300 / 7)
        self.assertEqual(found["instances_hit_turn_limit_judged"], 2)
        self.assertEqual(found["instances_hit_turn_limit_resolved"], 1)
        self.assertEqual(found["hit_resolved_share_pct"], 50)
        self.assertEqual(found["instances_other_judged"], 4)
        self.assertEqual(found["instances_other_resolved"], 1)
        self.assertEqual(found["other_resolved_share_pct"], 25)
        self.assertEqual(found["instances_hit_turn_limit_empty_patch"], 1)
        self.assertEqual(found["instances_ended_by_time"], 1)
        self.assertEqual(
            [found[f"turns_used_{n}_count"] for n in ("min", "median", "p90", "max")],
            [10, 70, 200, 200],
        )

    def test_unknown_shares_are_absent_and_different_limits_are_mixed(self):
        found = turns.summarize([item(5), item(6, turn_limit=100)])
        self.assertEqual(found["turn_limit"], "mixed")
        self.assertIsNone(found["hit_resolved_share_pct"])
        self.assertIsNone(found["other_resolved_share_pct"])
        empty = turns.summarize([])
        self.assertIsNone(empty["turn_limit"])
        self.assertIsNone(empty["turn_limit_hit_share_pct"])
        self.assertIsNone(empty["turns_used_median_count"])

    def test_the_distribution_covers_every_count(self):
        self.assertEqual(
            turns.distribution([0, 9, 10, 199, 200, 1000]),
            [2, 1, 0, 0, 0, 0, 0, 0, 1, 2],
        )
        self.assertEqual(len(turns.BINS), len(turns.distribution([])))
        self.assertEqual((turns.BINS[0], turns.BINS[-1]), ("0-9", "200+"))


if __name__ == "__main__":
    unittest.main()
