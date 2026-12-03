import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import Fixture, TempCase, harness_state
from test_report import blocks, labels, values


def finish_attempt(fixture, instance, turns_used, reason="completed", limit=200, edit=0):
    path = fixture.archive / instance / "attempt-001"
    (path / "agent_report.json").write_text(
        json.dumps(
            {
                "schema_version": 2,
                "iterations": turns_used,
                "terminal_reason": reason,
                "infrastructure_failure": False,
                "limits": {"max_iterations": limit},
            }
        )
    )
    event = {"event": "tool_call", "iteration": edit, "name": "edit_file", "ok": True}
    (path / "agent_transcript.jsonl").write_text(
        (json.dumps(event) + "\n") if edit else '{"event":"run_end"}\n'
    )


class Base(TempCase):
    def setUp(self):
        super().setUp()
        self.out = self.root / "dataset"

    def fixture(self, limit=200, **changes):
        changes.setdefault("resolved", 1)
        fixture = Fixture(self.root, **changes)
        ids = fixture.ids
        finish_attempt(fixture, ids[0], limit, "max_iterations", limit, edit=150)
        finish_attempt(fixture, ids[1], limit, "max_iterations", limit)
        harness_state(fixture.state, ids[1], reason="iteration_limit", patch="")
        for number, instance in enumerate(ids[2:], 1):
            finish_attempt(fixture, instance, 10 * number, limit=limit, edit=number)
        return fixture

    def rows(self, scope, instance="", run_id="run-1"):
        import dataset

        return {
            (r["metric"], r["attempt"]) if scope == "attempt" else r["metric"]: r[
                "value"
            ]
            for r in dataset.load(self.out)[run_id].rows
            if r["scope"] == scope and r["instance_id"] == instance
        }


class Export(Base):
    def test_each_instance_says_if_and_when_it_hit_the_limit(self):
        fixture = self.fixture()
        fixture.export(self.out)
        hit = self.rows("instance", "r__r-1")
        self.assertEqual(
            {
                key: hit[key]
                for key in (
                    "turns_used_count",
                    "turn_limit_count",
                    "hit_turn_limit",
                    "turn_limit_wall_s",
                    "patch_empty",
                    "outcome",
                    "last_edit_turn_count",
                    "ended_by_time",
                )
            },
            {
                "turns_used_count": "200",
                "turn_limit_count": "200",
                "hit_turn_limit": "1",
                "turn_limit_wall_s": "60",
                "patch_empty": "0",
                "outcome": "resolved",
                "last_edit_turn_count": "150",
                "ended_by_time": "0",
            },
        )
        empty = self.rows("instance", "r__r-2")
        self.assertEqual(
            (empty["patch_empty"], empty["last_edit_turn_count"]), ("1", "0")
        )
        other = self.rows("instance", "r__r-3")
        self.assertEqual(other["hit_turn_limit"], "0")
        self.assertNotIn("turn_limit_wall_s", other)
        attempt = self.rows("attempt", "r__r-1")
        self.assertEqual(attempt[("hit_turn_limit", "1")], "1")
        self.assertEqual(attempt[("turn_limit_wall_s", "1")], "60")

    def test_the_run_counts_hits_and_compares_their_resolved_share(self):
        self.fixture().export(self.out)
        run = self.rows("run")
        self.assertEqual(run["turn_limit_count"], "200")
        self.assertEqual(run["instances_turns_measured"], "6")
        self.assertEqual(run["instances_hit_turn_limit"], "2")
        self.assertAlmostEqual(float(run["turn_limit_hit_share_pct"]), 100 / 3, 4)
        self.assertEqual(run["instances_hit_turn_limit_resolved"], "1")
        self.assertEqual(run["instances_hit_turn_limit_judged"], "2")
        self.assertEqual(run["hit_resolved_share_pct"], "50")
        self.assertEqual(run["other_resolved_share_pct"], "0")
        self.assertEqual(run["instances_hit_turn_limit_empty_patch"], "1")
        self.assertEqual(run["turns_used_min_count"], "10")
        self.assertEqual(run["turns_used_median_count"], "35")
        self.assertEqual(run["turns_used_max_count"], "200")
        self.assertEqual(run["instances_ended_by_time"], "0")
        self.assertEqual(run["attempts_ended_by_time_count"], "0")

    def test_an_instance_ended_by_time_is_recorded(self):
        fixture = self.fixture()
        finish_attempt(fixture, "r__r-3", 12, "model_request_timeout")
        harness_state(fixture.state, "r__r-4", reason="timeout")
        path = fixture.archive / "r__r-4" / "attempt-001"
        (path / "harness").mkdir()
        (path / "harness" / "state.json").write_text('{"terminal_reason":"timeout"}')
        fixture.export(self.out)
        for instance in ("r__r-3", "r__r-4"):
            self.assertEqual(self.rows("instance", instance)["ended_by_time"], "1")
        run = self.rows("run")
        self.assertEqual(run["instances_ended_by_time"], "2")
        self.assertEqual(run["attempts_ended_by_time_count"], "2")

    def test_a_run_in_progress_is_exported_and_later_completed(self):
        fixture = self.fixture()
        early = fixture.export(
            self.out, scorer_dirs=[], scorer_version=None, audits=[]
        )
        run = self.rows("run")
        self.assertEqual(run["instances_hit_turn_limit"], "2")
        self.assertNotIn("hit_resolved_share_pct", run)
        late = fixture.export(self.out)
        self.assertEqual((early, late), (("appended", 1), ("appended", 2)))
        self.assertEqual(self.rows("run")["hit_resolved_share_pct"], "50")


