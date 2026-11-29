import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "merge_reports.py"
IDS = [f"repo__repo-{n}" for n in range(500)]
CATEGORIES = ("resolved_ids", "unresolved_ids", "empty_patch_ids", "error_ids")


class MergeReports(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dataset = self.write_dataset(IDS)

    def write_dataset(self, ids):
        path = self.root / "dataset.jsonl"
        path.write_text("".join(json.dumps({"instance_id": i}) + "\n" for i in ids))
        return path

    def run_dir(self, name, model="m", schema=2, infra=(), ambiguous=(), **outcomes):
        run = self.root / name
        run.mkdir()
        report = {key: outcomes.get(key.removesuffix("_ids"), []) for key in CATEGORIES}
        report["schema_version"] = schema
        report["infra_failure_ids"] = list(infra)
        report["ambiguous_failure_ids"] = list(ambiguous)
        (run / f"{model}.{name}.json").write_text(json.dumps(report))
        return run

    def manifest(self, ids):
        path = self.root / "manifest.json"
        path.write_text(json.dumps({"instance_ids": ids}))
        return path

    def merge(self, *runs, options=()):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *map(str, options), str(self.dataset), *map(str, runs)],
            capture_output=True,
            text=True,
        )

    def assertRejected(self, result, *fragments):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(result.stdout, "")
        for fragment in fragments:
            self.assertIn(fragment, result.stderr)

    def test_counts_every_category_and_missing_of_500(self):
        a = self.run_dir("a", resolved=IDS[:2], unresolved=IDS[2:3])
        b = self.run_dir("b", empty_patch=IDS[3:4], error=IDS[4:5])
        result = self.merge(a, b)
        self.assertEqual(result.returncode, 0, result.stderr)
        merged = json.loads(result.stdout)
        self.assertEqual(
            merged["counts"],
            {"total": 500, "resolved": 2, "unresolved": 1, "empty_patch": 1, "error": 1, "infra_failure": 0, "ambiguous_failure": 0, "missing": 495},
        )
        self.assertEqual(merged["resolved_ids"], sorted(IDS[:2]))
        self.assertEqual(merged["missing_ids"], sorted(IDS[5:]))

    def test_complete_run_has_nothing_missing(self):
        result = self.merge(self.run_dir("a", resolved=IDS))
        self.assertEqual(json.loads(result.stdout)["counts"]["missing"], 0)

    def test_rejects_id_resolved_in_one_run_and_unresolved_in_another(self):
        a = self.run_dir("a", resolved=IDS[:1])
        b = self.run_dir("b", unresolved=IDS[:1])
        self.assertRejected(self.merge(a, b), IDS[0], "a", "b")

    def test_rejects_id_with_the_same_outcome_in_two_runs(self):
        a = self.run_dir("a", resolved=IDS[:1])
        b = self.run_dir("b", resolved=IDS[:1])
        self.assertRejected(self.merge(a, b), IDS[0])

    def test_rejects_the_same_run_passed_twice(self):
        a = self.run_dir("a", resolved=IDS[:1])
        self.assertRejected(self.merge(a, a), IDS[0])

    def test_rejects_id_in_two_categories_of_one_report(self):
        a = self.run_dir("a", resolved=IDS[:1], error=IDS[:1])
        self.assertRejected(self.merge(a), IDS[0])

    def test_rejects_id_outside_the_dataset(self):
        a = self.run_dir("a", resolved=["other__other-1"])
        self.assertRejected(self.merge(a), "other__other-1")

    def test_rejects_run_without_a_report(self):
        empty = self.root / "crashed"
        empty.mkdir()
        self.assertRejected(self.merge(self.run_dir("a", resolved=IDS[:1]), empty), "crashed")

    def test_rejects_reports_from_different_models(self):
        a = self.run_dir("a", model="gold", resolved=IDS[:1])
        b = self.run_dir("b", model="nanna", resolved=IDS[1:2])
        self.assertRejected(self.merge(a, b), "gold", "nanna")

    def test_rejects_a_report_of_another_schema(self):
        self.assertRejected(self.merge(self.run_dir("a", schema=1, resolved=IDS[:1])), "schema")

    def test_rejects_a_dataset_that_is_not_500_unique_ids(self):
        self.dataset = self.write_dataset(IDS[:499] + IDS[:1])
        self.assertRejected(self.merge(self.run_dir("a", resolved=IDS[:1])), "500")

    def test_lite_counts_missing_of_300(self):
        self.dataset = self.write_dataset(IDS[:300])
        result = self.merge(self.run_dir("a", resolved=IDS[:1]), options=("--bench", "lite"))
        self.assertEqual(result.returncode, 0, result.stderr)
        counts = json.loads(result.stdout)["counts"]
        self.assertEqual((counts["total"], counts["missing"]), (300, 299))

    def test_lite_rejects_a_dataset_of_another_size(self):
        self.assertRejected(self.merge(self.run_dir("a", resolved=IDS[:1]), options=("--bench", "lite")), "300")

    def test_a_manifest_limits_the_expected_ids(self):
        pilot = IDS[:3]
        result = self.merge(
            self.run_dir("a", resolved=pilot[:1], empty_patch=pilot[1:2]),
            options=("--manifest", self.manifest(pilot)),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        merged = json.loads(result.stdout)
        self.assertEqual(
            merged["counts"],
            {"total": 3, "resolved": 1, "unresolved": 0, "empty_patch": 1, "error": 0, "infra_failure": 0, "ambiguous_failure": 0, "missing": 1},
        )
        self.assertEqual(merged["missing_ids"], pilot[2:])

    def test_a_manifest_accepts_a_dataset_holding_only_its_rows(self):
        self.dataset = self.write_dataset(IDS[:2])
        result = self.merge(self.run_dir("a", resolved=IDS[:2]), options=("--manifest", self.manifest(IDS[:2])))
        self.assertEqual(json.loads(result.stdout)["counts"]["total"], 2)

    def test_rejects_a_reported_id_outside_the_manifest(self):
        a = self.run_dir("a", resolved=IDS[5:6])
        self.assertRejected(self.merge(a, options=("--manifest", self.manifest(IDS[:2]))), IDS[5], "manifest")

    def test_rejects_a_manifest_id_the_dataset_lacks(self):
        a = self.run_dir("a", resolved=IDS[:1])
        wanted = [IDS[0], "other__other-1"]
        self.assertRejected(self.merge(a, options=("--manifest", self.manifest(wanted))), "other__other-1")

    def test_rejects_a_manifest_with_repeated_ids(self):
        a = self.run_dir("a", resolved=IDS[:1])
        self.assertRejected(self.merge(a, options=("--manifest", self.manifest(IDS[:1] * 2))), "unique")

    def test_flagged_failures_are_reported_apart_and_listed_for_rescoring(self):
        a = self.run_dir("a", unresolved=IDS[:2], error=IDS[2:3], infra=[IDS[0], IDS[2]], ambiguous=IDS[1:2])
        merged = json.loads(self.merge(a).stdout)
        counts = merged["counts"]
        self.assertEqual((counts["unresolved"], counts["error"]), (0, 0))
        self.assertEqual((counts["infra_failure"], counts["ambiguous_failure"]), (2, 1))
        self.assertEqual(merged["infra_failure_ids"], sorted([IDS[0], IDS[2]]))
        self.assertEqual(merged["ambiguous_failure_ids"], IDS[1:2])
        self.assertEqual(merged["rescore_ids"], sorted(IDS[:3]))

    def test_a_clean_rescore_replaces_a_flagged_outcome(self):
        a = self.run_dir("a", unresolved=IDS[:1], infra=IDS[:1])
        b = self.run_dir("b", unresolved=IDS[:1], infra=IDS[:1])
        c = self.run_dir("c", resolved=IDS[:1])
        result = self.merge(a, b, c)
        self.assertEqual(result.returncode, 0, result.stderr)
        merged = json.loads(result.stdout)
        self.assertEqual(merged["resolved_ids"], IDS[:1])
        self.assertEqual((merged["counts"]["infra_failure"], merged["rescore_ids"]), (0, []))
        self.assertEqual(merged["counts"]["missing"], 499)

    def test_repeatedly_flagged_ids_are_counted_once(self):
        a = self.run_dir("a", unresolved=IDS[:1], ambiguous=IDS[:1])
        b = self.run_dir("b", error=IDS[:1], infra=IDS[:1])
        counts = json.loads(self.merge(a, b).stdout)["counts"]
        self.assertEqual((counts["infra_failure"], counts["ambiguous_failure"], counts["missing"]), (1, 0, 499))

    def test_rejects_no_runs(self):
        self.assertRejected(self.merge(), "usage")


if __name__ == "__main__":
    unittest.main()
