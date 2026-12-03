import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import PACKAGE, TempCase, compact, message

import analyze
import transcript

SENTINEL = "GOLD_SENTINEL_9f3a"


def call(name, **arguments):
    return {"function": {"name": name, "arguments": arguments}}


class RunCase(TempCase):
    def setUp(self):
        super().setUp()
        self.run_dir = self.root / "run"
        self.run_dir.mkdir()
        (self.run_dir / "run.json").write_text("{}")
        self.rows = []

    def gold(self, instance):
        self.rows.append(
            {
                "instance_id": instance,
                "patch": f"diff --git a/pkg/core.py b/pkg/core.py\n+{SENTINEL}\n",
                "test_patch": SENTINEL,
                "FAIL_TO_PASS": json.dumps([SENTINEL]),
            }
        )

    def attempt(
        self,
        instance,
        turns=(),
        number=1,
        finish="agent_finished",
        patch=None,
        report=None,
        state=None,
        context_length=None,
        prompt_tokens=None,
        prompt=None,
    ):
        if instance not in {r["instance_id"] for r in self.rows}:
            self.gold(instance)
        path = self.run_dir / instance / f"attempt-{number:03d}"
        path.mkdir(parents=True)
        (path / "attempt.json").write_text(
            json.dumps(
                {
                    "instance_id": instance,
                    "started_at": number,
                    "argv": ["agent", "--prompt", prompt] if prompt else [],
                }
            )
        )
        if finish:
            (path / "finish.json").write_text(
                json.dumps(
                    {
                        "terminal_reason": finish,
                        "wall_s": 9,
                        "context_length": context_length,
                    }
                )
            )
        log = transcript.EventLog(path / "transcript.jsonl")
        encoder = transcript.RequestEncoder()
        history = [message("user", "fix")]
        for seq, (calls, results) in enumerate(turns):
            body = compact({"model": "m", "messages": history, "stream": False})
            log.append(
                {
                    "event": "request",
                    "seq": seq,
                    "path": "/api/chat",
                    **encoder.encode(seq, body),
                }
            )
            reply = message("assistant", f"turn {seq}", tool_calls=list(calls))
            count = prompt_tokens[seq] if prompt_tokens else 100 + seq
            log.append(
                {
                    "event": "response",
                    "seq": seq,
                    "status": 200,
                    "chunked": False,
                    "elapsed_s": float(seq + 1),
                    "metrics": {"prompt_eval_count": count, "eval_count": 5},
                    "body": json.dumps({"message": reply, "done": True}),
                }
            )
            history = history + [reply] + [message("tool", r) for r in results]
        if patch is not None:
            (path / "patch.diff").write_text(patch)
        if report is not None:
            scored = path / "scorer" / "r__m"
            scored.mkdir(parents=True)
            (scored / "report.json").write_text(json.dumps({instance: report}))
        if state is not None:
            (path / "harness").mkdir()
            (path / "harness" / "state.json").write_text(json.dumps(state))
        return path

    def features(self, instance):
        return {f["instance_id"]: f for f in analyze.collect(self.run_dir, self.rows)}[
            instance
        ]


def report(resolved, f2p_ok=0, f2p_bad=1, p2p_bad=0, applied=True):
    names = lambda n: [f"t{i}" for i in range(n)]
    return {
        "resolved": resolved,
        "patch_successfully_applied": applied,
        "tests_status": {
            "FAIL_TO_PASS": {"success": names(f2p_ok), "failure": names(f2p_bad)},
            "PASS_TO_PASS": {"success": names(3), "failure": names(p2p_bad)},
        },
    }


PATCH = "diff --git a/pkg/core.py b/pkg/core.py\n--- a/pkg/core.py\n+++ b/pkg/core.py\n+x\n"


