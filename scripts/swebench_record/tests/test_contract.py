import json
import os
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_preflight import Preflight
from test_record import IID, PROMPT, Wrapper

import archive
import wrapper

HELP = "      --model-timeout-secs <SECS>\n      --transcript-jsonl <PATH>\n"
ERROR = "nanna: agent error: "


def report(reason, infrastructure=False):
    return {
        "schema_version": 2,
        "task_completed": reason == "completed",
        "terminal_reason": reason,
        "infrastructure_failure": infrastructure,
    }


class SchemaTwoClassification(unittest.TestCase):
    def test_the_report_decides_not_stderr(self):
        stderr = ERROR + "Maximum iterations exceeded after 1 iterations"
        for reason in ("completed", "blocked", "max_iterations", "model_unreachable", "unheard_of"):
            with self.subTest(reason=reason):
                self.assertEqual(archive.classify_exit(0, stderr, report(reason), contract=True), reason)

    def test_a_missing_report_is_not_classified_from_stderr(self):
        stderr = ERROR + "Maximum iterations exceeded after 1 iterations"
        for code, expected in ((0, "no_report"), (2, "no_report"), (3, "pod_failure"), (-9, "signal_SIGKILL")):
            with self.subTest(code=code):
                self.assertEqual(archive.classify_exit(code, stderr, None, contract=True), expected)

    def test_infrastructure_comes_from_the_report_or_its_absence(self):
        self.assertIs(archive.infrastructure_failure(report("model_error", True), True), True)
        self.assertIs(archive.infrastructure_failure(report("blocked"), True), False)
        self.assertIs(archive.infrastructure_failure(None, True), True)
        self.assertIs(archive.infrastructure_failure({"schema_version": 2}, True), True)
        self.assertIsNone(archive.infrastructure_failure(None, False))
        self.assertIsNone(archive.infrastructure_failure({"task_completed": True}, False))


AGENT = r"""
import json, os, sys, time, urllib.request
args = sys.argv[1:]
if "--help" in args:
    print(HELP_TEXT)
    sys.exit(0)
opt = lambda name: args[args.index(name) + 1]
mode = os.path.basename(opt("--work-dir"))
body = json.dumps({"model": opt("--model"), "messages": [{"role": "user", "content": opt("--prompt")}]}).encode()
urllib.request.urlopen(urllib.request.Request(opt("--ollama-url") + "/api/chat", data=body), timeout=30).read()
open(opt("--transcript-jsonl"), "w").write('{"seq":1,"ts_ms":1,"event":"run_start"}\n')
if mode == "hang":
    open(os.path.join(opt("--work-dir"), "pid"), "w").write(str(os.getpid()))
    time.sleep(60)
reason = "model_unreachable" if mode == "unreachable" else "completed"
open(opt("--output-json"), "w").write(json.dumps({"schema_version": 2, "task_completed": reason == "completed", "terminal_reason": reason, "infrastructure_failure": mode == "unreachable", "argv": args}))
""".replace("HELP_TEXT", repr(HELP))


