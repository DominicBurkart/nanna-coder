import http.server
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPT = Path(__file__).resolve().with_name("eval_conflicts.py")
SPEC = importlib.util.spec_from_file_location("eval_conflicts", SCRIPT)
ec = importlib.util.module_from_spec(SPEC)
sys.modules["eval_conflicts"] = ec
SPEC.loader.exec_module(ec)

ROOT = SCRIPT.parents[2]
VERIFIER = Path("/var/tmp/nanna-conflict/target/debug/conflict-verify")


def make_case(root, case_id, files, klass="trivial", outside=False, visibility="public", language="rust"):
    case = Path(root) / case_id
    entries = []
    for n, (base, ours, theirs, gold) in enumerate(files):
        d = case / "files" / str(n)
        d.mkdir(parents=True)
        for name, text in (("base", base), ("ours", ours), ("theirs", theirs), ("gold", gold)):
            (d / name).write_bytes(text.encode())
        entries.append({"path": f"src/f{n}.rs", "dir": f"files/{n}", "language": language, "hunks": 1, "add_add": base == ""})
    (case / "case.json").write_text(json.dumps({
        "schema": 1, "id": case_id, "visibility": visibility, "language": language,
        "languages": [language], "size": {"files": len(files), "hunks": len(files)},
        "class": klass, "needs_outside_edits": outside, "files": entries,
        "source": {"repo": "x/y", "merge": "0" * 40, "parents": ["1" * 40, "2" * 40], "license": "MIT"},
    }))
    return case


A = "fn a() {}\n"
B = "fn b() {}\n"
BASE = "head\nmid\ntail\n"


def three_way(ours_mid, theirs_mid, gold_mid, base_mid="mid\n"):
    return (
        f"head\n{base_mid}tail\n",
        f"head\n{ours_mid}tail\n",
        f"head\n{theirs_mid}tail\n",
        f"head\n{gold_mid}tail\n",
    )


class ParseTests(unittest.TestCase):
    def test_parse_and_render_roundtrip(self):
        base, ours, theirs, _ = three_way("o\n", "t\n", "x\n")
        text = ec.merge_text(base, ours, theirs)
        segments = ec.parse_marked(text)
        hunks = [s for s in segments if s["kind"] == "hunk"]
        self.assertEqual(len(hunks), 1)
        self.assertEqual((hunks[0]["ours"], hunks[0]["base"], hunks[0]["theirs"]), ("o\n", "mid\n", "t\n"))
        self.assertEqual(ec.render(segments, [None]), text)
        self.assertEqual(ec.render(segments, ["z\n"]), "head\nz\ntail\n")

    def test_gold_alignment(self):
        base, ours, theirs, gold = three_way("o\n", "t\n", "o\nt\n")
        segments = ec.parse_marked(ec.merge_text(base, ours, theirs))
        self.assertEqual(ec.gold_hunks(segments, gold), ["o\nt\n"])

    def test_gold_alignment_fails_when_outside_differs(self):
        base, ours, theirs, _ = three_way("o\n", "t\n", "x\n")
        segments = ec.parse_marked(ec.merge_text(base, ours, theirs))
        self.assertIsNone(ec.gold_hunks(segments, "other\nx\ntail\n"))

    def test_two_hunks(self):
        base = "a\n1\nb\nc\nd\n2\ne\n"
        ours = "a\nO1\nb\nc\nd\nO2\ne\n"
        theirs = "a\nT1\nb\nc\nd\nT2\ne\n"
        segments = ec.parse_marked(ec.merge_text(base, ours, theirs))
        self.assertEqual(sum(s["kind"] == "hunk" for s in segments), 2)
        gold = "a\nO1\nT1\nb\nc\nd\nT2\ne\n"
        self.assertEqual(ec.gold_hunks(segments, gold), ["O1\nT1\n", "T2\n"])


class ClassifyTests(unittest.TestCase):
    def test_levels(self):
        self.assertEqual(ec.classify("a\nb\n", "a\nb\n"), "exact")
        self.assertEqual(ec.classify("a  \n\nb\r\n", "a\nb\n"), "normalised")
        self.assertEqual(ec.classify("b\na\n", "a\nb\n"), "reordered")
        self.assertEqual(ec.classify("a\n", "a\nb\n"), "differs")


