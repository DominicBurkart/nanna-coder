import hashlib
import json
import os
import signal
import subprocess
import sys
import time
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import PACKAGE, FakeOllama, FakePodman, TempCase, clean_env

import archive
import record
import transcript

IID = "repo__repo-1"
PROMPT = "Widgets break.\nPlease fix é."

FAKE_NANNA = r"""
import json, os, sys, time, urllib.request
args = sys.argv[1:]
if args[:1] != ["agent"]:
    print("passthrough " + " ".join(args))
    sys.exit(0)
if "--help" in args:
    print("--model-timeout-secs --transcript-jsonl")
    sys.exit(0)
opt = lambda name: args[args.index(name) + 1]
mode = os.path.basename(opt("--work-dir"))
url = opt("--ollama-url")
body = json.dumps({"model": opt("--model"), "messages": [{"role": "user", "content": opt("--prompt")}], "stream": False}).encode()
urllib.request.urlopen(urllib.request.Request(url + "/api/chat", data=body), timeout=30).read()
print("working")
if mode == "iterations":
    print("nanna: agent error: Maximum iterations exceeded after 100 iterations", file=sys.stderr)
    sys.exit(2)
if mode == "hang":
    open(os.path.join(opt("--work-dir"), "pid"), "w").write(str(os.getpid()))
    time.sleep(60)
open(opt("--output-json"), "w").write(json.dumps({"task_completed": True, "iterations": 1, "argv": args}))
"""


