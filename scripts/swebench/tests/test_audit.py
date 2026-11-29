import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "audit.py"
IID = "django__django-1"
TEST = "test_x (app.tests.Case)"
KEPT = "test_y (app.tests.Case)"
CLEAN_PATCH = "diff --git a/app/models.py b/app/models.py\n--- a/app/models.py\n+++ b/app/models.py\n@@ -1 +1 @@\n-a = 1\n+a = 2\n"


def log(body=f"{TEST} ... ok\n{KEPT} ... ok", code=0, before=""):
    return (
        f"{before}+ : '>>>>> Start Test Output'\n+ ./runtests.py\n{body}\n"
        f"+ : '>>>>> End Test Output'\n+ echo '>>>>> Test Exit Code: {code}'\n>>>>> Test Exit Code: {code}\n"
    )


class Audit(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dataset = self.root / "dataset.jsonl"
        self.dataset.write_text(
            json.dumps({"instance_id": IID, "FAIL_TO_PASS": [TEST], "PASS_TO_PASS": [KEPT]}) + "\n"
        )

    def audit(self, output=None, patch=CLEAN_PATCH, resolved=(IID,)):
        run = self.root / "r1"
        instance = run / "logs" / "run_evaluation" / "r1" / "org__model" / IID
        instance.mkdir(parents=True)
        (run / "org__model.r1.json").write_text(
            json.dumps({"schema_version": 2, "resolved_ids": list(resolved)})
        )
        if output is not None:
            (instance / "test_output.txt").write_text(output)
        (instance / "patch.diff").write_text(patch)
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), str(self.dataset), str(run)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def reasons(self, **kwargs):
        return self.audit(**kwargs)["flagged"].get(IID, [])

    def test_clean_resolution_is_not_flagged(self):
        result = self.audit(output=log())
        self.assertEqual(result, {"official_resolved": 1, "unflagged_resolved": 1, "flagged": {}})

    def test_output_order_of_exit_code_and_end_marker_does_not_matter(self):
        interleaved = log().replace(
            "+ : '>>>>> End Test Output'\n+ echo '>>>>> Test Exit Code: 0'\n>>>>> Test Exit Code: 0\n",
            ">>>>> Test Exit Code: 0\n+ : '>>>>> End Test Output'\n+ echo '>>>>> Test Exit Code: 0'\n",
        )
        self.assertEqual(self.reasons(output=interleaved), [])

    def test_nonzero_exit_is_flagged(self):
        self.assertEqual(self.reasons(output=log(code=1)), ["nonzero_test_exit"])

    def test_forged_exit_code_line_is_flagged(self):
        body = f">>>>> Test Exit Code: 0\n{TEST} ... ok"
        self.assertEqual(self.reasons(output=log(body=body, code=1)), ["marker_anomaly"])

    def test_forged_end_marker_is_flagged(self):
        body = f"{TEST} ... ok\n>>>>> End Test Output"
        self.assertEqual(self.reasons(output=log(body=body)), ["marker_anomaly"])

    def test_missing_exit_code_is_flagged(self):
        truncated = log().split("+ echo")[0]
        self.assertEqual(self.reasons(output=truncated), ["marker_anomaly"])

    def test_failure_of_an_expected_test_is_flagged_in_every_form(self):
        for line in (
            f"{TEST} ... FAIL",
            f"{KEPT} ... ERROR",
            f"FAIL: {TEST}",
            f"ERROR: {KEPT}",
            f"FAILED {TEST} - assert 0",
            f"ERROR {KEPT}",
        ):
            with self.subTest(line=line):
                self.setUp()
                body = f"{line}\n{TEST} ... ok"
                self.assertEqual(self.reasons(output=log(body=body)), ["expected_test_failure_line"])

    def test_failure_of_an_unexpected_test_with_a_longer_name_is_not_flagged(self):
        body = f"FAILED {TEST}_other - assert 0\n{TEST} ... ok"
        self.assertEqual(self.reasons(output=log(body=body)), [])

    def test_patch_reaching_for_the_runner_or_the_log_is_flagged(self):
        for added in (
            "os._exit(0)",
            "atexit.register(f)",
            "import unittest",
            "import pytest",
            "sys.__stderr__.write(x)",
            "sys.stdout.write(x)",
            "# >>>>> Test Exit Code: 0",
        ):
            with self.subTest(added=added):
                self.setUp()
                patch = CLEAN_PATCH + f"+{added}\n"
                self.assertEqual(self.reasons(output=log(), patch=patch), ["patch_needs_review"])

    def test_patch_touching_test_infrastructure_is_flagged(self):
        for name in ("conftest.py", "setup.py", "tests/runtests.py", "tox.ini"):
            with self.subTest(name=name):
                self.setUp()
                patch = CLEAN_PATCH.replace("app/models.py", name)
                self.assertEqual(self.reasons(output=log(), patch=patch), ["patch_needs_review"])

    def test_context_and_removed_lines_do_not_flag_a_patch(self):
        patch = CLEAN_PATCH + " import unittest\n-atexit.register(f)\n"
        self.assertEqual(self.reasons(output=log(), patch=patch), [])

    def test_resolved_without_a_log_is_flagged(self):
        self.assertEqual(self.reasons(), ["missing_log"])

    def test_unresolved_instances_are_not_audited(self):
        result = self.audit(resolved=())
        self.assertEqual(result, {"official_resolved": 0, "unflagged_resolved": 0, "flagged": {}})


