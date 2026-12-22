import argparse
import collections
import json
import re
import statistics
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import archive
import transcript
import turns
from turns import agent_events, latest, latest_state, load_json

TOOL_ERRORS = (
    ("Invalid arguments:", "invalid_arguments"),
    ("Execution failed:", "execution_failed"),
    ("Tool not found:", "tool_not_found"),
    ("Serialization error:", "serialization"),
    ("Path security violation:", "path_security_violation"),
    ("Scope denial:", "scope_denial"),
    ("Protected path:", "protected_path"),
    ("IO error:", "io_error"),
    ("Production effects are held", "production_held"),
    ("Budget refused", "budget_refused"),
)
WRITE_TOOLS = {"write_file", "edit_file", "replace"}
TYPED_ERROR = re.compile(r"error ([a-z]+(?:_[a-z]+)*): ")
LOOP_THRESHOLD = 3
CONTEXT_FRACTION = 0.95
BYTES_PER_TOKEN = 4
EXCERPT_TURNS = 3
EXCERPT_CHARS = 300
LISTED = 50


def error_code(content):
    if typed := TYPED_ERROR.match(content):
        return typed.group(1)
    if not content.startswith("Error: "):
        return None
    text = content.removeprefix("Error: ")
    return next((code for p, code in TOOL_ERRORS if text.startswith(p)), "other")


def command_failed(content):
    try:
        value = json.loads(content)
    except ValueError:
        return False
    return isinstance(value, dict) and value.get("success") is False


def assistant_messages(body):
    try:
        values = [json.loads(body)]
    except ValueError:
        values = []
        for line in body.splitlines():
            try:
                values.append(json.loads(line))
            except ValueError:
                pass
    return [
        v["message"]
        for v in values
        if isinstance(v, dict) and isinstance(v.get("message"), dict)
    ]


def argument(argv, name):
    for flag, value in zip(argv, argv[1:]):
        if flag == name:
            return value
    return None


def transcript_problems(path, events, corrupt, broken, finished):
    problems = []
    if not path.is_file():
        problems.append("no transcript")
    if transcript.incomplete_marker(path).exists():
        problems.append("a write failed")
    if corrupt:
        problems.append(f"corrupt lines: {len(corrupt)}")
    if broken:
        problems.append(f"unrecoverable requests: {len(broken)}")
    bodies = transcript.response_bodies(events)
    if any(
        transcript.sha256(bodies.get(e["seq"], b"")) != e["body_sha256"]
        for e in events
        if e["event"] == "response" and e.get("chunked")
    ):
        problems.append("response chunks missing")
    if finished:
        ends = ("response", "client_disconnect", "upstream_error")
        answered = {e.get("seq") for e in events if e["event"] in ends}
        if any(e["event"] == "request" and e["seq"] not in answered for e in events):
            problems.append("requests without an outcome")
    return problems


