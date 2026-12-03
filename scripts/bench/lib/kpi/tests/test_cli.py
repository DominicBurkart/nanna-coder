import os
import signal
import subprocess
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import PACKAGE, FakeOllama, Fixture, TempCase

KPI = str(PACKAGE / "kpi.py")
STAND_IN = (
    "import os, sys, time\n"
    "block = bytearray(80 << 20)\n"
    "block[::4096] = b'x' * len(block[::4096])\n"
    "end = time.time() + 1.5\n"
    "while time.time() < end: pass\n"
    "print(os.getpid(), flush=True)\n"
    "sys.exit(7)\n"
)


def kpi(*args, **extra):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    return subprocess.Popen(
        [sys.executable, "-I", "-B", KPI, *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        **extra,
    )


class Base(TempCase):
    def setUp(self):
        super().setUp()
        self.ollama = FakeOllama()
        self.addCleanup(self.ollama.close)

    def options(self, data=None):
        return [
            "--data",
            str(data or self.root / "data"),
            "--run-id",
            "cli",
            "--interval",
            "0.2",
            "--no-podman",
            "--ollama-url",
            self.ollama.url,
            "--ollama-cgroup",
            str(self.root / "no-cgroup"),
        ]

    def events(self, wanted="end", timeout=15):
        import store

        deadline = time.time() + timeout
        while True:
            paths = list(self.root.glob("data/runs/cli/sittings/*/samples.jsonl"))
            found = [e for p in paths for e in store.read(p)]
            if any(e["type"] == wanted for e in found) or time.time() > deadline:
                return found
            time.sleep(0.05)


class Sit(Base):
    def test_the_command_keeps_its_process_and_exit_status_and_is_measured(self):
        process = kpi(
            "sit",
            *self.options(),
            "--agent-bin",
            sys.executable,
            "--",
            sys.executable,
            "-I",
            "-c",
            STAND_IN,
        )
        out, err = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 7, err)
        self.assertEqual(out.strip(), str(process.pid))
        events = self.events()
        self.assertEqual(events[-1]["reason"], "root_exited")
        samples = [e for e in events if e["type"] == "sample"]
        self.assertGreater(len(samples), 3)
        self.assertGreater(max(s["tree"]["agent"]["pss"] for s in samples), 80 << 20)
        self.assertGreater(samples[-1]["tree"]["agent"]["cpu_s"], 0.5)
        self.assertEqual([e for e in events if e["type"] == "error"], [])

    def test_the_command_runs_even_when_nothing_can_be_recorded(self):
        blocked = self.root / "file"
        blocked.write_text("")
        process = kpi("sit", *self.options(blocked), "--", "/bin/sh", "-c", "exit 3")
        _, err = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 3)
        self.assertIn("not sampled", err)

    def test_a_missing_command_is_reported(self):
        process = kpi("sit", *self.options(), "--", str(self.root / "absent"))
        _, err = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 127, err)

    def test_a_second_sitting_adds_a_file_and_leaves_the_first(self):
        for _ in range(2):
            kpi("sit", *self.options(), "--", "/bin/true").communicate(timeout=60)
        self.events()
        time.sleep(0.5)
        paths = list(self.root.glob("data/runs/cli/sittings/*/samples.jsonl"))
        self.assertEqual(len(paths), 2)


class Watch(Base):
    def test_stopping_the_watcher_leaves_the_watched_process_alone(self):
        watched = subprocess.Popen(["/bin/sleep", "30"])
        self.addCleanup(watched.wait)
        self.addCleanup(watched.kill)
        watcher = kpi("watch", *self.options(), "--pid", str(watched.pid))
        self.events("sample")
        watcher.send_signal(signal.SIGTERM)
        _, err = watcher.communicate(timeout=30)
        self.assertEqual(watcher.returncode, 0, err)
        self.assertIsNone(watched.poll())
        self.assertEqual(self.events()[-1]["reason"], "sampler_signal")

    def test_watching_a_process_that_does_not_exist_fails(self):
        watcher = kpi("watch", *self.options(), "--pid", "999999999")
        _, err = watcher.communicate(timeout=30)
        self.assertNotEqual(watcher.returncode, 0)


class ExportAndReport(Base):
    def test_the_two_commands_produce_the_page(self):
        fixture = Fixture(self.root)
        dataset = self.root / "dataset"
        export = kpi(
            "export",
            "--data",
            str(fixture.data),
            "--run-id",
            "run-1",
            "--dataset",
            str(dataset),
            "--archive",
            str(fixture.archive),
            "--manifest",
            str(fixture.manifest),
            "--manifests-dir",
            str(fixture.manifests),
            "--state-dir",
            str(fixture.state),
            "--scorer-dir",
            str(fixture.scorer),
            "--scorer-version",
            "swebench-5.0.2",
            "--audit",
            str(fixture.audit),
        )
        out, err = export.communicate(timeout=60)
        self.assertEqual((export.returncode, out.strip()), (0, "appended revision 1"), err)
        page = self.root / "page"
        render = kpi("report", "--dataset", str(dataset), "--out", str(page))
        out, err = render.communicate(timeout=60)
        self.assertEqual(render.returncode, 0, err)
        self.assertTrue((page / "section.md").is_file())

    def test_a_refusal_is_a_message_not_a_traceback(self):
        render = kpi(
            "report", "--dataset", str(self.root), "--out", str(self.root / "page")
        )
        _, err = render.communicate(timeout=60)
        self.assertEqual(render.returncode, 1)
        self.assertNotIn("Traceback", err)


if __name__ == "__main__":
    unittest.main()
