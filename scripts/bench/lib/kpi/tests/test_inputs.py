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
                "model_retries_count": 0,
                "model_retry_pause_s": 0,
                "truncated_replies_count": 0,
                "truncated_length_count": 0,
                "truncated_empty_count": 0,
                "nudges_count": 0,
                "prompt_tokens": 10,
                "completion_tokens": 2,
                "total_tokens": 12,
            },
        )

    def test_a_missing_run_end_means_the_agent_was_killed(self):
        found = self.read({"type": "run_start"}, tail='{"type":"run_')
        self.assertEqual(found["agent_run_end"], False)
        self.assertNotIn("turns", found)

    def test_retries_cut_off_replies_and_nudges_are_counted(self):
        found = self.read(
            {"seq": 0, "ts_ms": 1, "event": "model_retry", "pause_secs": 2},
            {"event": "model_retry", "pause_secs": 4, "unforeseen": 1},
            {"event": "model_retry"},
            {"event": "truncated_reply", "reason": "length"},
            {"event": "truncated_reply", "reason": "empty"},
            {"event": "truncated_reply", "reason": "other"},
            {"event": "nudge"},
        )
        self.assertEqual(
            {k: v for k, v in found.items() if k != "agent_run_end"},
            {
                "model_retries_count": 3,
                "model_retry_pause_s": 6,
                "truncated_replies_count": 3,
                "truncated_length_count": 1,
                "truncated_empty_count": 1,
                "nudges_count": 1,
            },
        )

    def test_retry_limits_come_from_the_report_and_may_be_null(self):
        import agent_report

        found = agent_report.read(
            json.dumps(
                {"limits": {"model_retries": 3, "model_connection_retries": 10}}
            )
        )
        self.assertEqual(
            found,
            {"limit_model_retries": 3, "limit_model_connection_retries": 10},
        )
        self.assertEqual(agent_report.read(b'{"limits": null}'), {})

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
            (found.agent_log["turns"], found.recorder_infrastructure_failure),
            (1, True),
        )

    def test_the_proxys_waits_for_the_model_server_are_counted(self):
        path = attempt(self.root, "r__r-1", 100, 30, requests=[(101, 110)])
        with open(path / "transcript.jsonl", "a") as handle:
            for pause in (1, 2):
                handle.write(
                    json.dumps({"t": 105, "event": "upstream_retry", "pause_s": pause})
                    + "\n"
                )
        found = self.load()[0][0]
        self.assertEqual(found.upstream_retries, (2, 3))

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

    def history(self, found, instance="r__r-1"):
        return [(s.run, s.outcome, s.superseded) for s in found.history[instance]]

    def test_the_latest_scoring_wins_and_the_earlier_one_is_kept(self):
        scorer_run(self.root, "pilot-001", unresolved=["r__r-1"], seconds=10)
        scorer_run(self.root, "pilot-002", resolved=["r__r-1"], seconds=30)
        found = self.read()
        self.assertEqual(found.outcomes, {"r__r-1": "resolved"})
        self.assertEqual(
            self.history(found),
            [("pilot-001", "unresolved", True), ("pilot-002", "resolved", False)],
        )
        self.assertAlmostEqual(found.score_s["r__r-1"], 30.5)
        self.assertAlmostEqual(found.total_s, 41.0)

    def test_batch_numbers_order_the_runs_and_not_their_names_or_logs(self):
        scorer_run(self.root, "pilot-1000", resolved=["r__r-1"], hour=10)
        scorer_run(self.root, "pilot-999", unresolved=["r__r-1"], hour=12)
        self.assertEqual(self.read().outcomes, {"r__r-1": "resolved"})

    def test_runs_without_a_shared_numbering_are_ordered_by_their_logs(self):
        scorer_run(self.root, "redo", resolved=["r__r-1"], hour=12)
        scorer_run(self.root, "pilot-001", unresolved=["r__r-1"], hour=10)
        self.assertEqual(self.read().outcomes, {"r__r-1": "resolved"})

    def test_scorings_that_cannot_be_ordered_are_refused(self):
        scorer_run(self.root, "a", resolved=["r__r-1"])
        scorer_run(self.root, "b", unresolved=["r__r-1"])
        with self.assertRaisesRegex(ValueError, "order"):
            self.read()

    def test_a_clean_rescore_replaces_a_flagged_failure(self):
        scorer_run(
            self.root, "pilot-001", unresolved=["r__r-1"], infra=["r__r-1"]
        )
        scorer_run(self.root, "pilot-002", resolved=["r__r-1"])
        found = self.read()
        self.assertEqual(found.outcomes, {"r__r-1": "resolved"})
        self.assertEqual(
            self.history(found)[0],
            ("pilot-001", "scorer_infra_failure", True),
        )

    def test_a_later_flagged_run_of_the_same_patch_does_not_undo_a_verdict(self):
        scorer_run(self.root, "pilot-001", resolved=["r__r-1"])
        scorer_run(self.root, "pilot-002", ambiguous=["r__r-1"])
        found = self.read()
        self.assertEqual(found.outcomes, {"r__r-1": "resolved"})
        self.assertEqual(
            self.history(found),
            [
                ("pilot-001", "resolved", False),
                ("pilot-002", "scorer_ambiguous_failure", True),
            ],
        )

    def test_a_verdict_on_an_older_patch_does_not_count(self):
        scorer_run(self.root, "pilot-001", resolved=["r__r-1"])
        scorer_run(
            self.root,
            "pilot-002",
            infra=["r__r-1"],
            patches={"r__r-1": "diff --git a/y b/y\n"},
        )
        found = self.read()
        self.assertEqual(found.outcomes, {"r__r-1": "scorer_infra_failure"})
        self.assertEqual(found.patches["r__r-1"], b"diff --git a/y b/y\n")

    def test_flagged_ids_are_not_verdicts_and_infrastructure_comes_first(self):
        scorer_run(
            self.root,
            "pilot-001",
            error=["r__r-1"],
            infra=["r__r-1"],
            ambiguous=["r__r-1", "r__r-2"],
        )
        self.assertEqual(
            self.read().outcomes,
            {
                "r__r-1": "scorer_infra_failure",
                "r__r-2": "scorer_ambiguous_failure",
            },
        )

    def test_ambiguous_verdicts_count_only_when_accepted(self):
        scorer_run(
            self.root,
            "pilot-001",
            resolved=["r__r-1", "r__r-2"],
            ambiguous=["r__r-1"],
            infra=["r__r-2"],
        )
        found = self.read(accept_ambiguous=True)
        self.assertEqual(
            found.outcomes,
            {"r__r-1": "resolved", "r__r-2": "scorer_infra_failure"},
        )
        self.assertEqual(found.accepted_ambiguous, {"r__r-1"})

    def test_failed_batches_and_adapter_inputs_are_left_out(self):
        scorer_run(self.root, "pilot-001", unresolved=["r__r-1"])
        failed = scorer_run(self.root, "pilot-002", resolved=["r__r-1"])
        failed.rename(self.root / "failed-pilot-002")
        write(self.root / "finalize-inputs" / "pilot-002.predictions.jsonl", "{}\n")
        found = self.read()
        self.assertEqual((found.model, found.outcomes), ("nanna", {"r__r-1": "unresolved"}))

    def test_a_model_name_with_a_slash_finds_its_logs(self):
        scorer_run(self.root, "pilot-001", resolved=["r__r-1"], model="org/m")
        report = self.root / "pilot-001"
        (report / "org").mkdir(exist_ok=True)
        (report / "org" / "m.pilot-001.json").rename(report / "org__m.pilot-001.json")
        self.assertIn("r__r-1", self.read().patches)

    def test_one_report_naming_an_id_in_two_categories_is_refused(self):
        scorer_run(self.root, "a", resolved=["r__r-1"], unresolved=["r__r-1"])
        with self.assertRaisesRegex(ValueError, "two categories"):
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

    def test_harness_state_counters_are_read_when_present(self):
        import scores

        harness_state(self.root / "s", "r__r-1", infra_failures=2, agent_attempts=3)
        harness_state(self.root / "s", "r__r-2")
        found = scores.read_states([self.root / "s"])
        self.assertEqual(
            (found["r__r-1"]["infra_failures"], found["r__r-1"]["agent_attempts"]),
            (2, 3),
        )
        self.assertIsNone(found["r__r-2"]["infra_failures"])


if __name__ == "__main__":
    unittest.main()
