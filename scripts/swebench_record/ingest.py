import json
from pathlib import Path

import archive
import transcript

SCORER_FILES = ("report.json", "test_output.txt", "run_instance.log", "patch.diff")
UNMATCHED_FILES = ("report.json",)
CONTROL_MODEL = "gold"
SLACK_SECONDS = 5


def regular(path):
    return path.is_file() and not path.is_symlink()


def load_json(path):
    try:
        return json.loads(path.read_bytes())
    except (OSError, ValueError):
        return None


def attempts_of(instance_dir):
    found = []
    for path in sorted(instance_dir.glob("attempt-*")):
        start = load_json(path / "attempt.json")
        if start:
            found.append((path, start, load_json(path / "finish.json")))
    return found


def state_identity(state_dir, state):
    counters = ("agent_attempts", "infra_failures")
    return {
        "state_dir": str(state_dir.resolve()),
        "agent_metrics": state.get("agent_metrics"),
        **{key: state[key] for key in counters if key in state},
    }


def observed_seconds(attempt):
    path, start, finish = attempt
    if finish:
        return finish["wall_s"]
    try:
        events = transcript.read_events(path / "transcript.jsonl")
    except OSError:
        return None
    return max((e["t"] for e in events), default=start["started_at"]) - start[
        "started_at"
    ]


def could_have_produced(attempt, state):
    wall = (state.get("agent_metrics") or {}).get("wall_secs") or 0
    finish = attempt[2]
    if state.get("status") not in ("completed_diff", "verified"):
        timed_out = state.get("terminal_reason") == "timeout" or str(
            state.get("error") or ""
        ).startswith("agent timeout after ")
        if not wall or state.get("status") == "materialize_error":
            return False
        succeeded = finish and finish["exit_code"] == 0
        if timed_out == bool(finish) or (
            succeeded and not finish.get("infrastructure_failure")
        ):
            return False
    elif not finish:
        return False
    seconds = observed_seconds(attempt)
    return seconds is not None and seconds <= wall + SLACK_SECONDS


def choose_attempt(attempts, identity, state, modified):
    linked, unclaimed = [], []
    for attempt in attempts:
        links = [load_json(p) for p in attempt[0].glob("harness-link*.json")]
        if identity in links:
            linked.append(attempt)
        elif not any(
            link and link["state_dir"] == identity["state_dir"] for link in links
        ):
            unclaimed.append(attempt)
    wall = (state.get("agent_metrics") or {}).get("wall_secs") or 0

    def in_window(attempt):
        started = attempt[1]["started_at"]
        return modified - wall - SLACK_SECONDS <= started <= modified + 1

    if linked:
        latest = max(a[1]["started_at"] for a in linked)
        newer = [a for a in unclaimed if a[1]["started_at"] > latest]
        completed = state.get("status") in ("completed_diff", "verified")
        if not any(map(in_window, newer)) and (completed or not newer):
            return max(linked, key=lambda a: a[1]["started_at"])[0]
    window = [a for a in linked + unclaimed if in_window(a)]
    if window:
        return max(window, key=lambda a: a[1]["started_at"])[0]
    if len(attempts) == 1 and unclaimed and could_have_produced(unclaimed[0], state):
        return unclaimed[0][0]
    return None


def ingest_attempt_diffs(run, state_dir, notes):
    for path in sorted((state_dir / "predictions").glob("*.attempt-*.diff")):
        if not regular(path):
            notes.append(f"skipped non-regular attempt diff {path.name}")
            continue
        try:
            instance = archive.component(path.name.rsplit(".attempt-", 1)[0])
        except ValueError as error:
            notes.append(str(error))
            continue
        kept = run / instance / "harness" / "attempt-diffs"
        archive.write_new(kept, path.name, path.read_bytes())


def unsubmitted_diff(state_dir, instance, state):
    if state.get("status") != "infra_failure":
        return None
    ordinal = state.get("agent_attempts", 0) + state.get("infra_failures", 0)
    path = state_dir / "predictions" / f"{instance}.attempt-{ordinal}.diff"
    return path if regular(path) else None


