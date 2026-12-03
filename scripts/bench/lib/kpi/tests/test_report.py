import csv
import re
import sys
import unittest
import xml.etree.ElementTree as ElementTree
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import FACTS, Fixture, TempCase, sample, scorer_run, sitting


def blocks(markdown):
    return re.findall(r"```mermaid\n(.*?)```", markdown, re.S)


def values(block, kind):
    return [
        [v for v in match.split(", ") if v]
        for match in re.findall(rf"^\s*{kind} \[(.*)\]$", block, re.M)
    ]


def labels(block):
    return re.findall(r'"([^"]*)"', re.search(r"x-axis (?:\"[^\"]*\" )?\[(.*)\]", block)[1])


class Base(TempCase):
    def setUp(self):
        super().setUp()
        self.data_set = self.root / "dataset"
        self.number = 0

    def run_(self, **changes):
        self.number += 1
        changes.setdefault("run_id", f"run-{self.number}")
        changes.setdefault("day", self.number)
        fixture = Fixture(self.root, **changes)
        fixture.export(self.data_set, manifest=fixture.manifest)
        return fixture

    def render(self, name="out"):
        import kpi_report as report

        self.out = self.root / name
        report.render(self.data_set, self.out)
        return (self.out / "section.md").read_text()


class Classification(Base):
    def test_full_pilot_and_partial_runs_never_share_a_chart(self):
        self.run_(resolved=3)
        self.run_(resolved=4)
        self.run_(bench="lite-pilot-3", resolved=1)
        self.run_(ids=["r__r-1"], resolved=1)
        markdown = self.render()
        self.assertEqual(
            re.findall(r"^#### (\w+)", markdown, re.M), ["FULL", "PILOT", "PARTIAL"]
        )
        full, rest = markdown.split("#### PILOT")
        pilot, partial = rest.split("#### PARTIAL")
        for block in blocks(full):
            self.assertNotRegex(block, "PILOT|PARTIAL")
        for part, word in ((pilot, "PILOT"), (partial, "PARTIAL")):
            self.assertTrue(blocks(part))
            for block in blocks(part):
                self.assertRegex(block, f'title "{word}')
        self.assertIn("resolved, % of 6", full)
        self.assertNotIn("resolved, %", partial)
        self.assertIn("not a benchmark score", pilot)
        score = next(b for b in blocks(full) if "resolved, % of 6" in b)
        self.assertEqual(values(score, "bar"), [["50", "66.7"]])
        self.assertEqual(len(labels(score)), 2)

    def test_the_pilot_score_is_over_the_full_dataset(self):
        self.run_(bench="lite-pilot-3", resolved=3)
        markdown = self.render()
        self.assertIn("| 3/6 | 50 |", markdown)

    def test_a_run_without_scores_is_partial_and_says_so(self):
        self.run_(scored=False)
        markdown = self.render()
        self.assertIn("#### PARTIAL", markdown)
        self.assertNotIn("#### FULL", markdown)
        self.assertIn("not scored", markdown)

    def test_scores_for_instances_never_attempted_do_not_make_a_full_run(self):
        import shutil

        fixture = Fixture(self.root, ids=["r__r-1"], audit=False)
        shutil.rmtree(fixture.scorer)
        scorer_run(
            fixture.scorer,
            "full-000",
            resolved=["r__r-1"],
            empty=[f"r__r-{n}" for n in range(2, 7)],
        )
        fixture.export(self.data_set)
        markdown = self.render()
        self.assertIn("#### PARTIAL", markdown)
        self.assertNotIn("#### FULL", markdown)

    def test_agent_reported_infrastructure_failures_have_their_own_column(self):
        self.run_()
        markdown = self.render()
        self.assertIn("| infra failed | agent-reported infra |", markdown)

    def test_flagged_scorings_rescoring_and_retries_are_shown(self):
        self.run_()
        markdown = self.render()
        self.assertIn("| scorer infra | scorer ambiguous | rescored |", markdown)
        self.assertIn("##### Agent behaviour", markdown)
        self.assertIn("| model retries | retry wait h |", markdown)

    def test_gaps_in_the_measurement_are_shown(self):
        self.run_()
        markdown = self.render()
        self.assertIn("| attempts outside sittings | interrupted sittings |", markdown)
        self.assertIn("| killed attempts | interrupted runs |", markdown)

    def test_devices_are_never_compared(self):
        self.run_()
        self.run_(facts={**FACTS, "memory_gib": 128})
        markdown = self.render()
        self.assertEqual(len(re.findall(r"^### Device device-", markdown, re.M)), 2)
        for block in blocks(markdown):
            self.assertLessEqual(len(labels(block)), 16)
            if "resolved, %" in block:
                self.assertEqual(len(labels(block)), 1)

    def test_contended_runs_are_marked(self):
        fixture = self.run_()
        loud = [
            sample(fixture.start + 1000 + 2 * i, device_cpu=40.0 * i) for i in range(30)
        ]
        sitting(fixture.data / "runs" / fixture.run_id, "loud", loud)
        fixture.export(self.data_set)
        self.run_()
        markdown = self.render()
        score = next(b for b in blocks(markdown) if "resolved, %" in b)
        first, second = labels(score)
        self.assertTrue(first.endswith("*"))
        self.assertFalse(second.endswith("*"))
        self.assertIn("contended", markdown)