class Report(Base):
    def render(self):
        import kpi_report

        out = self.root / "out"
        kpi_report.render(self.out, out)
        return (out / "section.md").read_text()

    def chart(self, markdown, title):
        return [b for b in blocks(markdown) if title in b]

    def test_charts_show_hits_shares_and_the_distribution_over_runs(self):
        self.fixture(run_id="run-1", day=1).export(self.out)
        self.fixture(run_id="run-2", day=2, resolved=3).export(self.out)
        markdown = self.render()
        self.assertIn("##### Turn limit", markdown)
        (share,) = self.chart(markdown, "instances hitting the turn limit")
        self.assertEqual(values(share, "bar"), [["33.3", "33.3"]])
        (resolved,) = self.chart(markdown, "resolved share, hit the limit or not")
        self.assertEqual(values(resolved, "bar"), [["50", "100"]])
        self.assertEqual(values(resolved, "line"), [["0", "25"]])
        (spread,) = self.chart(markdown, "turns used over time")
        self.assertEqual(values(spread, "bar"), [["35", "35"]])
        self.assertEqual(values(spread, "line"), [["200", "200"]])
        (histogram,) = self.chart(markdown, "turns used, 11-")
        self.assertEqual(
            values(histogram, "bar"),
            [["0", "2", "2", "0", "0", "0", "0", "0", "0", "2"]],
        )
        self.assertEqual(len(self.chart(markdown, "ended by time")), 1)
        self.assertIn("| turn limit | measured | hit the limit |", markdown)
        self.assertNotRegex(labels(share)[0], " L200")

    def test_runs_with_different_limits_are_told_apart(self):
        self.fixture(run_id="run-1", day=1, limit=100).export(self.out)
        self.fixture(run_id="run-2", day=2).export(self.out)
        markdown = self.render()
        (share,) = self.chart(markdown, "instances hitting the turn limit")
        first, second = labels(share)
        self.assertTrue(first.endswith(" L100"), first)
        self.assertTrue(second.endswith(" L200"), second)
        self.assertIn("| 100 |", markdown)

    def test_a_run_in_progress_already_has_turn_charts(self):
        self.fixture().export(
            self.out, scorer_dirs=[], scorer_version=None, audits=[]
        )
        markdown = self.render()
        self.assertIn("#### PARTIAL", markdown)
        self.assertTrue(self.chart(markdown, "instances hitting the turn limit"))
        self.assertIn("No data for", markdown)

    def test_a_run_without_turn_metrics_still_renders(self):
        Fixture(self.root).export(self.out)
        import dataset

        path = self.out / dataset.FILE
        self.assertTrue(path.is_file())
        self.assertIn("##### Turn limit", self.render())


class ContainerisedAgent(unittest.TestCase):
    def view(self, **values):
        import dataset
        import kpi_report

        rows = [
            {"scope": "run", "metric": name, "value": value, "instance_id": ""}
            for name, value in values.items()
        ]
        return kpi_report.View(dataset.Run("run-1", 1, {}, rows))

    def test_the_agent_cpu_includes_its_containers(self):
        import kpi_report

        view = self.view(agent_cpu_core_s="0", agent_containers_cpu_core_s="7200")
        self.assertEqual(
            kpi_report.metric("agent_cpu_core_s", 3600)(view), 2
        )
        means = self.view(agent_cpu_mean_cores="0.5", agent_containers_cpu_mean_cores="1")
        self.assertEqual(kpi_report.metric("agent_cpu_mean_cores")(means), 1.5)
        self.assertEqual(
            kpi_report.metric("agent_cpu_core_s")(self.view(agent_cpu_core_s="3")), 3
        )
        self.assertIsNone(kpi_report.metric("agent_cpu_core_s")(self.view()))

    def test_images_used_by_id_are_counted_once(self):
        import sampler

        listed = [
            {"Id": "ab12", "Names": ["localhost/x:1", "localhost/x:2"], "Size": 5},
            {"Id": "ab12", "Names": ["localhost/x:1", "localhost/x:2"], "Size": 5},
        ]
        original = sampler.podman_json
        sampler.podman_json = lambda *args: listed
        self.addCleanup(setattr, sampler, "podman_json", original)
        self.assertEqual(
            sampler.podman_images(["podman"])(),
            [{"names": ["localhost/x:1", "localhost/x:2", "sha256:ab12"], "size": 5}],
        )


if __name__ == "__main__":
    unittest.main()
