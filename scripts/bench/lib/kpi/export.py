import dataclasses
import json
import re
import time
from pathlib import Path

import dataset
import host as hosts
import resources
import runs
import sampler
import scores
import store
import turns

HERE = Path(__file__).resolve().parent
MANIFESTS = HERE.parent / "record" / "manifests"
NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
WINDOW_SLACK_S = 5
TERMINAL = ("completed_diff", "verified")
INTERRUPTED = "interrupted"
REPEATING_CALLS = 3
EVENT_TOTALS = (
    ("model_retries_count", "model_retries_count"),
    ("model_retry_pause_s", "model_retry_pause_total_s"),
    ("truncated_replies_count", "truncated_replies_count"),
    ("truncated_length_count", "truncated_length_count"),
    ("truncated_empty_count", "truncated_empty_count"),
    ("nudges_count", "nudges_count"),
)
LIMITS = ("limit_model_retries", "limit_model_connection_retries")
JUDGED = {
    "resolved": True,
    "unresolved": False,
    "empty_patch": False,
    "empty_not_scored": False,
}
TURN_METRICS = (
    ("turn_limit", "turn_limit_count"),
    ("hit_turn_limit", "hit_turn_limit"),
    ("turn_limit_wall_s", "turn_limit_wall_s"),
    ("last_edit_turn", "last_edit_turn_count"),
    ("ended_by_time", "ended_by_time"),
)
FAMILIES = {"SWE-bench_Lite": "lite", "SWE-bench_Verified": "verified"}
ATTEMPT_METRICS = (
    "samples",
    "measured_s",
    "agent_observed_sample_fraction",
    "agent_memory_peak_bytes",
    "agent_tree_pss_peak_bytes",
    "agent_containers_memory_peak_bytes",
    "server_memory_peak_bytes",
    "server_anon_peak_bytes",
    "footprint_memory_peak_bytes",
    "agent_cpu_core_s",
    "agent_containers_cpu_core_s",
    "server_cpu_core_s",
    "agent_cpu_mean_cores",
    "server_cpu_mean_cores",
    "model_vram_peak_bytes",
    "model_vram_observed_sample_fraction",
    "agent_vram_peak_bytes",
    "background_cpu_mean_cores",
    "background_busy_sample_fraction",
    "other_model_sample_fraction",
    "foreign_client_sample_fraction",
    "foreign_server_load_fraction",
)
SCORER_METRICS = (
    "harness_pss_peak_bytes",
    "scorer_containers_memory_peak_bytes",
    "harness_cpu_core_s",
    "scorer_containers_cpu_core_s",
    "device_memory_used_peak_bytes",
)
UNITS = (
    ("_core_s", "core_s"),
    ("_bytes", "bytes"),
    ("_cores", "cores"),
    ("_fraction", "fraction"),
    ("_percent", "percent"),
    ("_pct", "percent"),
    ("_count", "count"),
    ("_gib", "GiB"),
    ("_s", "s"),
)


@dataclasses.dataclass
class Inputs:
    data: Path
    run_id: str
    archive: Path
    manifest: Path
    manifests_dir: Path = MANIFESTS
    state_dirs: list = dataclasses.field(default_factory=list)
    scorer_dirs: list = dataclasses.field(default_factory=list)
    scorer_version: str | None = None
    scorer_model: str | None = None
    audits: list = dataclasses.field(default_factory=list)
    pulls: list = dataclasses.field(default_factory=list)
    device_label: str | None = None
    allow_unmeasured: bool = False
    allow_unlinked_scores: bool = False
    allow_removal: bool = False
    accept_ambiguous: bool = False
    features: Path | None = None
    host: object = None
    limits: Path | None = None


class Rows(list):
    def add(self, metric, value, source, instance="", attempt="", scope=None):
        if value is None:
            return
        unit = next((u for s, u in UNITS if metric.endswith(s)), "")
        if metric.startswith("instances_"):
            unit = "count"
        self.append(
            {
                "scope": scope or ("instance" if instance else "run"),
                "instance_id": instance,
                "attempt": attempt,
                "metric": metric,
                "value": value,
                "unit": unit,
                "source": source,
            }
        )


