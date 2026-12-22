import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
IDS = ["a__a-1", "b__b-2", "c__c-3"]
MPL = ["matplotlib__matplotlib-5", "matplotlib__matplotlib-6"]
MODULE = ["-m", "swebench.harness.run_evaluation"]
RUN_BATCH = r"""
import json, os, sys
from pathlib import Path
run, preds, batch = sys.argv[1:]
ids = [l.rsplit(".", 1)[1].removesuffix(":latest").replace("_1776_", "__") for l in Path(batch).read_text().split()]
rows = {r["instance_id"]: r for r in map(json.loads, Path(preds).read_text().splitlines())}
with open(os.environ["CALLS"], "a") as calls:
    calls.write(json.dumps({"run": run, "ids": ids, "workers": os.environ.get("MAX_WORKERS"), "keep": os.environ.get("KEEP_IMAGES")}) + "\n")
out = Path(os.environ["RUNS"]) / run
out.mkdir(parents=True)
if os.environ.get("FAIL_ON") in ids:
    sys.exit(1)
done = []
for iid in ids:
    if iid not in rows or iid == os.environ.get("ERROR_ON"):
        continue
    model = rows[iid]["model_name_or_path"]
    logs = out / "logs" / "run_evaluation" / run / model / iid
    logs.mkdir(parents=True)
    (logs / "patch.diff").write_text(rows[iid]["model_patch"])
    (logs / "report.json").write_text(json.dumps({iid: {"resolved": True, "scored_by": run}}))
    done.append(iid)
flagged = {key: [i for i in os.environ.get(key.upper(), "").split() if i in done] for key in ("infra", "ambiguous")}
(out / f"m.{run}.json").write_text(json.dumps({"schema_version": 2, "resolved_ids": done, "infra_failure_ids": flagged["infra"], "ambiguous_failure_ids": flagged["ambiguous"]}))
"""