class StrategyTests(unittest.TestCase):
    def hunk(self, ours, base, theirs):
        return {"ours": ours, "base": base, "theirs": theirs}

    def test_fixed(self):
        h = self.hunk("o\n", "b\n", "t\n")
        self.assertEqual(ec.STRATEGIES["take_ours"](h)[0], "o\n")
        self.assertEqual(ec.STRATEGIES["take_theirs"](h)[0], "t\n")
        self.assertEqual(ec.STRATEGIES["union_ot"](h)[0], "o\nt\n")
        self.assertEqual(ec.STRATEGIES["union_to"](h)[0], "t\no\n")

    def test_prepass_rules(self):
        pre = ec.STRATEGIES["prepass_py"]
        self.assertEqual(pre(self.hunk("x\n", "b\n", "x\n")), ("x\n", "identical_sides"))
        self.assertEqual(pre(self.hunk("b\n", "b\n", "t\n")), ("t\n", "one_side_unchanged"))
        self.assertEqual(pre(self.hunk("o\n", "b\n", "b\n")), ("o\n", "one_side_unchanged"))
        self.assertEqual(pre(self.hunk("x \n", "b\n", "x\n"))[1], "whitespace_only")
        self.assertEqual(pre(self.hunk("o\n", "", "t\n")), ("o\nt\n", "independent_additions"))
        self.assertEqual(pre(self.hunk("o\n", "b\n", "t\n")), (None, None))
        self.assertEqual(pre(self.hunk("o\nc\n", "", "c\nt\n")), (None, None))


class ProseRuleTests(unittest.TestCase):
    def hunk(self, language, path="a/x"):
        return {"ours": "o\n", "base": "", "theirs": "t\n", "language": language, "path": path}

    def test_independent_additions_not_applied_to_prose_or_list_files(self):
        restricted = ec.STRATEGIES["prepass_py"]
        for language, path in (("markdown", "README.md"), ("other", "notes"), ("rust", ".gitignore"), ("text", "a.txt")):
            self.assertEqual(restricted(self.hunk(language, path)), (None, None), (language, path))
        self.assertEqual(restricted(self.hunk("rust", "src/a.rs")), ("o\nt\n", "independent_additions"))

    def test_unrestricted_variant_keeps_the_rule_everywhere(self):
        unrestricted = ec.STRATEGIES["prepass_py_unrestricted"]
        self.assertEqual(unrestricted(self.hunk("markdown", "README.md")), ("o\nt\n", "independent_additions"))
        self.assertEqual(unrestricted(self.hunk("other", ".gitignore")), ("o\nt\n", "independent_additions"))

    def test_other_rules_unchanged_for_prose(self):
        h = dict(self.hunk("markdown", "README.md"), ours="x\n", theirs="x\n")
        self.assertEqual(ec.STRATEGIES["prepass_py"](h), ("x\n", "identical_sides"))

    def test_loaded_hunks_carry_the_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            make_case(tmp, "case-p", [three_way("o\n", "t\n", "x\n")])
            case = ec.load_case(Path(tmp) / "case-p", "public")
            self.assertEqual(ec.hunks_of(case["files"][0]["segments"])[0]["path"], "src/f0.rs")


class GoldLabelTests(unittest.TestCase):
    def row(self, cid, l2, bad=False):
        return {"id": cid, "needs_outside_edits": False, "class": "semantic", "language": "rust",
                "size": {"files": 1, "hunks": 1}, "outcome": "resolved", "false_success": False, "equivalent": True,
                "all_exact": True, "wall_seconds": 0.0, "turns": 0, "levels": {"1": "pass", "2": l2, "3": "pass"},
                "share": {"prepass_py_hunks": 0, "model_hunks": 0, "total_hunks": 1},
                "model": {"prompt_tokens": 0, "completion_tokens": 0}, "hunk_matches": [], "hunks_claimed": 1,
                "gold_parse_invalid": bad}

    def test_gold_levels_reported_with_and_without_labelled_cases(self):
        agg = ec.aggregate([self.row("a", "pass"), self.row("b", "fail", bad=True), self.row("c", "fail")])
        self.assertEqual(agg["gold_l2"]["including"], {"pass": 1, "fail": 2, "not_run": 0})
        self.assertEqual(agg["gold_l2"]["excluding"], {"pass": 1, "fail": 1, "not_run": 0})
        self.assertEqual(agg["gold_l2"]["labelled_gold_parse_invalid"], 1)

    def test_labels_file_marks_rows(self):
        labels = ec.load_labels(ROOT / "evals" / "conflict-eval-labels.json")
        self.assertIn("conflict-dominicburkart-marigold-4f84d9816f17", labels["gold_parse_invalid"])
        self.assertIn("conflict-dominicburkart-marigold-b6f1fd6deb7d", labels["verifier_false_block"])
        self.assertNotIn("conflict-dominicburkart-marigold-b6f1fd6deb7d", labels["gold_parse_invalid"])