def read_manifests(inputs):
    chosen = json.loads(Path(inputs.manifest).read_bytes())
    dataset_id = chosen["source"]["dataset_id"]
    family = FAMILIES.get(dataset_id.rsplit("/", 1)[-1])
    if not family:
        raise ValueError("the manifest is not for SWE-bench Lite or Verified")
    directory = Path(inputs.manifests_dir)
    whole = json.loads((directory / f"{family}.json").read_bytes())
    overlap = json.loads((directory / "lite-verified-overlap.json").read_bytes())
    wanted = set(chosen["instance_ids"])
    if not wanted <= set(whole["instance_ids"]):
        raise ValueError("the manifest has instances outside the full dataset")
    return chosen, family, whole, set(overlap["instance_ids"])


def within(attempt, sitting):
    margin = sitting.start.get("interval_s", 0) + WINDOW_SLACK_S
    return (
        sitting.began - WINDOW_SLACK_S <= attempt.started_at <= sitting.ended + margin
    )


def identity(attempts, manifests, chosen):
    used = [manifests.get(name) for name in sorted({a.manifest for a in attempts})]
    if not used or None in used:
        raise ValueError("no attempt, or an attempt without its run manifest")
    first = used[0]
    keys = ("commit", "model", "model_digest", "dataset_id", "dataset_revision")
    for key in keys:
        if any(m.get(key) != first.get(key) for m in used):
            raise ValueError(f"the attempts of this run differ in {key}")
    source = chosen["source"]
    if first.get("dataset_revision") != source["dataset_revision"]:
        raise ValueError("the run and the manifest differ in dataset revision")
    if first.get("dataset_id") != source["dataset_id"]:
        raise ValueError("the run and the manifest differ in dataset id")
    return first


def hardware(inputs, sittings):
    if sittings:
        prints = {s.start["fingerprint"] for s in sittings}
        if len(prints) > 1:
            raise ValueError("the sittings of this run come from different devices")
        start = sittings[0].start
        return start["hardware"], start, "samples"
    host = inputs.host or hosts.Host()
    start = {"kernel": host.kernel()}
    return host.facts(), start, "export_host"


def agent_verdict(attempt):
    reported = attempt.report.get("infrastructure_failure")
    if reported is None:
        return attempt.recorder_infrastructure_failure
    return reported


def interrupted(attempt):
    reason = attempt.report.get("terminal_reason", attempt.recorder_reason)
    return reason == INTERRUPTED


def total_seconds(attempts):
    return round(sum(a.duration_s or 0 for a in attempts), 3)


def add_history(rows, rescored):
    for instance, history in sorted(rescored.items()):
        for number, scoring in enumerate(history, 1):
            for metric, value in (
                ("scoring_outcome", scoring.outcome),
                ("scoring_superseded", scoring.superseded),
                ("scoring_run", scoring.run),
                ("scoring_s", scoring.seconds),
            ):
                rows.add(metric, value, "scorer", instance, number, "scoring")


def add_events(rows, included):
    logs = [a.agent_log for a in included if "model_retries_count" in a.agent_log]
    if logs:
        rows.add("agent_transcripts_count", len(logs), "agent_transcript")
        for metric, name in EVENT_TOTALS:
            rows.add(name, sum(log[metric] for log in logs), "agent_transcript")
    waits = [a.upstream_retries for a in included if a.upstream_retries is not None]
    if waits:
        rows.add("upstream_retries_count", sum(w[0] for w in waits), "recorder")
        rows.add(
            "upstream_retry_pause_total_s", sum(w[1] for w in waits), "recorder"
        )
    for name in LIMITS:
        seen = {a.report[name] for a in included if name in a.report}
        if seen:
            value = seen.pop() if len(seen) == 1 else "mixed"
            rows.add(name, value, "agent_report")


