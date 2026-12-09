import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import support  # noqa: F401
from benchlib import cgroup, limits, orchestrate, settings
from test_cgroup_live import usable

GIB = 2**30
SHA = "a" * 40


def args(*extra):
    return orchestrate.parser().parse_args([SHA, *extra])


class Parsing(unittest.TestCase):
    def test_commit_is_required(self):
        with self.assertRaises(SystemExit), mock.patch("sys.stderr"):
            orchestrate.parser().parse_args([])

    def test_flags(self):
        found = args("--self-test", "--root", "/r", "--release", "0.1")
        self.assertEqual((found.self_test, found.root, found.release), (True, "/r", "0.1"))

    def test_the_root_comes_from_the_flag_then_the_environment_then_the_user_data_dir(self):
        self.assertEqual(orchestrate.data_root(args("--root", "/x"), {"HOME": "/h"}), Path("/x"))
        self.assertEqual(orchestrate.data_root(args(), {"HOME": "/h", "BENCH_ROOT": "/y"}), Path("/y"))
        self.assertEqual(orchestrate.data_root(args(), {"HOME": "/h"}), Path("/h/.local/share/nanna-bench"))
        self.assertEqual(orchestrate.data_root(args(), {"HOME": "/h", "XDG_DATA_HOME": "/d"}), Path("/d/nanna-bench"))

    def test_a_bad_parameter_is_a_usage_error(self):
        with self.assertRaises(orchestrate.UsageError):
            orchestrate.prepare(args(), {"BENCH_CPU_PERCENT": "0", "HOME": "/h"})

    def test_a_release_label_cannot_be_combined_with_test_flags(self):
        with mock.patch.object(orchestrate.checks, "check_tools"):
            with self.assertRaisesRegex(orchestrate.UsageError, "release"):
                orchestrate.prepare(args("--test-fake-model", "http://127.0.0.1:1", "--release", "1"), {"HOME": "/h"})
            with self.assertRaisesRegex(orchestrate.UsageError, "release"):
                orchestrate.prepare(args("--test-instances", "a"), {"HOME": "/h", "BENCH_RELEASE": "1"})

    def test_main_reports_a_refusal_with_status_two(self):
        with mock.patch("sys.stderr"):
            self.assertEqual(orchestrate.main(["main"], {"HOME": "/h"}), 2)

    def test_the_default_percentages_are_the_whole_machine(self):
        found = limits.parse_params({})
        self.assertEqual((float(found.cpu_percent), float(found.mem_percent)), (100.0, 100.0))

    def test_test_instances_must_be_lite_instances(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(orchestrate.UsageError, "not Lite"):
                orchestrate.make_manifest(tmp, args("--test-instances", "nope__nope-1"))
            path = orchestrate.make_manifest(tmp, args("--test-instances", "sympy__sympy-13895,django__django-11099"))
            found = json.loads(Path(path).read_text())
        self.assertEqual(found["instance_ids"], ["django__django-11099", "sympy__sympy-13895"])
        self.assertEqual(found["count"], 2)
        self.assertEqual(found["source"]["dataset_id"], "SWE-bench/SWE-bench_Lite")

    def test_the_full_manifest_is_the_whole_of_lite(self):
        with tempfile.TemporaryDirectory() as tmp:
            found = json.loads(Path(orchestrate.make_manifest(tmp, args())).read_text())
        self.assertEqual((found["count"], len(found["instance_ids"])), (300, 300))
        self.assertEqual(found["instance_ids"], sorted(found["instance_ids"]))

    def test_the_driver_command_is_one_systemd_run_in_the_slice(self):
        seen = []
        code = orchestrate.launch_driver(
            "u", "s.slice", ["python3", "x"], "/w", {"PATH": "/p"},
            runner=lambda argv: seen.append(argv) or subprocess.CompletedProcess(argv, 5),
        )
        self.assertEqual(code, 5)
        argv = seen[0]
        self.assertIn("--slice=s.slice", argv)
        self.assertIn("--unit=u", argv)
        self.assertEqual(argv[-2:], ["python3", "x"])

    def test_a_fake_model_on_the_host_port_is_refused(self):
        with self.assertRaises(orchestrate.EngineError):
            orchestrate.execute(
                args("--test-fake-model", "http://127.0.0.1:11434"), {"HOME": "/h"},
                limits.parse_params({}), limits.make_plan(limits.parse_params({}), 2, 2 * GIB),
                {"origin_main": SHA}, Path(tempfile.mkdtemp()), launcher=lambda *a: 0,
            )


@unittest.skipUnless(usable(), "needs a systemd user manager with cpu and memory delegated")
class Live(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.sha = ("%08x" % os.getpid()).ljust(40, "e")
        self.addCleanup(cgroup.stop, cgroup.slice_name(self.sha))

    def run_execute(self, env, launcher, **extra):
        params = limits.parse_params(env)
        plan = limits.make_plan(params, 2, 2 * GIB)
        found = orchestrate.parser().parse_args([self.sha, "--test-instances", "django__django-11099", *extra])
        with mock.patch.object(orchestrate.cgroup.Sampler, "start", lambda self_: self_), mock.patch.object(
            orchestrate.cgroup.Sampler, "stop", lambda self_: self_.once()
        ):
            return orchestrate.execute(found, {"HOME": "/h", "PATH": os.environ["PATH"], "BENCH_GPU": "none"}, params, plan, {"origin_main": "o" * 40}, self.root, launcher=launcher), plan

    def work_in_slice(self, unit, slice_name, command, workdir, environ):
        busy = "import time\nend=time.time()+3\nwhile time.time()<end: pass"
        procs = [
            subprocess.Popen(["systemd-run", "--user", "--wait", "--quiet", "--collect", f"--slice={slice_name}", "-p", "CPUWeight=1", sys.executable, "-I", "-c", busy])
            for _ in range(3)
        ]
        return max(p.wait(timeout=60) for p in procs) or 7

    def test_limits_are_applied_read_back_and_recorded_in_the_run_directory(self):
        code, plan = self.run_execute({"BENCH_CPU_PERCENT": "100", "BENCH_MEM_PERCENT": "100"}, self.work_in_slice)
        self.assertEqual(code, 7)
        run = self.root / f"lite-{self.sha[:12]}"
        recorded = json.loads((run / "limits.json").read_text())
        self.assertEqual(recorded["limits"]["cpus"], 2.0)
        self.assertEqual(recorded["limits"]["mem_bytes"], 2 * GIB)
        self.assertEqual(recorded["limits"]["swap_max_bytes"], 0)
        self.assertEqual(recorded["params"]["cpu_percent"], 100.0)
        self.assertGreater(recorded["limits"]["cpu_nr_throttled"], 0)
        self.assertGreater(recorded["limits"]["memory_peak_bytes"], 0)
        self.assertGreaterEqual(len(json.loads((run / "samples.json").read_text())), 1)
        record = json.loads((run / "run.json").read_text())
        self.assertEqual(record["settings"]["requested_limits"]["cpus"], 2.0)
        self.assertEqual(record["epochs"][0]["effective"]["cpus"], 2.0)
        self.assertEqual(record["settings"]["nanna_commit"], self.sha)
        self.assertEqual(record["origin_main"], "o" * 40)

    def test_a_resume_with_other_limits_is_refused(self):
        self.run_execute({"BENCH_CPU_PERCENT": "100"}, lambda *a: 7)
        with self.assertRaises(settings.SettingsMismatch):
            self.run_execute({"BENCH_CPU_PERCENT": "50"}, lambda *a: 7)

    def test_an_identical_resume_adds_an_epoch(self):
        self.run_execute({}, lambda *a: 7)
        self.run_execute({}, lambda *a: 7)
        record = json.loads((self.root / f"lite-{self.sha[:12]}" / "run.json").read_text())
        self.assertEqual(len(record["epochs"]), 2)
        samples = json.loads((self.root / f"lite-{self.sha[:12]}" / "samples.json").read_text())
        self.assertEqual({s["epoch"] for s in samples}, {1, 2})

    def test_the_slice_is_stopped_at_the_end(self):
        self.run_execute({}, lambda *a: 7)
        self.assertFalse(cgroup.is_active(cgroup.slice_name(self.sha)))

    def test_seed_and_threads_are_recorded(self):
        self.run_execute({"BENCH_SEED": "9", "BENCH_THREADS": "3"}, lambda *a: 7)
        run = self.root / f"lite-{self.sha[:12]}"
        recorded = json.loads((run / "limits.json").read_text())
        self.assertEqual((recorded["params"]["seed"], recorded["params"]["threads"]), (9, 3))
        config = json.loads((run / "run-config.json").read_text())
        self.assertEqual(config["params"]["seed"], 9)

    def test_the_fake_model_flag_is_recorded_as_a_test_run(self):
        self.run_execute({}, lambda *a: 7, **{})
        record = json.loads((self.root / f"lite-{self.sha[:12]}" / "run.json").read_text())
        self.assertEqual(record["settings"]["test"]["instances"], "django__django-11099")


class Guards(unittest.TestCase):
    def test_no_bench_script_defaults_to_the_host_model_server(self):
        lib = support.LIB
        for name in ("sample.sh", "score.sh"):
            text = (lib / name).read_text()
            self.assertNotIn("11434", text)
        self.assertIn('--ollama-url "$URL"', (lib / "sample.sh").read_text())
        self.assertIn('--upstream "$URL"', (lib / "benchlib" / "pipeline.py").read_text())

    def test_lite_sh_unsets_git_variables_and_runs_python_isolated(self):
        text = (support.LIB.parent / "lite.sh").read_text()
        self.assertIn("GIT_", text)
        self.assertIn("python3 -I", text)


if __name__ == "__main__":
    unittest.main()
