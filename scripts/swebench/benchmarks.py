import hashlib
import json
import sys
from pathlib import Path

SHARD = "data/test-00000-of-00001.parquet"
BENCHMARKS = {
    "lite": {
        "repo": "SWE-bench/SWE-bench_Lite",
        "revision": "b0dde1093fe417d83b7184254edf8199c1f0dff5",
        "parquet_sha256": "438e281d80587aa7be470896ce410557002fde02d2ceee3e099331d308f62dd3",
        "rows": 300,
        "jsonl_sha256": "ec84a8f7798a2d7f4d91bfa54a819f4340c504ee673076978e892230ea901c34",
    },
    "verified": {
        "repo": "SWE-bench/SWE-bench_Verified",
        "revision": "78f471bf655a3137b2e8a75af1501690ec009ec3",
        "parquet_sha256": "030cfd7f2a704c4c0226e7f104c725a3b41230b1d3517f9c915ad7ea5be3fa25",
        "rows": 500,
        "jsonl_sha256": "faf8fab974e851c5065a84d2a46e6c77ab99143d2f3d0a9922c81105514403dd",
    },
}


def benchmark(name):
    if name not in BENCHMARKS:
        raise SystemExit(f"unknown benchmark {name}; known: {', '.join(BENCHMARKS)}")
    return BENCHMARKS[name]


def manifest_ids(path):
    ids = json.loads(Path(path).read_bytes())["instance_ids"]
    if not ids or len(set(ids)) != len(ids):
        raise SystemExit(f"{path}: instance_ids must be a non-empty list of unique ids")
    return ids


def verify(name, path):
    expected = benchmark(name)["jsonl_sha256"]
    actual = hashlib.sha256(Path(path).read_bytes()).hexdigest()
    if actual != expected:
        raise SystemExit(f"{path}: sha256 {actual} is not the pinned {name} dataset {expected}")


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["show", name]:
            print(json.dumps(benchmark(name)))
        case ["verify", name, path]:
            verify(name, path)
        case ["ids", path]:
            print("\n".join(manifest_ids(path)))
        case _:
            raise SystemExit(f"usage: {sys.argv[0]} show BENCH | verify BENCH DATASET | ids MANIFEST")
