import contextlib
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
LITE = {
    "repo": "SWE-bench/SWE-bench_Lite",
    "revision": "b0dde1093fe417d83b7184254edf8199c1f0dff5",
    "parquet_sha256": "438e281d80587aa7be470896ce410557002fde02d2ceee3e099331d308f62dd3",
    "rows": 300,
    "jsonl_sha256": "ec84a8f7798a2d7f4d91bfa54a819f4340c504ee673076978e892230ea901c34",
}
VERIFIED = {
    "repo": "SWE-bench/SWE-bench_Verified",
    "revision": "78f471bf655a3137b2e8a75af1501690ec009ec3",
    "parquet_sha256": "030cfd7f2a704c4c0226e7f104c725a3b41230b1d3517f9c915ad7ea5be3fa25",
    "rows": 500,
    "jsonl_sha256": "faf8fab974e851c5065a84d2a46e6c77ab99143d2f3d0a9922c81105514403dd",
}


class TempScripts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def env(self, **extra):
        return {"PATH": os.environ["PATH"], "ROOT": str(self.root), **extra}

    def shell(self, script, **extra):
        return subprocess.run(
            ["bash", "-c", script, "bash"], capture_output=True, text=True, env=self.env(**extra)
        )


class Pins(TempScripts):
    def table(self, *args):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPTS / "benchmarks.py"), *args],
            capture_output=True,
            text=True,
        )

    def test_lite_and_verified_are_pinned(self):
        for name, expected in (("lite", LITE), ("verified", VERIFIED)):
            result = self.table("show", name)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), expected)

    def test_unknown_benchmark_is_refused(self):
        result = self.table("show", "multimodal")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("multimodal", result.stderr)

    def test_verify_rejects_a_dataset_with_other_content(self):
        path = self.root / "d.jsonl"
        path.write_text("{}\n")
        result = self.table("verify", "lite", str(path))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(LITE["jsonl_sha256"], result.stderr)

    def test_ids_lists_a_manifest(self):
        path = self.root / "m.json"
        path.write_text(json.dumps({"instance_ids": ["a__a-1", "b__b-2"]}))
        self.assertEqual(self.table("ids", str(path)).stdout.split(), ["a__a-1", "b__b-2"])


class Environment(TempScripts):
    def values(self, **extra):
        result = self.shell(
            f'set -euo pipefail; source "{SCRIPTS / "env.sh"}"; printf "%s\\n" "$BENCH" "$DATASET" "$INSTANCES"',
            **extra,
        )
        return result, result.stdout.split("\n")

    def test_verified_is_the_default(self):
        result, (bench, dataset, instances, _) = self.values()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(bench, "verified")
        self.assertEqual(dataset, f"{self.root}/data/swebench_verified_test.jsonl")
        self.assertIn("django__django-15127", instances)

    def test_lite_selects_its_own_dataset_and_no_verified_controls(self):
        result, (bench, dataset, instances, _) = self.values(BENCH="lite")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(dataset, f"{self.root}/data/swebench_lite_test.jsonl")
        self.assertEqual(instances, "")

    def test_unknown_benchmark_stops_the_scripts(self):
        result, _ = self.values(BENCH="lyte")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("lyte", result.stderr)