def ingest_state_dir(run, state_dir, notes):
    ingest_attempt_diffs(run, state_dir, notes)
    for path in sorted((state_dir / "state").glob("*.json")):
        if not regular(path):
            notes.append(f"skipped non-regular state file {path.name}")
            continue
        data = path.read_bytes()
        try:
            state = json.loads(data)
            instance = archive.component(state["instance_id"])
        except (ValueError, KeyError, TypeError):
            notes.append(f"unreadable state file {path.name}")
            archive.write_new(run / "harness" / "unreadable", path.name, data)
            continue
        instance_dir = run / instance
        identity = state_identity(state_dir, state)
        attempt = choose_attempt(
            attempts_of(instance_dir), identity, state, path.stat().st_mtime
        )
        target = attempt or instance_dir / "unlinked"
        archive.write_new(target / "harness", "state.json", data)
        if attempt:
            archive.write_new(
                attempt, "harness-link.json", archive.json_bytes(identity)
            )
            if partial := unsubmitted_diff(state_dir, instance, state):
                archive.write_new(attempt, "unsubmitted.diff", partial.read_bytes())
        else:
            notes.append(f"{instance}: harness state not linked to an attempt")
        diff = state_dir / "predictions" / f"{instance}.diff"
        if state.get("diff_path") and regular(diff):
            archive.write_new(target, "patch.diff", diff.read_bytes())
    for name in ("predictions.jsonl", "instances.jsonl"):
        if regular(state_dir / name):
            archive.write_new(run / "harness", name, (state_dir / name).read_bytes())


def matching_attempt(instance_dir, patch):
    matches = [
        path
        for path, _, _ in attempts_of(instance_dir)
        if regular(path / "patch.diff")
        and (path / "patch.diff").read_bytes().rstrip(b"\n") == patch.rstrip(b"\n")
    ]
    return matches[-1] if matches else None


def ingest_scorer_dir(run, scorer_dir, notes):
    for logs in sorted(scorer_dir.rglob("run_evaluation")):
        if logs.parent.name != "logs":
            continue
        for source in sorted(logs.glob("*/*/*")):
            if not source.is_dir() or source.is_symlink():
                continue
            run_id, model, instance = source.relative_to(logs).parts
            if model == CONTROL_MODEL:
                notes.append(
                    f"{instance}: skipped control run {run_id}__{model}; nothing copied"
                )
                continue
            try:
                slot = archive.component(f"{run_id}__{model}")
                instance_dir = run / archive.component(instance)
            except ValueError as error:
                notes.append(str(error))
                continue
            patch = source / "patch.diff"
            attempt = (
                matching_attempt(instance_dir, patch.read_bytes())
                if regular(patch)
                else None
            )
            if not attempt:
                notes.append(
                    f"{instance}: scorer run {slot} matches no archived patch; "
                    "only its report was kept"
                )
            target = (attempt or instance_dir / "unlinked") / "scorer" / slot
            for name in SCORER_FILES if attempt else UNMATCHED_FILES:
                if regular(source / name):
                    archive.write_new(target, name, (source / name).read_bytes())
    for summary in sorted(scorer_dir.rglob("*.json")):
        if "logs" in summary.relative_to(scorer_dir).parts or not regular(summary):
            continue
        if summary.name.startswith(f"{CONTROL_MODEL}."):
            continue
        value = load_json(summary)
        if isinstance(value, dict) and "resolved_ids" in value:
            archive.write_new(
                run / "scorer-summaries", summary.name, summary.read_bytes()
            )


def ingest(run, state_dirs, scorer_dirs):
    run = Path(run)
    if not (run / "run.json").is_file():
        raise SystemExit(f"{run} is not a prepared run directory")
    notes = []
    for state_dir in map(Path, state_dirs):
        if not (state_dir / "state").is_dir():
            raise SystemExit(f"{state_dir} has no state directory")
        ingest_state_dir(run, state_dir, notes)
        if (state_dir / "verify").is_dir():
            ingest_scorer_dir(run, state_dir / "verify", notes)
    for scorer_dir in map(Path, scorer_dirs):
        if not scorer_dir.is_dir():
            raise SystemExit(f"{scorer_dir} is not a directory")
        ingest_scorer_dir(run, scorer_dir, notes)
    return notes
