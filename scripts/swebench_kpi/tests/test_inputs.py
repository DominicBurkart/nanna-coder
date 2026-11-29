import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import (
    TempCase,
    attempt,
    harness_state,
    run_manifest,
    scorer_run,
    write,
)


class AgentReport(TempCase):
    def read(self, value):
        import agent_report

        data = value if isinstance(value, bytes) else json.dumps(value).encode()
        return agent_report.read(data)

    def test_the_current_schema(self):
        found = self.read(
            {
                "schema_version": 1,
                "task_completed": True,
                "iterations": 4,
                "token_usage": {
                    "prompt_tokens": 1,
                    "completion_tokens": 2,
                    "total_tokens": 3,
                },
            }
        )
        self.assertEqual(
            found,
            {
                "report_schema_version": 1,
                "task_completed": True,
                "turns": 4,
                "prompt_tokens": 1,
                "completion_tokens": 2,
                "total_tokens": 3,
            },
        )

    def test_the_planned_schema(self):
        found = self.read(
            {
                "schema_version": 2,
                "iterations": 9,
                "token_usage": None,
                "wall_time_ms": 1500,
                "terminal_reason": "model_unreachable",
                "infrastructure_failure": True,
                "tool_calls": [1, 2],
                "unforeseen": {"x": 1},
            }
        )
        self.assertEqual(
            found,
            {
                "report_schema_version": 2,
                "turns": 9,
                "agent_wall_s": 1.5,
                "terminal_reason": "model_unreachable",
                "infrastructure_failure": True,
                "tool_calls": 2,
            },
        )

    def test_wrong_types_and_garbage_give_no_values_rather_than_errors(self):
        self.assertEqual(self.read(b"{"), {})
        self.assertEqual(self.read([1]), {})
        self.assertEqual(
            self.read(
                {"iterations": "many", "token_usage": 5, "terminal_reason": "a b/c"}
            ),
            {},
        )


class AgentTranscript(TempCase):
    def read(self, *events, tail=""):
        import agent_report

        data = "".join(json.dumps(e) + "\n" for e in events) + tail
        return agent_report.read_transcript(data.encode())

    def test_turns_and_tokens_come_from_model_responses(self):
        found = self.read(
            {"type": "run_start", "ts_ms": 1},
            {
                "type": "model_response",
                "ts_ms": 2,
                "duration_ms": 1500,
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 2,
                    "total_tokens": 12,
                },
            },
            {
                "event": "model_response",
                "model_response": {"duration_ms": 500, "usage": None},
            },
            {"type": "run_end"},
        )
        self.assertEqual(
            found,
            {
                "agent_run_end": True,
                "turns": 2,
                "model_time_s": 2.0,
                "prompt_tokens": 10,
                "completion_tokens": 2,
                "total_tokens": 12,
            },
        )

    def test_a_missing_run_end_means_the_agent_was_killed(self):
        found = self.read({"type": "run_start"}, tail='{"type":"run_')
        self.assertEqual(found, {"agent_run_end": False})

    def test_an_unreadable_transcript_gives_nothing(self):
        self.assertEqual(self.read(tail="garbage\n[1]\n"), {})


class Attempts(TempCase):
    def load(self):
        import runs

        return runs.load(self.root)

    def test_finished_and_killed_attempts(self):
        run_manifest(self.root)
        attempt(self.root, "r__r-1", 100, 30, requests=[(101, 110), (111, 120)])
        attempt(
            self.root,
            "r__r-1",
            200,
            45,
            number=2,
            finish=False,
            requests=[(201, 245)],
            patch=None,
        )
        found, manifests = self.load()
        self.assertEqual([a.number for a in found], [1, 2])
        self.assertEqual(
            [(a.duration_s, a.duration_source) for a in found],
            [(30, "finish"), (45, "transcript_lower_bound")],
        )
        self.assertEqual(found[0].in_flight, [(101, 110), (111, 120)])
        self.assertEqual(found[1].finished_at, 245)
        self.assertIn("run.json", manifests)

    def test_the_agents_own_transcript_and_recorder_verdict_are_read(self):
        path = attempt(self.root, "r__r-1", 100, 30)
        write(path / "agent_transcript.jsonl", '{"type":"model_response"}\n')
        finish = json.loads((path / "finish.json").read_text())
        finish["infrastructure_failure"] = True
        (path / "finish.json").write_text(json.dumps(finish))
        found = self.load()[0][0]
        self.assertEqual(
            (found.agent_log, found.recorder_infrastructure_failure),
            ({"agent_run_end": False, "turns": 1}, True),
        )

    def test_a_request_without_an_answer_stays_in_flight_until_the_end(self):
        attempt(self.root, "r__r-1", 100, 30, requests=[(101, None)])
        self.assertEqual(self.load()[0][0].in_flight, [(101, 130)])

    def test_unidentified_unlinked_and_empty_directories_are_not_attempts(self):
        attempt(self.root, "unidentified-abc", 1, 1)
        attempt(self.root / "r__r-2" / "unlinked", "r__r-2", 1, 1)
        (self.root / "r__r-3" / "attempt-001").mkdir(parents=True)
        self.assertEqual(self.load()[0], [])

    def test_a_damaged_transcript_line_is_skipped(self):
        path = attempt(self.root, "r__r-1", 100, 30, requests=[(101, 110)])
        with open(path / "transcript.jsonl", "a") as handle:
            handle.write('{"t":12')
        self.assertEqual(self.load()[0][0].in_flight, [(101, 110)])


