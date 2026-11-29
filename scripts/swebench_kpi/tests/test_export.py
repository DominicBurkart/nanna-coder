import csv
import getpass
import json
import re
import socket
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import (
    EPOCH,
    FACTS,
    GIB,
    Fixture,
    TempCase,
    attempt,
    harness_state,
    sample,
    scorer_run,
    sitting,
)


class Base(TempCase):
    def setUp(self):
        super().setUp()
        self.out = self.root / "dataset"

    def run_values(self, run_id="run-1"):
        import dataset

        run = dataset.load(self.out)[run_id]
        return {r["metric"]: r["value"] for r in run.rows if r["scope"] == "run"}

    def instance(self, instance, metric, scope="instance", run_id="run-1"):
        import dataset

        run = dataset.load(self.out)[run_id]
        return [
            r["value"]
            for r in run.rows
            if r["scope"] == scope
            and r["instance_id"] == instance
            and r["metric"] == metric
        ]


class Scores(Base):
    def test_resolved_is_counted_over_the_whole_dataset(self):
        Fixture(self.root, ids=["r__r-1", "r__r-2", "r__r-3"], resolved=2).export(
            self.out
        )
        values = self.run_values()
        self.assertEqual(values["instances_dataset"], "6")
        self.assertEqual(values["instances_attempted"], "3")
        self.assertEqual(values["instances_resolved"], "2")
        self.assertEqual(values["instances_missing"], "3")
        self.assertEqual(values["instances_unaccounted"], "3")
        self.assertAlmostEqual(float(values["score_pct"]), 100 * 2 / 6, 4)
        self.assertEqual(values["instances_audit_flagged"], "1")
        self.assertEqual(values["instances_resolved_unflagged"], "1")

    def test_infra_failures_empty_patches_and_scorer_errors_are_distinct(self):
        fixture = Fixture(self.root, resolved=1, audit=False)
        import shutil

        shutil.rmtree(fixture.scorer)
        scorer_run(
            fixture.scorer,
            "full-000",
            resolved=["r__r-1"],
            unresolved=["r__r-2"],
            error=["r__r-3"],
        )
        harness_state(fixture.state, "r__r-4", patch="")
        (fixture.state / "predictions" / "r__r-5.diff").unlink()
        harness_state(
            fixture.state,
            "r__r-6",
            status="infra_failure",
            reason="infra_failure",
            patch=None,
        )
        (fixture.state / "predictions" / "r__r-6.diff").unlink()
        fixture.export(self.out)
        values = self.run_values()
        self.assertEqual(values["instances_scorer_error"], "1")
        self.assertEqual(values["instances_infra_failed"], "1")
        self.assertEqual(values["instances_empty_not_scored"], "2")
        self.assertEqual(values["instances_attempted"], "5")
        self.assertEqual(values["instances_unaccounted"], "1")
        self.assertEqual(self.instance("r__r-6", "outcome"), ["infra_failed"])
        self.assertEqual(self.instance("r__r-4", "outcome"), ["empty_not_scored"])

    def test_the_agents_own_infrastructure_verdict_is_counted_separately(self):
        fixture = Fixture(self.root, ids=["r__r-1", "r__r-2"], resolved=0)
        attempt(
            fixture.archive,
            "r__r-1",
            fixture.start + 10,
            60,
            report={"schema_version": 2, "infrastructure_failure": True},
        )
        path = fixture.archive / "r__r-2" / "attempt-001"
        finish = json.loads((path / "finish.json").read_text())
        finish["infrastructure_failure"] = True
        (path / "finish.json").write_text(json.dumps(finish))
        fixture.export(self.out)
        values = self.run_values()
        self.assertEqual(values["instances_agent_reported_infra"], "2")
        self.assertEqual(values["instances_infra_failed"], "0")
        self.assertEqual(self.instance("r__r-1", "agent_reported_infra"), ["1"])

    def test_an_agent_that_says_nothing_about_infrastructure_is_not_zero(self):
        Fixture(self.root).export(self.out)
        self.assertNotIn("instances_agent_reported_infra", self.run_values())

    def test_without_an_audit_nothing_is_said_to_be_unflagged(self):
        Fixture(self.root, audit=False).export(self.out)
        self.assertNotIn("instances_audit_flagged", self.run_values())

    def test_without_scores_there_is_no_score(self):
        Fixture(self.root, scored=False).export(self.out)
        values = self.run_values()
        self.assertNotIn("score_pct", values)
        self.assertNotIn("instances_resolved", values)
        self.assertEqual(values["instances_attempted"], "6")

    def test_scores_need_a_scorer_version(self):
        with self.assertRaisesRegex(ValueError, "scorer version"):
            Fixture(self.root).export(self.out, scorer_version=None)

    def test_verified_is_split_by_overlap_with_lite(self):
        Fixture(self.root, bench="verified", resolved=4).export(self.out)
        values = self.run_values()
        self.assertEqual(values["bench"], "verified")
        self.assertEqual(
            (values["instances_lite_overlap"], values["instances_outside_lite"]),
            ("3", "5"),
        )
        self.assertEqual(
            (values["resolved_lite_overlap"], values["resolved_outside_lite"]),
            ("3", "1"),
        )

    def test_a_patch_from_another_run_is_refused(self):
        fixture = Fixture(self.root)
        (fixture.archive / "r__r-1" / "attempt-001" / "patch.diff").write_text("else\n")
        with self.assertRaisesRegex(ValueError, "does not match"):
            fixture.export(self.out)
        fixture.export(self.out, allow_unlinked_scores=True)

    def test_scores_for_instances_outside_the_bench_set_are_refused(self):
        fixture = Fixture(self.root, audit=False)
        scorer_run(fixture.scorer, "extra", resolved=["z__z-1"])
        with self.assertRaisesRegex(ValueError, "outside"):
            fixture.export(self.out)

    def test_an_audit_of_a_different_set_of_runs_is_refused(self):
        fixture = Fixture(self.root, resolved=1)
        fixture.audit.write_text(json.dumps({"official_resolved": 5, "flagged": {}}))
        with self.assertRaisesRegex(ValueError, "audit"):
            fixture.export(self.out)

    def test_a_dataset_revision_other_than_the_manifest_is_refused(self):
        fixture = Fixture(self.root)
        with self.assertRaisesRegex(ValueError, "revision"):
            fixture.export(self.out, manifest=fixture.manifests / "verified.json")


