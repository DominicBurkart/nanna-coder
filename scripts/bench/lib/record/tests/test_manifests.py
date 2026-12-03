import collections
import json
import random
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import PACKAGE, TempCase

import manifests

COUNTS = {"a/a": 114, "b/b": 77, "c/c": 23, "d/d": 23, "e/e": 17, "f/f": 16,
          "g/g": 6, "h/h": 6, "i/i": 6, "j/j": 5, "k/k": 4, "l/l": 3}


def rows(counts):
    return [
        {"instance_id": f"{repo.replace('/', '__')}-{n}", "repo": repo, "patch": "p"}
        for repo, size in counts.items()
        for n in range(size)
    ]


class Sampling(unittest.TestCase):
    def test_allocation_is_proportional_and_exact(self):
        allocation = manifests.allocate(COUNTS, 50)
        self.assertEqual(sum(allocation.values()), 50)
        for repo, size in COUNTS.items():
            self.assertLess(abs(allocation[repo] - size * 50 / 300), 1, repo)

    def test_the_sample_ignores_input_order_and_depends_on_the_seed(self):
        data = rows(COUNTS)
        shuffled = list(data)
        random.Random(1).shuffle(shuffled)
        first = manifests.stratified_sample(data, 50, "s1")
        self.assertEqual(first, manifests.stratified_sample(shuffled, 50, "s1"))
        self.assertNotEqual(first, manifests.stratified_sample(data, 50, "s2"))
        self.assertEqual((len(set(first)), first), (50, sorted(first)))
        got = collections.Counter(i.rsplit("-", 1)[0].replace("__", "/") for i in first)
        self.assertEqual(dict(got), {k: v for k, v in manifests.allocate(COUNTS, 50).items() if v})

    def test_bad_sizes_and_duplicates_are_rejected(self):
        with self.assertRaises(ValueError):
            manifests.stratified_sample(rows({"a/a": 3}), 4, "s")
        with self.assertRaises(ValueError):
            manifests.stratified_sample(rows({"a/a": 3}) * 2, 2, "s")


class Commands(TempCase):
    def write(self, name, data):
        path = self.root / name
        path.write_text("".join(json.dumps(r) + "\n" for r in data))
        return path

    def cli(self, *args):
        return subprocess.run(
            [sys.executable, "-I", str(PACKAGE / "manifests.py"), *map(str, args)],
            capture_output=True, text=True, timeout=60,
        )

    def test_subset_writes_exactly_the_listed_rows(self):
        data = self.write("d.jsonl", rows({"a/a": 5}))
        manifest = self.root / "m.json"
        manifest.write_text(json.dumps({
            "instance_ids": ["a__a-3", "a__a-1"],
            "source": {"dataset_sha256": manifests.file_sha256(data)},
        }))
        out = self.root / "sub.jsonl"
        result = self.cli("subset", "--manifest", manifest, "--dataset", data, "--out", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([json.loads(l)["instance_id"] for l in out.read_text().splitlines()],
                         ["a__a-1", "a__a-3"])
        self.assertNotEqual(self.cli("subset", "--manifest", manifest, "--dataset", data, "--out", out).returncode, 0)

    def test_subset_refuses_a_different_dataset(self):
        data = self.write("d.jsonl", rows({"a/a": 5}))
        manifest = self.root / "m.json"
        manifest.write_text(json.dumps({"instance_ids": ["a__a-1"], "source": {"dataset_sha256": "0"}}))
        result = self.cli("subset", "--manifest", manifest, "--dataset", data, "--out", self.root / "o")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("sha256", result.stderr)


class Committed(unittest.TestCase):
    def load(self, name):
        return json.loads((PACKAGE / "manifests" / name).read_text())

    def test_committed_manifests_are_consistent(self):
        lite, verified = self.load("lite.json"), self.load("verified.json")
        pilot, overlap = self.load("lite-pilot-50.json"), self.load("lite-verified-overlap.json")
        for manifest, size in ((lite, 300), (verified, 500), (pilot, 50)):
            ids = manifest["instance_ids"]
            self.assertEqual((manifest["count"], len(ids), len(set(ids))), (size, size, size))
            self.assertEqual(ids, sorted(ids))
            self.assertRegex(manifest["source"]["dataset_revision"], r"^[0-9a-f]{40}$")
            self.assertRegex(manifest["source"]["dataset_sha256"], r"^[0-9a-f]{64}$")
        self.assertEqual(pilot["source"], lite["source"])
        self.assertLess(set(pilot["instance_ids"]), set(lite["instance_ids"]))
        shared = sorted(set(lite["instance_ids"]) & set(verified["instance_ids"]))
        self.assertEqual((overlap["count"], overlap["instance_ids"]), (len(shared), shared))

    def test_the_committed_pilot_is_reproducible_from_the_lite_ids(self):
        lite, pilot = self.load("lite.json"), self.load("lite-pilot-50.json")
        data = [{"instance_id": i, "repo": i.rsplit("-", 1)[0]} for i in lite["instance_ids"]]
        self.assertEqual(manifests.stratified_sample(data, 50, pilot["seed"]), pilot["instance_ids"])


if __name__ == "__main__":
    unittest.main()