def add_state_counters(rows, states, bench_set):
    totals = []
    for instance in sorted(bench_set & states.keys()):
        state = states[instance]
        for key, metric in (
            ("infra_failures", "harness_infra_failures_count"),
            ("agent_attempts", "harness_agent_attempts_count"),
        ):
            rows.add(metric, state[key], "harness_state", instance)
        if state["infra_failures"] is not None:
            totals.append(state["infra_failures"])
    if totals:
        rows.add("harness_infra_failures_count", sum(totals), "harness_state")
        rows.add(
            "instances_with_harness_infra_failures",
            sum(t > 0 for t in totals),
            "harness_state",
        )


def feature_values(row):
    errors = row.get("tool_errors")
    sent = row.get("prompt_sent")
    overflow = row.get("context_overflow")
    return {
        "context_overflow_suspected": None
        if overflow is None
        else overflow == "suspected",
        "max_identical_calls_count": row.get("max_identical_calls"),
        "client_disconnects_count": row.get("client_disconnects"),
        "prompt_not_sent": None if sent is None else not sent,
        "tool_errors_count": None if errors is None else sum(errors.values()),
        "command_failures_count": row.get("command_failures"),
    }


def add_features(rows, path, recorded):
    used, stale = {}, 0
    for row in store.read(path):
        instance = row.get("instance_id")
        if instance not in recorded:
            continue
        if row.get("attempt") != f"attempt-{recorded[instance][-1].number:03d}":
            stale += 1
            continue
        used[instance] = feature_values(row)
    rows.add("instances_with_features", len(used), "features")
    rows.add("instances_stale_features", stale, "features")
    for instance, values in sorted(used.items()):
        for metric, value in values.items():
            rows.add(metric, value, "features", instance)
    for metric, name, counted in (
        ("context_overflow_suspected", "instances_context_overflow_suspected", bool),
        (
            "max_identical_calls_count",
            "instances_repeating_calls",
            lambda v: v >= REPEATING_CALLS,
        ),
        ("client_disconnects_count", "instances_model_disconnects", bool),
        ("prompt_not_sent", "instances_prompt_not_sent", bool),
        ("tool_errors_count", "tool_errors_count", int),
        ("command_failures_count", "command_failures_count", int),
    ):
        known = [v[metric] for v in used.values() if v[metric] is not None]
        if known:
            rows.add(name, sum(counted(v) for v in known), "features")


def check_scores(found, bench_set, attempts, allow_unlinked):
    outside = sorted(set(found.outcomes) - bench_set)
    if outside:
        raise ValueError(f"scored instances outside the bench set: {outside[:5]}")
    unlinked = set()
    for instance, patch in found.patches.items():
        if not patch.strip():
            continue
        archived = [a.patch for a in attempts.get(instance, []) if a.patch]
        if any(p.rstrip(b"\n") == patch.rstrip(b"\n") for p in archived):
            continue
        if archived and not allow_unlinked:
            raise ValueError(
                f"{instance}: the scored patch does not match any attempt of this run"
            )
        unlinked.add(instance)
    return unlinked | (set(found.outcomes) - set(found.patches))


def outcome_of(instance, found, state, attempted):
    if state and state["status"] == "infra_failure":
        infra = True
    else:
        infra = False
    if found and instance in found.outcomes:
        return found.outcomes[instance], infra
    if infra:
        return "infra_failed", infra
    if state and state["status"] in TERMINAL and state["patch_empty"]:
        return "empty_not_scored", infra
    return ("unscored" if attempted else "not_attempted"), infra


def add_instance_turns(rows, instance, recorded, state, resolved, infra):
    last = recorded[-1]
    facts = dict(last.turn_facts)
    facts["ended_by_time"] = any(a.turn_facts["ended_by_time"] for a in recorded)
    if state and state["status"] in TERMINAL:
        empty = state["patch_empty"]
    else:
        empty = None if last.patch is None else not last.patch.strip()
    for key, metric in (("turns_used", "turns_used_count"), *TURN_METRICS):
        rows.add(metric, facts[key], "recorder", instance)
    rows.add("patch_empty", empty, "harness_state" if state else "recorder", instance)
    return {
        **facts,
        "patch_empty": empty,
        "resolved": resolved,
        "infrastructure_failure": infra or agent_verdict(last) is True,
    }