class Features(RunCase):
    def test_turns_tools_errors_and_repeats(self):
        read = call("read_file", path="a")
        self.attempt(
            "r__r-1",
            turns=[
                ([read], ["Error: Execution failed: no such file"]),
                ([read], ["Error: Execution failed: no such file"]),
                ([read, call("run_command", command="x")], [
                    "Error: Invalid arguments: bad",
                    '{"stderr":"boom","stdout":"","success":false}',
                ]),
                ([call("write_file", path="pkg/core.py", content="x")], ['{"success":true}']),
                ([], []),
            ],
            patch=PATCH,
            report=report(False, f2p_ok=1, f2p_bad=1),
        )
        found = self.features("r__r-1")
        self.assertEqual(found["turns"], 5)
        self.assertEqual(found["tool_calls"], {"read_file": 3, "run_command": 1, "write_file": 1})
        self.assertEqual(found["tool_errors"], {"execution_failed": 2, "invalid_arguments": 1})
        self.assertEqual(found["command_failures"], 1)
        self.assertEqual((found["repeated_calls"], found["max_identical_calls"]), (2, 3))
        self.assertEqual(found["files_written"], ["pkg/core.py"])
        self.assertEqual(found["files_in_patch"], ["pkg/core.py"])
        self.assertEqual(found["gold_files_touched"], 1)
        self.assertEqual(found["patch"], "nonempty")
        self.assertIs(found["patch_applies"], True)
        self.assertIs(found["resolved"], False)
        self.assertEqual(found["tests"], "fail_to_pass_partial")
        self.assertEqual(found["fail_to_pass"], {"passed": 1, "failed": 1})
        self.assertEqual((found["turn_seconds_median"], found["turn_seconds_max"]), (3.0, 5.0))
        self.assertEqual(found["context_overflow"], "no")

    def test_test_outcome_patterns(self):
        cases = {
            "r__r-1": (report(False, 0, 2), "fail_to_pass_none"),
            "r__r-2": (report(False, 2, 0, p2p_bad=1), "pass_to_pass_broken"),
            "r__r-3": (report(True, 2, 0), "all_passed"),
            "r__r-4": (report(False, 0, 0, applied=False), "patch_not_applied"),
            "r__r-5": (None, "not_scored"),
        }
        for instance, (given, _) in cases.items():
            self.attempt(instance, patch=PATCH, report=given)
        for instance, (_, expected) in cases.items():
            self.assertEqual(self.features(instance)["tests"], expected, instance)

    def test_a_killed_attempt_uses_the_harness_reason(self):
        self.attempt(
            "r__r-1",
            finish=None,
            turns=[([call("read_file", path="a")], ["x"])],
            state={"status": "completed_diff", "terminal_reason": "timeout", "diff_path": None},
        )
        self.attempt("r__r-2", finish=None)
        self.assertEqual(self.features("r__r-1")["terminal_reason"], "timeout")
        self.assertEqual(self.features("r__r-2")["terminal_reason"], "killed_before_finish")

    def test_the_latest_attempt_is_analysed_and_all_are_counted(self):
        self.attempt("r__r-1", number=1, finish="model_error")
        self.attempt("r__r-1", number=2, finish="iteration_limit", patch="")
        found = self.features("r__r-1")
        self.assertEqual((found["attempts"], found["terminal_reason"], found["patch"]),
                         (2, "iteration_limit", "empty"))
        self.assertTrue(found["transcript"].endswith("attempt-002/transcript.jsonl"))

    def test_a_task_prompt_missing_from_every_request_is_flagged(self):
        turn = ([], [])
        self.attempt("r__r-1", turns=[turn], prompt="fix")
        self.attempt("r__r-2", turns=[turn], prompt="the widget is broken")
        self.attempt("r__r-3", turns=[turn])
        self.assertEqual(
            [self.features(f"r__r-{n}")["prompt_sent"] for n in (1, 2, 3)],
            [True, False, None],
        )
        found = analyze.collect(self.run_dir, self.rows)
        text = analyze.render(found, self.run_dir, [])
        self.assertIn("task prompt never sent to the model: 1", text)
        self.assertIn(False, [c["signature"]["prompt_sent"] for c in analyze.cluster(found)])

    def test_a_harness_timeout_without_a_terminal_reason_field(self):
        self.attempt(
            "r__r-1",
            finish=None,
            state={"status": "agent_error", "error": "agent timeout after 1800s"},
        )
        self.assertEqual(self.features("r__r-1")["terminal_reason"], "timeout")

    def test_context_overflow_signals(self):
        turn = ([call("read_file", path="a")], ["y" * 40])
        self.attempt("r__r-1", turns=[turn] * 3, prompt_tokens=[900, 4000, 200])
        self.attempt("r__r-2", turns=[turn] * 2, prompt_tokens=[100, 4096], context_length=4096)
        self.attempt("r__r-3", turns=[([], [])], context_length=1)
        self.assertEqual(self.features("r__r-1")["context_overflow"], "suspected")
        self.assertEqual(self.features("r__r-1")["prompt_token_drops"], 1)
        self.assertEqual(self.features("r__r-2")["context_overflow"], "suspected")
        self.assertEqual(self.features("r__r-3")["context_overflow"], "suspected")

    def test_an_unreadable_transcript_does_not_stop_the_analysis(self):
        path = self.attempt("r__r-1")
        (path / "transcript.jsonl").write_bytes(b"{bad\n{}\n")
        self.assertIs(self.features("r__r-1")["transcript_incomplete"], True)