class StatsTests(unittest.TestCase):
    def test_wilson(self):
        lo, hi = ec.wilson(0, 0)
        self.assertEqual((lo, hi), (0.0, 1.0))
        lo, hi = ec.wilson(10, 10)
        self.assertAlmostEqual(hi, 1.0)
        self.assertGreater(lo, 0.7)
        lo, hi = ec.wilson(5, 10)
        self.assertAlmostEqual((lo + hi) / 2, 0.5, delta=0.02)

    def test_fmt_always_has_n(self):
        self.assertEqual(ec.fmt_rate(0, 0), "n=0")
        self.assertIn("3/4", ec.fmt_rate(3, 4))

    def test_bucket(self):
        self.assertEqual([ec.size_bucket(n) for n in (1, 2, 3, 4, 9)], ["1", "2-3", "2-3", "4+", "4+"])


class ScoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    count = 0

    def load(self, files, **kw):
        ScoreTests.count += 1
        name = f"case-{ScoreTests.count}"
        make_case(self.tmp.name, name, files, **kw)
        return ec.load_case(Path(self.tmp.name) / name, "public")

    def test_oracle_resolves_exact(self):
        case = self.load([three_way("o\n", "t\n", "o\nt\n")])
        result = ec.run_case(case, "oracle", verifier=None)
        self.assertEqual(result["outcome"], "resolved")
        self.assertEqual(result["hunks"][0]["match"], "exact")
        self.assertFalse(result["false_success"])
        self.assertTrue(result["all_exact"])

    def test_take_ours_false_success(self):
        case = self.load([three_way("o\n", "t\n", "o\nt\n")], klass="trivial")
        result = ec.run_case(case, "take_ours", verifier=None)
        self.assertEqual(result["outcome"], "resolved")
        self.assertTrue(result["false_success"])
        self.assertEqual(result["hunks"][0]["match"], "differs")
        self.assertEqual(result["levels"]["1"], "not_run")

    def test_prepass_partial_when_one_hunk_open(self):
        case = self.load([three_way("o\n", "t\n", "x\n")], klass="semantic")
        result = ec.run_case(case, "prepass_py", verifier=None)
        self.assertEqual(result["outcome"], "refused")
        self.assertFalse(result["false_success"])

    def test_prepass_resolves_whitespace_only(self):
        case = self.load([three_way("x \n", "x\n", "x \n")])
        result = ec.run_case(case, "prepass_py", verifier=None)
        self.assertEqual(result["outcome"], "resolved")
        self.assertEqual(result["hunks"][0]["rule"], "whitespace_only")
        self.assertEqual(result["hunks"][0]["match"], "exact")

    def test_outside_case_flagged(self):
        case = self.load([three_way("o\n", "t\n", "x\n")], klass="outside", outside=True)
        result = ec.run_case(case, "take_ours", verifier=None)
        self.assertTrue(result["needs_outside_edits"])

    def test_result_row_has_no_content_for_private(self):
        make_case(self.tmp.name, "conflict-p-abc", [three_way("secret\n", "t\n", "x\n")], visibility="private")
        case = ec.load_case(Path(self.tmp.name) / "conflict-p-abc", "private")
        result = ec.run_case(case, "take_ours", verifier=None)
        row = json.dumps(ec.public_row(result))
        self.assertNotIn("secret", row)
        self.assertNotIn("src/f0", row)

    def test_fake_verifier_blocks(self):
        fake = Path(self.tmp.name) / "fake-verify"
        fake.write_text(
            "#!/bin/sh\ncat <<'J'\n"
            + json.dumps({"blocked": True, "highest_level_run": 2, "flags": 0, "levels": [
                {"level": "unresolved", "status": "pass"}, {"level": "parse", "status": "fail"},
                {"level": "preservation", "status": "not_run"}, {"level": "scope", "status": "not_run"},
                {"level": "oracles", "status": "not_run"}]})
            + "\nJ\nexit 1\n"
        )
        fake.chmod(0o755)
        case = self.load([three_way("o\n", "t\n", "o\n")])
        result = ec.run_case(case, "take_ours", verifier=str(fake))
        self.assertEqual(result["outcome"], "partial")
        self.assertEqual(result["levels"]["2"], "fail")
        self.assertEqual(result["levels"]["3"], "not_run")
        self.assertFalse(result["false_success"])

    @unittest.skipUnless(VERIFIER.exists(), "verifier binary missing")
    def test_real_verifier_levels(self):
        case = self.load([three_way("fn o() {}\n", "fn t() {}\n", "fn o() {}\nfn t() {}\n")])
        result = ec.run_case(case, "oracle", verifier=str(VERIFIER))
        self.assertEqual(result["levels"]["1"], "pass")
        self.assertEqual(result["levels"]["2"], "pass")


