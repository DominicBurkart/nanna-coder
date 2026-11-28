import json
import sys
from pathlib import Path

TOTAL = 500
CATEGORIES = ("resolved", "unresolved", "empty_patch", "error")


def merge(dataset, runs):
    ids = [json.loads(line)["instance_id"] for line in dataset.read_text().splitlines()]
    known = set(ids)
    if len(ids) != TOTAL or len(known) != TOTAL:
        raise SystemExit(f"dataset must hold {TOTAL} unique ids, got {len(ids)} rows and {len(known)} ids")
    merged = {category: [] for category in CATEGORIES}
    seen = {}
    models = {}
    for run in runs:
        reports = sorted(run.glob(f"*.{run.name}.json"))
        if len(reports) != 1:
            raise SystemExit(f"expected one report in {run}, found {len(reports)}")
        report = json.loads(reports[0].read_text())
        if report.get("schema_version") != 2:
            raise SystemExit(f"unsupported report schema {report.get('schema_version')} in {reports[0]}")
        models.setdefault(reports[0].name.removesuffix(f".{run.name}.json"), []).append(str(run))
        for category in CATEGORIES:
            for iid in report[f"{category}_ids"]:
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
    unknown = sorted(seen.keys() - known)
    if unknown:
        raise SystemExit(f"ids not in the dataset: {', '.join(unknown)}")
    missing = sorted(known - seen.keys())
    counts = {"total": TOTAL, **{c: len(v) for c, v in merged.items()}, "missing": len(missing)}
    return {
        "counts": counts,
        **{f"{c}_ids": sorted(v) for c, v in merged.items()},
        "missing_ids": missing,
    }


if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(f"usage: {sys.argv[0]} DATASET RUN_DIR...")
    print(json.dumps(merge(Path(sys.argv[1]), [Path(p) for p in sys.argv[2:]]), indent=2))
