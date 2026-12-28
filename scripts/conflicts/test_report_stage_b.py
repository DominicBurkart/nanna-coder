import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import report_stage_b as report


def row(case_id, tier="public", klass="trivial", outcome="resolved", equivalent=True, l3="pass", outside=False):
    return {
        "id": case_id,
        "tier": tier,
        "class": klass,
        "language": "rust",
        "outcome": outcome,
        "equivalent": equivalent,
        "false_success": outcome == "resolved" and not equivalent,
        "needs_outside_edits": outside,
        "size": {"files": 1, "hunks": 1},
        "share": {"total_hunks": 1, "prepass_py_hunks": 0, "model_hunks": 1},
        "levels": {"1": "pass", "2": "pass", "3": l3, "4": "pass", "5": "not_run"},
        "hunk_matches": ["exact" if equivalent else "differs"],
        "hunks_claimed": 1,
        "wall_seconds": 10.0,
        "model": {
            "calls": 1,
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "truncated": 0,
            "refusals": 0,
            "unparsed": 0,
            "errors": 0,
        },
    }


ROWS = [
    row("conflict-a-1"),
    row("conflict-a-2", equivalent=False, l3="fail"),
    row("conflict-p-ffff", tier="private", klass="semantic", equivalent=False),
    row("conflict-a-3", outside=True, equivalent=False),
]

GATE = {
    "false_success_max_overall": 0.02,
    "false_success_max_semantic": 0.0,
    "trivial_resolved_min": 0.8,
    "median_wall_seconds_max": 1800,
    "median_wall_hunks_max": 10,
}


class ReportTests(unittest.TestCase):
    def test_outside_edit_cases_are_excluded_from_rates(self):
        text = report.render(ROWS, GATE)
        self.assertIn("| all | all | 3 | 1/3", text)

    def test_gate_applies_the_trivial_bar_to_solved(self):
        text = report.render(ROWS, GATE)
        self.assertIn("trivial solved >= 80%: 1/2", text)
        self.assertIn("FAIL", text)

    def test_blocking_l3_columns_are_reported_in_order(self):
        rows = [
            row("conflict-a-1"),
            row("conflict-a-2", l3="fail"),
            row("conflict-a-3", equivalent=False, l3="fail"),
            row("conflict-a-4", equivalent=False),
            row("conflict-a-5", outcome="refused", equivalent=False),
        ]
        text = report.render(rows, GATE)
        section = text[text.index("## What a blocking L3 would change"):]
        line = next(l for l in section.splitlines() if l.startswith("| all |"))
        counts = [c.strip().split(" ")[0] for c in line.strip("|").split("|")]
        self.assertEqual(counts, ["all", "5", "4/5", "2/5", "2/5", "1/5", "2/5", "1/5"])

    def test_results_dir_follows_the_conflicts_dir_override(self):
        with mock.patch.dict(os.environ, {"NANNA_CONFLICTS_DIR": "/nowhere/conflicts"}):
            self.assertEqual(report.local_dir(), Path("/nowhere/conflicts"))

    def test_private_case_ids_never_appear(self):
        self.assertNotIn("conflict-p-", report.render(ROWS, GATE))

    def test_manifest_keeps_only_public_repository_cases_without_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            public = Path(tmp) / "public"
            for case_id in ("conflict-a-1", "conflict-a-2", "conflict-a-3"):
                (public / case_id).mkdir(parents=True)
                source = {"repo": "o/r", "merge": "m" * 40, "parents": ["p" * 40, "q" * 40], "path": "/home/x/r"}
                (public / case_id / "case.json").write_text(json.dumps({"source": source}))
            lines = report.manifest(ROWS, [public])
        entries = [json.loads(l) for l in lines]
        self.assertEqual([e["id"] for e in entries], ["conflict-a-1", "conflict-a-2", "conflict-a-3"])
        self.assertNotIn("/home/", "".join(lines))
        self.assertEqual(entries[1]["false_success"], True)
        self.assertEqual(entries[0]["merge"], "m" * 40)

    def test_cli_reads_a_results_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            results = Path(tmp) / "model"
            results.mkdir()
            for r in ROWS:
                (results / (r["id"] + ".json")).write_text(json.dumps(r))
            gate = Path(tmp) / "gate.json"
            gate.write_text(json.dumps(GATE))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = report.main(["--results-dir", tmp, "--gate", str(gate)])
        self.assertEqual(code, 0)
        self.assertIn("## By tier", out.getvalue())


if __name__ == "__main__":
    unittest.main()
