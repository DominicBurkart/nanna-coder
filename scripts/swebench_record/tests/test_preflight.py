import json
import os
import subprocess
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import PACKAGE, FakeOllama, FakePodman, TempCase, clean_env

FAKE = r"""
import json, os, sys, time, urllib.request
args = sys.argv[1:]
if "--help" in args:
    print(HELP)
    sys.exit(0)
opt = lambda name: args[args.index(name) + 1]
prompt = opt("--prompt")
mode = MODE
open(SEEN, "w").write(json.dumps({"argv": args, "pid": os.getpid(), "no_pod": os.environ.get("NANNA_NO_ENSURE_POD"), "git_env": sorted(k for k in os.environ if k.startswith("GIT_")), "git": os.path.isdir(os.path.join(opt("--work-dir"), ".git"))}))
if mode == "silent":
    print("nanna: pod ensure failed: nope", file=sys.stderr)
    sys.exit(3)
if mode == "stuck":
    time.sleep(60)
system = {"role": "system", "content": "be useful " + (prompt if mode == "system_only" else "")}
messages = [system] + ([{"role": "user", "content": "Task:\n" + prompt}] if mode == "good" else [])
body = json.dumps({"model": opt("--model"), "messages": messages}).encode()
urllib.request.urlopen(urllib.request.Request(opt("--ollama-url") + "/api/chat", data=body), timeout=30).read()
time.sleep(60)
"""


class Preflight(TempCase):
    help = "      --model-timeout-secs <SECS>\n      --transcript-jsonl <PATH>\n"

    def prepare(self, mode, *extra):
        self.fake = FakeOllama()
        self.addCleanup(self.fake.close)
        self.seen = self.root / "seen.json"
        binary = self.root / "nanna-real"
        code = FAKE.replace("HELP", repr(self.help)).replace("MODE", repr(mode)).replace("SEEN", repr(str(self.seen)))
        binary.write_text(f"#!{sys.executable}\n{code}")
        binary.chmod(0o755)
        dataset = self.root / "data.jsonl"
        dataset.write_text("{}\n")
        began = time.monotonic()
        result = subprocess.run(
            [sys.executable, "-I", "-B", str(PACKAGE / "record.py"), "prepare",
             "--out", str(self.root / "shim"), "--real-bin", str(binary), "--root", str(self.root / "runs"),
             "--commit", "c0ffee", "--bench", "b", "--scenario", "s", "--dataset", str(dataset),
             "--dataset-id", "d", "--dataset-revision", "r", "--model", "m:1", *FakePodman(self.root).prepare_args(),
             "--upstream", self.fake.url, *extra],
            capture_output=True, text=True, timeout=60,
            env=clean_env(GIT_DIR=str(self.root / "leaked"), GIT_INDEX_FILE=str(self.root / "index")),
        )
        self.assertLess(time.monotonic() - began, 40)
        return result

    def assert_refused(self, result, *words):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        for word in words:
            self.assertIn(word, result.stderr)
        self.assertFalse((self.root / "shim").exists())
        self.assertFalse((self.root / "runs").exists())

    def alive(self, pid):
        try:
            return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
        except (FileNotFoundError, ProcessLookupError):
            return False

    def test_a_binary_that_sends_the_prompt_is_prepared_without_using_the_upstream_model(self):
        result = self.prepare("good")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "shim" / "nanna").is_file())
        self.assertNotIn("/api/chat", [r["path"] for r in self.fake.requests])
        seen = json.loads(self.seen.read_text())
        self.assertEqual((seen["no_pod"], seen["git"]), ("1", True))
        self.assertIn("--tools", seen["argv"])
        self.assertEqual(seen["argv"][seen["argv"].index("--model-timeout-secs") + 1], "86400")
        self.assertFalse(self.alive(seen["pid"]))
        self.assertEqual(seen["git_env"], [])

    def test_a_binary_that_never_sends_the_prompt_is_refused(self):
        self.assert_refused(self.prepare("no_user"), "task prompt", "roles sent: system")

    def test_a_prompt_outside_a_user_message_is_refused(self):
        self.assert_refused(self.prepare("system_only"), "task prompt")

    def test_a_binary_that_exits_without_a_model_request_is_refused(self):
        self.assert_refused(self.prepare("silent"), "no model request", "exit code 3", "pod ensure failed")

    def test_a_binary_that_hangs_is_refused_and_killed(self):
        self.assert_refused(
            self.prepare("stuck", "--preflight-timeout-secs", "3"), "no model request", "3 s"
        )
        self.assertFalse(self.alive(json.loads(self.seen.read_text())["pid"]))


if __name__ == "__main__":
    unittest.main()