class Layout(TempCase):
    def test_default_root_is_under_xdg_data_home(self):
        self.assertEqual(
            archive.default_root({"XDG_DATA_HOME": "/data", "HOME": "/h"}),
            Path("/data/nanna-swebench-runs"),
        )
        self.assertEqual(
            archive.default_root({"HOME": "/h"}),
            Path("/h/.local/share/nanna-swebench-runs"),
        )

    def test_scenario_directory_follows_issue_129(self):
        self.assertEqual(
            archive.scenario_dir(self.root, "abc", "lite", "nanna__host"),
            self.root / "abc" / "lite" / "nanna__host",
        )

    def test_path_components_cannot_escape(self):
        for bad in ("..", ".", "", "a/b"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                archive.scenario_dir(self.root, "abc", bad, "s")

    def test_attempts_are_numbered_and_never_reused(self):
        first = archive.new_attempt(self.root / "i")
        second = archive.new_attempt(self.root / "i")
        self.assertEqual((first.name, second.name), ("attempt-001", "attempt-002"))

    def test_write_new_never_overwrites(self):
        a = archive.write_new(self.root, "state.json", b"1")
        self.assertEqual(archive.write_new(self.root, "state.json", b"1"), a)
        b = archive.write_new(self.root, "state.json", b"2")
        self.assertEqual(b.name, "state-2.json")
        self.assertEqual(a.read_bytes(), b"1")
        self.assertEqual(archive.write_new(self.root, "state.json", b"2"), b)


class Classification(unittest.TestCase):
    def test_terminal_reasons(self):
        done = {"task_completed": True}
        error = "nanna: agent error: "
        cases = [
            (0, "", done, "agent_finished"),
            (0, "", None, "no_report"),
            (2, error + "Maximum iterations exceeded after 100 iterations", None, "iteration_limit"),
            (2, error + "Agent state error: action review escalated `x`; see", None, "action_escalated"),
            (2, error + "Agent state error: LLM call failed: Service unavailable: Request timeout", None, "model_request_timeout"),
            (2, error + "Agent state error: LLM call failed: boom", None, "model_error"),
            (2, error + "something else", None, "agent_error"),
            (2, "error: unexpected argument", None, "cli_error"),
            (3, "nanna: pod ensure failed: x", None, "pod_failure"),
            (-9, "", None, "signal_SIGKILL"),
            (101, "panicked", None, "exit_101"),
        ]
        for code, stderr, report, expected in cases:
            with self.subTest(expected=expected):
                self.assertEqual(archive.classify_exit(code, "noise\n" + stderr, report), expected)


class PrepareMetadata(TempCase):
    def prepare(self, *extra):
        fake = FakeOllama()
        self.addCleanup(fake.close)
        binary = self.root / "nanna-real"
        binary.write_text(f"#!{sys.executable}\n{FAKE_NANNA}")
        binary.chmod(0o755)
        data = self.root / "data.jsonl"
        data.write_text("{}\n")
        with unittest.mock.patch.object(record.preflight, "check"):
            record.main(
                [
                    "prepare",
                    "--out",
                    str(self.root / "shim"),
                    "--real-bin",
                    str(binary),
                    "--commit",
                    "abc",
                    "--bench",
                    "b",
                    "--scenario",
                    "s",
                    "--model",
                    "m:1",
                    "--upstream",
                    fake.url,
                    "--dataset",
                    str(data),
                    "--dataset-id",
                    "d",
                    "--dataset-revision",
                    "r",
                    "--root",
                    str(self.root / "archive"),
                    *FakePodman(self.root).prepare_args(),
                    *extra,
                ]
            )
        manifest = json.loads(
            (self.root / "archive" / "abc" / "b" / "s" / "run.json").read_text()
        )
        return [(r["method"], r["path"]) for r in fake.requests], manifest

    def test_without_model_parameters_only_get_requests_are_sent(self):
        sent, manifest = self.prepare("--no-model-parameters")
        self.assertEqual(sorted(sent), [("GET", "/api/tags"), ("GET", "/api/version")])
        self.assertEqual(manifest["model_digest"], "d1g")
        self.assertEqual(manifest["ollama_version"], "0.0.test")
        self.assertIsNone(manifest["model_parameters"])

    def test_by_default_the_model_parameters_are_recorded(self):
        sent, manifest = self.prepare()
        self.assertIn(("POST", "/api/show"), sent)
        self.assertEqual(manifest["model_parameters"], "num_ctx 4096")


class Wrapper(TempCase):
    def setUp(self):
        super().setUp()
        self.fake = FakeOllama()
        self.addCleanup(self.fake.close)
        self.bin = self.root / "nanna-real"
        self.bin.write_text(f"#!{sys.executable}\n{FAKE_NANNA}")
        self.bin.chmod(0o755)
        self.dataset = self.root / "data.jsonl"
        self.dataset.write_text(
            json.dumps({"instance_id": IID, "problem_statement": PROMPT, "base_commit": "0" * 40}) + "\n"
        )
        self.shim_dir = self.root / "shim"
        self.runs = self.root / "runs"
        result = self.cli(
            "prepare", "--out", self.shim_dir, "--real-bin", self.bin, "--root", self.runs,
            "--commit", "c0ffee", "--bench", "swe-bench-lite", "--scenario", "nanna__laptop",
            "--dataset", self.dataset, "--dataset-id", "org/lite", "--dataset-revision", "rev1",
            "--upstream", self.fake.url, "--runner-timeout-secs", "86400", "--model", "m:1",
            *FakePodman(self.root).prepare_args(),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.shim = self.shim_dir / "nanna"
        self.scenario = self.runs / "c0ffee" / "swe-bench-lite" / "nanna__laptop"

    def cli(self, *args):
        return subprocess.run(
            [sys.executable, "-I", str(PACKAGE / "record.py"), *map(str, args)],
            capture_output=True, text=True, env=clean_env(), timeout=60,
        )

    def argv(self, mode, prompt=PROMPT, extra=()):
        work = self.root / mode
        work.mkdir(exist_ok=True)
        return [
            str(self.shim), "agent", "--prompt", prompt, "--model", "m:1",
            "--max-iterations", "100", "--work-dir", str(work),
            "--output-json", str(self.root / f"{mode}.report.json"), "--tools", *extra,
        ]

    def run_shim(self, mode, **kwargs):
        return subprocess.run(
            self.argv(mode, **kwargs), capture_output=True, text=True, timeout=60,
            env={"PATH": os.environ["PATH"]},
        )

    def load(self, attempt, name):
        return json.loads((self.scenario / IID / attempt / name).read_text())

    def test_prepare_writes_a_run_manifest(self):
        manifest = json.loads((self.scenario / "run.json").read_text())
        self.assertEqual(manifest["commit"], "c0ffee")
        self.assertEqual(manifest["binary_sha256"], hashlib.sha256(self.bin.read_bytes()).hexdigest())
        self.assertEqual(manifest["dataset_revision"], "rev1")
        self.assertEqual(manifest["dataset_sha256"], hashlib.sha256(self.dataset.read_bytes()).hexdigest())
        self.assertEqual(manifest["runner_timeout_secs"], 86400)
        self.assertEqual(manifest["model_digest"], "d1g")

    def test_a_successful_run_is_archived_with_a_stripped_environment(self):
        result = self.run_shim("ok")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "working\n")
        attempt = self.scenario / IID / "attempt-001"
        self.assertEqual((attempt / "stdout.log").read_text(), "working\n")
        self.assertTrue((self.root / "ok.report.json").is_file())
        self.assertEqual(self.load("attempt-001", "agent_report.json")["iterations"], 1)
        start = self.load("attempt-001", "attempt.json")
        self.assertEqual(start["instance_id"], IID)
        self.assertEqual(start["argv"], self.argv("ok")[1:])
        self.assertEqual(start["model_digest"], "d1g")
        self.assertEqual(start["limits"]["max_iterations"], 100)
        self.assertEqual(start["limits"]["runner_timeout_secs"], 86400)
        finish = self.load("attempt-001", "finish.json")
        self.assertEqual(finish["terminal_reason"], "agent_finished")
        self.assertEqual(finish["context_length"], 4096)
        events = transcript.read_events(attempt / "transcript.jsonl")
        self.assertEqual(
            json.loads(transcript.reconstruct(events)[0].body)["messages"][0]["content"], PROMPT
        )
        passed = self.load("attempt-001", "agent_report.json")["argv"]
        original = self.argv("ok")[1:]
        index = passed.index("--ollama-url")
        passed = passed[:index] + passed[index + 2:]
        report = passed.index("--output-json") + 1
        self.assertEqual(os.path.basename(passed[report]), "report.json")
        passed[report] = original[report]
        self.assertEqual(passed, original)

    def test_an_existing_ollama_url_becomes_the_upstream(self):
        other = FakeOllama()
        self.addCleanup(other.close)
        result = self.run_shim("ok", extra=("--ollama-url", other.url))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.load("attempt-001", "attempt.json")["upstream"], other.url)
        self.assertIn("/api/chat", [r["path"] for r in other.requests])
        passed = self.load("attempt-001", "agent_report.json")["argv"]
        self.assertEqual(passed.count("--ollama-url"), 1)
        self.assertNotIn(other.url, passed)

    def test_failures_keep_their_exit_code_and_stderr_and_earlier_attempts(self):
        self.run_shim("ok")
        result = self.run_shim("iterations")
        self.assertEqual(result.returncode, 2)
        self.assertTrue(result.stderr.startswith("nanna: agent error: Maximum"), result.stderr)
        self.assertEqual(self.load("attempt-002", "finish.json")["terminal_reason"], "iteration_limit")
        self.assertEqual(self.load("attempt-001", "finish.json")["terminal_reason"], "agent_finished")

    def test_an_unknown_prompt_is_still_recorded(self):
        self.assertEqual(self.run_shim("ok", prompt="mystery").returncode, 0)
        digest = hashlib.sha256(b"mystery").hexdigest()[:12]
        self.assertTrue((self.scenario / f"unidentified-{digest}" / "attempt-001" / "finish.json").is_file())

    def test_a_prompt_with_appended_hints_is_identified(self):
        rows = [
            {"instance_id": IID, "problem_statement": PROMPT, "hints_text": "", "base_commit": "0" * 40},
            {"instance_id": "repo__repo-2", "problem_statement": "Gears slip.", "hints_text": "Look at é\nthe teeth.\n", "base_commit": "0" * 40},
        ]
        self.dataset.write_text("".join(json.dumps(r) + "\n" for r in rows))
        for prompt in ("Gears slip.\n\nHints:\nLook at é\nthe teeth.\n", "Gears slip."):
            self.assertEqual(self.run_shim("ok", prompt=prompt).returncode, 0)
        self.assertEqual(
            sorted(p.name for p in (self.scenario / "repo__repo-2").iterdir()),
            ["attempt-001", "attempt-002"],
        )
        self.assertEqual(list(self.scenario.glob("unidentified-*")), [])

    def test_only_the_exact_prompt_forms_are_identified(self):
        rows = [{"instance_id": IID, "problem_statement": PROMPT, "hints_text": "h", "base_commit": "0" * 40}]
        self.dataset.write_text("".join(json.dumps(r) + "\n" for r in rows))
        for prompt in (PROMPT + "\n\nHints:\nother", PROMPT + "\n\nHints:\nh\n", PROMPT + " more"):
            self.assertEqual(self.run_shim("ok", prompt=prompt).returncode, 0)
        self.assertEqual(len(list(self.scenario.glob("unidentified-*"))), 3)
        self.assertFalse((self.scenario / IID).exists())

    def test_other_subcommands_pass_straight_through(self):
        result = subprocess.run([str(self.shim), "models"], capture_output=True, text=True, timeout=30)
        self.assertEqual(result.stdout, "passthrough models\n")

    def test_killing_the_wrapper_kills_nanna_and_keeps_the_transcript(self):
        child = subprocess.Popen(self.argv("hang"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pid_file = self.root / "hang" / "pid"
        deadline = time.time() + 20
        while not (pid_file.exists() and pid_file.read_text()) and time.time() < deadline:
            time.sleep(0.05)
        nanna = int(pid_file.read_text())
        child.send_signal(signal.SIGKILL)
        child.wait()

        def alive():
            try:
                return Path(f"/proc/{nanna}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
            except (FileNotFoundError, ProcessLookupError):
                return False

        while alive() and time.time() < deadline:
            time.sleep(0.05)
        self.assertFalse(alive())
        attempt = self.scenario / IID / "attempt-001"
        self.assertFalse((attempt / "finish.json").exists())
        events = [e["event"] for e in transcript.read_events(attempt / "transcript.jsonl")]
        self.assertEqual(events, ["request", "response_start", "response"])

    def state(self, name, wall=1, status="completed_diff", verdict=None, diff=True):
        state_dir = self.root / name
        (state_dir / "state").mkdir(parents=True, exist_ok=True)
        (state_dir / "predictions").mkdir(exist_ok=True)
        diff_path = state_dir / "predictions" / f"{IID}.diff"
        if diff:
            diff_path.write_text("diff --git a/x.py b/x.py\n+1\n")
        (state_dir / "state" / f"{IID}.json").write_text(
            json.dumps(
                {
                    "schema_version": 2,
                    "instance_id": IID,
                    "status": status,
                    "terminal_reason": "agent_finished" if diff else "infra_failure",
                    "diff_path": str(diff_path) if diff else None,
                    "agent_metrics": {"iterations": 1, "wall_secs": wall},
                    "verdict": verdict,
                    "error": None,
                }
            )
        )
        return state_dir

    def scorer(self, base, patch, resolved):
        out = base / "logs" / "run_evaluation" / "run1" / "model" / IID
        out.mkdir(parents=True)
        (out / "patch.diff").write_text(patch)
        (out / "report.json").write_text(json.dumps({IID: {"resolved": resolved}}))
        (out / "test_output.txt").write_text("OK\n")
        (out / "eval.sh").write_text("git apply <<'EOF'\ngold test patch\nEOF\n")
        (base / "model.run1.json").write_text(
            json.dumps({"schema_version": 2, "resolved_ids": [IID] if resolved else []})
        )

    def ingest(self, *args):
        result = self.cli("ingest", "--run", self.scenario, *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def test_ingest_links_state_patch_and_scorer_output_to_the_attempt(self):
        self.run_shim("ok")
        state_dir = self.state("state1")
        self.ingest("--state-dir", state_dir)
        attempt = self.scenario / IID / "attempt-001"
        self.assertEqual((attempt / "patch.diff").read_text(), "diff --git a/x.py b/x.py\n+1\n")
        self.state("state1", status="verified", verdict={"resolved": True, "error": None})
        later = time.time() + 7200
        os.utime(state_dir / "state" / f"{IID}.json", (later, later))
        self.scorer(state_dir / "verify", "diff --git a/x.py b/x.py\n+1\n", True)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(
            json.loads((attempt / "harness" / "state-2.json").read_text())["status"], "verified"
        )
        self.assertEqual(
            json.loads((attempt / "harness" / "state.json").read_text())["status"], "completed_diff"
        )
        scored = attempt / "scorer" / "run1__model"
        self.assertEqual((scored / "test_output.txt").read_text(), "OK\n")
        self.assertTrue((self.scenario / "scorer-summaries" / "model.run1.json").is_file())
        self.assertEqual(list(self.scenario.rglob("eval*.sh")), [])
        before = sorted(p for p in self.scenario.rglob("*"))
        self.ingest("--state-dir", state_dir)
        self.assertEqual(sorted(p for p in self.scenario.rglob("*")), before)

    def test_a_scorer_run_for_another_patch_is_not_attached_to_the_attempt(self):
        self.run_shim("ok")
        self.ingest("--state-dir", self.state("state1"))
        other = self.root / "scored"
        self.scorer(other, "diff --git a/y.py b/y.py\n+2\n", False)
        self.ingest("--scorer-dir", other)
        self.assertFalse((self.scenario / IID / "attempt-001" / "scorer").exists())
        self.assertTrue(
            (self.scenario / IID / "unlinked" / "scorer" / "run1__model" / "report.json").is_file()
        )

    def control(self, base, instance, model="gold"):
        out = base / "logs" / "run_evaluation" / "gold" / model / instance
        out.mkdir(parents=True)
        for name in ("patch.diff", "run_instance.log", "test_output.txt"):
            (out / name).write_text("diff --git a/x.py b/x.py\n+1\nGOLD-SENTINEL\n")
        (out / "report.json").write_text(json.dumps({instance: {"resolved": True}}))
        (base / f"{model}.gold.json").write_text(json.dumps({"resolved_ids": [instance]}))

    def archived(self):
        return {p.relative_to(self.scenario).as_posix(): p.read_bytes() for p in self.scenario.rglob("*") if p.is_file()}

    def test_ingest_skips_gold_control_runs_entirely(self):
        self.run_shim("ok")
        self.ingest("--state-dir", self.state("state1"))
        before = self.archived()
        scored = self.root / "controls"
        self.control(scored, IID)
        self.control(scored, "repo__repo-7")
        result = self.ingest("--scorer-dir", scored)
        self.assertEqual(self.archived(), before)
        self.assertFalse((self.scenario / "repo__repo-7").exists())
        self.assertIn("control run gold__gold", result.stdout)

    def test_unmatched_scorer_output_keeps_only_the_report(self):
        self.run_shim("ok")
        scored = self.root / "scored"
        self.control(scored, "repo__repo-7", model="reference")
        self.ingest("--scorer-dir", scored)
        slot = self.scenario / "repo__repo-7" / "unlinked" / "scorer" / "gold__reference"
        self.assertEqual([p.name for p in slot.iterdir()], ["report.json"])
        for path, data in self.archived().items():
            self.assertNotIn(b"GOLD-SENTINEL", data, path)

    def test_a_harness_failure_without_an_agent_run_is_kept_separately(self):
        self.run_shim("ok")
        state_dir = self.state("state2", wall=0, status="infra_failure", diff=False)
        later = time.time() + 7200
        os.utime(state_dir / "state" / f"{IID}.json", (later, later))
        self.ingest("--state-dir", state_dir)
        self.assertFalse((self.scenario / IID / "attempt-001" / "harness").exists())
        self.assertTrue((self.scenario / IID / "unlinked" / "harness" / "state.json").is_file())

    def test_repeated_harness_failures_each_stay_with_their_own_attempt(self):
        state_dir = self.state("state3")
        for number in ("attempt-001", "attempt-002"):
            self.run_shim("ok")
            self.state("state3", status="infra_failure", diff=False)
            self.ingest("--state-dir", state_dir)
            self.assertTrue((self.scenario / IID / number / "harness" / "state.json").is_file())

    def move_mtime(self, state_dir, seconds=7200):
        later = time.time() + seconds
        os.utime(state_dir / "state" / f"{IID}.json", (later, later))

    def timed_out_state(self, name, wall=30):
        state_dir = self.state(name, wall=wall, status="agent_error", diff=False)
        path = state_dir / "state" / f"{IID}.json"
        value = json.loads(path.read_text())
        value.update(terminal_reason="timeout", error="agent timeout after 30s")
        path.write_text(json.dumps(value))
        return state_dir

    def killed_attempt(self):
        child = subprocess.Popen(self.argv("hang"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pid_file = self.root / "hang" / "pid"
        deadline = time.time() + 20
        while not (pid_file.exists() and pid_file.read_text()) and time.time() < deadline:
            time.sleep(0.05)
        child.send_signal(signal.SIGKILL)
        child.wait()
        pid_file.unlink()

    def linked(self, attempt):
        harness = self.scenario / IID / attempt / "harness"
        return sorted(p.name for p in harness.glob("*")) if harness.exists() else []

    def assert_nothing_unlinked(self):
        self.assertFalse((self.scenario / IID / "unlinked").exists())

    def test_a_linked_timeout_state_stays_linked_after_a_rewrite(self):
        self.killed_attempt()
        state_dir = self.timed_out_state("state4")
        self.ingest("--state-dir", state_dir)
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), ["state.json"])
        self.assert_nothing_unlinked()

    def test_a_timeout_state_first_seen_after_a_rewrite_is_linked(self):
        self.killed_attempt()
        state_dir = self.timed_out_state("state5")
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), ["state.json"])
        self.assert_nothing_unlinked()

    def test_a_failed_state_first_seen_after_a_rewrite_is_linked(self):
        self.run_shim("iterations")
        state_dir = self.state("state6", wall=30, status="agent_error", diff=False)
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), ["state.json"])

    def test_identical_timeouts_follow_the_latest_linked_attempt(self):
        state_dir = self.timed_out_state("state7")
        for _ in range(2):
            self.killed_attempt()
            self.timed_out_state("state7")
            self.ingest("--state-dir", state_dir)
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), ["state.json"])
        self.assertEqual(self.linked("attempt-002"), ["state.json"])
        self.assert_nothing_unlinked()

    def test_an_unseen_retry_does_not_take_an_earlier_link_after_a_rewrite(self):
        self.killed_attempt()
        state_dir = self.timed_out_state("state8")
        self.ingest("--state-dir", state_dir)
        self.killed_attempt()
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-002"), [])
        self.assertTrue((self.scenario / IID / "unlinked" / "harness" / "state.json").is_file())

    def test_a_timeout_shorter_than_the_attempt_is_not_linked(self):
        self.killed_attempt()
        transcript_path = self.scenario / IID / "attempt-001" / "transcript.jsonl"
        transcript.EventLog(transcript_path).append({"event": "client_disconnect", "seq": 0})
        start = self.scenario / IID / "attempt-001" / "attempt.json"
        value = json.loads(start.read_text())
        value["started_at"] -= 600
        start.write_text(json.dumps(value))
        state_dir = self.timed_out_state("state9", wall=30)
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), [])

    def test_ingest_refuses_symlinked_artifacts(self):
        self.run_shim("ok")
        state_dir = self.state("state1")
        diff = state_dir / "predictions" / f"{IID}.diff"
        diff.unlink()
        diff.symlink_to(self.dataset)
        self.ingest("--state-dir", state_dir)
        self.assertFalse((self.scenario / IID / "attempt-001" / "patch.diff").exists())


if __name__ == "__main__":
    unittest.main()
