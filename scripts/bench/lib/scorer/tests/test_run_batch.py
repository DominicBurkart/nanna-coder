import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
BATCH = "swebench/sweb.eval.x86_64.a_1776_a-1:latest\nswebench/sweb.eval.x86_64.b_1776_b-2:latest\n"
MPL = [f"swebench/sweb.eval.x86_64.matplotlib_1776_matplotlib-{n}:latest" for n in (5, 6)]
IDS = ["matplotlib__matplotlib-5", "matplotlib__matplotlib-6"]


class RunBatch(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        scorer = self.root / "scorer"
        scorer.mkdir()
        for name in ("env.sh", "run_batch.sh"):
            shutil.copy(SCRIPTS / name, scorer / name)
        self.log = self.root / "calls.log"
        self.stub(scorer / "pull_images.sh", 'echo pull >>"$CALLS"; sed "s/^/pulled</; s/$/>/" "$1" >>"$CALLS"')
        self.stub(scorer / "isolated.sh", 'echo "isolated $*" >>"$CALLS"; exit "${ISOLATED_EXIT:-0}"')
        self.stub(scorer / "evaluate.sh", 'echo "evaluate $#" >>"$CALLS"; printf "arg<%s>\\n" "$@" >>"$CALLS"')
        self.stub(self.root / "bin" / "podman", 'echo "podman ${*: -2}" >>"$CALLS"')
        self.stub(self.root / "venv" / "bin" / "python", f'exec "{sys.executable}" "$@"')
        self.batch = self.root / "batch.txt"
        self.batch.write_text(BATCH)
        self.script = scorer / "run_batch.sh"

    def stub(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)

    def predictions(self, *ids):
        path = self.root / "preds.jsonl"
        path.write_text("".join(json.dumps({"instance_id": i}) + "\n" for i in ids))
        return path

    def run_batch(self, predictions, **extra):
        env = {
            "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
            "ROOT": str(self.root),
            "CALLS": str(self.log),
            **extra,
        }
        result = subprocess.run(
            [str(self.script), "run", str(predictions), str(self.batch)],
            capture_output=True,
            text=True,
            env=env,
        )
        calls = self.log.read_text().splitlines() if self.log.exists() else []
        return result, calls

    def test_batch_without_any_predicted_id_does_nothing_and_succeeds(self):
        result, calls = self.run_batch(self.predictions("c__c-3"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [])
        self.assertIn("no predictions", result.stdout)

    def test_only_predicted_ids_are_evaluated(self):
        result, calls = self.run_batch(self.predictions("b__b-2", "c__c-3"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([c for c in calls if c.startswith("arg<")][2:], ["arg<b__b-2>"])
        self.assertEqual(calls[0], "pull")
        self.assertEqual(sum(c.startswith("podman rmi") for c in calls), 2)

    def test_gold_evaluates_the_whole_batch(self):
        result, calls = self.run_batch("gold")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [c for c in calls if c.startswith("arg<")],
            ["arg<run>", "arg<gold>", "arg<a__a-1>", "arg<b__b-2>"],
        )

    def test_unreadable_predictions_fail_without_side_effects(self):
        broken = self.root / "broken.jsonl"
        broken.write_text("not json\n")
        result, calls = self.run_batch(broken)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, [])

    def test_keep_images_skips_removal(self):
        result, calls = self.run_batch("gold", KEEP_IMAGES="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(c.startswith("podman rmi") for c in calls))

    def test_a_lone_isolated_instance_takes_the_run_id_and_never_touches_the_default_store(self):
        self.batch.write_text(MPL[0] + "\n")
        predictions = self.predictions(IDS[0])
        result, calls = self.run_batch(predictions)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [f"isolated score run {predictions} {MPL[0]} {IDS[0]}"])

    def test_a_mixed_batch_gives_each_isolated_instance_its_own_run(self):
        self.batch.write_text(BATCH + "".join(f"{key}\n" for key in MPL))
        result, calls = self.run_batch("gold")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [c for c in calls if c.startswith("pulled<")],
            [f"pulled<{key}>" for key in BATCH.split()],
        )
        self.assertEqual(
            [c for c in calls if c.startswith("arg<")],
            ["arg<run>", "arg<gold>", "arg<a__a-1>", "arg<b__b-2>"],
        )
        self.assertEqual(
            [c for c in calls if c.startswith("podman rmi")],
            [f"podman rmi docker.io/{key}" for key in BATCH.split()],
        )
        self.assertEqual(
            [c for c in calls if c.startswith("isolated")],
            [f"isolated score run-{iid} gold {key} {iid}" for key, iid in zip(MPL, IDS)],
        )

    def test_only_predicted_isolated_instances_are_scored(self):
        self.batch.write_text("".join(f"{key}\n" for key in MPL))
        result, calls = self.run_batch(self.predictions(IDS[1]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([c.split()[2] for c in calls], ["run"])
        self.assertIn(IDS[1], calls[0])

    def test_a_failed_isolated_instance_fails_the_batch(self):
        self.batch.write_text("".join(f"{key}\n" for key in MPL))
        result, calls = self.run_batch("gold", ISOLATED_EXIT="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(calls), 1)


if __name__ == "__main__":
    unittest.main()
