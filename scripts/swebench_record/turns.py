import json
import re
import statistics

HIT_REASONS = ("max_iterations", "iteration_limit")
TIME_REASONS = (
    "timeout",
    "wall_clock_exceeded",
    "inactivity_timeout",
    "model_request_timeout",
)
EDIT_TOOLS = ("edit_file", "write_file", "replace")
EDGES = (0, 10, 25, 50, 75, 100, 125, 150, 175, 200)
BINS = (
    *(f"{low}-{high - 1}" for low, high in zip(EDGES, EDGES[1:])),
    f"{EDGES[-1]}+",
)
TIMEOUT_ERROR = "agent timeout after "


def load_json(path):
    try:
        return json.loads(path.read_bytes())
    except (OSError, ValueError):
        return None


def numbered(directory, stem, suffix):
    pattern = re.compile(re.escape(stem) + r"(?:-(\d+))?" + re.escape(suffix))
    found = []
    for path in directory.glob(f"{stem}*{suffix}"):
        if match := pattern.fullmatch(path.name):
            found.append((int(match.group(1) or 1), path))
    return [path for _, path in sorted(found)]


def latest(directory, stem, suffix):
    found = numbered(directory, stem, suffix)
    return found[-1] if found else None


def latest_state(directory):
    path = latest(directory / "harness", "state", ".json")
    return (load_json(path) or {}) if path else {}


def agent_events(attempt):
    path = attempt / "agent_transcript.jsonl"
    try:
        lines = path.read_bytes().splitlines()
    except OSError:
        return None
    events = []
    for line in lines:
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict) and isinstance(value.get("event"), str):
            events.append(value)
    return events


def mapping(value):
    return value if isinstance(value, dict) else {}


def count(value):
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def first(*values):
    return next((value for value in values if value is not None), None)


def iterations(events, kind):
    return [
        number
        for event in events
        if event["event"] == kind
        and (number := count(event.get("iteration"))) is not None
    ]


def changed_content(event):
    data = mapping(mapping(event.get("outcome")).get("data"))
    return (
        event.get("name") in EDIT_TOOLS
        and event.get("ok") is True
        and data.get("changed") is not False
    )


def attempt_facts(attempt):
    start = mapping(load_json(attempt / "attempt.json"))
    finish = load_json(attempt / "finish.json")
    report = mapping(load_json(attempt / "agent_report.json"))
    state = latest_state(attempt)
    events = agent_events(attempt)
    ends = [e for e in events or [] if e["event"] == "run_end"]
    end = ends[-1] if ends else {}
    timed_out = state.get("terminal_reason") == "timeout" or (
        not finish and str(state.get("error") or "").startswith(TIMEOUT_ERROR)
    )
    reason = (
        "timeout"
        if timed_out
        else report.get("terminal_reason")
        or mapping(finish).get("terminal_reason")
        or end.get("terminal_reason")
        or state.get("terminal_reason")
        or "killed_before_finish"
    )
    answered = iterations(events or [], "model_response")
    used = first(
        count(report.get("iterations")),
        count(end.get("iterations")),
        max(answered, default=None),
    )
    limit = first(
        count(mapping(report.get("limits")).get("max_iterations")),
        count(mapping(start.get("limits")).get("max_iterations")),
    )
    hit = reason in HIT_REASONS
    reported = count(report.get("wall_time_ms"))
    wall = first(
        mapping(finish).get("wall_s"),
        None if reported is None else reported / 1000,
    )
    edits = [e for e in events or [] if e["event"] == "tool_call" and changed_content(e)]
    return {
        "terminal_reason": reason,
        "turns_used": used,
        "turn_limit": limit,
        "hit_turn_limit": hit,
        "turn_limit_wall_s": wall if hit else None,
        "ended_by_time": reason in TIME_REASONS,
        "last_edit_turn": None
        if events is None
        else max(iterations(edits, "tool_call"), default=0),
    }


def percentile(values, share):
    ordered = sorted(values)
    return ordered[max(-(-len(ordered) * share // 100) - 1, 0)]


def share(part, whole):
    return 100 * part / whole if whole else None


def distribution(values):
    counts = [0] * len(BINS)
    for value in values:
        counts[sum(value >= edge for edge in EDGES[1:])] += 1
    return counts


def summarize(items):
    ran = [
        i
        for i in items
        if i["turns_used"] is not None and not i["infrastructure_failure"]
    ]
    hits = [i for i in ran if i["hit_turn_limit"]]
    others = [i for i in ran if not i["hit_turn_limit"]]
    limits = {i["turn_limit"] for i in items if i["turn_limit"] is not None}
    used = [i["turns_used"] for i in ran]
    found = {
        "turn_limit": None
        if not limits
        else limits.pop()
        if len(limits) == 1
        else "mixed",
        "instances_turns_measured": len(ran),
        "instances_hit_turn_limit": len(hits),
        "turn_limit_hit_share_pct": share(len(hits), len(ran)),
        "instances_hit_turn_limit_empty_patch": sum(
            i["patch_empty"] is True for i in hits
        ),
        "instances_ended_by_time": sum(bool(i["ended_by_time"]) for i in items),
        "turns_used_min_count": min(used, default=None),
        "turns_used_median_count": statistics.median(used) if used else None,
        "turns_used_p90_count": percentile(used, 90) if used else None,
        "turns_used_max_count": max(used, default=None),
    }
    for name, share_name, group in (
        ("hit_turn_limit", "hit_resolved_share_pct", hits),
        ("other", "other_resolved_share_pct", others),
    ):
        judged = [i["resolved"] for i in group if i["resolved"] is not None]
        found[f"instances_{name}_judged"] = len(judged)
        found[f"instances_{name}_resolved"] = sum(judged)
        found[share_name] = share(sum(judged), len(judged))
    return found