def transcript_features(path, context_length, prompt, finished):
    events, corrupt = transcript.read_log(path) if path.is_file() else ([], [])
    broken = []
    sizes = {r.seq: len(r.body) for r in transcript.reconstruct(events, broken)}
    problems = transcript_problems(path, events, corrupt, broken, finished)
    requests = {
        e["seq"]: e
        for e in events
        if e["event"] == "request" and e.get("path", "").endswith("/api/chat")
    }
    bodies = transcript.response_bodies(events)
    sent = None
    if prompt and requests:
        sent = any(
            prompt in str(m.get("content") or "")
            for r in requests.values()
            for m in r.get("messages", [])
        )
    calls, identical, errors = (collections.Counter() for _ in range(3))
    written, command_failures = set(), 0
    for seq, request in sorted(requests.items()):
        for item in request.get("messages", []):
            if item.get("role") != "tool":
                continue
            content = item.get("content") or ""
            if code := error_code(content):
                errors[code] += 1
            command_failures += command_failed(content)
        for reply in assistant_messages(bodies.get(seq, b"")):
            for tool_call in reply.get("tool_calls") or []:
                function = tool_call.get("function") or {}
                name = str(function.get("name"))
                arguments = function.get("arguments")
                calls[name] += 1
                identical[name, json.dumps(arguments, sort_keys=True)] += 1
                if name in WRITE_TOOLS and isinstance(arguments, dict):
                    if isinstance(arguments.get("path"), str):
                        written.add(arguments["path"])
    responses = {
        e["seq"]: e for e in events if e["event"] == "response" and e["seq"] in requests
    }
    tokens = {
        seq: e["metrics"].get("prompt_eval_count") for seq, e in responses.items()
    }
    drops = 0
    for seq, request in requests.items():
        base = request.get("base")
        if request.get("prefix_changed") or base is None:
            continue
        before, now = tokens.get(base), tokens.get(seq)
        if before is not None and now is not None and now < before:
            drops += 1
    overflow = drops > 0
    if context_length:
        counts = [t for t in tokens.values() if t is not None]
        overflow |= bool(counts) and max(counts) >= CONTEXT_FRACTION * context_length
        overflow |= any(
            sizes.get(s, 0) / BYTES_PER_TOKEN > context_length for s in requests
        )
    http_errors = [e for e in responses.values() if e["status"] >= 400]
    overflow |= any(
        b"context" in bodies.get(e["seq"], b"").lower() for e in http_errors
    )
    seconds = [e["elapsed_s"] for e in responses.values()]
    kinds = collections.Counter(e["event"] for e in events)
    return {
        "transcript_incomplete": bool(problems),
        "transcript_problems": problems,
        "prompt_sent": sent,
        "turns": len(requests),
        "responses": len(responses),
        "tool_calls": dict(sorted(calls.items())),
        "tool_errors": dict(sorted(errors.items())),
        "command_failures": command_failures,
        "repeated_calls": sum(n - 1 for n in identical.values()),
        "max_identical_calls": max(identical.values(), default=0),
        "files_written": sorted(written),
        "prompt_token_drops": drops,
        "max_prompt_tokens": max((t for t in tokens.values() if t), default=None),
        "context_overflow": "suspected" if overflow else "no",
        "rewritten_prefixes": sum(
            bool(r.get("prefix_changed")) for r in requests.values()
        ),
        "turn_seconds_median": statistics.median(seconds) if seconds else None,
        "turn_seconds_max": max(seconds, default=None),
        "client_disconnects": kinds["client_disconnect"],
        "upstream_errors": kinds["upstream_error"],
        "http_errors": len(http_errors),
    }


def scorer_reports(attempt, instance):
    found = []
    for slot in sorted((attempt / "scorer").glob("*")):
        path = latest(slot, "report", ".json")
        value = (load_json(path) or {}).get(instance) if path else None
        if value is not None:
            found.append(value)
    return found


def test_pattern(report):
    if report is None:
        return "not_scored", None, None
    if report.get("patch_successfully_applied") is False:
        return "patch_not_applied", None, None
    status = report.get("tests_status") or {}
    counts = []
    for name in ("FAIL_TO_PASS", "PASS_TO_PASS"):
        group = status.get(name) or {}
        counts.append(
            {
                "passed": len(group.get("success") or []),
                "failed": len(group.get("failure") or []),
            }
        )
    f2p, p2p = counts
    if f2p["failed"]:
        pattern = "fail_to_pass_partial" if f2p["passed"] else "fail_to_pass_none"
    elif p2p["failed"]:
        pattern = "pass_to_pass_broken"
    else:
        pattern = "all_passed" if f2p["passed"] else "no_test_results"
    return pattern, f2p, p2p


def patch_files(text):
    return sorted(set(re.findall(r"^diff --git a/.+? b/(.+)$", text, re.M)))


def agent_features(attempt):
    events = agent_events(attempt)
    if events is None:
        keys = ("agent_events", "model_retries", "truncated_replies", "run_ended")
        return dict.fromkeys(keys)
    kinds = collections.Counter(e["event"] for e in events)
    truncated = collections.Counter(
        str(e.get("reason")) for e in events if e["event"] == "truncated_reply"
    )
    return {
        "agent_events": dict(sorted(kinds.items())),
        "model_retries": kinds["model_retry"],
        "truncated_replies": dict(sorted(truncated.items())),
        "run_ended": kinds["run_end"] > 0,
    }


def summary_of(attempt):
    finish = load_json(attempt / "finish.json") or {}
    state = latest_state(attempt)
    return {
        "attempt": attempt.name,
        "terminal_reason": finish.get("terminal_reason")
        or state.get("terminal_reason")
        or "killed_before_finish",
        "infrastructure_failure": finish.get("infrastructure_failure"),
        "wall_s": finish.get("wall_s"),
        "unsubmitted_patch": latest(attempt, "unsubmitted", ".diff") is not None,
        **agent_features(attempt),
    }


