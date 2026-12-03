import json
import os
import shutil
import signal
import subprocess
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import FAKE_IMAGE, PACKAGE, FakeOllama, FakePodman, TempCase, clean_env

import container

IID = "repo__repo-1"
PROMPT = "Widgets break."

AGENT = r"""
import json, os, sys, time, urllib.request
args = sys.argv[1:]
if "--help" in args:
    print("--model-timeout-secs --transcript-jsonl")
    sys.exit(0)
opt = lambda name: args[args.index(name) + 1]
work = opt("--work-dir")
body = json.dumps({"model": opt("--model"), "messages": [{"role": "user", "content": opt("--prompt")}], "stream": False}).encode()
urllib.request.urlopen(urllib.request.Request(opt("--ollama-url") + "/api/chat", data=body), timeout=30).read()
open(os.path.join(work, "edited.txt"), "w").write("partial\n")
open(opt("--transcript-jsonl"), "a").write('{"event":"model_response","iteration":1}\n')
mode = open(os.path.join(work, "mode")).read()
if mode == "hang":
    open(os.path.join(work, "pid"), "w").write(str(os.getpid()))
    time.sleep(120)
if mode == "exit":
    sys.exit(7)
json.dump({"schema_version": 2, "terminal_reason": "completed", "infrastructure_failure": False, "iterations": 1, "argv": args, "env": sorted(os.environ)}, open(opt("--output-json"), "w"))
print("done")
"""


def wait_for(condition, seconds=20):
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > deadline:
            raise AssertionError("timed out")
        time.sleep(0.05)


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    status = Path(f"/proc/{pid}/status")
    return status.is_file() and "State:\tZ" not in status.read_text()


class Case(TempCase):
    def setUp(self):
        super().setUp()
        self.fake = FakeOllama()
        self.addCleanup(self.fake.close)
        self.podman = FakePodman(self.root)
        self.bin = self.root / "nanna-real"
        self.bin.write_text(f"#!{sys.executable}\n{AGENT}")
        self.bin.chmod(0o755)
        self.dataset = self.root / "data.jsonl"
        self.dataset.write_text(
            json.dumps({"instance_id": IID, "problem_statement": PROMPT}) + "\n"
        )
        self.shim_dir = self.root / "shim"
        self.runs = self.root / "runs"
        self.scenario = self.runs / "c0ffee" / "lite" / "s"
        self.work = self.root / "state" / "work" / IID
        self.output = self.root / "report.json"
        self.agent_log = self.root / "agent.jsonl"

    def cli(self, *args):
        return subprocess.run(
            [sys.executable, "-I", str(PACKAGE / "record.py"), *map(str, args)],
            capture_output=True,
            text=True,
            env=clean_env(),
            timeout=120,
        )

    def prepare(self, extra=None):
        return self.cli(
            "prepare", "--out", self.shim_dir, "--real-bin", self.bin,
            "--root", self.runs, "--commit", "c0ffee", "--bench", "lite",
            "--scenario", "s", "--model", "m:1", "--upstream", self.fake.url,
            "--dataset", self.dataset, "--dataset-id", "org/lite",
            "--dataset-revision", "rev1", "--preflight-timeout-secs", "30",
            *(self.podman.prepare_args() if extra is None else extra),
        )

    def prepared(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)

    def argv(self, mode):
        self.work.mkdir(parents=True, exist_ok=True)
        (self.work / "mode").write_text(mode)
        (self.work / "link").symlink_to("/etc/hostname")
        return [
            str(self.shim_dir / "nanna"), "agent", "--prompt", PROMPT,
            "--model", "m:1", "--max-iterations", "200",
            "--work-dir", str(self.work), "--output-json", str(self.output),
            "--tools", "--model-timeout-secs", "86400",
            "--transcript-jsonl", str(self.agent_log),
            "--ollama-url", self.fake.url,
        ]

    def start(self, mode, **extra):
        env = clean_env(SECRET_TOKEN="s3cret", NANNA_NUM_CTX="4096", **extra)
        return subprocess.Popen(
            self.argv(mode), env=env, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True,
        )

    def attempt(self):
        return self.scenario / IID / "attempt-001"

    def run_calls(self):
        return [c["argv"] for c in self.podman.calls() if c.get("argv", [""])[0] == "run"]

    def assert_clean(self):
        self.assertEqual(self.podman.names("containers"), [])
        self.assertEqual(self.podman.names("volumes"), [])
        self.assertTrue(self.work.is_dir() and not self.work.is_symlink())
        self.assertEqual(
            [p.name for p in self.work.parent.iterdir()], [self.work.name]
        )


