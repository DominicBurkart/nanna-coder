import json
from pathlib import Path

SCHEMA = 1
ISOLATED_PREFIXES = ("matplotlib__",)
HOST_PREFIX = "hardware_"
ERROR_TERMINALS = {"timeout", "wall_clock_exceeded", "inactivity_timeout", "model_request_timeout"}


class SummaryError(ValueError):
    pass


def load_gold_unscorable(path):
    if path is None:
        return []
    found = json.loads(Path(path).read_bytes())
    if not isinstance(found, list):
        raise SummaryError("gold_unscorable.json must be a list")
    seen = set()
    for item in found:
        if (
            not isinstance(item, dict)
            or set(item) != {"instance_id", "reason"}
            or not isinstance(item["instance_id"], str)
            or not isinstance(item["reason"], str)
            or not item["reason"].strip()
        ):
            raise SummaryError("each gold_unscorable entry needs exactly instance_id and a reason")
        if item["instance_id"] in seen:
            raise SummaryError(f"{item['instance_id']} is listed twice in gold_unscorable")
        seen.add(item["instance_id"])
    return sorted(found, key=lambda i: i["instance_id"])


def index(rows):
    run, instance, attempt = {}, {}, {}
    for row in rows:
        if row["scope"] == "run":
            run[row["metric"]] = row["value"]
        elif row["scope"] == "instance":
            instance.setdefault(row["instance_id"], {})[row["metric"]] = row["value"]
        elif row["scope"] == "attempt":
            attempt.setdefault(row["instance_id"], {}).setdefault(row["attempt"], {})[row["metric"]] = row["value"]
    return run, instance, attempt


def error_category(outcome, facts, last):
    if outcome == "resolved":
        return None
    if facts.get("infra_failed"):
        return "infra_failure"
    if outcome in ("empty_patch", "empty_not_scored"):
        return "empty_patch"
    if outcome == "scorer_error":
        return "scorer_error"
    if outcome in ("scorer_infra_failure", "scorer_ambiguous_failure"):
        return outcome
    if outcome in ("unscored", "not_attempted", "infra_failed"):
        return outcome
    if facts.get("hit_turn_limit"):
        return "turn_limit"
    reason = last.get("terminal_reason")
    if reason in ERROR_TERMINALS:
        return reason
    return "unresolved"


def last_attempt(attempts):
    if not attempts:
        return {}
    return attempts[sorted(attempts, key=lambda k: int(k) if str(k).isdigit() else 0)[-1]]


def instance_entries(ids, per_instance, per_attempt):
    entries = []
    for instance in ids:
        facts = per_instance.get(instance, {})
        outcome = facts.get("outcome", "not_attempted")
        last = last_attempt(per_attempt.get(instance, {}))
        final = facts.get("final_attempt_s")
        wall = facts.get("total_attempts_s", final)
        entries.append(
            {
                "instance_id": instance,
                "resolved": outcome == "resolved",
                "audit_flagged": bool(facts.get("audit_flagged", False)),
                "scorer_path": "isolated" if instance.startswith(ISOLATED_PREFIXES) else "shared",
                "infra_failed": bool(facts.get("infra_failed", False)),
                "agent_wall_s": wall,
                "final_attempt_s": final,
                "turns": facts.get("turns_used_count"),
                "hit_turn_limit": facts.get("hit_turn_limit"),
                "error_category": error_category(outcome, facts, last),
            }
        )
    return entries


def host_block(meta, run):
    found = {key.removeprefix(HOST_PREFIX): value for key, value in run.items() if key.startswith(HOST_PREFIX)}
    found["device_fingerprint"] = meta.get("device_fingerprint")
    found["kernel"] = run.get("kernel")
    found["ollama_version"] = run.get("ollama_version")
    return dict(sorted(found.items()))


def build(meta, rows, ids, settings, telemetry, gold, release):
    run, per_instance, per_attempt = index(rows)
    limits_block = dict((telemetry or {}).get("limits", {}))
    limits_block.pop("samples", None)
    return {
        "schema": SCHEMA,
        "release": release,
        "run_id": settings.get("run_id") or meta.get("run_id"),
        "nanna_commit": meta.get("nanna_commit"),
        "scorer_version": meta.get("scorer_version"),
        "dataset": {
            "id": meta.get("dataset_id"),
            "revision": meta.get("dataset_revision"),
            "instances_total": len(ids),
            "instances_scored": run.get("instances_scored", 0),
        },
        "model": {"name": meta.get("model"), "digest": meta.get("model_digest")},
        "num_ctx": settings.get("num_ctx"),
        "max_turns": settings.get("max_turns"),
        "host": host_block(meta, run),
        "params": (telemetry or {}).get("params"),
        "limits": limits_block,
        "gold_unscorable": gold,
        "instances": instance_entries(ids, per_instance, per_attempt),
    }


def write(out, summary, samples):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "summary.json").write_text(json.dumps(summary, indent=1, sort_keys=True) + "\n")
    (out / "samples.json").write_text(json.dumps(samples, indent=1, sort_keys=True) + "\n")
    return out / "summary.json", out / "samples.json"
