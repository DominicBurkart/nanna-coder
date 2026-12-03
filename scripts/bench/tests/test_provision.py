import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import support  # noqa: F401
from fake_model import DIGEST, FakeModel
from benchlib import build, limits, modelserver, pipeline, runenv, settings
from benchlib.engine import EngineError

PINS = json.loads((support.LIB / "pins.json").read_text())
NAMES = runenv.names_for("e" * 40)


class Model(unittest.TestCase):
    def test_the_pinned_digest_is_what_the_fake_serves(self):
        self.assertEqual("sha256:" + DIGEST, PINS["model"]["digest"])

    def test_the_model_is_verified_against_its_pinned_digest(self):
        with FakeModel() as fake:
            self.assertEqual(modelserver.verify_model(fake.url, PINS), PINS["model"]["digest"])
            other = json.loads(json.dumps(PINS))
            other["model"]["digest"] = "sha256:" + "0" * 64
            with self.assertRaisesRegex(EngineError, "pinned"):
                modelserver.verify_model(fake.url, other)

    def test_a_missing_model_is_reported_as_none(self):
        with FakeModel() as fake:
            self.assertIsNone(modelserver.model_digest(fake.url, "other:model"))

    def test_the_server_is_ready_when_it_answers(self):
        with FakeModel() as fake:
            self.assertEqual(modelserver.wait_ready(fake.url, seconds=5), "0.0.0-fake")

    def test_a_server_that_never_answers_is_an_error(self):
        ticks = iter(range(0, 1000))
        with self.assertRaisesRegex(EngineError, "did not answer"):
            modelserver.wait_ready("http://127.0.0.1:1", seconds=3, clock=lambda: next(ticks), sleep=lambda s: None)

    def test_the_container_runs_in_the_slice_with_the_pinned_image_and_the_context(self):
        command = modelserver.run_command(NAMES, "img@sha256:1", "s.slice", "none", 65536, 5555)
        self.assertIn("--cgroup-parent=s.slice", command)
        self.assertIn("127.0.0.1:5555:11434", command)
        self.assertIn("OLLAMA_CONTEXT_LENGTH=65536", command)
        self.assertIn("OLLAMA_NUM_PARALLEL=1", command)
        self.assertEqual(command[-1], "img@sha256:1")
        self.assertNotIn("--device", command)
        self.assertIn(f"{NAMES['models']}:/root/.ollama", command)

    def test_the_rocm_variant_passes_the_gpu_devices(self):
        command = modelserver.run_command(NAMES, "img", "s.slice", "rocm", 65536, 5555)
        self.assertIn("/dev/kfd", command)

    def test_the_host_port_can_never_be_chosen(self):
        self.assertNotEqual(modelserver.free_port(), 11434)
        with self.assertRaises(EngineError):
            modelserver.start(mock.Mock(), PINS, NAMES, "s.slice", "none", 65536, ".", 11434)

    def test_gpu_choice(self):
        with mock.patch.object(modelserver.Path, "exists", return_value=False):
            self.assertEqual(modelserver.gpu_choice({}), "none")
            with self.assertRaises(EngineError):
                modelserver.gpu_choice({"BENCH_GPU": "rocm"})
        with mock.patch.object(modelserver.Path, "exists", return_value=True):
            self.assertEqual(modelserver.gpu_choice({}), "rocm")
            self.assertEqual(modelserver.gpu_choice({"BENCH_GPU": "none"}), "none")
        with self.assertRaises(EngineError):
            modelserver.gpu_choice({"BENCH_GPU": "cuda"})

    def test_the_image_follows_the_gpu_choice(self):
        self.assertEqual(modelserver.image_for(PINS, "none"), PINS["ollama"]["cpu"]["image"])
        self.assertEqual(modelserver.image_for(PINS, "rocm"), PINS["ollama"]["rocm"]["image"])