class Scores(TempCase):
    def read(self, *dirs, **extra):
        import scores

        self.scores = scores
        return scores.read_reports(dirs or [self.root], **extra)

    def test_reports_from_several_batches_are_merged(self):
        scorer_run(self.root, "full-000", resolved=["r__r-1"], error=["r__r-2"])
        scorer_run(self.root, "full-001", unresolved=["r__r-3"], empty=["r__r-4"])
        found = self.read()
        self.assertEqual(
            found.outcomes,
            {
                "r__r-1": "resolved",
                "r__r-2": "scorer_error",
                "r__r-3": "unresolved",
                "r__r-4": "empty_patch",
            },
        )
        self.assertEqual(found.model, "nanna")
        self.assertAlmostEqual(found.score_s["r__r-1"], 20.5)
        self.assertEqual(found.patches["r__r-1"], b"diff --git a/x b/x\n")

    def test_an_id_reported_twice_is_refused(self):
        scorer_run(self.root, "a", resolved=["r__r-1"])
        scorer_run(self.root, "b", unresolved=["r__r-1"])
        with self.assertRaisesRegex(ValueError, "more than once"):
            self.read()

    def test_two_models_are_refused_unless_one_is_chosen(self):
        scorer_run(self.root, "a", resolved=["r__r-1"])
        scorer_run(self.root, "b", resolved=["r__r-2"], model="other")
        with self.assertRaisesRegex(ValueError, "models"):
            self.read()
        self.assertEqual(list(self.read(model="other").outcomes), ["r__r-2"])

    def test_gold_controls_and_merged_summaries_are_ignored(self):
        scorer_run(self.root, "g", resolved=["r__r-1"], model="gold")
        write(self.root / "merged.json", json.dumps({"resolved_ids": ["r__r-9"]}))
        scorer_run(self.root, "a", unresolved=["r__r-1"])
        self.assertEqual(self.read().outcomes, {"r__r-1": "unresolved"})

    def test_an_unknown_report_schema_is_refused(self):
        run = scorer_run(self.root, "a", resolved=["r__r-1"])
        path = run / "nanna.a.json"
        value = json.loads(path.read_text())
        path.write_text(json.dumps({**value, "schema_version": 9}))
        with self.assertRaisesRegex(ValueError, "schema"):
            self.read()

    def test_directories_without_a_report_are_refused(self):
        with self.assertRaisesRegex(ValueError, "no scorer report"):
            self.read()

    def test_audit_flags_are_combined(self):
        import scores

        one = write(
            self.root / "a.json",
            json.dumps(
                {"official_resolved": 2, "flagged": {"r__r-1": ["marker_anomaly"]}}
            ),
        )
        two = write(
            self.root / "b.json",
            json.dumps({"official_resolved": 1, "flagged": {}}),
        )
        self.assertEqual(
            scores.read_audits([one, two]), (3, {"r__r-1": ["marker_anomaly"]})
        )

    def test_image_pull_times_are_keyed_by_instance(self):
        import scores

        path = write(
            self.root / "pull.tsv",
            "image\twall_s\tuser_images_bytes_after\n"
            "docker.io/swebench/sweb.eval.x86_64.pytest-dev_1776_pytest-10051:latest"
            "\t150.5\t900\n",
        )
        self.assertEqual(
            scores.read_pulls([path]), ({"pytest-dev__pytest-10051": 150.5}, 900)
        )

    def test_the_latest_harness_state_wins(self):
        import os

        import scores

        old, new = self.root / "old", self.root / "new"
        harness_state(old, "r__r-1", status="infra_failure", patch=None)
        harness_state(new, "r__r-1", patch="  \n")
        os.utime(old / "state" / "r__r-1.json", (1, 1))
        found = scores.read_states([new, old])["r__r-1"]
        self.assertEqual((found["status"], found["patch_empty"]), ("completed_diff", True))


if __name__ == "__main__":
    unittest.main()