class SchemaTwoWrapper(Wrapper):
    def setUp(self):
        super().setUp()
        self.bin.write_text(f"#!{sys.executable}\n{AGENT}")
        config = self.shim_dir / "config.json"
        value = json.loads(config.read_text())
        if "binary_sha256" in value:
            value["binary_sha256"] = archive.file_sha256(self.bin)
            config.write_text(json.dumps(value))

    def flags(self, mode):
        return ("--model-timeout-secs", "86400", "--transcript-jsonl", str(self.root / f"{mode}.agent.jsonl"))

    def test_the_agent_transcript_is_archived_and_still_delivered_to_the_caller(self):
        result = self.run_shim("ok", extra=self.flags("ok"))
        self.assertEqual(result.returncode, 0, result.stderr)
        attempt = self.scenario / IID / "attempt-001"
        archived = (attempt / "agent_transcript.jsonl").read_text()
        self.assertIn("run_start", archived)
        self.assertEqual((self.root / "ok.agent.jsonl").read_text(), archived)
        passed = self.load("attempt-001", "agent_report.json")["argv"]
        given = passed[passed.index("--transcript-jsonl") + 1]
        self.assertEqual(os.path.basename(given), "agent_transcript.jsonl")
        self.assertNotIn(given, (str(attempt / "agent_transcript.jsonl"), str(self.root / "ok.agent.jsonl")))
        self.assertEqual(self.load("attempt-001", "attempt.json")["limits"]["client_request_timeout_secs"], 86400)
        finish = self.load("attempt-001", "finish.json")
        self.assertEqual((finish["terminal_reason"], finish["infrastructure_failure"]), ("completed", False))

    def test_an_infrastructure_report_is_recorded_as_one_despite_exit_zero(self):
        self.assertEqual(self.run_shim("unreachable", extra=self.flags("unreachable")).returncode, 0)
        finish = self.load("attempt-001", "finish.json")
        self.assertEqual((finish["terminal_reason"], finish["infrastructure_failure"]), ("model_unreachable", True))

    def test_a_killed_run_keeps_the_agent_transcript(self):
        self.killed_attempt_with(self.flags("hang"))
        self.assertEqual(self.cli("recover", "--shim", self.shim_dir).returncode, 0)
        self.assertIn("run_start", (self.scenario / IID / "attempt-001" / "agent_transcript.jsonl").read_text())

    def killed_attempt_with(self, extra):
        import signal
        import subprocess

        child = subprocess.Popen(self.argv("hang", extra=extra), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pid_file = self.root / "hang" / "pid"
        deadline = time.time() + 20
        while not (pid_file.exists() and pid_file.read_text()) and time.time() < deadline:
            time.sleep(0.05)
        child.send_signal(signal.SIGKILL)
        child.wait()

    def test_a_binary_changed_after_prepare_is_not_run(self):
        self.bin.write_text(self.bin.read_text() + "\n")
        result = self.run_shim("ok", extra=self.flags("ok"))
        self.assertEqual(result.returncode, 70, result.stderr)
        self.assertIn("changed since prepare", result.stderr)
        self.assertFalse((self.scenario / IID).exists())
        self.assertNotIn("/api/chat", [r["path"] for r in self.fake.requests])

    def test_a_probe_without_a_prompt_records_nothing(self):
        result = self.cli_shim("agent", "--help")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--transcript-jsonl", result.stdout)
        self.assertEqual([p.name for p in self.scenario.iterdir()], ["run.json"])

    def cli_shim(self, *args):
        import subprocess

        return subprocess.run(
            [str(self.shim), *args], capture_output=True, text=True, timeout=30, env={"PATH": os.environ["PATH"]}
        )

    def test_a_failed_state_after_an_exit_zero_infrastructure_attempt_is_linked(self):
        self.run_shim("unreachable", extra=self.flags("unreachable"))
        state_dir = self.state("state-infra", wall=30, status="infra_failure", diff=False)
        self.move_mtime(state_dir)
        self.ingest("--state-dir", state_dir)
        self.assertEqual(self.linked("attempt-001"), ["state.json"])


class ConnectionWait(unittest.TestCase):
    def test_the_proxy_waits_for_the_model_server_unless_connection_retries_are_off(self):
        self.assertEqual(wrapper.connect_wait(["agent"]), 600)
        self.assertEqual(wrapper.connect_wait(["agent", "--model-connection-retries", "10"]), 600)
        self.assertEqual(wrapper.connect_wait(["agent", "--model-connection-retries", "0"]), 0)
        self.assertEqual(wrapper.connect_wait(["agent", "--model-connection-retries=0"]), 0)


class LegacyBinary(Preflight):
    def test_a_binary_without_the_report_contract_is_refused_by_name(self):
        self.help = "      --prompt <PROMPT>\n"
        self.assert_refused(self.prepare("good"), "--model-timeout-secs", "--transcript-jsonl", "report schema 2")
        self.assertFalse(self.seen.exists())


def load_tests(loader, tests, pattern):
    suite = unittest.TestSuite()
    suite.addTests(loader.loadTestsFromTestCase(SchemaTwoClassification))
    suite.addTests(loader.loadTestsFromTestCase(ConnectionWait))
    for case, base in ((SchemaTwoWrapper, Wrapper), (LegacyBinary, Preflight)):
        inherited = set(loader.getTestCaseNames(base))
        suite.addTests(case(name) for name in loader.getTestCaseNames(case) if name not in inherited)
    return suite


if __name__ == "__main__":
    unittest.main()