class AggregateTests(unittest.TestCase):
    def rows(self):
        def row(klass, outcome, fs, outside=False, lang="rust", files=1):
            return {"id": "c", "tier": "public", "class": klass, "language": lang,
                    "size": {"files": files, "hunks": 1}, "needs_outside_edits": outside,
                    "outcome": outcome, "false_success": fs, "equivalent": outcome == "resolved" and not fs,
                    "wall_seconds": 1.0, "turns": 0,
                    "share": {"prepass_py_hunks": 1, "model_hunks": 0, "total_hunks": 1},
                    "model": {"prompt_tokens": 0, "completion_tokens": 0},
                    "hunk_matches": ["exact" if not fs else "differs"], "hunks_claimed": 1,
                    "levels": {"1": "pass", "2": "pass", "3": "not_run"},
                    "hunks": [{"match": "exact" if not fs else "differs", "claimed": outcome == "resolved"}],
                    "strategy": "x"}
        return [row("trivial", "resolved", False), row("trivial", "resolved", True),
                row("semantic", "refused", False), row("outside", "resolved", True, outside=True)]

    def test_outside_excluded_from_headline(self):
        agg = ec.aggregate(self.rows())
        self.assertEqual(agg["headline"]["cases"], 3)
        self.assertEqual(agg["outside"]["cases"], 1)
        self.assertEqual(agg["headline"]["false_success"], 1)
        self.assertEqual(agg["by_class"]["trivial"]["resolved"], 2)

    def test_gate_evaluation(self):
        gate = json.loads((ROOT / "evals" / "conflict-gate.json").read_text())
        verdict = ec.evaluate_gate(ec.aggregate(self.rows()), gate)
        self.assertFalse(verdict["false_success_overall"]["pass"])
        self.assertFalse(verdict["trivial_resolved"]["pass"])

    def test_markdown_has_n_and_caveat(self):
        md = ec.markdown({"strategies": {"x": ec.aggregate(self.rows())}, "caveat": "Rust only"}, {})
        self.assertIn("Rust only", md)
        self.assertIn("2/2", md)
        self.assertNotRegex(md, r"\d%\s*\|")


class CeilingTests(unittest.TestCase):
    def result(self, strategy, matches):
        return {"id": "c", "class": "trivial", "needs_outside_edits": False, "language": "rust",
                "hunks": [{"file": 0, "hunk": i, "claimed": True, "match": m} for i, m in enumerate(matches)]}

    def test_single_and_per_hunk_ceilings(self):
        by_strategy = {
            "take_ours": [self.result("take_ours", ["exact", "differs"])],
            "take_theirs": [self.result("take_theirs", ["differs", "exact"])],
            "union_ot": [self.result("union_ot", ["differs", "differs"])],
            "union_to": [self.result("union_to", ["differs", "differs"])],
        }
        got = ec.ceilings(by_strategy)
        self.assertEqual(got["trivial"], {"cases": 1, "single_fixed": 0, "per_hunk_fixed": 1})

    def test_unaligned_never_counts(self):
        by_strategy = {name: [self.result(name, ["unaligned"])] for name in ec.FIXED}
        self.assertEqual(ec.ceilings(by_strategy)["trivial"]["per_hunk_fixed"], 0)