class Durations(Base):
    def test_final_and_total_over_attempts_and_whole_bench_time(self):
        fixture = Fixture(self.root, ids=["r__r-1"], wall=60)
        attempt(
            fixture.archive,
            "r__r-1",
            fixture.start + 90,
            30,
            number=2,
        )
        sitting(
            fixture.data / "runs" / "run-1",
            "s2",
            [sample(fixture.start + 85), sample(fixture.start + 125)],
        )
        sitting(
            fixture.data / "runs" / "run-1",
            "p",
            [sample(fixture.start + 500), sample(fixture.start + 560)],
            kind="score",
        )
        sitting(
            fixture.data / "runs" / "run-1",
            "d",
            [sample(fixture.start - 100), sample(fixture.start - 80)],
            kind="download",
        )
        fixture.export(self.out)
        self.assertEqual(self.instance("r__r-1", "final_attempt_s"), ["30"])
        self.assertEqual(self.instance("r__r-1", "total_attempts_s"), ["90"])
        self.assertEqual(self.instance("r__r-1", "attempts_count"), ["2"])
        values = self.run_values()
        self.assertEqual(values["bench_wall_span_s"], "125")
        self.assertEqual(values["bench_active_s"], "120")
        self.assertEqual(values["score_phase_s"], "60")
        self.assertEqual(values["download_phase_s"], "20")
        self.assertEqual(values["agent_attempts_total_s"], "90")
        self.assertEqual(values["outside_attempts_s"], "30")
        self.assertAlmostEqual(float(self.instance("r__r-1", "score_s")[0]), 20.5)

    def test_attempts_outside_every_sitting_are_not_mixed_in(self):
        fixture = Fixture(self.root, ids=["r__r-1"])
        attempt(fixture.archive, "r__r-2", fixture.start + 90000, 5)
        fixture.export(self.out)
        values = self.run_values()
        self.assertEqual(values["attempts_outside_sittings_count"], "1")
        self.assertEqual(values["instances_attempted"], "1")

    def test_an_unmeasured_run_needs_to_be_allowed_and_has_no_resources(self):
        fixture = Fixture(self.root, measured=False)
        with self.assertRaisesRegex(ValueError, "no sampled sitting"):
            fixture.export(self.out)
        import host

        fixture.export(self.out, allow_unmeasured=True, host=self.machine())
        values = self.run_values()
        self.assertEqual(values["hardware_source"], "export_host")
        self.assertNotIn("footprint_memory_peak_bytes", values)
        self.assertNotIn("bench_active_s", values)
        self.assertEqual(self.instance("r__r-1", "total_attempts_s"), ["60"])
        self.assertEqual(
            self.instance("r__r-1", "agent_cpu_core_s", scope="attempt"), []
        )

    def machine(self):
        from support import FakeMachine

        return FakeMachine(self.root / "machine").host()

    def test_turns_tokens_and_the_reported_reason_are_kept(self):
        Fixture(self.root, ids=["r__r-1"]).export(self.out)
        for metric, value in (
            ("turns", "2"),
            ("total_tokens", "110"),
            ("terminal_reason", "completed"),
            ("duration_s", "60"),
        ):
            self.assertEqual(
                self.instance("r__r-1", metric, scope="attempt"), [value], metric
            )

    def test_interrupted_runs_are_counted_apart_from_attempts(self):
        fixture = Fixture(self.root, ids=["r__r-1", "r__r-2"], resolved=1)
        interrupted = {
            "schema_version": 2,
            "terminal_reason": "interrupted",
            "infrastructure_failure": True,
            "limits": None,
        }
        attempt(
            fixture.archive,
            "r__r-1",
            fixture.start + 90,
            30,
            number=2,
            report=interrupted,
        )
        attempt(
            fixture.archive,
            "r__r-3",
            fixture.start + 130,
            20,
            report=None,
            reason="interrupted",
        )
        sitting(
            fixture.data / "runs" / "run-1",
            "s2",
            [sample(fixture.start + 85), sample(fixture.start + 160)],
        )
        fixture.export(self.out)
        values = self.run_values()
        self.assertEqual(values["attempts_count"], "2")
        self.assertEqual(values["attempts_interrupted_count"], "2")
        self.assertEqual(values["interrupted_attempts_total_s"], "50")
        self.assertEqual(values["agent_attempts_total_s"], "180")
        self.assertEqual(values["instances_attempted"], "2")
        self.assertNotIn("instances_agent_reported_infra", values)
        self.assertEqual(self.instance("r__r-1", "attempts_count"), ["1"])
        self.assertEqual(self.instance("r__r-1", "final_attempt_s"), ["60"])
        self.assertEqual(self.instance("r__r-1", "total_attempts_s"), ["60"])
        self.assertEqual(self.instance("r__r-1", "interrupted_attempts_count"), ["1"])
        self.assertEqual(self.instance("r__r-3", "attempts_count"), [])
        self.assertEqual(self.instance("r__r-3", "interrupted_attempts_count"), ["1"])
        self.assertEqual(
            self.instance("r__r-1", "terminal_reason", scope="attempt"),
            ["completed", "interrupted"],
        )

    def test_a_killed_attempt_takes_turns_from_the_agents_transcript(self):
        fixture = Fixture(self.root, ids=["r__r-1"])
        path = attempt(
            fixture.archive,
            "r__r-1",
            fixture.start + 10,
            60,
            finish=False,
        )
        (path / "agent_report.json").unlink()
        (path / "agent_transcript.jsonl").write_text(
            '{"type":"model_response","usage":{"total_tokens":7}}\n'
        )
        fixture.export(self.out)
        for metric, value in (
            ("turns", "1"),
            ("total_tokens", "7"),
            ("agent_run_end", "0"),
        ):
            self.assertEqual(
                self.instance("r__r-1", metric, scope="attempt"), [value], metric
            )

    def test_success_is_not_derived_from_the_exit_code(self):
        fixture = Fixture(self.root, ids=["r__r-1"], resolved=0)
        attempt(fixture.archive, "r__r-1", fixture.start + 10, 60, exit_code=0)
        fixture.export(self.out)
        self.assertEqual(self.instance("r__r-1", "outcome"), ["unresolved"])