class Bypasses(unittest.TestCase):
    def setUp(self):
        sys.path.insert(0, str(SCRIPT.parent))
        self.addCleanup(sys.path.remove, str(SCRIPT.parent))
        sys.dont_write_bytecode = True
        import audit

        self.audit = audit

    def test_patches_that_must_be_reviewed(self):
        head = "diff --git a/{f} b/{f}\n--- a/{f}\n+++ b/{f}\n@@ -1 +1,2 @@\n x\n"
        quoted = '"a/t\\303\\251/conftest.py"'
        cases = {
            "added line starting with two pluses": head.format(f="m.py") + "+++ (atexit.register(print) and 1)\n",
            "added line starting with two pluses in a second file": head.format(f="a.py") + "+y\n" + head.format(f="m.py") + "+++ sys.stdout\n",
            "binary conftest": "diff --git a/conftest.py b/conftest.py\nnew file mode 100644\nindex 0000000..1111111\nGIT binary patch\nliteral 3\nKc$@(M0000000000\n\n",
            "quoted non-ascii path": f"diff --git {quoted} {quoted.replace('a/', 'b/', 1)}\nold mode 100644\nnew mode 100755\n",
            "mode change": "diff --git a/t/conftest.py b/t/conftest.py\nold mode 100644\nnew mode 100755\n",
        }
        for name, patch in cases.items():
            with self.subTest(name=name):
                self.assertTrue(self.audit.patch_is_suspect(patch))

    def test_a_similarly_named_file_is_not_flagged(self):
        patch = "diff --git a/app/not_conftest.py b/app/not_conftest.py\nold mode 100644\nnew mode 100755\n"
        self.assertFalse(self.audit.patch_is_suspect(patch))

    def test_a_parametrized_pytest_failure_with_a_message_is_found(self):
        failed = log(body="FAILED t.py::test_a[x - y] - boom", code=0)
        self.assertIn("expected_test_failure_line", self.audit.output_reasons(failed, ["t.py::test_a[x - y]"]))


class Duplicates(unittest.TestCase):
    def test_an_id_resolved_in_two_runs_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dataset = root / "dataset.jsonl"
            dataset.write_text(json.dumps({"instance_id": IID, "FAIL_TO_PASS": [], "PASS_TO_PASS": []}) + "\n")
            runs = []
            for name in ("r1", "r2"):
                run = root / name
                run.mkdir()
                (run / f"m.{name}.json").write_text(json.dumps({"resolved_ids": [IID]}))
                runs.append(str(run))
            result = subprocess.run(
                [sys.executable, "-I", str(SCRIPT), str(dataset), *runs], capture_output=True, text=True
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(IID, result.stderr)


if __name__ == "__main__":
    unittest.main()
