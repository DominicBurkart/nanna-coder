import hashlib
import json
import os
from pathlib import Path

CONSTANTS = {
    "bench": "lite",
    "max_turns": 200,
    "instance_timeout_secs": 604800,
    "max_inactivity_secs": 0,
    "model_timeout_secs": 86400,
    "num_ctx": 65536,
    "max_workers": 1,
    "containers_only": True,
    "host_fallback": False,
    "category": "nanna_solo",
}
FORBIDDEN_PORT = 11434


class SettingsMismatch(Exception):
    pass


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def digest(value):
    return hashlib.sha256(canonical(value)).hexdigest()


def frozen(commit, plan, pins, gpu, model_url_mode):
    return {
        "schema": 1,
        "nanna_commit": commit,
        "constants": CONSTANTS,
        "params": plan.params.recorded(),
        "requested_limits": plan.requested(),
        "pins": pins,
        "gpu": gpu,
        "model_server": model_url_mode,
    }


def write_json(path, value):
    path = Path(path)
    partial = path.with_name(path.name + ".partial")
    partial.write_text(json.dumps(value, indent=1, sort_keys=True) + "\n")
    os.replace(partial, path)


def read_json(path):
    return json.loads(Path(path).read_text())


def differences(old, new, prefix=""):
    found = []
    for key in sorted(set(old) | set(new)):
        a, b = old.get(key), new.get(key)
        name = f"{prefix}{key}"
        if isinstance(a, dict) and isinstance(b, dict):
            found += differences(a, b, name + ".")
        elif a != b:
            found.append(f"{name}: {a!r} -> {b!r}")
    return found


def freeze(run_dir, settings):
    path = Path(run_dir) / "run.json"
    if not path.exists():
        write_json(path, {"settings": settings, "settings_sha256": digest(settings), "epochs": []})
        return "new"
    record = read_json(path)
    changed = differences(record["settings"], settings)
    if changed:
        raise SettingsMismatch(
            "refusing to resume: the settings differ from run.json:\n  " + "\n  ".join(changed)
        )
    return "resumed"


def update(run_dir, **fields):
    path = Path(run_dir) / "run.json"
    record = read_json(path)
    record.update(fields)
    write_json(path, record)
    return record


def add_epoch(run_dir, entry):
    path = Path(run_dir) / "run.json"
    record = read_json(path)
    record.setdefault("epochs", []).append(entry)
    write_json(path, record)
    return len(record["epochs"])