class Resources(Base):
    def test_footprint_and_storage_for_the_developer_exclude_the_scorer(self):
        Fixture(self.root, memory=2).export(self.out)
        values = self.run_values()
        self.assertEqual(values["footprint_memory_peak_bytes"], str(23 * GIB))
        self.assertEqual(values["model_storage_bytes"], str(9 * GIB))
        self.assertEqual(values["scorer_images_peak_bytes"], str(3 * GIB))
        expected = (
            9 * GIB
            + 40_000_000
            + GIB
            + int(values["archive_final_bytes"])
        )
        self.assertEqual(int(values["developer_storage_bytes"]), expected)

    def test_each_attempt_has_its_own_measurement(self):
        Fixture(self.root, ids=["r__r-1"]).export(self.out)
        self.assertEqual(
            self.instance("r__r-1", "agent_memory_peak_bytes", scope="attempt"),
            [str(GIB)],
        )
        self.assertTrue(
            self.instance("r__r-1", "server_cpu_core_s", scope="attempt")
        )

    def test_sittings_from_two_devices_are_refused(self):
        fixture = Fixture(self.root)
        sitting(
            fixture.data / "runs" / "run-1",
            "other",
            [sample(EPOCH + 5000), sample(EPOCH + 5001)],
            facts={**FACTS, "memory_gib": 128},
        )
        with self.assertRaisesRegex(ValueError, "devices"):
            fixture.export(self.out)