class Prepare(Case):
    def test_preparing_without_a_container_is_refused(self):
        result = self.prepare(extra=[])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("containerisation is off", result.stderr)
        self.assertFalse((self.shim_dir / "nanna").exists())

    def test_an_unknown_image_is_refused(self):
        result = self.prepare(
            extra=["--image", "sha256:" + "00" * 32, "--podman", self.podman.command]
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("image", result.stderr)

    def test_the_preflight_runs_the_binary_only_inside_the_container(self):
        self.prepared()
        self.assertEqual(len(self.run_calls()), 2)
        self.assertEqual(self.podman.names("containers"), [])
        self.assertEqual(self.podman.names("volumes"), [])

    def test_the_image_is_recorded(self):
        self.prepared()
        manifest = json.loads((self.scenario / "run.json").read_text())
        recorded = manifest["container"]
        self.assertEqual(recorded["image_id"], FAKE_IMAGE)
        self.assertEqual(recorded["image_digest"], "sha256:" + "cd" * 32)
        self.assertEqual(recorded["base_image"], "base@sha256:ee")
        self.assertIn("--network=none", recorded["options"])


class Attempt(Case):
    def test_the_agent_runs_hardened_with_only_its_two_volumes(self):
        self.prepared()
        child = self.start("done")
        out, err = child.communicate(timeout=60)
        self.assertEqual(child.returncode, 0, err)
        self.assertIn("done", out)
        argv = self.run_calls()[-1]
        for flag in (
            "--network=none", "--cap-drop=all", "--security-opt=no-new-privileges",
            "--read-only", "--pids-limit=-1", "--pull=never", "--user=0:0",
        ):
            self.assertIn(flag, argv)
        text = " ".join(argv)
        for forbidden in (
            "--memory", "--cpus", "--privileged", "--network=host", "label=",
            ":z", ":Z", "--device", "podman.sock",
        ):
            self.assertNotIn(forbidden, text)
        mounts = [argv[i + 1] for i, a in enumerate(argv) if a == "-v"]
        self.assertEqual([m.split(":")[1] for m in mounts], ["/nanna-io", str(self.work)])
        for mount in mounts:
            self.assertFalse(mount.startswith("/"), mount)
        env = [argv[i + 1] for i, a in enumerate(argv) if a == "--env"]
        self.assertEqual(sorted(env), ["HOME=/tmp", "NANNA_NUM_CTX=4096"])
        self.assertNotIn("s3cret", text)
        self.assertIn(FAKE_IMAGE, argv)

    def test_report_transcript_edits_and_record_come_back(self):
        self.prepared()
        child = self.start("done")
        child.communicate(timeout=60)
        report = json.loads(self.output.read_text())
        self.assertEqual(report["terminal_reason"], "completed")
        self.assertNotIn("SECRET_TOKEN", report["env"])
        self.assertEqual((self.work / "edited.txt").read_text(), "partial\n")
        self.assertEqual(os.readlink(self.work / "link"), "/etc/hostname")
        self.assertIn("model_response", self.agent_log.read_text())
        attempt = self.attempt()
        self.assertIn("model_response", (attempt / "agent_transcript.jsonl").read_text())
        self.assertTrue((attempt / "agent_report.json").is_file())
        start = json.loads((attempt / "attempt.json").read_text())
        self.assertEqual(start["container"]["image_id"], FAKE_IMAGE)
        finish = json.loads((attempt / "finish.json").read_text())
        self.assertEqual(finish["terminal_reason"], "completed")
        chats = [r for r in self.fake.requests if r["path"] == "/api/chat"]
        self.assertEqual(len(chats), 1)
        self.assert_clean()

    def test_a_server_blip_does_not_reach_the_agent(self):
        result = self.prepare(
            extra=[*self.podman.prepare_args(), "--chat-retry-pauses", "0.05,0.05"]
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = json.loads((self.scenario / "run.json").read_text())
        self.assertEqual(
            manifest["chat_retry"], {"pauses_s": [0.05, 0.05], "window_s": 3600}
        )
        answered, working = [], self.fake.reply

        def reply(handler, body):
            if handler.path == "/api/chat" and not answered:
                answered.append(True)
                return FakeOllama.send_json(handler, {"error": "blip"}, 500)
            working(handler, body)

        self.fake.reply = reply
        child = self.start("done")
        _, err = child.communicate(timeout=60)
        self.assertEqual(child.returncode, 0, err)
        events = (self.attempt() / "transcript.jsonl").read_text()
        self.assertEqual(events.count('"upstream_retry"'), 1)

    def test_the_exit_code_of_the_agent_is_kept(self):
        self.prepared()
        child = self.start("exit")
        child.communicate(timeout=60)
        self.assertEqual(child.returncode, 7)
        self.assert_clean()

    def test_a_container_that_cannot_start_is_an_infrastructure_failure(self):
        self.prepared()
        self.podman.refuse_runs()
        child = self.start("done")
        _, err = child.communicate(timeout=60)
        self.assertEqual(child.returncode, 70, err)
        self.assertIn("container", err)
        self.assertFalse(self.output.exists())
        self.assertEqual([r for r in self.fake.requests if r["path"] == "/api/chat"], [])
        finish = json.loads((self.attempt() / "finish.json").read_text())
        self.assertEqual(finish["terminal_reason"], "container_failed")
        self.assertTrue(finish["infrastructure_failure"])
        self.assert_clean()

    def test_a_missing_image_never_falls_back_to_the_host(self):
        self.prepared()
        path = self.shim_dir / "config.json"
        config = json.loads(path.read_text())
        config.pop("container")
        path.write_text(json.dumps(config))
        child = self.start("done")
        _, err = child.communicate(timeout=60)
        self.assertEqual(child.returncode, 70)
        self.assertIn("containerisation is off", err)
        self.assertFalse((self.work / "edited.txt").exists())

    def test_help_is_answered_from_inside_a_container(self):
        self.prepared()
        before = len(self.run_calls())
        result = subprocess.run(
            [str(self.shim_dir / "nanna"), "agent", "--help"],
            capture_output=True, text=True, env=clean_env(), timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--transcript-jsonl", result.stdout)
        self.assertEqual(len(self.run_calls()), before + 1)
        self.assertEqual(self.podman.names("volumes"), [])

    def hanging(self):
        self.prepared()
        child = self.start("hang")
        wait_for(lambda: (self.work / "pid").is_file() and (self.work / "pid").read_text())
        return child, int((self.work / "pid").read_text())

    def test_a_signal_reaches_the_agent_and_leaves_nothing_behind(self):
        for number in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=number):
                self.tearDown_state()
                child, agent = self.hanging()
                child.send_signal(number)
                child.communicate(timeout=60)
                self.assertEqual(child.returncode, -number)
                wait_for(lambda: not alive(agent))
                self.assertEqual((self.work / "edited.txt").read_text(), "partial\n")
                self.assert_clean()

    def tearDown_state(self):
        import shutil

        for path in (self.shim_dir, self.runs, self.work.parent):
            shutil.rmtree(path, ignore_errors=True)

    def test_a_killed_wrapper_stops_the_agent_and_recovery_keeps_the_edits(self):
        child, agent = self.hanging()
        os.killpg(child.pid, signal.SIGKILL)
        child.communicate(timeout=60)
        wait_for(lambda: not alive(agent))
        self.assertTrue(self.work.is_symlink())
        self.assertEqual((self.work / "edited.txt").read_text(), "partial\n")
        result = self.cli("recover", "--shim", self.shim_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.work / "edited.txt").read_text(), "partial\n")
        self.assertIn(
            "model_response",
            (self.attempt() / "agent_transcript.jsonl").read_text(),
        )
        self.assert_clean()

    def test_recovery_leaves_a_running_attempt_alone(self):
        child, agent = self.hanging()
        result = self.cli("recover", "--shim", self.shim_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(alive(agent))
        self.assertEqual(len(self.podman.names("containers")), 1)
        child.send_signal(signal.SIGTERM)
        child.communicate(timeout=60)
        self.assert_clean()

    def test_recovery_after_the_harness_discarded_the_workspace(self):
        child, agent = self.hanging()
        os.killpg(child.pid, signal.SIGKILL)
        child.communicate(timeout=60)
        self.work.unlink()
        self.assertEqual(self.cli("recover", "--shim", self.shim_dir).returncode, 0)
        self.assertEqual(self.podman.names("volumes"), [])
        self.assertEqual(list(self.work.parent.iterdir()), [])

    def pruned(self):
        child, agent = self.hanging()
        os.killpg(child.pid, signal.SIGKILL)
        child.communicate(timeout=60)
        wait_for(lambda: not alive(agent))
        shutil.rmtree(self.podman.root / "volumes")
        shutil.rmtree(self.podman.root / "containers")
        self.assertTrue(self.work.is_symlink() and not self.work.exists())

    def test_a_volume_removed_before_recovery_is_reported_and_recorded(self):
        self.pruned()
        result = self.cli("recover", "--shim", self.shim_dir)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("partial diff is lost", result.stderr)
        recorded = json.loads((self.attempt() / "recovery.json").read_text())
        self.assertTrue(recorded["partial_diff_lost"])
        self.assertEqual(recorded["work_dir"], str(self.work))
        self.assertFalse(self.work.is_symlink())
        self.assertEqual(list(self.work.iterdir()), [])
        self.assertEqual([p.name for p in self.work.parent.iterdir()], [self.work.name])
        again = self.cli("recover", "--shim", self.shim_dir)
        self.assertNotIn("lost", again.stderr)

    def test_only_containers_and_volumes_of_this_run_are_removed(self):
        self.prepared()
        other = self.podman.root / "volumes" / "other"
        (other / "_data").mkdir(parents=True)
        (other / "labels.json").write_text('{"nanna.swebench.run": "someone-else"}')
        containers = self.podman.root / "containers"
        containers.mkdir(exist_ok=True)
        (containers / "foreign.json").write_text('{"labels": {}}')
        self.assertEqual(self.cli("recover", "--shim", self.shim_dir).returncode, 0)
        self.assertEqual(self.podman.names("volumes"), ["other"])
        self.assertEqual(self.podman.names("containers"), ["foreign.json"])


class Workspace(TempCase):
    def setUp(self):
        super().setUp()
        self.work = self.root / "work"
        self.data = self.root / "data"
        self.work.mkdir()
        (self.work / "a").write_text("original")
        self.data.mkdir()

    def names(self):
        return sorted(p.name for p in self.root.iterdir())

    def test_changes_come_back_as_a_real_directory(self):
        container.adopt(self.work, self.data)
        self.assertTrue(self.work.is_symlink())
        (self.work / "a").write_text("changed")
        self.assertFalse(container.restore(self.work, self.data))
        self.assertFalse(self.work.is_symlink())
        self.assertEqual((self.work / "a").read_text(), "changed")
        self.assertEqual(self.names(), ["data", "work"])

    def test_a_swap_cut_between_its_two_renames_is_repaired(self):
        self.work.rename(self.root / ".work.before-container")
        (self.root / ".work.link").symlink_to(self.data)
        container.restore(self.work, self.data)
        self.assertEqual((self.work / "a").read_text(), "original")
        self.assertEqual(self.names(), ["data", "work"])

    def test_a_restore_cut_after_removing_the_link_is_finished(self):
        container.adopt(self.work, self.data)
        self.work.unlink()
        partial = self.root / ".work.restore"
        partial.mkdir()
        (partial / "a").write_text("changed")
        container.restore(self.work, None)
        self.assertEqual((self.work / "a").read_text(), "changed")
        self.assertEqual(self.names(), ["data", "work"])

    def test_a_lost_volume_leaves_an_empty_directory_and_no_stale_copy(self):
        container.adopt(self.work, self.data)
        shutil.rmtree(self.data)
        self.assertTrue(container.restore(self.work, None))
        self.assertEqual(list(self.work.iterdir()), [])
        self.assertEqual(self.names(), ["work"])

    def test_a_discarded_workspace_stays_discarded(self):
        container.adopt(self.work, self.data)
        self.work.unlink()
        container.restore(self.work, self.data)
        self.assertEqual(self.names(), ["data"])


if __name__ == "__main__":
    unittest.main()