class DiscoverTests(unittest.TestCase):
    def test_same_id_in_both_dirs_counted_once_as_public(self):
        with tempfile.TemporaryDirectory() as tmp:
            pub, work = Path(tmp) / "pub", Path(tmp) / "work"
            pub.mkdir(), work.mkdir()
            make_case(pub, "conflict-a-b-1", [three_way("o\n", "t\n", "x\n")])
            make_case(work, "conflict-a-b-1", [three_way("o\n", "t\n", "x\n")])
            make_case(work, "conflict-p-2", [three_way("o\n", "t\n", "x\n")], visibility="private")

            class Args:
                public_dir = str(pub)
                work_dir = str(work)

            found = [(p.name, t) for p, t in ec.discover(Args)]
            self.assertEqual(found, [("conflict-a-b-1", "public"), ("conflict-p-2", "private")])


class PrivateRowTests(unittest.TestCase):
    def test_exact_scorecard_keys_only(self):
        result = {"id": "conflict-p-" + "a" * 24, "tier": "private", "language": "rust", "size": {"files": 1, "hunks": 2},
                  "class": "trivial", "outcome": "resolved", "needs_outside_edits": False, "path": "src/secret.rs"}
        rows = ec.private_rows([result, dict(result, tier="public", id="conflict-x-y-1")])
        self.assertEqual(rows, [{"id": "conflict-p-" + "a" * 24, "language": "rust", "size": {"files": 1, "hunks": 2},
                                 "class": "trivial", "outcome": "resolved"}])


class StageTests(unittest.TestCase):
    def entries(self):
        def e(cid, tier, klass, language, hunks=1, outside=False):
            return (Path(cid), tier, {"id": cid, "class": klass, "language": language,
                                      "needs_outside_edits": outside, "size": {"files": 1, "hunks": hunks}})
        out = [e(f"pt{i}", "public", "trivial", "rust", hunks=i + 1) for i in range(8)]
        out += [e(f"ps{i}", "public", "semantic", "rust") for i in range(3)]
        out += [e(f"lt{i}", "local_public", "trivial", "python" if i % 2 else "c") for i in range(6)]
        out += [e(f"pr{i}", "private", "trivial", "yaml") for i in range(3)]
        out += [e("lo", "local_public", "trivial", "c", outside=True), e("ls", "private", "semantic", "rust")]
        return out

    def names(self, stage, **kw):
        return [item[0].name for item in ec.select_stage(self.entries(), stage, **kw)]

    def test_smoke_is_five_smallest_public_trivial(self):
        self.assertEqual(self.names("smoke"), ["pt0", "pt1", "pt2", "pt3", "pt4"])

    def test_public_stages(self):
        self.assertEqual(len(self.names("public_trivial")), 8)
        self.assertEqual(self.names("public_semantic"), ["ps0", "ps1", "ps2"])

    def test_samples_exclude_public_and_outside_and_mix_languages(self):
        picked = self.names("trivial_sample", sample_n=4)
        self.assertEqual(len(picked), 4)
        self.assertNotIn("lo", picked)
        self.assertFalse(any(n.startswith("pt") for n in picked))
        self.assertEqual(picked, self.names("trivial_sample", sample_n=4))
        languages = {dict((i[0].name, i[2]["language"]) for i in self.entries())[n] for n in picked}
        self.assertEqual(len(languages), 3)

    def test_semantic_sample(self):
        self.assertEqual(self.names("semantic_sample", sample_n=5), ["ls"])

    def test_wilson_sample_size_for_target_width(self):
        self.assertEqual(ec.sample_size(0.8, 0.08), 97)
        self.assertEqual(ec.sample_size(0.8, 0.10), 62)

    def test_early_stop_when_upper_bound_below_sixty(self):
        bad = [{"class": "trivial", "needs_outside_edits": False, "outcome": "refused", "equivalent": False}] * 12
        self.assertTrue(ec.should_stop(bad))
        few = bad[:5]
        self.assertFalse(ec.should_stop(few))
        good = [{"class": "trivial", "needs_outside_edits": False, "outcome": "resolved", "equivalent": True}] * 12
        self.assertFalse(ec.should_stop(good))
        self.assertFalse(ec.should_stop([dict(r, **{"class": "semantic"}) for r in bad]))