class Download(TempScripts):
    def download(self, bench, rows, digest=None):
        shard = self.root / "shard.parquet"
        shard.write_bytes(b"parquet")
        asked = {}

        def hf_hub_download(repo, name, **kwargs):
            asked.update(repo=repo, name=name, **kwargs)
            return str(shard)

        hub = types.ModuleType("huggingface_hub")
        hub.hf_hub_download = hf_hub_download
        parquet = types.ModuleType("pyarrow.parquet")
        parquet.read_table = lambda _: types.SimpleNamespace(to_pylist=lambda: rows)
        arrow = types.ModuleType("pyarrow")
        arrow.parquet = parquet
        fakes = {"huggingface_hub": hub, "pyarrow": arrow, "pyarrow.parquet": parquet}
        saved = {name: sys.modules.get(name) for name in (*fakes, "benchmarks", "download_dataset")}
        sys.modules.update(fakes)
        sys.modules.pop("benchmarks", None)
        sys.modules.pop("download_dataset", None)
        sys.path.insert(0, str(SCRIPTS))
        try:
            import benchmarks
            import download_dataset

            benchmarks.BENCHMARKS[bench]["parquet_sha256"] = digest or hashlib.sha256(b"parquet").hexdigest()
            out = self.root / "out.jsonl"
            with contextlib.redirect_stdout(io.StringIO()):
                download_dataset.download(bench, out)
            return asked, out
        finally:
            sys.path.remove(str(SCRIPTS))
            for name, module in saved.items():
                if module is None:
                    sys.modules.pop(name, None)
                else:
                    sys.modules[name] = module

    def test_lite_downloads_the_pinned_revision(self):
        rows = [{"instance_id": f"r__r-{n}"} for n in range(300)]
        asked, out = self.download("lite", rows)
        self.assertEqual(asked["repo"], LITE["repo"])
        self.assertEqual(asked["revision"], LITE["revision"])
        self.assertIs(asked["token"], False)
        self.assertEqual(len(out.read_text().splitlines()), 300)

    def test_a_short_dataset_is_refused(self):
        with self.assertRaisesRegex(SystemExit, "300"):
            self.download("lite", [{"instance_id": "r__r-1"}])

    def test_a_changed_shard_is_refused(self):
        with self.assertRaisesRegex(SystemExit, "sha256"):
            self.download("lite", [], digest="0" * 64)


class Setup(TempScripts):
    def setUp(self):
        super().setUp()
        self.scorer = self.root / "scorer"
        shutil.copytree(SCRIPTS, self.scorer, ignore=shutil.ignore_patterns("tests", "__pycache__"))
        for path, body in (
            (self.root / "venv" / "bin" / "python", f'exec "{sys.executable}" "$@"'),
            (self.root / "bin" / "uv", "true"),
        ):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"#!/usr/bin/env bash\n{body}\n")
            path.chmod(0o755)
        (self.root / "data").mkdir()
        rows = [
            {"instance_id": i, "image": f"swebench/{i}:latest"} for i in ("a__a-1", "b__b-2", "c__c-3")
        ]
        self.dataset = self.root / "data" / "swebench_lite_test.jsonl"
        self.dataset.write_text("".join(json.dumps(r) + "\n" for r in rows))
        self.manifest = self.root / "manifest.json"
        self.manifest.write_text(json.dumps({"instance_ids": ["c__c-3", "a__a-1"]}))

    def pin_to_the_fixture(self):
        table = self.scorer / "benchmarks.py"
        digest = hashlib.sha256(self.dataset.read_bytes()).hexdigest()
        table.write_text(table.read_text().replace(LITE["jsonl_sha256"], digest))

    def setup_script(self, **extra):
        return subprocess.run(
            [str(self.scorer / "setup.sh")],
            capture_output=True,
            text=True,
            env=self.env(
                BENCH="lite", PATH=f"{self.root / 'bin'}:{os.environ['PATH']}", **extra
            ),
        )

    def images(self):
        return (self.root / "image_manifest.txt").read_text().split()

    def test_a_manifest_selects_the_images(self):
        self.pin_to_the_fixture()
        result = self.setup_script(MANIFEST=str(self.manifest))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.images(), ["swebench/c__c-3:latest", "swebench/a__a-1:latest"])

    def test_without_a_selection_lite_lists_every_image(self):
        self.pin_to_the_fixture()
        result = self.setup_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.images()), 3)

    def test_a_dataset_that_does_not_match_the_pin_is_refused(self):
        result = self.setup_script()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "image_manifest.txt").exists())


if __name__ == "__main__":
    unittest.main()
