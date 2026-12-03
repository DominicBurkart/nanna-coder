import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.dont_write_bytecode = True

import benchmarks

CATEGORIES = ("resolved", "unresolved", "empty_patch", "error")
FLAGS = ("infra_failure", "ambiguous_failure")


def expected_ids(dataset, bench, manifest):
    ids = [json.loads(line)["instance_id"] for line in dataset.read_text().splitlines()]
    known = set(ids)
    if manifest:
        wanted = set(benchmarks.manifest_ids(manifest))
        if len(known) != len(ids):
            raise SystemExit(f"dataset must hold unique ids, got {len(ids)} rows and {len(known)} ids")
        if absent := sorted(wanted - known):
            raise SystemExit(f"manifest ids not in the dataset: {', '.join(absent)}")
        return wanted
    total = benchmarks.benchmark(bench)["rows"]
    if len(ids) != total or len(known) != total:
        raise SystemExit(f"dataset must hold {total} unique ids, got {len(ids)} rows and {len(known)} ids")
    return known


def merge(dataset, runs, bench="verified", manifest=None):
    known = expected_ids(dataset, bench, manifest)
    merged = {category: [] for category in CATEGORIES}
    seen = {}
    flagged = {}
    models = {}
    for run in runs:
        reports = sorted(run.glob(f"*.{run.name}.json"))
        if len(reports) != 1:
            raise SystemExit(f"expected one report in {run}, found {len(reports)}")
        report = json.loads(reports[0].read_text())
        if report.get("schema_version") != 2:
            raise SystemExit(f"unsupported report schema {report.get('schema_version')} in {reports[0]}")
        models.setdefault(reports[0].name.removesuffix(f".{run.name}.json"), []).append(str(run))
        flags = {iid: flag for flag in reversed(FLAGS) for iid in report.get(f"{flag}_ids", [])}
        for iid, flag in flags.items():
            if flagged.get(iid) != FLAGS[0]:
                flagged[iid] = flag
        for category in CATEGORIES:
            for iid in report[f"{category}_ids"]:
                if iid not in flags:
                    seen.setdefault(iid, []).append(f"{run} ({category})")
                    merged[category].append(iid)
    if len(models) > 1:
        raise SystemExit(f"reports come from different models: {models}")
    duplicates = {iid: where for iid, where in seen.items() if len(where) > 1}
    if duplicates:
        raise SystemExit(
            "ids reported more than once:\n"
            + "\n".join(f"{iid}: {', '.join(where)}" for iid, where in sorted(duplicates.items()))
        )
    unknown = sorted((seen.keys() | flagged.keys()) - known)
    if unknown:
        source = "manifest" if manifest else "dataset"
        raise SystemExit(f"ids not in the {source}: {', '.join(unknown)}")
    for flag in FLAGS:
        merged[flag] = [iid for iid, kind in flagged.items() if kind == flag and iid not in seen]
    missing = sorted(known - seen.keys() - flagged.keys())
    counts = {"total": len(known), **{c: len(v) for c, v in merged.items()}, "missing": len(missing)}
    return {
        "counts": counts,
        **{f"{c}_ids": sorted(v) for c, v in merged.items()},
        "missing_ids": missing,
        "rescore_ids": sorted(flagged.keys() - seen.keys()),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(prog="merge_reports.py")
    parser.add_argument("--bench", choices=sorted(benchmarks.BENCHMARKS), default="verified")
    parser.add_argument("--manifest", type=Path)
    parser.add_argument("dataset", metavar="DATASET", type=Path)
    parser.add_argument("runs", metavar="RUN_DIR", type=Path, nargs="+")
    args = parser.parse_args(argv)
    print(json.dumps(merge(args.dataset, args.runs, args.bench, args.manifest), indent=2))


if __name__ == "__main__":
    main()
