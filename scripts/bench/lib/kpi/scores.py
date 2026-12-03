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
INFRA = "scorer_infra_failure"
AMBIGUOUS = "scorer_ambiguous_failure"
FLAGS = (("infra_failure_ids", INFRA), ("ambiguous_failure_ids", AMBIGUOUS))
FLAGGED = (INFRA, AMBIGUOUS)
FAILED_RUN = "failed-"
NUMBERED = re.compile(r"(.+)-(\d+)")
REPORT_SCHEMA = 2
CONTROL_MODEL = "gold"
STAMP = re.compile(r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3})", re.M)
IMAGE = re.compile(r"sweb\.eval\.[A-Za-z0-9_]+?\.([^:/]+)")


@dataclasses.dataclass
class Scoring:
    run: str
    category: str | None
    flag: str | None
    patch: bytes | None
    seconds: float | None
    started: object
    superseded: bool = True

    @property
    def outcome(self):
        return self.flag or self.category


@dataclasses.dataclass
class Scores:
    outcomes: dict
    model: str
    score_s: dict
    patches: dict
    history: dict
    accepted_ambiguous: set
    total_s: float


def log_times(path):
    try:
        stamps = STAMP.findall(path.read_text(errors="replace"))
    except OSError:
        return None, None
    if not stamps:
        return None, None
    first, last = (
        datetime.strptime(s, "%Y-%m-%d %H:%M:%S,%f") for s in (stamps[0], stamps[-1])
    )
    return first, (last - first).total_seconds()


def find_reports(directory):
    directory = Path(directory)
    for path in sorted(directory.rglob("*.json")):
        parts = path.relative_to(directory).parts
        run = path.resolve().parent.name
        if "logs" in parts or run.startswith(FAILED_RUN):
            continue
        value = runs.load_json(path)
        if value and "resolved_ids" in value and "submitted_ids" in value:
            yield path, value


def scorings_of(path, run_id, name, value):
    categories, flags = {}, {}
    for key, outcome in CATEGORIES.items():
        for instance in value.get(key) or []:
            if categories.setdefault(instance, outcome) != outcome:
                raise ValueError(f"{instance} is in two categories of one report")
    for key, outcome in reversed(FLAGS):
        flags.update(dict.fromkeys(value.get(key) or [], outcome))
    for instance in categories.keys() | flags.keys():
        logs = path.parent / "logs" / "run_evaluation" / run_id / name / instance
        started, seconds = log_times(logs / "run_instance.log")
        yield instance, Scoring(
            run_id,
            categories.get(instance),
            flags.get(instance),
            runs.read_bytes(logs / "patch.diff"),
            seconds,
            started,
        )


def in_order(instance, found):
    numbered = [NUMBERED.fullmatch(s.run) for s in found]
    if all(numbered) and len({m[1] for m in numbered}) == 1:
        keys = [int(m[2]) for m in numbered]
    else:
        keys = [s.started for s in found]
    if len(found) > 1 and (None in keys or len(set(keys)) != len(keys)):
        raise ValueError(
            f"cannot order the scorings of {instance}: "
            f"{sorted(s.run for s in found)}"
        )
    if len(found) < 2:
        return found
    return [s for _, s in sorted(zip(keys, found), key=lambda pair: pair[0])]


def same_patch(one, other):
    if one is None or other is None:
        return one is other
    return one.rstrip(b"\n") == other.rstrip(b"\n")


def read_reports(directories, model=None, accept_ambiguous=False):
    reports = {}
    for directory in directories:
        for path, value in find_reports(directory):
            run_id = path.resolve().parent.name
            name = path.name.removesuffix(".json")
            name = name.removesuffix(f".{run_id}")
            if name == CONTROL_MODEL or (model and name != model.replace("/", "__")):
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
    every = {}
    for path, (run_id, name, value) in sorted(reports.items()):
        for instance, scoring in scorings_of(path, run_id, name, value):
            every.setdefault(instance, []).append(scoring)
    found = Scores({}, models[0], {}, {}, {}, set(), 0.0)
    for instance, unordered in sorted(every.items()):
        history = in_order(instance, unordered)
        current = [s for s in history if same_patch(s.patch, history[-1].patch)]
        verdicts = [
            s
            for s in current
            if s.category
            and (s.flag is None or (accept_ambiguous and s.flag == AMBIGUOUS))
        ]
        winner = verdicts[-1] if verdicts else current[-1]
        winner.superseded = False
        found.history[instance] = history
        found.outcomes[instance] = winner.category if verdicts else winner.outcome
        if verdicts and winner.flag:
            found.accepted_ambiguous.add(instance)
        if winner.seconds is not None:
            found.score_s[instance] = winner.seconds
        if winner.patch is not None:
            found.patches[instance] = winner.patch
        found.total_s += sum(s.seconds or 0 for s in history)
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
                "infra_failures": value.get("infra_failures"),
                "agent_attempts": value.get("agent_attempts"),
                "status": value.get("status"),
                "terminal_reason": value.get("terminal_reason"),
                "patch_empty": not (patch or b"").strip(),
            }
    return found