class Report(RunCase):
    def build(self):
        loop = ([call("read_file", path="a")], ["Error: Execution failed: nope"])
        for number in (3, 1, 2):
            self.attempt(f"r__r-{number}", turns=[loop] * (number + 2), finish="iteration_limit", patch="")
        self.attempt("s__s-1", patch=PATCH, report=report(False))
        self.attempt("s__s-2", patch=PATCH, report=report(True, 1, 0))
        self.gold("z__z-9")
        self.dataset = self.root / "gold.jsonl"
        self.dataset.write_text("".join(json.dumps(r) + "\n" for r in self.rows))
        self.manifest = self.root / "manifest.json"
        self.manifest.write_text(json.dumps({"instance_ids": [r["instance_id"] for r in self.rows]}))

    def analyze(self, out, *extra):
        return subprocess.run(
            [sys.executable, "-I", str(PACKAGE / "analyze.py"), "--run", str(self.run_dir),
             "--dataset", str(self.dataset), "--manifest", str(self.manifest), "--out", str(out), *extra],
            capture_output=True, text=True, timeout=60,
        )

    def test_clusters_and_representatives(self):
        self.build()
        out = self.root / "out"
        result = self.analyze(out)
        self.assertEqual(result.returncode, 0, result.stderr)
        clusters = json.loads((out / "clusters.json").read_text())
        self.assertEqual([c["size"] for c in clusters], [3, 1])
        self.assertEqual(clusters[0]["signature"]["outcome"], "unresolved")
        self.assertEqual(clusters[0]["instances"], ["r__r-1", "r__r-2", "r__r-3"])
        self.assertEqual(clusters[0]["representative"], "r__r-2")
        self.assertEqual(clusters[0]["signature"]["terminal_reason"], "iteration_limit")
        self.assertEqual(clusters[0]["signature"]["dominant_tool_error"], "execution_failed")
        self.assertIs(clusters[0]["signature"]["repeating"], True)
        text = (out / "report.md").read_text()
        self.assertIn("attempted: 5", text)
        self.assertIn("resolved: 1", text)
        self.assertIn("unresolved: 4", text)
        self.assertIn("not scored: 0", text)
        self.assertIn("never attempted: 1", text)
        self.assertIn("z__z-9", text)
        self.assertIn("r__r-2/attempt-001/transcript.jsonl", text)
        self.assertEqual(len((out / "features.jsonl").read_text().splitlines()), 5)

    def test_unidentified_attempts_are_listed_but_not_counted(self):
        self.build()
        self.attempt("unidentified-0123456789ab", finish="iteration_limit", patch="")
        out = self.root / "out"
        self.assertEqual(self.analyze(out).returncode, 0)
        text = (out / "report.md").read_text()
        self.assertIn("attempted: 5\n", text)
        self.assertIn("unresolved: 4\n", text)
        self.assertIn("unidentified attempts (not counted): 1", text)
        self.assertIn("unidentified-0123456789ab/attempt-001/transcript.jsonl", text)
        clusters = json.loads((out / "clusters.json").read_text())
        self.assertEqual(sum(c["size"] for c in clusters), 4)

    def test_unlinked_output_is_never_an_attempt(self):
        self.build()
        unlinked = self.run_dir / "z__z-9" / "unlinked"
        (unlinked / "scorer" / "r__m").mkdir(parents=True)
        (unlinked / "scorer" / "r__m" / "report.json").write_text(json.dumps({"z__z-9": report(True, 1, 0)}))
        (unlinked / "harness").mkdir()
        (unlinked / "harness" / "state.json").write_text(
            json.dumps({"status": "materialize_error", "error": "clone failed"})
        )
        out = self.root / "out"
        self.assertEqual(self.analyze(out).returncode, 0)
        text = (out / "report.md").read_text()
        for line in ("attempted: 5\n", "resolved: 1\n", "never attempted: 1\n"):
            self.assertIn(line, text)
        self.assertIn("## Harness state without an agent attempt\n\n~~~text\n- z__z-9: materialize_error", text)
        self.assertEqual(len((out / "features.jsonl").read_text().splitlines()), 5)

    def test_incomplete_transcripts_are_reported(self):
        self.build()
        (self.run_dir / "s__s-1" / "attempt-001" / "transcript.jsonl.incomplete").write_bytes(b"")
        out = self.root / "out"
        self.assertEqual(self.analyze(out).returncode, 0)
        text = (out / "report.md").read_text()
        self.assertIn("incomplete transcripts: 1\n", text)
        self.assertIn("## Incomplete transcripts\n\n- s__s-1: `s__s-1/attempt-001/transcript.jsonl`", text)

    def test_output_is_deterministic(self):
        self.build()
        self.analyze(self.root / "a")
        self.analyze(self.root / "b")
        for name in ("clusters.json", "report.md", "features.jsonl"):
            self.assertEqual((self.root / "a" / name).read_bytes(), (self.root / "b" / name).read_bytes())

    def test_gold_content_is_never_written(self):
        self.build()
        out = self.root / "out"
        self.assertEqual(self.analyze(out).returncode, 0)
        for path in self.root.rglob("*"):
            if path.is_file() and path != self.dataset:
                self.assertNotIn(SENTINEL, path.read_text(errors="replace"), path)

    def test_an_existing_output_directory_is_refused(self):
        self.build()
        out = self.root / "out"
        out.mkdir()
        self.assertNotEqual(self.analyze(out).returncode, 0)

    def test_transcript_text_cannot_break_out_of_its_fence(self):
        turn = ([call("read_file", path="~~~~~~")], ["~~~~~~~\n# injected"])
        self.attempt("r__r-1", turns=[turn, turn], finish="iteration_limit")
        text = analyze.render(analyze.collect(self.run_dir, self.rows), self.run_dir, [])
        fence = "~" * 8
        self.assertEqual(text.count("\n" + fence), 2)