class Finalize(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.scorer = self.root / "scorer"
        shutil.copytree(SCRIPTS, self.scorer, ignore=shutil.ignore_patterns("tests", "__pycache__"))
        self.stub(self.scorer / "run_batch.sh", f'exec "{sys.executable}" -I "{self.root / "run_batch.py"}" "$@"')
        (self.root / "run_batch.py").write_text(RUN_BATCH)
        self.stub(self.root / "venv" / "bin" / "python", f'exec "{sys.executable}" "$@"')
        data = self.root / "data"
        data.mkdir()
        self.dataset = data / "swebench_lite_test.jsonl"
        self.dataset.write_text(
            "".join(
                json.dumps({"instance_id": i, "image": f"swebench/sweb.eval.x86_64.{i.replace('__', '_1776_')}:latest"}) + "\n"
                for i in [*IDS, *MPL]
            )
        )
        table = self.scorer / "benchmarks.py"
        digest = hashlib.sha256(self.dataset.read_bytes()).hexdigest()
        table.write_text(table.read_text().replace("ec84a8f7798a2d7f4d91bfa54a819f4340c504ee673076978e892230ea901c34", digest))
        self.verify = self.root / "state" / "verify"
        self.verify.mkdir(parents=True)
        self.calls = self.root / "calls.jsonl"

    def stub(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)

    def finalize(self, patches, name="SWE-bench/SWE-bench_Lite", module=MODULE, **extra):
        predictions = self.verify / "predictions.json"
        predictions.write_text(
            json.dumps([{"instance_id": i, "model_patch": p, "model_name_or_path": "m"} for i, p in patches.items()])
        )
        return subprocess.run(
            ["python", *module, "--predictions_path", str(predictions), "--dataset_name", name,
             "--max_workers", "2", "--run_id", "pilot"],
            capture_output=True,
            text=True,
            cwd=self.verify,
            env={
                "PATH": f"{self.scorer / 'finalize'}:{os.environ['PATH']}",
                "ROOT": str(self.root),
                "BENCH": "lite",
                "CALLS": str(self.calls),
                "SCORE_BATCH_SIZE": "2",
                **extra,
            },
        )

    def recorded(self):
        return [json.loads(l) for l in self.calls.read_text().splitlines()] if self.calls.exists() else []

    def delivered(self):
        base = self.verify / "logs" / "run_evaluation" / "pilot" / "m"
        return {p.parent.name: json.loads(p.read_text())[p.parent.name]["scored_by"] for p in base.glob("*/report.json")}

    def test_predictions_are_scored_in_batches_and_delivered_where_harness_score_reads(self):
        result = self.finalize({i: "p\n" for i in IDS})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.recorded(),
            [
                {"run": "pilot-001", "ids": IDS[:2], "workers": "2", "keep": "1"},
                {"run": "pilot-002", "ids": IDS[2:], "workers": "2", "keep": "1"},
            ],
        )
        self.assertEqual(self.delivered(), {IDS[0]: "pilot-001", IDS[1]: "pilot-001", IDS[2]: "pilot-002"})

    def test_each_isolated_instance_is_its_own_numbered_batch_after_the_others(self):
        ids = [MPL[0], *IDS, MPL[1]]
        result = self.finalize({i: "p\n" for i in ids})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [(c["run"], c["ids"]) for c in self.recorded()],
            [("pilot-001", IDS[:2]), ("pilot-002", IDS[2:]), ("pilot-003", MPL[:1]), ("pilot-004", MPL[1:])],
        )
        self.assertEqual(sorted(self.delivered()), sorted(ids))

    def test_a_failed_batch_fails_the_call_and_a_rerun_scores_only_the_rest(self):
        patches = {i: "p\n" for i in IDS}
        result = self.finalize(patches, FAIL_ON=IDS[2])
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "runs" / "pilot-002").exists())
        self.assertTrue((self.root / "runs" / "failed-pilot-002").is_dir())
        self.calls.unlink()
        result = self.finalize(patches)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([c["ids"] for c in self.recorded()], [IDS[2:]])
        self.assertEqual(sorted(self.delivered()), IDS)

    def test_a_changed_patch_is_scored_again_and_replaces_the_delivered_report(self):
        self.assertEqual(self.finalize({IDS[0]: "old\n"}).returncode, 0)
        self.assertEqual(self.finalize({IDS[0]: "new\n"}).returncode, 0)
        self.assertEqual(self.delivered(), {IDS[0]: "pilot-002"})

    def test_an_instance_without_a_report_is_not_delivered(self):
        result = self.finalize({IDS[0]: "p\n", IDS[1]: "p\n"}, ERROR_ON=IDS[1])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.delivered()), [IDS[0]])
        self.assertIn(IDS[1], result.stderr)

    def test_images_are_kept_unless_removal_is_asked_for(self):
        self.assertEqual(self.finalize({IDS[0]: "p\n"}).returncode, 0)
        self.assertEqual(self.finalize({IDS[1]: "p\n"}, KEEP_IMAGES="0").returncode, 0)
        self.assertEqual([c["keep"] for c in self.recorded()], ["1", "0"])

    def test_flagged_failures_are_not_delivered_and_are_scored_again(self):
        patches = {i: "p\n" for i in IDS}
        result = self.finalize(patches, INFRA=IDS[0], AMBIGUOUS=IDS[1])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.delivered()), [IDS[2]])
        for word in (IDS[0], IDS[1], "infrastructure"):
            self.assertIn(word, result.stderr)
        self.calls.unlink()
        self.assertEqual(self.finalize(patches).returncode, 0)
        self.assertEqual([c["ids"] for c in self.recorded()], [IDS[:2]])
        self.assertEqual(sorted(self.delivered()), IDS)

    def test_ambiguous_failures_can_be_accepted_but_infrastructure_ones_cannot(self):
        result = self.finalize({i: "p\n" for i in IDS[:2]}, INFRA=IDS[0], AMBIGUOUS=IDS[1], ACCEPT_AMBIGUOUS="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.delivered()), [IDS[1]])

    def test_the_report_directory_exists_when_nothing_can_be_delivered(self):
        result = self.finalize({IDS[0]: "p\n"}, INFRA=IDS[0])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.verify / "logs" / "run_evaluation" / "pilot" / "m").is_dir())

    def test_a_dataset_name_other_than_the_selected_benchmark_is_refused(self):
        result = self.finalize({IDS[0]: "p\n"}, name="SWE-bench/SWE-bench_Verified")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SWE-bench/SWE-bench_Lite", result.stderr)
        self.assertEqual(self.recorded(), [])

    def test_an_id_outside_the_dataset_is_refused_before_any_scoring(self):
        result = self.finalize({IDS[0]: "p\n", "z__z-9": "p\n"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("z__z-9", result.stderr)
        self.assertEqual(self.recorded(), [])

    def test_a_changed_dataset_is_refused(self):
        self.dataset.write_text("{}\n")
        result = self.finalize({IDS[0]: "p\n"})
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])

    def test_only_the_evaluation_module_is_handled(self):
        result = self.finalize({IDS[0]: "p\n"}, module=["-m", "http.server"])
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])


if __name__ == "__main__":
    unittest.main()