class Dataset(Base):
    def lines(self):
        return (self.out / "kpi-v1.csv").read_text().splitlines()

    def test_export_is_idempotent_and_later_exports_only_append(self):
        fixture = Fixture(self.root, audit=False)
        self.assertEqual(fixture.export(self.out), ("appended", 1))
        before = self.lines()
        self.assertEqual(fixture.export(self.out), ("unchanged", 1))
        self.assertEqual(self.lines(), before)
        audit = self.root / "late.json"
        audit.write_text(json.dumps({"official_resolved": 1, "flagged": {}}))
        self.assertEqual(fixture.export(self.out, audits=[audit]), ("appended", 2))
        self.assertEqual(self.lines()[: len(before)], before)
        self.assertEqual(self.run_values()["instances_audit_flagged"], "0")
        self.assertTrue((self.out / "series" / "run-1-r2.csv").is_file())

    def test_a_later_export_that_drops_values_is_refused(self):
        fixture = Fixture(self.root)
        fixture.export(self.out)
        with self.assertRaisesRegex(ValueError, "drop"):
            fixture.export(
                self.out, scorer_dirs=[], audits=[], scorer_version=None
            )

    def test_a_run_id_cannot_change_identity(self):
        fixture = Fixture(self.root)
        fixture.export(self.out)
        from support import run_manifest

        run_manifest(fixture.archive, model_digest="d2")
        with self.assertRaisesRegex(ValueError, "model_digest"):
            fixture.export(self.out)

    def test_an_interrupted_append_is_ignored_and_does_not_block_the_next(self):
        import dataset

        fixture = Fixture(self.root)
        fixture.export(self.out)
        path = self.out / "kpi-v1.csv"
        complete = path.read_bytes()
        partial = complete.split(b"\n")[1].replace(b",1,", b",2,", 1)
        path.write_bytes(complete + partial + b"\n" + b'1,run-1,2,"torn')
        self.assertEqual(dataset.load(self.out)["run-1"].revision, 1)
        Fixture(self.root, run_id="run-2", day=1).export(self.out)
        self.assertEqual(sorted(dataset.load(self.out)), ["run-1", "run-2"])
        self.assertTrue(path.read_bytes().startswith(complete))

    def test_every_row_carries_the_identity_columns(self):
        Fixture(self.root).export(self.out)
        with open(self.out / "kpi-v1.csv", newline="") as handle:
            rows = list(csv.DictReader(handle))
        for column in (
            "schema_version",
            "run_id",
            "run_date",
            "nanna_commit",
            "model_digest",
            "dataset_revision",
            "scorer_version",
            "device_label",
            "device_fingerprint",
        ):
            self.assertTrue(all(r[column] for r in rows), column)
        self.assertRegex(rows[0]["run_date"], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$")
        self.assertRegex(rows[0]["device_label"], r"^device-[0-9a-f]{8}$")

    def test_exports_hold_nothing_that_identifies_the_owner(self):
        Fixture(self.root).export(self.out)
        files = [p for p in self.out.rglob("*") if p.is_file()]
        self.assertGreaterEqual(len(files), 2)
        forbidden = [str(Path.home()), str(self.root), "/home/", "/var/tmp"]
        forbidden += [t for t in (socket.gethostname(), getpass.getuser()) if t]
        for path in files:
            content = path.read_text()
            for term in forbidden:
                self.assertNotIn(term.lower(), content.lower(), path.name)
            self.assertIsNone(re.search(r"[\w.+-]+@[\w-]+\.\w+", content))

    def test_identifying_values_are_refused_before_anything_is_written(self):
        fixture = Fixture(self.root)
        for label in (socket.gethostname(), "someone@example.org", "/home/x"):
            with self.assertRaises(ValueError):
                fixture.export(self.out, device_label=label)
        from support import run_manifest

        run_manifest(fixture.archive, model="/home/someone/model.gguf")
        with self.assertRaisesRegex(ValueError, "identif"):
            fixture.export(self.out)
        self.assertFalse((self.out / "kpi-v1.csv").exists())


if __name__ == "__main__":
    unittest.main()