def add_turn_summary(rows, items, included):
    for key, value in turns.summarize(items).items():
        name = "turn_limit_count" if key == "turn_limit" else key
        rows.add(name, value, "recorder")
    rows.add(
        "attempts_ended_by_time_count",
        sum(a.turn_facts["ended_by_time"] for a in included),
        "recorder",
    )


def tree_size(paths, only=None):
    return sampler.disk_usage(paths, only)


def add_limits(rows, path):
    found = json.loads(Path(path).read_bytes())
    for key, value in sorted(found.get("params", {}).items()):
        rows.add(f"limits_param_{key}", value, "cgroup")
    for key, value in sorted(found.get("limits", {}).items()):
        if isinstance(value, dict):
            for inner, number in sorted(value.items()):
                rows.add(f"limits_{key}_{inner}", number, "cgroup")
        else:
            rows.add(f"limits_{key}", value, "cgroup")


def collect(inputs):
    for value in (inputs.run_id, inputs.device_label):
        if value is not None and not NAME.fullmatch(value):
            raise ValueError(
                "run id and device label may not identify anything: use letters, "
                "digits, dot, dash and underscore"
            )
    chosen, family, whole, overlap = read_manifests(inputs)
    bench_set = set(chosen["instance_ids"])
    sittings = resources.load_sittings(Path(inputs.data) / "runs" / inputs.run_id)
    agent = [s for s in sittings if s.kind == "agent"]
    if not agent and not inputs.allow_unmeasured:
        raise ValueError("this run id has no sampled sitting")
    every, manifests = runs.load(inputs.archive)
    included = [a for a in every if not agent or any(within(a, s) for s in agent)]
    run = identity(included, manifests, chosen)
    stray = sorted({a.instance for a in included} - bench_set)
    if stray:
        raise ValueError(f"attempted instances outside the bench set: {stray[:5]}")
    facts, start, hardware_source = hardware(inputs, sittings)
    recorded, attempts, stopped = {}, {}, {}
    for item in sorted(included, key=lambda a: (a.started_at, a.number)):
        recorded.setdefault(item.instance, []).append(item)
        group = stopped if interrupted(item) else attempts
        group.setdefault(item.instance, []).append(item)
    states = scores.read_states(inputs.state_dirs)
    found, unlinked = None, set()
    if inputs.scorer_dirs:
        if not inputs.scorer_version:
            raise ValueError("scores need a scorer version")
        found = scores.read_reports(
            inputs.scorer_dirs, inputs.scorer_model, inputs.accept_ambiguous
        )
        unlinked = check_scores(
            found, bench_set, attempts, inputs.allow_unlinked_scores
        )
    flagged = None
    if inputs.audits:
        if not found:
            raise ValueError("an audit needs the scorer reports it audited")
        audited, flagged = scores.read_audits(inputs.audits)
        resolved = {i for i, o in found.outcomes.items() if o == "resolved"}
        ever = [
            instance
            for instance, history in found.history.items()
            for s in history
            if s.category == "resolved"
        ]
        if not len(resolved) <= audited <= len(ever) or not set(flagged) <= set(ever):
            raise ValueError("the audit does not cover the same runs as the reports")
        flagged = {i: why for i, why in flagged.items() if i in resolved}
    pulls, pulled_peak = scores.read_pulls(inputs.pulls)
    rows = Rows()
    fingerprint = hosts.fingerprint(facts)
    rows.add("bench", family, "manifest")
    rows.add("bench_set", chosen["name"], "manifest")
    rows.add("hardware_source", hardware_source, hardware_source)
    for key, value in facts.items():
        name = f"hardware_{key}"
        value = " ".join(value) if isinstance(value, list) else value
        rows.add(name, value, hardware_source)
    rows.add("kernel", start.get("kernel"), hardware_source)
    if inputs.limits:
        add_limits(rows, inputs.limits)
    rows.add("ollama_version", run.get("ollama_version"), "recorder")
    rows.add("source_dirty", run.get("source_dirty"), "recorder")
    rows.add("binary_sha256", run.get("binary_sha256"), "recorder")
    outcomes, infra = {}, set()
    for instance in sorted(bench_set):
        state = states.get(instance)
        outcomes[instance], failed = outcome_of(
            instance, found, state, instance in attempts
        )
        if failed:
            infra.add(instance)
    attempted = set(attempts) - infra
    count = {
        name: sum(o == name for o in outcomes.values())
        for name in (
            "resolved",
            "unresolved",
            "empty_patch",
            "scorer_error",
            "empty_not_scored",
            *scores.FLAGGED,
        )
    }
    dataset_size = len(whole["instance_ids"])
    rows.add("instances_dataset", dataset_size, "manifest")
    rows.add("instances_bench_set", len(bench_set), "manifest")
    rows.add("instances_attempted", len(attempted), "recorder")
    if states:
        rows.add("instances_infra_failed", len(infra), "harness_state")
        rows.add(
            "instances_empty_not_scored", count["empty_not_scored"], "harness_state"
        )
    if found:
        reported = set(found.outcomes)
        scored = {i for i in reported if found.outcomes[i] not in scores.FLAGGED}
        resolved = {i for i in scored if found.outcomes[i] == "resolved"}
        rows.add("scorer_model_name", found.model, "scorer")
        rows.add("instances_scored", len(scored), "scorer")
        for name, metric in (
            ("resolved", "instances_resolved"),
            ("unresolved", "instances_unresolved"),
            ("empty_patch", "instances_empty_patch"),
            ("scorer_error", "instances_scorer_error"),
            (scores.INFRA, "instances_scorer_infra_failure"),
            (scores.AMBIGUOUS, "instances_scorer_ambiguous_failure"),
        ):
            rows.add(metric, count[name], "scorer")
        rows.add(
            "instances_scorer_ambiguous_accepted",
            len(found.accepted_ambiguous),
            "scorer",
        )
        rescored = {i: h for i, h in found.history.items() if len(h) > 1}
        rows.add("instances_rescored", len(rescored), "scorer")
        add_history(rows, rescored)
        rows.add("instances_missing", dataset_size - len(reported), "scorer")
        rows.add(
            "instances_unaccounted",
            len(bench_set) - len(scored) - count["empty_not_scored"],
            "scorer",
        )
        rows.add("instances_unlinked_scores", len(unlinked), "scorer")
        rows.add("score_pct", 100 * len(resolved) / dataset_size, "scorer")
        if family == "verified":
            rows.add("instances_lite_overlap", len(overlap), "manifest")
            rows.add("instances_outside_lite", dataset_size - len(overlap), "manifest")
            rows.add("resolved_lite_overlap", len(resolved & overlap), "scorer")
            rows.add("resolved_outside_lite", len(resolved - overlap), "scorer")
        if flagged is not None:
            rows.add("instances_audit_flagged", len(flagged), "audit")
            rows.add(
                "instances_resolved_unflagged", len(resolved - set(flagged)), "audit"
            )
    turn_items = []
    for instance in sorted(bench_set):
        mine = attempts.get(instance, [])
        outcome = outcomes[instance]
        if cut := stopped.get(instance):
            rows.add("interrupted_attempts_count", len(cut), "recorder", instance)
            rows.add(
                "interrupted_attempts_s", total_seconds(cut), "recorder", instance
            )
        if outcome == "not_attempted":
            continue
        rows.add("outcome", outcome, "scorer" if found else "harness_state", instance)
        if states:
            rows.add("infra_failed", instance in infra, "harness_state", instance)
        if flagged is not None and outcome == "resolved":
            rows.add("audit_flagged", instance in flagged, "audit", instance)
        if found:
            rows.add("score_s", found.score_s.get(instance), "scorer", instance)
        rows.add("image_pull_s", pulls.get(instance), "pull_times", instance)
        if not mine:
            continue
        rows.add("attempts_count", len(mine), "recorder", instance)
        turn_items.append(
            add_instance_turns(
                rows,
                instance,
                mine,
                states.get(instance),
                JUDGED.get(outcome) if found else None,
                instance in infra,
            )
        )
        last = mine[-1]
        rows.add("agent_reported_infra", agent_verdict(last), "agent_report", instance)
        rows.add("final_attempt_s", last.duration_s, "recorder", instance)
        if all(a.duration_s is not None for a in mine):
            rows.add(
                "total_attempts_s",
                round(sum(a.duration_s for a in mine), 3),
                "recorder",
                instance,
            )
        rows.add(
            "duration_lower_bound",
            any(a.duration_source != "finish" for a in mine),
            "recorder",
            instance,
        )
    verdicts = [
        v for mine in attempts.values() if (v := agent_verdict(mine[-1])) is not None
    ]
    if verdicts:
        rows.add("instances_agent_reported_infra", sum(verdicts), "agent_report")
    add_turn_summary(rows, turn_items, included)
    add_events(rows, included)
    add_state_counters(rows, states, bench_set)
    if inputs.features:
        add_features(rows, inputs.features, recorded)
    in_flight = resources.merged(pair for a in included for pair in a.in_flight)
    covered, spent = 0.0, 0.0
    for instance, mine in sorted(recorded.items()):
        for item in mine:

            def add(metric, value, source):
                rows.add(metric, value, source, instance, item.number, "attempt")

            add("started_offset_s", offset(item.started_at, agent), "recorder")
            add("duration_s", item.duration_s, item.duration_source or "recorder")
            for metric, value in item.report.items():
                if metric != "terminal_reason":
                    add(metric, value, "agent_report")
            if "terminal_reason" in item.report:
                add("terminal_reason", item.report["terminal_reason"], "agent_report")
            else:
                add("terminal_reason", item.recorder_reason, "recorder")
            if "infrastructure_failure" not in item.report:
                add(
                    "infrastructure_failure",
                    item.recorder_infrastructure_failure,
                    "recorder",
                )
            for metric, value in item.agent_log.items():
                if metric not in item.report:
                    add(metric, value, "agent_transcript")
            if item.upstream_retries is not None:
                add("upstream_retries_count", item.upstream_retries[0], "recorder")
                add("upstream_retry_pause_s", item.upstream_retries[1], "recorder")
            for key, metric in TURN_METRICS:
                add(metric, item.turn_facts[key], "recorder")
            if item.finished_at is None:
                continue
            window = (item.started_at, item.finished_at)
            overlapping = sum(
                other is not item
                and other.started_at < window[1]
                and (other.finished_at or other.started_at) > window[0]
                for other in included
            )
            add("overlapping_attempts_count", overlapping, "recorder")
            measured = resources.summarize(agent, window, run["model_digest"], in_flight)
            for metric in ATTEMPT_METRICS:
                add(metric, measured.get(metric), "samples")
            if item.duration_s:
                covered += min(measured.get("measured_s", 0), item.duration_s)
                spent += item.duration_s
    counted = [a for a in included if not interrupted(a)]
    cut = [a for a in included if interrupted(a)]
    rows.add("attempts_count", len(counted), "recorder")
    rows.add("attempts_interrupted_count", len(cut), "recorder")
    rows.add("interrupted_attempts_total_s", total_seconds(cut), "recorder")
    rows.add(
        "attempts_killed_count",
        sum(a.duration_source != "finish" for a in counted),
        "recorder",
    )
    rows.add("attempts_outside_sittings_count", len(every) - len(included), "recorder")
    total = total_seconds(counted)
    rows.add("agent_attempts_total_s", total, "recorder")
    if agent:
        active = round(sum(s.active_s for s in agent), 3)
        rows.add(
            "bench_wall_span_s",
            round(max(s.ended for s in agent) - agent[0].began, 3),
            "samples",
        )
        rows.add("bench_active_s", active, "samples")
        outside = max(active - total - total_seconds(cut), 0)
        rows.add("outside_attempts_s", round(outside, 3), "samples")
        rows.add("sittings_count", len(agent), "samples")
        rows.add(
            "interrupted_sittings_count", sum(s.interrupted for s in agent), "samples"
        )
        rows.add(
            "all_phases_span_s",
            round(max(s.ended for s in sittings) - sittings[0].began, 3),
            "samples",
        )
        if spent:
            rows.add("attempt_time_measured_fraction", covered / spent, "samples")
    for kind in ("score", "download"):
        phase = [s for s in sittings if s.kind == kind]
        if phase:
            rows.add(
                f"{kind}_phase_s",
                round(sum(s.active_s for s in phase), 3),
                "samples",
            )
    if found and found.score_s:
        rows.add("scoring_instances_total_s", round(found.total_s, 3), "scorer")
    if pulls:
        rows.add("image_pull_total_s", round(sum(pulls.values()), 3), "pull_times")
    add_resources(rows, inputs, sittings, agent, run, in_flight, pulled_peak)
    dates = [s.began for s in agent] or [min(a.started_at for a in included)]
    meta = {
        "run_date": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(min(dates))),
        "device_label": inputs.device_label or f"device-{fingerprint[:8]}",
        "device_fingerprint": fingerprint,
        "nanna_commit": run.get("commit"),
        "model": run.get("model"),
        "model_digest": run.get("model_digest"),
        "dataset_id": run.get("dataset_id"),
        "dataset_revision": run.get("dataset_revision"),
        "scorer_version": inputs.scorer_version if found else None,
    }
    return meta, rows, resources.series(agent)


