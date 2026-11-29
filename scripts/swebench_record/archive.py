import hashlib
import json
import os
import re
import signal
from pathlib import Path

COMPONENT = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._+-]*")
AGENT_ERROR = "nanna: agent error: "
UNIDENTIFIED = "unidentified-"


def default_root(env):
    data = env.get("XDG_DATA_HOME") or os.path.join(env["HOME"], ".local", "share")
    return Path(data) / "nanna-swebench-runs"


def component(value):
    if not COMPONENT.fullmatch(value):
        raise ValueError(f"unsafe path component: {value!r}")
    return value


def scenario_dir(root, commit, bench, scenario):
    return Path(root) / component(commit) / component(bench) / component(scenario)


def new_attempt(instance_dir):
    instance_dir.mkdir(parents=True, exist_ok=True)
    number = 1
    while True:
        path = instance_dir / f"attempt-{number:03d}"
        try:
            path.mkdir()
            return path
        except FileExistsError:
            number += 1


def write_new(directory, name, data):
    directory.mkdir(parents=True, exist_ok=True)
    stem, suffix = Path(name).stem, Path(name).suffix
    number = 1
    while True:
        path = directory / (name if number == 1 else f"{stem}-{number}{suffix}")
        try:
            with open(path, "xb") as handle:
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
            return path
        except FileExistsError:
            if path.is_file() and path.read_bytes() == data:
                return path
            number += 1


def json_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while block := handle.read(1 << 20):
            digest.update(block)
    return digest.hexdigest()


def schema_two(report):
    return (
        isinstance(report, dict)
        and report.get("schema_version") == 2
        and isinstance(report.get("terminal_reason"), str)
    )


def infrastructure_failure(report, contract):
    if schema_two(report):
        flag = report.get("infrastructure_failure")
        return flag if isinstance(flag, bool) else True
    return True if contract else None


def classify_exit(code, stderr, report, contract=False):
    if code == 0 and schema_two(report):
        return report["terminal_reason"]
    if code < 0:
        try:
            return f"signal_{signal.Signals(-code).name}"
        except ValueError:
            return f"signal_{-code}"
    if contract:
        names = {0: "no_report", 2: "no_report", 3: "pod_failure"}
        return names.get(code, f"exit_{code}")
    if code == 3 and "nanna: pod ensure failed" in stderr:
        return "pod_failure"
    if code == 0:
        if report is None:
            return "no_report"
        return "agent_finished" if report.get("task_completed") else "agent_incomplete"
    if code != 2:
        return f"exit_{code}"
    for line in stderr.splitlines():
        if not line.startswith(AGENT_ERROR):
            continue
        error = line.removeprefix(AGENT_ERROR)
        if error.startswith("Maximum iterations exceeded after "):
            return "iteration_limit"
        if error.startswith("Agent state error: action review escalated "):
            return "action_escalated"
        if "LLM call failed" in error:
            return (
                "model_request_timeout"
                if "Request timeout" in error
                else "model_error"
            )
        return "agent_error"
    return "cli_error"