class TurnLimit(RunCase):
    def hit(self):
        path = self.attempt(
            "r__r-1",
            finish="max_iterations",
            patch="diff --git a/pkg/core.py b/pkg/core.py\n+x\n",
            report=report(True, f2p_ok=1, f2p_bad=0),
        )
        (path / "agent_report.json").write_text(
            json.dumps(
                {
                    "iterations": 200,
                    "terminal_reason": "max_iterations",
                    "limits": {"max_iterations": 200},
                }
            )
        )
        (path / "agent_transcript.jsonl").write_text(
            json.dumps(
                {"event": "tool_call", "iteration": 150, "name": "edit_file", "ok": True}
            )
            + "\n"
        )

    def render(self):
        return analyze.render(
            analyze.collect(self.run_dir, self.rows), self.run_dir, []
        )

    def test_features_carry_the_turn_limit_facts(self):
        self.hit()
        found = self.features("r__r-1")
        self.assertEqual(
            {
                key: found[key]
                for key in (
                    "turns_used",
                    "turn_limit",
                    "hit_turn_limit",
                    "turn_limit_wall_s",
                    "last_edit_turn",
                    "ended_by_time",
                    "resolved",
                )
            },
            {
                "turns_used": 200,
                "turn_limit": 200,
                "hit_turn_limit": True,
                "turn_limit_wall_s": 9,
                "last_edit_turn": 150,
                "ended_by_time": False,
                "resolved": True,
            },
        )

    def test_the_report_summarises_the_limit_and_lists_every_instance(self):
        self.hit()
        self.attempt("r__r-2", finish="timeout", patch="")
        markdown = self.render()
        self.assertIn("## Turn limit", markdown)
        self.assertIn("- turn limit: 200", markdown)
        self.assertIn("- hit the turn limit: 1 of 1", markdown)
        self.assertIn("- resolved among hits: 1 of 1 judged", markdown)
        self.assertIn("- resolved among the others: 0 of 0 judged", markdown)
        self.assertIn("- ended by time rather than turns: 1 (r__r-2)", markdown)
        self.assertIn(
            "| r__r-1 | 200 | 200 | yes | 9 | nonempty | yes | 150 | no |", markdown
        )

    def test_an_earlier_attempt_ended_by_time_is_still_reported(self):
        self.attempt("r__r-1", number=1, finish="model_request_timeout")
        self.attempt("r__r-1", number=2, finish="completed")
        markdown = self.render()
        self.assertIn("- ended by time rather than turns: 1 (r__r-1)", markdown)


if __name__ == "__main__":
    unittest.main()