class Build(unittest.TestCase):
    def test_the_build_is_locked_and_runs_in_the_slice_with_the_cpu_budget(self):
        plan = limits.make_plan(limits.parse_params({"BENCH_CPU_PERCENT": "50"}), 8, 2**33)
        command = build.build_command(None, NAMES, PINS["builder"]["image"], "s.slice", build.cargo_jobs(plan))
        self.assertIn("--cgroup-parent=s.slice", command)
        self.assertIn("CARGO_BUILD_JOBS=4", command)
        self.assertIn(PINS["builder"]["image"], command)
        script = command[-1]
        self.assertEqual(script.count("--locked"), 2)
        self.assertIn("--features eval-runner --bin harness-score", script)
        self.assertNotIn("--offline", script)

    def test_one_cpu_still_builds(self):
        plan = limits.make_plan(limits.parse_params({"BENCH_CPU_PERCENT": "1"}), 8, 2**33)
        self.assertEqual(build.cargo_jobs(plan), 1)

    def test_the_source_is_the_exact_commit_archive(self):
        from test_checks import Repo

        class Case(Repo):
            def runTest(self):
                pass

        case = Case()
        case.setUp()
        case.addCleanup(lambda: None)
        with tempfile.TemporaryDirectory() as tmp:
            first = build.export_source(case.work, case.first, Path(tmp) / "a.tar")
            case.advance()
            again = build.export_source(case.work, case.first, Path(tmp) / "b.tar")
        self.assertEqual(first, again)

    def test_binary_hashes_are_recorded_and_changes_are_caught(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "src"
            source.mkdir()
            for name in build.BINARIES:
                (source / name).write_bytes(name.encode())
            logs = Path(tmp) / "logs"
            logs.mkdir()
            info = build.adopt_prebuilt(source, tmp, logs)
            self.assertEqual(set(info["binaries_sha256"]), set(build.BINARIES))
            self.assertIn("bin/nanna", (logs / "binaries.sha256").read_text())
            build.check_unchanged(info["binaries_sha256"], tmp)
            (Path(tmp) / "bin" / "nanna").write_bytes(b"other")
            with self.assertRaisesRegex(EngineError, "changed"):
                build.check_unchanged(info["binaries_sha256"], tmp)


class Shim(unittest.TestCase):
    def test_the_prepare_command_carries_the_limits_and_forced_options(self):
        seen = []
        with tempfile.TemporaryDirectory() as tmp:
            config = {"run_dir": tmp, "commit": "f" * 40, "dataset_revision": PINS["dataset"]["revision"]}
            params = limits.parse_params({"BENCH_SEED": "7", "BENCH_THREADS": "3"})
            with mock.patch.object(pipeline, "bash", lambda run, script, **kw: seen.append(script)):
                pipeline.prepare_shim(config, None, "sha256:img", params)
        script = seen[0]
        self.assertIn("--chat-option '\"seed\": 7'", script)
        self.assertIn("--chat-option '\"num_thread\": 3'", script)
        self.assertIn('--cgroup-parent "$BENCH_CGROUP_PARENT"', script)
        self.assertIn('--upstream "$URL"', script)
        self.assertIn("--commit " + "f" * 40, script)
        self.assertIn("--runner-timeout-secs", script)
        self.assertNotIn("--source-dir", script)

    def test_a_prepared_shim_is_not_prepared_again(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "shim").mkdir()
            (Path(tmp) / "shim" / "config.json").write_text("{}")
            with mock.patch.object(pipeline, "bash") as bash:
                pipeline.prepare_shim({"run_dir": tmp, "commit": "f" * 40, "dataset_revision": "r"}, None, "i", limits.parse_params({}))
            bash.assert_not_called()


class Locking(unittest.TestCase):
    def test_resolving_twice_gives_a_mismatch_when_a_tag_moved(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            (run / "s" / "data").mkdir(parents=True)
            (run / "s" / "image_manifest.txt").write_text("swebench/a:latest\nswebench/b:latest\n")
            (run / "s" / "data" / "swebench_lite_test.jsonl").write_text("{}\n")
            config = {"run_dir": tmp, "bench": "lite"}
            answers = {"docker.io/swebench/a:latest": "sha256:1", "docker.io/swebench/b:latest": "sha256:2"}
            with mock.patch.object(pipeline.locks, "skopeo_digest", side_effect=lambda ref: answers[ref]):
                self.assertEqual(pipeline.lock_scoring(config, None, PINS), "new")
                self.assertEqual(pipeline.lock_scoring(config, None, PINS), "same")
                answers["docker.io/swebench/b:latest"] = "sha256:9"
                with self.assertRaisesRegex(pipeline.locks.LockMismatch, "swebench/b"):
                    pipeline.lock_scoring(config, None, PINS)
            self.assertEqual(settings.read_json(run / "locks.json")["scoring_images"]["swebench/b:latest"], "sha256:2")


if __name__ == "__main__":
    unittest.main()