class HandReviewTests(unittest.TestCase):
    def test_lists_false_successes_and_non_byte_equal_accepts(self):
        rows = [
            {"id": "a", "tier": "public", "class": "trivial", "needs_outside_edits": False, "false_success": True,
             "outcome": "resolved", "hunks": [{"file": 0, "hunk": 0, "claimed": True, "match": "differs", "rule": "r", "source": "s"}]},
            {"id": "b", "tier": "private", "class": "trivial", "needs_outside_edits": False, "false_success": False,
             "outcome": "resolved", "hunks": [{"file": 0, "hunk": 1, "claimed": True, "match": "reordered", "rule": "r", "source": "s"}]},
            {"id": "c", "tier": "public", "class": "trivial", "needs_outside_edits": False, "false_success": False,
             "outcome": "resolved", "hunks": [{"file": 0, "hunk": 0, "claimed": True, "match": "exact", "rule": "r", "source": "s"}]},
        ]
        review = ec.hand_review(rows)
        self.assertEqual([r["id"] for r in review], ["a", "b"])
        self.assertTrue(review[0]["false_success"])
        self.assertEqual(review[1]["hunks"], [{"file": 0, "hunk": 1, "rule": "r", "match": "reordered"}])


class LabelTests(unittest.TestCase):
    def test_markdown_labels_proxy_and_widening(self):
        agg = ec.aggregate([])
        report = {"strategies": {"prepass_py": agg, "model": agg}, "caveat": "c"}
        md = ec.markdown(report, {})
        self.assertIn("Python proxy of the pre-pass", md)
        self.assertIn("syntactic-unit widening unavailable", md)


