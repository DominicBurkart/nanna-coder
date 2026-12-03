import dataclasses
import json
import re
import sys
from pathlib import Path

import agent_report
import store

sys.path.append(str(Path(__file__).resolve().parent.parent / "swebench_record"))

import turns

ATTEMPT = re.compile(r"attempt-(\d+)")
UNIDENTIFIED = "unidentified-"
ANSWERS = ("response", "client_disconnect", "upstream_error")


@dataclasses.dataclass
class Attempt:
    instance: str
    number: int
    started_at: float
    finished_at: float | None
    duration_s: float | None
    duration_source: str | None
    manifest: str
    patch: bytes | None
    report: dict
    recorder_reason: str | None
    in_flight: list
    agent_log: dict
    recorder_infrastructure_failure: bool | None
    upstream_retries: tuple | None
    turn_facts: dict


def load_json(path):
    try:
        value = json.loads(path.read_bytes())
    except (OSError, ValueError):
        return None
    return value if isinstance(value, dict) else None


def read_bytes(path):
    try:
        return path.read_bytes()
    except OSError:
        return None


def load_attempt(path, instance, number):
    start = load_json(path / "attempt.json")
    if not start:
        return None
    started = start["started_at"]
    finish = load_json(path / "finish.json")
    try:
        events = store.read(path / "transcript.jsonl")
    except OSError:
        events = []
    if finish:
        duration, source = finish["wall_s"], "finish"
        finished = finish.get("finished_at", started + duration)
    elif events:
        finished = max(e.get("t", started) for e in events)
        duration, source = round(finished - started, 3), "transcript_lower_bound"
    else:
        finished = duration = source = None
    answered = {}
    for event in events:
        if event.get("event") in ANSWERS:
            answered[event.get("seq")] = event["t"]
    in_flight = [
        (e["t"], answered.get(e.get("seq"), finished or e["t"]))
        for e in events
        if e.get("event") == "request"
    ]
    pauses = [
        e.get("pause_s") or 0 for e in events if e.get("event") == "upstream_retry"
    ]
    report = read_bytes(path / "agent_report.json")
    own = read_bytes(path / "agent_transcript.jsonl")
    return Attempt(
        instance,
        number,
        started,
        finished,
        duration,
        source,
        start.get("run_manifest") or "run.json",
        read_bytes(path / "patch.diff"),
        agent_report.read(report) if report else {},
        (finish or {}).get("terminal_reason"),
        in_flight,
        agent_report.read_transcript(own) if own else {},
        (finish or {}).get("infrastructure_failure"),
        (len(pauses), sum(pauses)) if events else None,
        turns.attempt_facts(path),
    )


def load(archive):
    archive = Path(archive)
    attempts = []
    for path in archive.glob("*/attempt-*"):
        instance = path.parent.name
        match = ATTEMPT.fullmatch(path.name)
        if not match or instance.startswith(UNIDENTIFIED):
            continue
        if found := load_attempt(path, instance, int(match.group(1))):
            attempts.append(found)
    manifests = {
        path.name: value
        for path in archive.glob("run*.json")
        if (value := load_json(path))
    }
    return sorted(attempts, key=lambda a: (a.instance, a.number)), manifests