def offset(moment, agent):
    return round(moment - agent[0].began, 3) if agent else None


def add_resources(rows, inputs, sittings, agent, run, in_flight, pulled_peak):
    digest = run.get("model_digest")
    measured = resources.summarize(
        agent, model_digest=digest, in_flight=in_flight
    )
    for metric, value in measured.items():
        if metric != "measured_s" and not metric.startswith("scorer_"):
            rows.add(metric, value, "samples")
    scoring = [s for s in sittings if s.kind != "agent"]
    found = resources.summarize(scoring, model_digest=digest)
    for metric in SCORER_METRICS:
        name = metric.replace("harness_", "tree_")
        name = name if name.startswith("scorer_") else f"scorer_{name}"
        rows.add(name, found.get(metric), "samples")
    storage = resources.storage_peaks(agent)
    for metric, value in storage.items():
        if not metric.startswith("scorer_"):
            rows.add(metric, value, "samples")
    images = [
        v
        for v in (
            resources.storage_peaks(sittings).get("scorer_images_peak_bytes"),
            pulled_peak,
        )
        if v is not None
    ]
    rows.add("scorer_images_peak_bytes", max(images) if images else None, "samples")
    model = None
    for sitting in agent:
        for tag in sitting.start.get("model_tags", []):
            if tag.get("digest") == digest:
                model = tag.get("size")
    rows.add("model_storage_bytes", model, "ollama")
    loaded, resident = False, resources.Peak()
    for sitting in agent:
        for item in sitting.samples:
            for entry in item.get("ollama") or []:
                if entry.get("digest") == digest:
                    loaded = True
                    resident.add(entry.get("size"))
    if agent:
        rows.add("model_observed_loaded", loaded, "ollama")
    rows.add("model_resident_peak_bytes", resident.value, "ollama")
    archived = [inputs.archive, *inputs.state_dirs]
    final = tree_size(archived)
    rows.add("archive_final_bytes", final, "export_host")
    rows.add(
        "transcript_final_bytes",
        tree_size([inputs.archive], sampler.TRANSCRIPTS),
        "export_host",
    )
    parts = (
        model,
        storage.get("binary_peak_bytes"),
        storage.get("workspace_peak_bytes"),
        final,
    )
    if all(p is not None for p in parts):
        total = sum(parts) + storage.get("agent_images_used_peak_bytes", 0)
        rows.add("developer_storage_bytes", total, "samples")


def export(inputs, directory):
    meta, rows, series = collect(inputs)
    return dataset.append(
        directory, inputs.run_id, meta, rows, series, inputs.allow_removal
    )
