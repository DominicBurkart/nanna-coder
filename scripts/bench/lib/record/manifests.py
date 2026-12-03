import argparse
import collections
import hashlib
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from archive import file_sha256

PILOT_SEED = "nanna-swebench-lite-pilot-1"


def allocate(counts, size):
    total = sum(counts.values())
    quotas = {repo: divmod(count * size, total) for repo, count in counts.items()}
    allocation = {repo: whole for repo, (whole, _) in quotas.items()}
    leftover = size - sum(allocation.values())
    for repo in sorted(quotas, key=lambda r: (-quotas[r][1], r))[:leftover]:
        allocation[repo] += 1
    return dict(sorted(allocation.items()))


def rank(seed, instance):
    return hashlib.sha256(f"{seed}\n{instance}".encode()).hexdigest()


def stratified_sample(rows, size, seed):
    ids = [row["instance_id"] for row in rows]
    if len(set(ids)) != len(ids):
        raise ValueError("duplicate instance ids")
    if not 0 < size <= len(ids):
        raise ValueError(f"cannot sample {size} of {len(ids)} instances")
    by_repo = collections.defaultdict(list)
    for row in rows:
        by_repo[row["repo"]].append(row["instance_id"])
    allocation = allocate({r: len(v) for r, v in by_repo.items()}, size)
    chosen = []
    for repo, wanted in allocation.items():
        chosen += sorted(by_repo[repo], key=lambda i: rank(seed, i))[:wanted]
    return sorted(chosen)


def load_rows(path):
    with open(path, encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def write_json(path, value):
    with open(path, "x", encoding="utf-8") as handle:
        handle.write(json.dumps(value, indent=1, sort_keys=True) + "\n")


def full_manifest(name, rows, expected, source):
    ids = sorted(row["instance_id"] for row in rows)
    if len(ids) != expected or len(set(ids)) != expected:
        raise SystemExit(f"{name}: expected {expected} unique instances")
    return {"name": name, "count": expected, "source": source, "instance_ids": ids}


def build(args):
    sources, rows = {}, {}
    for key in ("lite", "verified"):
        path = getattr(args, key)
        rows[key] = load_rows(path)
        sources[key] = {
            "dataset_id": getattr(args, f"{key}_id"),
            "dataset_revision": getattr(args, f"{key}_revision"),
            "split": "test",
            "parquet_sha256": getattr(args, f"{key}_parquet_sha256"),
            "dataset_sha256": file_sha256(path),
        }
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    lite = full_manifest("swe-bench-lite", rows["lite"], 300, sources["lite"])
    verified = full_manifest(
        "swe-bench-verified", rows["verified"], 500, sources["verified"]
    )
    sample = stratified_sample(rows["lite"], args.pilot_size, args.seed)
    repos = {row["instance_id"]: row["repo"] for row in rows["lite"]}
    shared = sorted(set(lite["instance_ids"]) & set(verified["instance_ids"]))
    write_json(out / "lite.json", lite)
    write_json(out / "verified.json", verified)
    write_json(
        out / f"lite-pilot-{args.pilot_size}.json",
        {
            "name": f"swe-bench-lite-pilot-{args.pilot_size}",
            "count": len(sample),
            "source": sources["lite"],
            "seed": args.seed,
            "method": "largest-remainder allocation by repo; lowest sha256(seed, id) within each repo",
            "allocation": dict(
                sorted(collections.Counter(repos[i] for i in sample).items())
            ),
            "instance_ids": sample,
        },
    )
    write_json(
        out / "lite-verified-overlap.json",
        {
            "count": len(shared),
            "lite_revision": args.lite_revision,
            "verified_revision": args.verified_revision,
            "instance_ids": shared,
        },
    )
    print(f"lite=300 verified=500 pilot={len(sample)} overlap={len(shared)}")


def subset(args):
    manifest = json.loads(Path(args.manifest).read_bytes())
    expected = manifest["source"]["dataset_sha256"]
    actual = file_sha256(args.dataset)
    if actual != expected:
        raise SystemExit(f"dataset sha256 {actual} does not match manifest {expected}")
    wanted = set(manifest["instance_ids"])
    with open(args.dataset, encoding="utf-8") as handle:
        lines = {
            json.loads(line)["instance_id"]: line for line in handle if line.strip()
        }
    if missing := wanted - lines.keys():
        raise SystemExit(f"dataset lacks {sorted(missing)}")
    with open(args.out, "x", encoding="utf-8") as handle:
        handle.writelines(lines[i].rstrip("\n") + "\n" for i in sorted(wanted))
    print(f"{args.out}: {len(wanted)} instances")


def main(argv=None):
    parser = argparse.ArgumentParser(prog="manifests.py")
    commands = parser.add_subparsers(dest="command", required=True)
    make = commands.add_parser("build")
    for key in ("lite", "verified"):
        make.add_argument(f"--{key}", required=True)
        make.add_argument(f"--{key}-id", required=True)
        make.add_argument(f"--{key}-revision", required=True)
        make.add_argument(f"--{key}-parquet-sha256", required=True)
    make.add_argument("--pilot-size", type=int, default=50)
    make.add_argument("--seed", default=PILOT_SEED)
    make.add_argument("--out", required=True)
    make.set_defaults(run=build)
    cut = commands.add_parser("subset")
    for name in ("--manifest", "--dataset", "--out"):
        cut.add_argument(name, required=True)
    cut.set_defaults(run=subset)
    args = parser.parse_args(argv)
    args.run(args)


if __name__ == "__main__":
    main()
