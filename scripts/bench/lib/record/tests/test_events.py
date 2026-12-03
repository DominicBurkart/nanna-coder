import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_analyze import RunCase, call

import analyze

EVENTS = [
    {"seq": 1, "ts_ms": 1, "event": "run_start", "unheard_of": {"a": 1}},
    {"seq": 2, "ts_ms": 2, "event": "model_retry", "iteration": 1, "attempt": 1, "error": "connection reset"},
    {"seq": 3, "ts_ms": 3, "event": "model_retry", "iteration": 1, "attempt": 2, "error": "HTTP 500"},
    {"seq": 4, "ts_ms": 4, "event": "truncated_reply", "iteration": 2, "reason": "length", "consecutive": 1},
    {"seq": 5, "ts_ms": 5, "event": "nudge", "iteration": 2},
    {"seq": 6, "ts_ms": 6, "event": "truncated_reply", "iteration": 3, "reason": "empty", "consecutive": 2},
    {"seq": 7, "ts_ms": 7, "event": "nudge", "iteration": 3},
    {"seq": 8, "ts_ms": 8, "event": "something_new", "x": 1},
]


class AgentEvents(RunCase):
    def agent_log(self, instance, events, number=1, tail=""):
        path = self.attempt(instance, number=number, finish="completed", patch="")
        (path / "agent_transcript.jsonl").write_text("".join(json.dumps(e) + "\n" for e in events) + tail)
        return path

    def collected(self):
        return {f["instance_id"]: f for f in analyze.collect(self.run_dir, self.rows)}

    def test_retries_truncations_and_nudges_are_counted(self):
        self.agent_log("r__r-1", EVENTS)
        found = self.collected()["r__r-1"]
        self.assertEqual(
            found["agent_events"],
            {"model_retry": 2, "nudge": 2, "run_start": 1, "something_new": 1, "truncated_reply": 2},
        )
        self.assertEqual(found["model_retries"], 2)
        self.assertEqual(found["truncated_replies"], {"empty": 1, "length": 1})
        self.assertIs(found["run_ended"], False)

    def test_a_torn_or_foreign_line_is_ignored(self):
        self.agent_log("r__r-1", [{"seq": 1, "event": "run_end"}], tail='[1]\n{"event": 5}\n{"seq": 2, "eve')
        found = self.collected()["r__r-1"]
        self.assertEqual((found["agent_events"], found["run_ended"]), ({"run_end": 1}, True))

    def test_an_attempt_without_an_agent_transcript_has_unknown_counts(self):
        self.attempt("r__r-1", patch="")
        found = self.collected()["r__r-1"]
        self.assertEqual(
            (found["agent_events"], found["model_retries"], found["truncated_replies"], found["run_ended"]),
            (None, None, None, None),
        )

    def test_the_report_totals_every_attempt(self):
        self.agent_log("r__r-1", EVENTS)
        self.agent_log("r__r-1", EVENTS, number=2)
        self.agent_log("r__r-2", EVENTS[:2])
        text = analyze.render(list(self.collected().values()), self.run_dir, [])
        self.assertIn("model retries: 5, truncated replies: 4, nudges: 4", text)


class ToolResultsOfTheTypedTools(RunCase):
    def test_plain_text_errors_and_replace_writes_are_recognised(self):
        replace = call("replace", path="pkg/core.py", old="a", new="b")
        self.attempt(
            "r__r-1",
            turns=[
                ([call("read_file", path="x")], ["error not_found: x does not exist\nhint: list it"]),
                ([replace], ["error ambiguous_match: 2 occurrences"]),
                ([replace], ["ok\nreplaced: 1"]),
                ([call("read_file", path="y")], ["error: this is file content\n"]),
                ([], []),
            ],
        )
        found = analyze.collect(self.run_dir, self.rows)[0]
        self.assertEqual(found["tool_errors"], {"ambiguous_match": 1, "not_found": 1})
        self.assertEqual(found["files_written"], ["pkg/core.py"])


def load_tests(loader, tests, pattern):
    inherited = set(loader.getTestCaseNames(RunCase))
    return unittest.TestSuite(
        case(n)
        for case in (AgentEvents, ToolResultsOfTheTypedTools)
        for n in loader.getTestCaseNames(case)
        if n not in inherited
    )


if __name__ == "__main__":
    unittest.main()
