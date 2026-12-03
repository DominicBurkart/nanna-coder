import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.dont_write_bytecode = True

import benchmarks

SCORER = Path(__file__).resolve().parent
MODULE = ["-m", "swebench.harness.run_evaluation"]


def environment(name):
    return Path(os.environ[name])


def report_directory(base, run_id, model, instance):
    return base / "logs" / "run_evaluation" / run_id / model.replace("/", "__") / instance


def same_patch(directory, patch):
    recorded = directory / "patch.diff"
    return (
        (directory / "report.json").is_file()
        and recorded.is_file()
        and recorded.read_text(errors="replace").rstrip("\n") == patch.rstrip("\n")
    )


def runs_of(runs, run_id):
    found = [p for p in runs.glob(f"{run_id}-*") if p.name[len(run_id) + 1 :].isdigit()]
    return sorted(found, key=lambda p: int(p.name.rsplit("-", 1)[1]))


def scored_before(runs, run_id, prediction):
    for run in reversed(runs_of(runs, run_id)):
        directory = report_directory(
            run, run.name, prediction["model_name_or_path"], prediction["instance_id"]
        )
        if same_patch(directory, prediction["model_patch"]) and not refused(run, prediction["instance_id"]):
            return directory
    return None


def next_run(runs, run_id):
    number = 1
    while any((runs / f"{prefix}{run_id}-{number:03d}").exists() for prefix in ("", "failed-")):
        number += 1
    return f"{run_id}-{number:03d}"


def flagged_in(run):
    summaries = list(run.glob(f"*.{run.name}.json"))
    flagged = {}
    for summary in summaries:
        report = json.loads(summary.read_text())
        for kind, key in (("ambiguous", "ambiguous_failure_ids"), ("infrastructure", "infra_failure_ids")):
            flagged.update(dict.fromkeys(report.get(key, []), kind))
    return flagged


def refused(run, instance):
    kind = flagged_in(run).get(instance)
    if kind == "ambiguous" and os.environ.get("ACCEPT_AMBIGUOUS") == "1":
        return None
    return kind


def score(runs, run_id, batch, images):
    name = next_run(runs, run_id)
    work = runs / "finalize-inputs"
    work.mkdir(parents=True, exist_ok=True)
    predictions = work / f"{name}.predictions.jsonl"
    predictions.write_text("".join(json.dumps(p) + "\n" for p in batch))
    listing = work / f"{name}.images.txt"
    listing.write_text("".join(images[p["instance_id"]] + "\n" for p in batch))
    code = subprocess.run(
        [str(SCORER / "run_batch.sh"), name, str(predictions), str(listing)]
    ).returncode
    if code != 0:
        if (runs / name).exists():
            (runs / name).rename(runs / f"failed-{name}")
        raise SystemExit(f"scoring batch {name} failed with exit code {code}")
    return name


def batches(pending, size, isolated):
    shared = [p for p in pending if not p["instance_id"].startswith(isolated)]
    for start in range(0, len(shared), size):
        yield shared[start : start + size]
    for prediction in pending:
        if prediction["instance_id"].startswith(isolated):
            yield [prediction]


def main(argv):
    if argv[:2] != MODULE:
        raise SystemExit(f"this stand-in for python only handles {' '.join(MODULE)}")
    parser = argparse.ArgumentParser(prog="finalize_verify.py")
    parser.add_argument("--predictions_path", type=Path, required=True)
    parser.add_argument("--dataset_name", required=True)
    parser.add_argument("--max_workers", type=int, required=True)
    parser.add_argument("--run_id", required=True)
    args = parser.parse_args(argv[2:])
    bench = os.environ["BENCH"]
    expected = benchmarks.benchmark(bench)["repo"]
    if args.dataset_name != expected:
        raise SystemExit(f"BENCH={bench} scores {expected}, not {args.dataset_name}")
    dataset, runs = environment("DATASET"), environment("RUNS")
    benchmarks.verify(bench, dataset)
    images = {
        row["instance_id"]: row["image"]
        for row in map(json.loads, dataset.read_text().splitlines())
    }
    predictions = sorted(
        json.loads(args.predictions_path.read_text()), key=lambda p: p["instance_id"]
    )
    if unknown := [p["instance_id"] for p in predictions if p["instance_id"] not in images]:
        raise SystemExit(f"ids not in {dataset}: {', '.join(unknown)}")
    runs.mkdir(parents=True, exist_ok=True)
    found = {p["instance_id"]: scored_before(runs, args.run_id, p) for p in predictions}
    pending = [p for p in predictions if not found[p["instance_id"]]]
    size = int(os.environ.get("SCORE_BATCH_SIZE", "10"))
    os.environ["MAX_WORKERS"] = str(args.max_workers)
    os.environ.setdefault("KEEP_IMAGES", "1")
    for batch in batches(pending, size, tuple(os.environ["ISOLATED_PREFIXES"].split())):
        name = score(runs, args.run_id, batch, images)
        for prediction in batch:
            directory = report_directory(
                runs / name, name, prediction["model_name_or_path"], prediction["instance_id"]
            )
            instance = prediction["instance_id"]
            if kind := refused(runs / name, instance):
                print(f"{instance}: {name} flagged a likely {kind} failure", file=sys.stderr)
            elif same_patch(directory, prediction["model_patch"]):
                found[instance] = directory
    for prediction in predictions:
        instance = prediction["instance_id"]
        target = report_directory(Path.cwd(), args.run_id, prediction["model_name_or_path"], instance)
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.exists():
            shutil.rmtree(target)
        if source := found[instance]:
            shutil.copytree(source, target)
        else:
            print(f"no report for {instance}; it stays unverified", file=sys.stderr)


if __name__ == "__main__":
    main(sys.argv[1:])
