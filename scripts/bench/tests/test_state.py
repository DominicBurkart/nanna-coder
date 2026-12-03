import json
import tempfile
import unittest
from pathlib import Path

import support  # noqa: F401
from benchlib import limits, locks, runenv, settings

GIB = 2**30
PINS = json.loads((support.LIB / "pins.json").read_text())


def frozen(**env):
    plan = limits.make_plan(limits.parse_params(env), 4, 8 * GIB)
    return settings.frozen("a" * 40, plan, PINS, "none", "private-container")


class Freeze(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_first_run_writes_and_a_second_identical_run_resumes(self):
        self.assertEqual(settings.freeze(self.dir, frozen()), "new")
        self.assertEqual(settings.freeze(self.dir, frozen()), "resumed")

    def test_every_parameter_is_frozen(self):
        settings.freeze(self.dir, frozen())
        for env in (
            {"BENCH_CPU_PERCENT": "50"}, {"BENCH_MEM_PERCENT": "50"}, {"BENCH_SEED": "1"}, {"BENCH_THREADS": "2"},
        ):
            with self.subTest(env=env), self.assertRaisesRegex(settings.SettingsMismatch, "refusing to resume"):
                settings.freeze(self.dir, frozen(**env))

    def test_a_changed_pin_or_constant_is_refused(self):
        settings.freeze(self.dir, frozen())
        changed = frozen()
        changed["constants"] = dict(changed["constants"], max_turns=100)
        with self.assertRaisesRegex(settings.SettingsMismatch, "max_turns"):
            settings.freeze(self.dir, changed)
        changed = frozen()
        changed["pins"] = json.loads(json.dumps(PINS))
        changed["pins"]["model"]["digest"] = "sha256:0"
        with self.assertRaisesRegex(settings.SettingsMismatch, "digest"):
            settings.freeze(self.dir, changed)

    def test_the_commit_is_frozen(self):
        settings.freeze(self.dir, frozen())
        other = frozen()
        other["nanna_commit"] = "b" * 40
        with self.assertRaises(settings.SettingsMismatch):
            settings.freeze(self.dir, other)

    def test_the_hard_constants_are_the_agreed_ones(self):
        c = settings.CONSTANTS
        self.assertEqual(
            (c["max_turns"], c["instance_timeout_secs"], c["max_inactivity_secs"], c["model_timeout_secs"], c["num_ctx"]),
            (200, 604800, 0, 86400, 65536),
        )
        self.assertTrue(c["containers_only"])
        self.assertFalse(c["host_fallback"])

    def test_epochs_and_updates_accumulate(self):
        settings.freeze(self.dir, frozen())
        self.assertEqual(settings.add_epoch(self.dir, {"a": 1}), 1)
        self.assertEqual(settings.add_epoch(self.dir, {"a": 2}), 2)
        settings.update(self.dir, status="x")
        self.assertEqual(settings.read_json(self.dir / "run.json")["status"], "x")


class Locks(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "locks.json"

    def document(self, scoring):
        return locks.build(PINS, list(scoring), scoring, "r" * 64, "d" * 64)

    def test_resolution_is_per_key_and_sorted(self):
        found = locks.resolve_scoring(["b", "a"], resolver=lambda ref: "sha256:" + ref[-1])
        self.assertEqual(list(found), ["a", "b"])
        self.assertEqual(found["a"], "sha256:a")

    def test_a_resolution_failure_propagates(self):
        def fail(ref):
            raise locks.LockMismatch("down")

        with self.assertRaises(locks.LockMismatch):
            locks.resolve_scoring(["a"], resolver=fail)

    def test_new_then_same(self):
        document = self.document({"x": "sha256:1"})
        self.assertEqual(locks.write_or_compare(self.path, document), "new")
        self.assertEqual(locks.write_or_compare(self.path, document), "same")

    def test_a_moved_tag_is_refused_and_named(self):
        locks.write_or_compare(self.path, self.document({"x": "sha256:1", "y": "sha256:2"}))
        with self.assertRaisesRegex(locks.LockMismatch, "scoring_images.y"):
            locks.write_or_compare(self.path, self.document({"x": "sha256:1", "y": "sha256:3"}))

    def test_a_changed_pin_is_refused(self):
        locks.write_or_compare(self.path, self.document({"x": "sha256:1"}))
        other = self.document({"x": "sha256:1"})
        other["builder_image"] = "docker.io/library/rust@sha256:0"
        with self.assertRaisesRegex(locks.LockMismatch, "builder_image"):
            locks.write_or_compare(self.path, other)

    def test_the_lock_holds_every_pinned_artifact(self):
        document = self.document({"x": "sha256:1"})
        for key in ("builder_image", "agent_base", "ollama_images", "model", "dataset", "scorer", "requirements_lock_sha256", "scoring_images"):
            self.assertIn(key, document)
        self.assertEqual(document["dataset"]["revision"], "b0dde1093fe417d83b7184254edf8199c1f0dff5")
        self.assertEqual(document["scorer"], "swebench==5.0.2")
        self.assertTrue(document["model"]["digest"].startswith("sha256:"))

    def test_every_pinned_image_is_by_digest(self):
        self.assertIn("@sha256:", PINS["builder"]["image"])
        self.assertIn("@sha256:", PINS["agent_base"])
        for variant in PINS["ollama"].values():
            self.assertIn("@sha256:", variant["image"])

    def test_the_agent_containerfile_uses_the_pinned_base(self):
        self.assertIn(PINS["agent_base"], (support.LIB / "record" / "image" / "Containerfile").read_text())

    def test_the_scorer_pin_matches_the_requirements_lock(self):
        self.assertIn(PINS["scorer"], (support.LIB / "scorer" / "requirements.lock").read_text())

    def test_the_dataset_pin_matches_the_manifest(self):
        manifest = json.loads((support.LIB / "record" / "manifests" / "lite.json").read_text())
        self.assertEqual(manifest["source"]["dataset_revision"], PINS["dataset"]["revision"])
        self.assertEqual(manifest["source"]["dataset_id"], PINS["dataset"]["id"])


class Env(unittest.TestCase):
    def test_the_run_environment_points_everything_at_the_run(self):
        from benchlib.engine import Engine

        with tempfile.TemporaryDirectory() as tmp:
            engine = Engine(tmp, "c" * 40, environ={"HOME": "/h"}, uid=1234)
            config = {
                "run_dir": tmp, "manifest": "/m.json", "model": "gemma4:e4b", "commit": "c" * 40, "num_ctx": 65536,
                "slice": "nannabench_x.slice", "repo": "/repo",
            }
            text = runenv.render(config, engine, "http://127.0.0.1:5555", settings.CONSTANTS)
        self.assertIn("export URL=http://127.0.0.1:5555", text)
        self.assertIn("export BENCH_CGROUP_PARENT=nannabench_x.slice", text)
        self.assertIn(f"export CONTAINERS_STORAGE_CONF={tmp}/store/storage.conf", text)
        self.assertIn("export XDG_RUNTIME_DIR=/run/user/1234/nbcccccccc", text)
        self.assertIn("export BENCH_TIMEOUT_SECS=604800", text)
        self.assertIn("export BENCH_MAX_TURNS=200", text)
        self.assertNotIn("11434", text)
        self.assertIn("unset DOCKER_HOST", text)

    def test_names_are_unique_to_the_commit(self):
        names = runenv.names_for("d" * 40)
        self.assertTrue(all(v.startswith("nannabench-dddddddddddd") for v in names.values()))


if __name__ == "__main__":
    unittest.main()
