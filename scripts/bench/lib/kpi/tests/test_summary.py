import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import Fixture, TempCase

import export
import summary

TELEMETRY = {
    "params": {"cpu_percent": 100.0, "mem_percent": 100.0, "cpuset": None, "seed": None, "threads": None},
    "limits": {
        "cpu_percent": 100.0, "mem_percent": 100.0, "cpus": 16.0, "mem_bytes": 1000,
        "cpu_nr_throttled": 3, "cpu_throttled_s": 1.5, "memory_peak_bytes": 500, "oom_kills": 0,
        "psi": {"memory_full_avg10_max": 2.0},
    },
}
INSTANCE_KEYS = {
    "instance_id", "resolved", "audit_flagged", "scorer_path", "infra_failed", "agent_wall_s",
    "final_attempt_s", "turns", "hit_turn_limit", "error_category",
}
TOP_KEYS = {
    "schema", "release", "run_id", "nanna_commit", "scorer_version", "dataset", "model", "num_ctx",
    "max_turns", "host", "params", "limits", "gold_unscorable", "instances",
}


class Summary(TempCase):
    def build(self, gold=None, release="0.1", **changes):
        fixture = Fixture(self.root, ids=["r__r-1", "r__r-2", "r__r-3"], resolved=2)
        inputs = fixture.inputs(**changes)
        meta, rows, _ = export.collect(inputs)
        chosen = json.loads(fixture.manifest.read_text())
        found = summary.build(
            meta, rows, chosen["instance_ids"], {"num_ctx": 65536, "max_turns": 200, "run_id": "run-1"},
            TELEMETRY, gold or [], release,
        )
        return found, fixture

    def test_schema_one_has_exactly_the_agreed_fields(self):
        found, _ = self.build()
        self.assertEqual(set(found), TOP_KEYS)
        self.assertEqual(found["schema"], 1)
        self.assertEqual(set(found["dataset"]), {"id", "revision", "instances_total", "instances_scored"})
        self.assertEqual(set(found["model"]), {"name", "digest"})
        self.assertEqual((found["num_ctx"], found["max_turns"], found["release"]), (65536, 200, "0.1"))
        for item in found["instances"]:
            self.assertEqual(set(item), INSTANCE_KEYS)

    def test_no_clean_count_and_no_contention_fields(self):
        found, _ = self.build()
        text = json.dumps(found)
        for word in ("clean", "contended", "contention"):
            self.assertNotIn(word, text)

    def test_samples_are_not_in_the_summary(self):
        found, _ = self.build()
        self.assertNotIn("samples", found["limits"])
        self.assertEqual(found["limits"]["cpu_nr_throttled"], 3)
        self.assertEqual(found["limits"]["psi"]["memory_full_avg10_max"], 2.0)
        self.assertEqual(found["params"]["cpu_percent"], 100.0)

    def test_instances_cover_the_manifest(self):
        found, fixture = self.build()
        self.assertEqual([i["instance_id"] for i in found["instances"]], json.loads(fixture.manifest.read_text())["instance_ids"])
        self.assertEqual(found["dataset"]["instances_total"], len(found["instances"]))

    def test_resolved_is_the_official_verdict_and_flags_are_separate(self):
        found, _ = self.build()
        by = {i["instance_id"]: i for i in found["instances"]}
        self.assertTrue(by["r__r-1"]["resolved"])
        self.assertTrue(by["r__r-1"]["audit_flagged"])
        self.assertTrue(by["r__r-2"]["resolved"])
        self.assertFalse(by["r__r-2"]["audit_flagged"])
        self.assertIsNone(by["r__r-1"]["error_category"])
        self.assertEqual(by["r__r-1"]["turns"], 2)

    def test_unattempted_instances_are_listed_not_resolved(self):
        found, _ = self.build()
        missing = [i for i in found["instances"] if i["error_category"] == "not_attempted"]
        self.assertTrue(missing)
        self.assertFalse(any(i["resolved"] for i in missing))

    def test_isolated_scorer_path_is_per_prefix(self):
        found = summary.instance_entries(["matplotlib__m-1", "r__r-1"], {}, {})
        self.assertEqual([i["scorer_path"] for i in found], ["isolated", "shared"])

    def test_scored_count_comes_from_the_scorer(self):
        found, _ = self.build()
        self.assertEqual(found["dataset"]["instances_scored"], 3)
        self.assertEqual(found["scorer_version"], "swebench-5.0.2")


class Gold(TempCase):
    def write(self, value):
        path = self.root / "gold.json"
        path.write_text(json.dumps(value))
        return path

    def test_none_and_empty_mean_none(self):
        self.assertEqual(summary.load_gold_unscorable(None), [])
        self.assertEqual(summary.load_gold_unscorable(self.write([])), [])

    def test_entries_are_sorted_and_kept(self):
        found = summary.load_gold_unscorable(
            self.write([{"instance_id": "b__b-1", "reason": "x"}, {"instance_id": "a__a-1", "reason": "y"}])
        )
        self.assertEqual([i["instance_id"] for i in found], ["a__a-1", "b__b-1"])

    def test_bad_entries_are_refused(self):
        for bad in (
            {"instance_id": "a"},
            [{"instance_id": "a"}],
            [{"instance_id": "a", "reason": " "}],
            [{"instance_id": "a", "reason": "x", "extra": 1}],
            [{"instance_id": "a", "reason": "x"}, {"instance_id": "a", "reason": "y"}],
            "text",
        ):
            with self.subTest(bad=bad), self.assertRaises(summary.SummaryError):
                summary.load_gold_unscorable(self.write(bad))

    def test_the_committed_file_is_empty_until_gold_validation_runs(self):
        committed = Path(__file__).resolve().parents[3] / "gold_unscorable.json"
        self.assertEqual(summary.load_gold_unscorable(committed), [])


class Categories(unittest.TestCase):
    def test_categories(self):
        cases = [
            ("resolved", {}, {}, None),
            ("unresolved", {"infra_failed": True}, {}, "infra_failure"),
            ("empty_patch", {}, {}, "empty_patch"),
            ("scorer_error", {}, {}, "scorer_error"),
            ("unresolved", {"hit_turn_limit": True}, {}, "turn_limit"),
            ("unresolved", {}, {"terminal_reason": "timeout"}, "timeout"),
            ("unresolved", {}, {"terminal_reason": "completed"}, "unresolved"),
        ]
        for outcome, facts, last, expected in cases:
            with self.subTest(outcome=outcome, facts=facts, last=last):
                self.assertEqual(summary.error_category(outcome, facts, last), expected)


class Limits(TempCase):
    def test_the_export_carries_the_limit_telemetry(self):
        import dataset

        path = self.root / "limits.json"
        path.write_text(json.dumps(TELEMETRY))
        fixture = Fixture(self.root, ids=["r__r-1"], resolved=1)
        out = self.root / "dataset"
        fixture.export(out, limits=path)
        run = dataset.load(out)["run-1"]
        values = {r["metric"]: r["value"] for r in run.rows if r["scope"] == "run"}
        self.assertEqual(float(values["limits_cpu_percent"]), 100.0)
        self.assertEqual(values["limits_cpu_nr_throttled"], "3")
        self.assertEqual(float(values["limits_psi_memory_full_avg10_max"]), 2.0)
        self.assertEqual(float(values["limits_param_cpu_percent"]), 100.0)


if __name__ == "__main__":
    unittest.main()