class Charts(Base):
    def test_output_is_deterministic(self):
        self.run_()
        self.run_(bench="verified", resolved=4)
        self.render("a")
        self.render("b")
        first = {p.name: p.read_bytes() for p in (self.root / "a").iterdir()}
        second = {p.name: p.read_bytes() for p in (self.root / "b").iterdir()}
        self.assertEqual(first, second)
        self.assertGreaterEqual(len(first), 4)

    def test_one_point_is_a_bar_and_never_an_invisible_line(self):
        self.run_(bench="verified", resolved=4)
        for block in blocks(self.render()):
            if "over time" in block:
                continue
            for series in values(block, "line"):
                self.assertGreater(len(series), 1, block)

    def test_empty_series_are_named_instead_of_drawn(self):
        fixture = Fixture(self.root, measured=False, scored=False)
        from support import FakeMachine

        host = FakeMachine(self.root / "machine").host()
        fixture.export(self.data_set, allow_unmeasured=True, host=host)
        markdown = self.render()
        for block in blocks(markdown):
            self.assertNotIn("[]", block)
        self.assertRegex(markdown, "No data.*memory")
        self.assertIn("n/a", markdown)

    def test_many_runs_keep_the_newest_twelve_with_unique_labels(self):
        for number in range(15):
            self.run_(day=number // 2, run_id=f"run-{number:02d}", resolved=1)
        markdown = self.render()
        score = next(b for b in blocks(markdown) if "resolved, %" in b)
        self.assertEqual(len(labels(score)), 12)
        self.assertEqual(len(set(labels(score))), 12)
        self.assertIn("newest 12 of 15", markdown)
        for number in range(15):
            self.assertIn(f"run-{number:02d}", markdown)

    def test_verified_overlap_and_rest_are_drawn_for_the_same_runs(self):
        self.run_(bench="verified", resolved=2)
        self.run_(bench="verified", resolved=5)
        block = next(b for b in blocks(self.render()) if "by Lite overlap" in b)
        self.assertEqual(values(block, "bar"), [["66.7", "100"]])
        self.assertEqual(values(block, "line"), [["0", "40"]])

    def test_one_verified_run_shows_both_subsets_as_bars(self):
        self.run_(bench="verified", resolved=4)
        block = next(b for b in blocks(self.render()) if "by Lite overlap" in b)
        self.assertEqual(labels(block), ["Lite 3", "rest 5"])
        self.assertTrue(all(len(label) <= 9 for label in labels(block)))
        self.assertEqual(values(block, "bar"), [["100", "20"]])

    def test_the_time_axis_stays_sparse(self):
        self.run_()
        block = next(b for b in blocks(self.render()) if "memory over time" in b)
        self.assertLessEqual(len(labels(block)), 16)

    def test_series_colours_are_stated_in_text(self):
        self.run_()
        self.run_()
        markdown = self.render()
        self.assertIn("orange line: median", markdown)
        self.assertIn("lilac line: 90th percentile", markdown)

    def test_the_gpu_zero_is_stated_with_its_evidence(self):
        self.run_()
        markdown = self.render()
        self.assertIn("GPU present: 1002:1114", markdown)
        self.assertIn("model server VRAM: largest peak 0 GiB", markdown)
        self.assertIn("size_vram", markdown)

    def test_a_model_never_seen_loaded_has_no_vram_figure(self):
        self.run_(loaded=())
        markdown = self.render()
        self.assertIn("model server VRAM: no data", markdown)

    def test_the_y_axis_covers_every_value(self):
        self.run_(wall=4000, memory=7)
        self.run_(wall=5, memory=0.01)
        for block in blocks(self.render()):
            top = float(re.search(r"--> ([\d.]+)", block)[1])
            for kind in ("bar", "line"):
                for series in values(block, kind):
                    self.assertLessEqual(max(map(float, series)), top, block)
                    self.assertNotRegex(" ".join(series), "[eE]")

    def test_nothing_in_the_page_identifies_the_owner(self):
        import dataset

        self.run_()
        self.render()
        for path in self.out.iterdir():
            content = path.read_text()
            self.assertNotIn(str(self.root), content)
            for term in dataset.private_terms():
                self.assertNotIn(term, content.lower(), path.name)


class Durations(Base):
    def test_histogram_data_is_long_format_and_counts_every_instance(self):
        self.run_(wall=60)
        self.run_(wall=600)
        self.render()
        with open(self.out / "duration-histogram.csv", newline="") as handle:
            rows = list(csv.DictReader(handle))
        for run in ("run-1", "run-2"):
            for measure in ("final", "total"):
                found = [
                    int(r["instances"])
                    for r in rows
                    if r["run_id"] == run and r["measure"] == measure
                ]
                self.assertEqual((len(found), sum(found)), (14, 6))

    def test_the_3d_chart_is_self_contained_svg_with_a_row_per_run(self):
        for _ in range(10):
            self.run_()
        markdown = self.render()
        paths = list(self.out.glob("*.svg"))
        self.assertEqual(len(paths), 1)
        self.assertIn(f"](/assets/nanna/imagery/{paths[0].name})", markdown)
        root = ElementTree.fromstring(paths[0].read_text())
        rows = [e for e in root.iter() if e.get("class") == "run-row"]
        self.assertEqual(len(rows), 8)
        content = paths[0].read_text()
        self.assertNotRegex(content, r"<script|href=|url\(")
        self.assertIn("#0E0E0E", content)
        self.assertEqual(
            set(re.findall(r'fill="(#[0-9A-F]{6})"', content))
            - {"#0E0E0E", "#F5F5F5", "#FF9933", "#CC99CC", "#9999FF", "#66CCCC"},
            set(),
        )

    def test_labels_stay_readable_in_both_renderers(self):
        import kpi_report
        import svg3d

        for name in kpi_report.BINS:
            self.assertNotRegex(name, r'[<>&"]')
        drawn = svg3d.histogram(
            "t", "s", ["0-1", "1+"], [("old", [7, 3]), ("new", [21, 0])]
        )
        root = ElementTree.fromstring(drawn)
        texts = [e.text for e in root.iter() if e.tag.endswith("text")]
        for tick in texts[2:7]:
            self.assertRegex(tick, r"^\d+$")
        self.assertIn("21", texts)
        self.assertNotIn("7", texts)
        self.assertNotIn("3", texts)


if __name__ == "__main__":
    unittest.main()
