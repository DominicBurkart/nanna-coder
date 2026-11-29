import dataclasses
import json
import re
from datetime import datetime
from pathlib import Path

import runs

CATEGORIES = {
    "resolved_ids": "resolved",
    "unresolved_ids": "unresolved",
    "empty_patch_ids": "empty_patch",
    "error_ids": "scorer_error",
}
REPORT_SCHEMA = 2
CONTROL_MODEL = "gold"
STAMP = re.compile(r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3})", re.M)
IMAGE = re.compile(r"sweb\.eval\.[A-Za-z0-9_]+?\.([^:/]+)")


@dataclasses.dataclass
class Scores:
    outcomes: dict
    model: str
    score_s: dict
    patches: dict


def log_seconds(path):
    try:
        stamps = STAMP.findall(path.read_text(errors="replace"))
    except OSError:
        return None
    if not stamps:
        return None
    first, last = (
        datetime.strptime(s, "%Y-%m-%d %H:%M:%S,%f") for s in (stamps[0], stamps[-1])
    )
    return (last - first).total_seconds()


def find_reports(directory):
    directory = Path(directory)
    for path in sorted(directory.rglob("*.json")):
        if "logs" in path.relative_to(directory).parts:
            continue
        value = runs.load_json(path)
        if value and "resolved_ids" in value and "submitted_ids" in value:
            yield path, value


def read_reports(directories, model=None):
    reports = {}
    for directory in directories:
        for path, value in find_reports(directory):
            run_id = path.parent.name
            name = path.name.removesuffix(".json")
            name = name.removesuffix(f".{run_id}")
            if name == CONTROL_MODEL or (model and name != model):
                continue
            if value.get("schema_version") != REPORT_SCHEMA:
                raise ValueError(
                    f"unsupported report schema {value.get('schema_version')}"
                    f" in {path.name}"
                )
            reports[path.resolve()] = (run_id, name, value)
    if not reports:
        raise ValueError("no scorer report found")
    models = sorted({name for _, name, _ in reports.values()})
    if len(models) > 1:
        raise ValueError(f"reports come from several models: {models}")
    found = Scores({}, models[0], {}, {})
    for path, (run_id, name, value) in reports.items():
        for key, outcome in CATEGORIES.items():
            for instance in value.get(key) or []:
                if instance in found.outcomes:
                    raise ValueError(f"{instance} is reported more than once")
                found.outcomes[instance] = outcome
                logs = path.parent / "logs" / "run_evaluation" / run_id / name
                seconds = log_seconds(logs / instance / "run_instance.log")
                if seconds is not None:
                    found.score_s[instance] = seconds
                patch = runs.read_bytes(logs / instance / "patch.diff")
                if patch is not None:
                    found.patches[instance] = patch
    return found


def read_audits(paths):
    resolved, flagged = 0, {}
    for path in paths:
        value = json.loads(Path(path).read_bytes())
        resolved += value["official_resolved"]
        flagged.update(value["flagged"])
    return resolved, flagged


def instance_of_image(image):
    match = IMAGE.search(image)
    return match.group(1).replace("_1776_", "__") if match else None


def read_pulls(paths):
    seconds, peak = {}, None
    for path in paths:
        for line in Path(path).read_text().splitlines()[1:]:
            fields = line.split("\t")
            if len(fields) < 3 or not (instance := instance_of_image(fields[0])):
                continue
            seconds[instance] = seconds.get(instance, 0) + float(fields[1])
            if fields[2].isdigit():
                peak = max(peak or 0, int(fields[2]))
    return seconds, peak


def read_states(directories):
    found = {}
    for directory in map(Path, directories):
        if not (directory / "state").is_dir():
            raise ValueError("a state directory has no state subdirectory")
        for path in (directory / "state").glob("*.json"):
            value = runs.load_json(path)
            if not value or "instance_id" not in value:
                continue
            instance, modified = value["instance_id"], path.stat().st_mtime
            if instance in found and found[instance]["modified"] > modified:
                continue
            patch = runs.read_bytes(directory / "predictions" / f"{instance}.diff")
            found[instance] = {
                "modified": modified,
                "status": value.get("status"),
                "terminal_reason": value.get("terminal_reason"),
                "patch_empty": not (patch or b"").strip(),
            }
    return found