class PlanTests(unittest.TestCase):
    def test_plan_lists_stages_and_targets(self):
        done = subprocess.run([sys.executable, "-I", str(SCRIPT), "--plan"], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        plan = json.loads(done.stdout)
        self.assertEqual([s["stage"] for s in plan["stages"]],
                         ["smoke", "public_trivial", "public_semantic", "trivial_sample", "semantic_sample"])
        self.assertEqual(plan["trivial_target_half_width"], 0.08)
        self.assertEqual(plan["early_stop"], "trivial solved Wilson upper bound below 0.60 with at least 10 cases")


class GateFileTests(unittest.TestCase):
    def test_gate_values_fixed(self):
        gate = json.loads((ROOT / "evals" / "conflict-gate.json").read_text())
        self.assertEqual(gate["false_success_max_overall"], 0.02)
        self.assertEqual(gate["false_success_max_semantic"], 0.0)
        self.assertEqual(gate["trivial_resolved_min"], 0.8)


class FakeOllama(http.server.BaseHTTPRequestHandler):
    reply = "<resolved>\nmodel\n</resolved>"
    done_reason = "stop"
    requests = []

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        FakeOllama.requests.append((self.path, body))
        payload = json.dumps({
            "message": {"role": "assistant", "content": FakeOllama.reply},
            "done": True, "done_reason": FakeOllama.done_reason,
            "prompt_eval_count": 11, "eval_count": 7, "total_duration": 2_000_000_000,
        }).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


class ModelTests(unittest.TestCase):
    def setUp(self):
        FakeOllama.requests = []
        FakeOllama.reply = "<resolved>\nmodel\n</resolved>"
        FakeOllama.done_reason = "stop"
        self.server = http.server.HTTPServer(("127.0.0.1", 0), FakeOllama)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.endpoint = f"http://127.0.0.1:{self.server.server_port}"
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        make_case(self.tmp.name, "case-1", [three_way("o\n", "t\n", "model\n")], klass="semantic")
        self.case = ec.load_case(Path(self.tmp.name) / "case-1", "public")

    def client(self):
        return ec.ModelClient(self.endpoint, "gemma4:e4b", num_ctx=65536)

    def test_prompt_contents_and_options(self):
        result = ec.run_case(self.case, "model", verifier=None, client=self.client())
        path, body = FakeOllama.requests[0]
        self.assertEqual(path, "/api/chat")
        self.assertEqual(body["options"]["num_ctx"], 65536)
        self.assertEqual(body["options"]["temperature"], 0)
        self.assertEqual(body["options"]["num_predict"], 16384)
        self.assertFalse(body["stream"])
        prompt = body["messages"][-1]["content"]
        for part in ("o\n", "t\n", "mid\n", "head\n", "tail\n"):
            self.assertIn(part, prompt)
        self.assertEqual(result["outcome"], "resolved")
        self.assertEqual(result["hunks"][0]["match"], "exact")
        self.assertEqual(result["model"]["calls"], 1)
        self.assertEqual(result["model"]["prompt_tokens"], 11)
        self.assertEqual(result["model"]["completion_tokens"], 7)
        self.assertEqual(result["model"]["model"], "gemma4:e4b")
        self.assertIn("prompt_version", result["model"])

    def test_prepass_py_hunks_skip_model(self):
        make_case(self.tmp.name, "case-2", [("", "o\n", "t\n", "o\nt\n")])
        case = ec.load_case(Path(self.tmp.name) / "case-2", "public")
        result = ec.run_case(case, "model", verifier=None, client=self.client())
        self.assertEqual(FakeOllama.requests, [])
        self.assertEqual(result["model"]["calls"], 0)
        self.assertEqual(result["share"]["prepass_py_hunks"], 1)
        self.assertEqual(result["share"]["model_hunks"], 0)

    def test_truncation_and_refusal_leave_hunk_open(self):
        FakeOllama.done_reason = "length"
        result = ec.run_case(self.case, "model", verifier=None, client=self.client())
        self.assertEqual(result["outcome"], "refused")
        self.assertEqual(result["model"]["truncated"], 1)
        FakeOllama.done_reason = "stop"
        FakeOllama.reply = "I cannot help with that."
        result = ec.run_case(self.case, "model", verifier=None, client=self.client())
        self.assertEqual(result["model"]["refusals"], 1)
        self.assertEqual(result["outcome"], "refused")
        FakeOllama.reply = "<resolved>\n</resolved>"
        result = ec.run_case(self.case, "model", verifier=None, client=self.client())
        self.assertEqual(result["outcome"], "resolved")
        self.assertEqual(result["hunks"][0]["match"], "differs")
        self.assertTrue(result["false_success"])

    @unittest.skipUnless(VERIFIER.exists(), "verifier binary missing")
    def test_invalid_model_output_is_blocked_by_parse_level(self):
        make_case(self.tmp.name, "case-3", [("fn m() {}\n", "fn o() {}\n", "fn t() {}\n", "fn o() {}\nfn t() {}\n")])
        case = ec.load_case(Path(self.tmp.name) / "case-3", "public")
        FakeOllama.reply = "<resolved>\nfn o( {\n</resolved>"
        result = ec.run_case(case, "model", verifier=str(VERIFIER), client=self.client())
        self.assertEqual(result["levels"]["2"], "fail")
        self.assertEqual(result["outcome"], "partial")
        self.assertFalse(result["false_success"])

    def test_no_retry(self):
        FakeOllama.reply = "garbage"
        ec.run_case(self.case, "model", verifier=None, client=self.client())
        self.assertEqual(len(FakeOllama.requests), 1)

    def test_connection_error_is_recorded_not_raised(self):
        client = ec.ModelClient("http://127.0.0.1:1", "m", num_ctx=1024)
        result = ec.run_case(self.case, "model", verifier=None, client=client)
        self.assertEqual(result["outcome"], "refused")
        self.assertEqual(result["model"]["errors"], 1)


class CliTests(unittest.TestCase):
    def setUp(self):
        FakeOllama.requests = []
        FakeOllama.reply = "<resolved>\nmodel\n</resolved>"
        FakeOllama.done_reason = "stop"
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.cases = Path(self.tmp.name) / "cases"
        self.cases.mkdir()
        make_case(self.cases, "conflict-a-b-111", [three_way("o\n", "t\n", "o\nt\n")])
        make_case(self.cases, "conflict-a-b-222", [three_way("mid\n", "t\n", "t\n")])
        self.results = Path(self.tmp.name) / "results"

    def run_cli(self, *args, env=None):
        full = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        full.update(env or {})
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--results-dir", str(self.results), *args],
            capture_output=True, text=True, env=full,
        )

    def test_stage_a_outputs(self):
        out = Path(self.tmp.name) / "o.json"
        md = Path(self.tmp.name) / "o.md"
        done = self.run_cli("--public-dir", str(self.cases), "--no-verifier", "--strategies",
                            "take_ours,prepass_py,oracle", "--out-json", str(out), "--out-md", str(md))
        self.assertEqual(done.returncode, 0, done.stderr)
        data = json.loads(out.read_text())
        self.assertIn("take_ours", data["strategies"])
        self.assertEqual(data["strategies"]["oracle"]["headline"]["cases"], 2)
        self.assertEqual(data["strategies"]["prepass_py"]["by_class"]["trivial"]["resolved"], 1)
        self.assertIn("/2", md.read_text())

    def test_skip_outside_filters_cases(self):
        make_case(self.cases, "conflict-a-b-333", [three_way("o\n", "t\n", "x\n")], klass="outside", outside=True)
        out = Path(self.tmp.name) / "o.json"
        done = self.run_cli("--public-dir", str(self.cases), "--no-verifier", "--strategies", "oracle",
                            "--skip-outside", "--out-json", str(out))
        self.assertEqual(done.returncode, 0, done.stderr)
        data = json.loads(out.read_text())
        self.assertEqual(data["strategies"]["oracle"]["outside"]["cases"], 0)
        self.assertEqual(data["strategies"]["oracle"]["headline"]["cases"], 2)

    def test_model_dry_mode_makes_no_requests(self):
        done = self.run_cli("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model", "--dry")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("model_hunks", done.stdout)
        self.assertFalse(self.results.exists() and any(self.results.rglob("*.json")))

    def test_model_requires_lock_turn_on_default_endpoint(self):
        done = self.run_cli("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("lock", done.stderr)

    def test_model_run_resume_and_limit(self):
        server = http.server.HTTPServer(("127.0.0.1", 0), FakeOllama)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        endpoint = f"http://127.0.0.1:{server.server_port}"
        args = ("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model",
                "--endpoint", endpoint, "--limit", "1")
        done = self.run_cli(*args)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(list(self.results.rglob("*.json"))), 1)
        calls = len(FakeOllama.requests)
        done = self.run_cli(*args)
        self.assertEqual(len(FakeOllama.requests), calls)
        self.assertEqual(len(list(self.results.rglob("*.json"))), 1)
        done = self.run_cli(*args[:-2])
        self.assertEqual(len(list(self.results.rglob("*.json"))), 2)

    def test_cached_only_reports_without_model_calls(self):
        server = http.server.HTTPServer(("127.0.0.1", 0), FakeOllama)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        endpoint = f"http://127.0.0.1:{server.server_port}"
        args = ("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model", "--endpoint", endpoint)
        self.run_cli(*args, "--limit", "1")
        calls = len(FakeOllama.requests)
        out = Path(self.tmp.name) / "c.json"
        done = self.run_cli(*args, "--cached-only", "--out-json", str(out))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(FakeOllama.requests), calls)
        self.assertEqual(json.loads(out.read_text())["strategies"]["model"]["headline"]["cases"], 1)

    def test_turn_cases_limits_new_model_cases(self):
        server = http.server.HTTPServer(("127.0.0.1", 0), FakeOllama)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        endpoint = f"http://127.0.0.1:{server.server_port}"
        args = ("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model",
                "--endpoint", endpoint, "--case-budget-seconds", "60", "--turn-cases", "1")
        done = self.run_cli(*args)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(list(self.results.rglob("*.json"))), 1)
        self.assertIn("budget", done.stdout)
        self.run_cli(*args)
        self.assertEqual(len(list(self.results.rglob("*.json"))), 2)

    def test_budget_stops_cleanly(self):
        server = http.server.HTTPServer(("127.0.0.1", 0), FakeOllama)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        endpoint = f"http://127.0.0.1:{server.server_port}"
        done = self.run_cli("--public-dir", str(self.cases), "--no-verifier", "--strategies", "model",
                            "--endpoint", endpoint, "--budget-seconds", "0")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(FakeOllama.requests, [])
        self.assertIn("budget", done.stdout)


if __name__ == "__main__":
    unittest.main()