def instance_features(run, directory, gold):
    instance = directory.name
    attempts = sorted(
        (p for p in directory.glob("attempt-*") if (p / "attempt.json").is_file()),
        key=lambda p: int(p.name.rsplit("-", 1)[1]),
    )
    attempt = attempts[-1]
    state = latest_state(attempt)
    finish = load_json(attempt / "finish.json") or {}
    harness_reason = state.get("terminal_reason")
    timed_out = str(state.get("error") or "").startswith("agent timeout after ")
    if harness_reason == "timeout" or (timed_out and not finish):
        harness_reason = "timeout"
        reason = "timeout"
    else:
        reason = (
            finish.get("terminal_reason") or harness_reason or "killed_before_finish"
        )
    path = latest(attempt, "patch", ".diff")
    text = path.read_text(errors="replace") if path else None
    reports = scorer_reports(attempt, instance)
    report = reports[-1] if reports else None
    verdict = state.get("verdict") or {}
    start = load_json(attempt / "attempt.json") or {}
    if report is not None:
        resolved = bool(report.get("resolved"))
    elif verdict and not verdict.get("error"):
        resolved = bool(verdict.get("resolved"))
    else:
        resolved = False if text is not None and not text.strip() else None
    pattern, f2p, p2p = test_pattern(report)
    files = patch_files(text or "")
    log = attempt / "transcript.jsonl"
    features = {
        "instance_id": instance,
        "identified": not instance.startswith(archive.UNIDENTIFIED),
        "attempts": len(attempts),
        "history": [summary_of(path) for path in attempts],
        "attempts_ended_by_time": [
            p.name for p in attempts if turns.attempt_facts(p)["ended_by_time"]
        ],
        **{
            key: value
            for key, value in turns.attempt_facts(attempt).items()
            if key != "terminal_reason"
        },
        **agent_features(attempt),
        "attempt": attempt.name,
        "transcript": log.relative_to(run).as_posix() if log.is_file() else None,
        "terminal_reason": reason,
        "harness_terminal_reason": harness_reason,
        "unlinked_artifacts": (directory / "unlinked").is_dir(),
        "resolved": resolved,
        "scorer_conflict": len({bool(r.get("resolved")) for r in reports}) > 1,
        "patch": "none" if text is None else "nonempty" if text.strip() else "empty",
        "patch_applies": report.get("patch_successfully_applied") if report else None,
        "files_in_patch": files,
        "gold_files_touched": len(
            set(files) & set(patch_files(gold.get("patch", "")))
        ),
        "tests": pattern,
        "fail_to_pass": f2p,
        "pass_to_pass": p2p,
        "wall_s": finish.get("wall_s"),
        "transcript_error": None,
        "transcript_incomplete": True,
    }
    try:
        prompt = argument(start.get("argv") or [], "--prompt")
        features.update(
            transcript_features(
                log, finish.get("context_length"), prompt, bool(finish)
            )
        )
    except (ValueError, KeyError, TypeError) as error:
        features["transcript_error"] = f"{type(error).__name__}: {error}"[:200]
    return features


def collect(run, rows):
    run = Path(run)
    gold = {row["instance_id"]: row for row in rows}
    return [
        instance_features(run, d, gold.get(d.name, {}))
        for d in sorted(run.iterdir())
        if d.is_dir() and any(d.glob("attempt-*/attempt.json"))
    ]


def without_attempt(run):
    found = {}
    for directory in sorted(Path(run).iterdir()):
        state = latest_state(directory / "unlinked")
        if state and not any(directory.glob("attempt-*/attempt.json")):
            reason = state.get("terminal_reason") or state.get("status")
            found[directory.name] = f"{reason}: {state.get('error')}"[:EXCERPT_CHARS]
    return found


def signature(features):
    errors = features.get("tool_errors") or {}
    dominant = min(errors, key=lambda c: (-errors[c], c)) if errors else "none"
    return {
        "outcome": "unresolved" if features["resolved"] is False else "not_scored",
        "terminal_reason": features["terminal_reason"],
        "patch": features["patch"],
        "tests": features["tests"],
        "dominant_tool_error": dominant,
        "repeating": features.get("max_identical_calls", 0) >= LOOP_THRESHOLD,
        "context_overflow": features.get("context_overflow", "unknown"),
        "model_disconnects": features.get("client_disconnects", 0) > 0,
        "prompt_sent": features.get("prompt_sent"),
    }


