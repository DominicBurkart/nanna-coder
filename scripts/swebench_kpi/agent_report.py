import json
import re

WORD = re.compile(r"[A-Za-z0-9_.-]{1,64}")


def count(value):
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def read(data):
    try:
        report = json.loads(data)
    except (ValueError, TypeError):
        return {}
    if not isinstance(report, dict):
        return {}
    usage = report.get("token_usage")
    usage = usage if isinstance(usage, dict) else {}
    calls = report.get("tool_calls")
    wall = count(report.get("wall_time_ms"))
    reason = report.get("terminal_reason")
    limits = report.get("limits")
    limits = limits if isinstance(limits, dict) else {}
    found = {
        "limit_model_retries": count(limits.get("model_retries")),
        "limit_model_connection_retries": count(
            limits.get("model_connection_retries")
        ),
        "report_schema_version": count(report.get("schema_version")),
        "task_completed": report.get("task_completed"),
        "turns": count(report.get("iterations")),
        "prompt_tokens": count(usage.get("prompt_tokens")),
        "completion_tokens": count(usage.get("completion_tokens")),
        "total_tokens": count(usage.get("total_tokens")),
        "agent_wall_s": None if wall is None else wall / 1000,
        "terminal_reason": reason
        if isinstance(reason, str) and WORD.fullmatch(reason)
        else None,
        "infrastructure_failure": report.get("infrastructure_failure"),
        "tool_calls": len(calls) if isinstance(calls, list) and calls else None,
    }
    for flag in ("task_completed", "infrastructure_failure"):
        if not isinstance(found[flag], bool):
            found[flag] = None
    return {key: value for key, value in found.items() if value is not None}


def event(line):
    try:
        value = json.loads(line)
    except (ValueError, TypeError, RecursionError):
        return None
    return value if isinstance(value, dict) else None


def read_transcript(data):
    events = [found for line in data.split(b"\n") if (found := event(line))]
    kinds = [e.get("type") or e.get("event") or e.get("kind") for e in events]
    if not any(isinstance(kind, str) for kind in kinds):
        return {}
    retries = [e for e, k in zip(events, kinds) if k == "model_retry"]
    cut = [e.get("reason") for e, k in zip(events, kinds) if k == "truncated_reply"]
    found = {
        "agent_run_end": "run_end" in kinds,
        "model_retries_count": len(retries),
        "model_retry_pause_s": sum(count(e.get("pause_secs")) or 0 for e in retries),
        "truncated_replies_count": len(cut),
        "truncated_length_count": cut.count("length"),
        "truncated_empty_count": cut.count("empty"),
        "nudges_count": kinds.count("nudge"),
    }
    responses = [
        e["model_response"] if isinstance(e.get("model_response"), dict) else e
        for e, kind in zip(events, kinds)
        if kind == "model_response"
    ]
    if responses:
        found["turns"] = len(responses)
    durations = [d for r in responses if (d := count(r.get("duration_ms"))) is not None]
    if durations:
        found["model_time_s"] = sum(durations) / 1000
    for key in ("prompt_tokens", "completion_tokens", "total_tokens"):
        tokens = [
            n
            for r in responses
            if isinstance(r.get("usage"), dict)
            and (n := count(r["usage"].get(key))) is not None
        ]
        if tokens:
            found[key] = sum(tokens)
    return found