def cluster(found):
    groups = collections.defaultdict(list)
    for features in found:
        if features["identified"] and features["resolved"] is not True:
            key = json.dumps(signature(features), sort_keys=True)
            groups[key].append(features)
    clusters = []
    for key, members in sorted(groups.items(), key=lambda g: (-len(g[1]), g[0])):
        ordered = sorted(
            members, key=lambda f: (f.get("turns", 0), f["instance_id"])
        )
        representative = ordered[(len(ordered) - 1) // 2]
        clusters.append(
            {
                "size": len(members),
                "signature": json.loads(key),
                "instances": sorted(f["instance_id"] for f in members),
                "representative": representative["instance_id"],
                "transcript": representative["transcript"],
            }
        )
    return clusters


def excerpt(path):
    try:
        events = transcript.read_events(path)
    except ValueError:
        return ["transcript unreadable"]
    bodies = transcript.response_bodies(events)
    results = {
        e["seq"]: [m for m in e.get("messages", []) if m.get("role") == "tool"]
        for e in events
        if e["event"] == "request"
    }

    def short(value):
        return json.dumps(value, sort_keys=True)[:EXCERPT_CHARS]

    lines = []
    for seq in sorted(results)[-EXCERPT_TURNS:]:
        lines.append(f"request {seq}")
        lines += [f"  result {short(m.get('content'))}" for m in results[seq]]
        for reply in assistant_messages(bodies.get(seq, b"")):
            lines.append(f"  assistant {short(reply.get('content'))}")
            for tool_call in reply.get("tool_calls") or []:
                lines.append(f"  call {short(tool_call.get('function'))}")
    lines += [
        f"{e['event']} {short(e.get('error') or e.get('phase'))}"
        for e in events
        if e["event"] in ("client_disconnect", "upstream_error")
    ][-EXCERPT_TURNS:]
    return lines


def fenced(lines):
    runs = re.findall(r"~+", "\n".join(lines))
    fence = "~" * max([3] + [len(r) + 1 for r in runs])
    return [fence + "text", *lines, fence]


def yes(value):
    return "n/a" if value is None else "yes" if value else "no"


def known(value):
    return "n/a" if value is None else value


def turn_limit_section(found):
    summary = turns.summarize(
        [
            {
                **f,
                "patch_empty": None if f["patch"] == "none" else f["patch"] == "empty",
                "ended_by_time": bool(f["attempts_ended_by_time"]),
                "infrastructure_failure": f["history"][-1]["infrastructure_failure"]
                is True,
            }
            for f in found
        ]
    )
    timed = [f["instance_id"] for f in found if f["attempts_ended_by_time"]]
    named = f" ({', '.join(timed)})" if timed else ""
    used = [
        f["turns_used"]
        for f in found
        if f["turns_used"] is not None
        and f["history"][-1]["infrastructure_failure"] is not True
    ]
    spread = ", ".join(
        f"{name}: {number}"
        for name, number in zip(turns.BINS, turns.distribution(used))
        if number
    )
    lines = [
        "",
        "## Turn limit",
        "",
        f"- turn limit: {known(summary['turn_limit'])}",
        f"- hit the turn limit: {summary['instances_hit_turn_limit']} of "
        f"{summary['instances_turns_measured']}",
        f"- resolved among hits: {summary['instances_hit_turn_limit_resolved']} of "
        f"{summary['instances_hit_turn_limit_judged']} judged",
        f"- resolved among the others: {summary['instances_other_resolved']} of "
        f"{summary['instances_other_judged']} judged",
        "- hits with an empty patch: "
        f"{summary['instances_hit_turn_limit_empty_patch']}",
        f"- ended by time rather than turns: {len(timed)}{named}",
        f"- turns used, instances per range: {spread or 'n/a'}",
        "",
        "The last edit is the latest turn in which an edit tool changed a file "
        "(0: none). Changes made by commands are not counted.",
        "",
        "| instance | turns | limit | hit | wall s at hit | patch | resolved "
        "| last edit turn | ended by time |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for f in found:
        cells = [
            f["instance_id"],
            known(f["turns_used"]),
            known(f["turn_limit"]),
            yes(f["hit_turn_limit"]),
            "" if f["turn_limit_wall_s"] is None else f["turn_limit_wall_s"],
            f["patch"],
            yes(f["resolved"]),
            known(f["last_edit_turn"]),
            yes(f["instance_id"] in timed),
        ]
        lines.append("| " + " | ".join(str(c) for c in cells) + " |")
    return lines


def render(found, run, missing):
    unidentified = [f for f in found if not f["identified"]]
    found = [f for f in found if f["identified"]]
    clusters = cluster(found)
    tally = collections.Counter(f["resolved"] for f in found)
    history = [a for f in found for a in f["history"]]
    broken = sum(a["infrastructure_failure"] is True for a in history)
    events = collections.Counter()
    for a in history:
        events.update(a["agent_events"] or {})
    lines = [
        "# SWE-bench failure clusters",
        "",
        f"- attempted: {len(found)}",
        f"- resolved: {tally[True]}",
        f"- unresolved: {tally[False]}",
        f"- not scored: {tally[None]}",
        f"- never attempted: {len(missing)}",
        f"- attempts: {len(history)}, infrastructure failures: {broken}",
        f"- model retries: {events['model_retry']}, "
        f"truncated replies: {events['truncated_reply']}, "
        f"nudges: {events['nudge']}",
        f"- unidentified attempts (not counted): {len(unidentified)}",
        f"- incomplete transcripts: {sum(f['transcript_incomplete'] for f in found)}",
        "- task prompt never sent to the model: "
        f"{sum(f.get('prompt_sent') is False for f in found)}",
        "",
        "Context overflow is inferred, not reported by the model server.",
        "",
        "| cluster | size | outcome | terminal reason | patch | tests | tool error | repeating | context | disconnects | prompt sent |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for number, group in enumerate(clusters, 1):
        s = group["signature"]
        cells = [
            number,
            group["size"],
            s["outcome"],
            s["terminal_reason"],
            s["patch"],
            s["tests"],
            s["dominant_tool_error"],
            s["repeating"],
            s["context_overflow"],
            s["model_disconnects"],
            s["prompt_sent"],
        ]
        lines.append("| " + " | ".join(str(c).replace("|", "/") for c in cells) + " |")
    lines += turn_limit_section(found)
    by_id = {f["instance_id"]: f for f in found}
    for number, group in enumerate(clusters, 1):
        chosen = by_id[group["representative"]]
        shown = ", ".join(group["instances"][:LISTED])
        if group["size"] > LISTED:
            shown += f" and {group['size'] - LISTED} more (see clusters.json)"
        lines += [
            "",
            f"## Cluster {number} ({group['size']})",
            "",
            f"Instances: {shown}",
            "",
            f"Representative: `{chosen['instance_id']}`, "
            f"{chosen.get('turns', 0)} turns, "
            f"median {chosen.get('turn_seconds_median')} s per turn",
            "",
        ]
        if chosen["transcript"]:
            lines += [f"Transcript: `{chosen['transcript']}`", ""]
            lines += fenced(excerpt(Path(run) / chosen["transcript"]))
        else:
            lines.append("No transcript was recorded.")
    if retried := [f for f in found if f["attempts"] > 1]:
        entries = []
        for f in retried:
            for a in f["history"]:
                kind = " (infrastructure)" if a["infrastructure_failure"] else ""
                kept = ", partial patch kept" if a["unsubmitted_patch"] else ""
                entries.append(
                    f"- {f['instance_id']} {a['attempt']}: "
                    f"{a['terminal_reason']}{kind}, {a['wall_s']} s{kept}"
                )
        lines += ["", "## Earlier attempts", ""]
        lines += fenced(entries)
    if incomplete := [f for f in found if f["transcript_incomplete"]]:
        lines += ["", "## Incomplete transcripts", ""]
        for f in incomplete:
            why = ", ".join(f.get("transcript_problems") or [f["transcript_error"]])
            lines.append(f"- {f['instance_id']}: `{f['transcript']}` ({why})")
    if unidentified:
        lines += ["", "## Unidentified attempts", ""]
        lines += [f"- {f['instance_id']}: `{f['transcript']}`" for f in unidentified]
    if failed := without_attempt(run):
        lines += ["", "## Harness state without an agent attempt", ""]
        lines += fenced([f"- {name}: {reason}" for name, reason in failed.items()])
    if missing:
        lines += ["", "## Never attempted", ""]
        lines += [f"- {instance}" for instance in missing]
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(prog="analyze.py")
    parser.add_argument("--run", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--manifest")
    parser.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    run = Path(args.run)
    if not (run / "run.json").is_file():
        raise SystemExit(f"{run} is not a recorded run directory")
    with open(args.dataset, encoding="utf-8") as handle:
        rows = [json.loads(line) for line in handle if line.strip()]
    found = collect(run, rows)
    missing = []
    if args.manifest:
        wanted = json.loads(Path(args.manifest).read_bytes())["instance_ids"]
        missing = sorted(set(wanted) - {f["instance_id"] for f in found})
    out = Path(args.out)
    out.mkdir(parents=True)
    (out / "features.jsonl").write_text(
        "".join(json.dumps(f, sort_keys=True) + "\n" for f in found)
    )
    (out / "clusters.json").write_text(
        json.dumps(cluster(found), indent=2, sort_keys=True) + "\n"
    )
    (out / "report.md").write_text(render(found, run, missing), errors="replace")
    print(out / "report.md")


if __name__ == "__main__":
    main()
