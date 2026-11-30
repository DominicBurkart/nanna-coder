import csv
import hashlib
import io
import statistics
from pathlib import Path

import charts
import dataset
import svg3d
from runs import turns

ASSET_BASE = "/assets/nanna/imagery/"
RECENT = 12
RECENT_3D = 8
TIME_BUCKETS = 16
GIB = 1 << 30
EDGES_MIN = (0, 1, 2, 5, 10, 15, 20, 25, 30, 45, 60, 90, 120, 180)
BINS = [
    *(f"{low}-{high}" for low, high in zip(EDGES_MIN, EDGES_MIN[1:])),
    f"{EDGES_MIN[-1]}+",
]
KINDS = ("full", "pilot", "partial")
FAMILIES = {"lite": "Lite", "verified": "Verified"}
LIMITS = {
    "background_busy_sample_fraction": 0.10,
    "other_model_sample_fraction": 0.0,
    "foreign_server_load_fraction": 0.02,
    "foreign_client_sample_fraction": 0.10,
}
PARTLY_MEASURED = 0.9
SPLIT_BY_CONTAINER = {
    "agent_cpu_core_s": "agent_containers_cpu_core_s",
    "agent_cpu_mean_cores": "agent_containers_cpu_mean_cores",
}


class View:
    def __init__(self, run):
        self.run_id = run.run_id
        self.revision = run.revision
        self.meta = run.meta
        self.values, self.instances = {}, {}
        for row in run.rows:
            if row["scope"] == "run":
                self.values[row["metric"]] = row["value"]
            elif row["scope"] == "instance":
                found = self.instances.setdefault(row["instance_id"], {})
                found[row["metric"]] = row["value"]

    def get(self, metric, scale=1):
        value = self.values.get(metric)
        return None if value is None else float(value) / scale

    @property
    def limit(self):
        return self.values.get("turn_limit_count")

    def turns_used(self):
        return [
            int(values["turns_used_count"])
            for values in self.instances.values()
            if "turns_used_count" in values
            and values.get("infra_failed") != "1"
            and values.get("agent_reported_infra") != "1"
        ]

    def count(self, metric):
        value = self.values.get(metric)
        return "n/a" if value is None else value

    @property
    def kind(self):
        if self.values.get("instances_unaccounted") != "0":
            return "partial"
        tried = self.get("instances_attempted") + (
            self.get("instances_infra_failed") or 0
        )
        if tried < self.get("instances_bench_set"):
            return "partial"
        same = self.values["instances_bench_set"] == self.values["instances_dataset"]
        return "full" if same else "pilot"

    @property
    def contention(self):
        if self.get("samples") is None:
            return "unknown"
        over = any(
            (self.get(name) or 0) > limit for name, limit in LIMITS.items()
        )
        if over:
            return "contended"
        if (self.get("attempt_time_measured_fraction") or 0) < PARTLY_MEASURED:
            return "partly measured"
        return "quiet"

    def durations(self, measure):
        found = []
        for values in self.instances.values():
            if (
                values.get("infra_failed") == "1"
                or values.get("duration_lower_bound") != "0"
            ):
                continue
            value = values.get(f"{measure}_attempt_s" if measure == "final" else "total_attempts_s")
            if value is not None:
                found.append(float(value))
        return found


def histogram(seconds):
    counts = [0] * len(BINS)
    for value in seconds:
        counts[sum(value / 60 >= edge for edge in EDGES_MIN[1:])] += 1
    return counts


def percentile(values, share):
    ordered = sorted(values)
    return ordered[max(-(-len(ordered) * share // 100) - 1, 0)]


def run_labels(views):
    years = {v.meta["run_date"][:4] for v in views}
    start = 2 if len(years) > 1 else 5
    seen, labels = {}, []
    for view in views:
        day = view.meta["run_date"][start:10]
        seen[day] = seen.get(day, 0) + 1
        label = day if seen[day] == 1 else f"{day} #{seen[day]}"
        mark = {"contended": "*", "unknown": "?"}.get(view.contention, "")
        labels.append(label + mark)
    return labels


def cell(value, pattern="{:.2f}"):
    return "n/a" if value is None else pattern.format(value)


def table(header, rows):
    lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    lines += ["| " + " | ".join(row) + " |" for row in rows]
    return "\n".join(lines)


class Series:
    def __init__(self, key, views):
        self.family, self.bench_set, self.kind, self.revision = key
        self.views = views
        self.shown = views[-RECENT:]
        self.labels = dict(zip((v.run_id for v in views), run_labels(views)))
        if len({v.limit for v in views}) > 1:
            for view in views:
                self.labels[view.run_id] += f" L{view.limit or '?'}"
        self.tag = "" if self.kind == "full" else f"{self.kind.upper()} "
        self.name = f"SWE-bench {FAMILIES[self.family]}"

    def title(self, text):
        return f"{self.tag}{self.name}: {text}"

    def chart(self, title, axis, columns):
        usable = [v for v in self.shown if all(read(v) is not None for _, read in columns)]
        if not usable:
            return f"No data for {title}."
        out = charts.xychart(
            self.title(title),
            [self.labels[v.run_id] for v in usable],
            axis,
            [(kind, [read(v) for v in usable]) for kind, read in columns],
        )
        missing = [self.labels[v.run_id] for v in self.shown if v not in usable]
        if missing:
            out += f"\n\nOmitted for lack of a value: {', '.join(missing)}."
        return out


def metric(name, scale=1):
    return lambda view: agent_total(view, name, scale)


def agent_total(view, name, scale=1):
    value = view.get(name, scale)
    if name not in SPLIT_BY_CONTAINER:
        return value
    inside = view.get(SPLIT_BY_CONTAINER[name], scale)
    if value is None or inside is None:
        return inside if value is None else value
    return value + inside


def share(name, size):
    def read(view):
        resolved, total = view.get(name), view.get(size)
        return None if resolved is None or not total else 100 * resolved / total

    return read


def spread(share_of):
    def read(view):
        found = view.durations("total")
        if not found:
            return None
        if share_of == 50:
            return statistics.median(found) / 60
        return percentile(found, share_of) / 60

    return read


def split_chart(series):
    view = series.views[-1]
    subsets = (
        ("Lite", "resolved_lite_overlap", "instances_lite_overlap"),
        ("rest", "resolved_outside_lite", "instances_outside_lite"),
    )
    if view.get(subsets[0][1]) is None:
        return "No data for resolved by Lite overlap."
    return charts.xychart(
        series.title(f"resolved by Lite overlap, {series.labels[view.run_id]}"),
        [f"{name} {view.count(size)}" for name, _, size in subsets],
        "% of subset",
        [("bar", [share(found, size)(view) for _, found, size in subsets])],
    )


def heading(series):
    size = series.views[-1].values["instances_dataset"]
    chosen = series.views[-1].values["instances_bench_set"]
    revision = f"dataset revision `{series.revision[:8]}`"
    if series.kind == "full":
        return f"#### FULL runs: {series.name} ({size} instances), {revision}"
    if series.kind == "pilot":
        return (
            f"#### PILOT runs, not a benchmark score: `{series.bench_set}` "
            f"({chosen} of {size} {series.name} instances), {revision}"
        )
    return (
        f"#### PARTIAL or unscored runs, not a score: `{series.bench_set}` "
        f"({series.name}), {revision}"
    )


def score_tables(series):
    rows = []
    for view in series.views:
        resolved = view.values.get("instances_resolved")
        size = view.values["instances_dataset"]
        pct = view.get("score_pct")
        rows.append(
            [
                series.labels[view.run_id],
                f"`{view.run_id}`",
                f"`{view.meta['nanna_commit'][:10]}`",
                f"{view.meta['model']} `{view.meta['model_digest'][:8]}`",
                "not scored" if resolved is None else f"{resolved}/{size}",
                "n/a" if pct is None else charts.number(pct),
                view.count("instances_bench_set"),
                view.count("instances_attempted"),
                view.count("instances_infra_failed"),
                view.count("instances_agent_reported_infra"),
                view.count("instances_missing"),
                view.count("instances_scorer_error"),
                view.count("instances_scorer_infra_failure"),
                view.count("instances_scorer_ambiguous_failure"),
                view.count("instances_rescored"),
                view.values.get("instances_audit_flagged", "not audited"),
                view.contention,
                view.meta["scorer_version"] or "n/a",
            ]
        )
    header = [
        "label",
        "run",
        "nanna",
        "model",
        "resolved / dataset",
        "% of dataset",
        "bench set",
        "attempted",
        "infra failed",
        "agent-reported infra",
        "missing",
        "scorer errors",
        "scorer infra",
        "scorer ambiguous",
        "rescored",
        "audit flagged",
        "contention",
        "scorer",
    ]
    return table(header, rows)


def time_table(series):
    rows = []
    for view in series.views:
        found = view.durations("total")
        rows.append(
            [
                series.labels[view.run_id],
                cell(view.get("bench_wall_span_s", 3600)),
                cell(view.get("bench_active_s", 3600)),
                cell(view.get("agent_attempts_total_s", 3600)),
                cell(view.get("download_phase_s", 3600)),
                cell(view.get("image_pull_total_s", 3600)),
                cell(view.get("score_phase_s", 3600)),
                cell(statistics.median(found) / 60 if found else None, "{:.1f}"),
                cell(percentile(found, 90) / 60 if found else None, "{:.1f}"),
                str(len(found)),
                view.count("attempts_killed_count"),
                view.count("attempts_interrupted_count"),
                view.count("attempts_outside_sittings_count"),
                view.count("interrupted_sittings_count"),
            ]
        )
    header = [
        "label",
        "wall h",
        "active h",
        "in attempts h",
        "download phase h",
        "image pulls h",
        "scoring phase h",
        "median min",
        "p90 min",
        "instances timed",
        "killed attempts",
        "interrupted runs",
        "attempts outside sittings",
        "interrupted sittings",
    ]
    return table(header, rows)


def turn_table(series):
    def judged(view, group):
        resolved = view.values.get(f"instances_{group}_resolved")
        total = view.values.get(f"instances_{group}_judged")
        return "n/a" if resolved is None else f"{resolved}/{total}"

    rows = []
    for view in series.views:
        rows.append(
            [
                series.labels[view.run_id],
                view.count("turn_limit_count"),
                view.count("instances_turns_measured"),
                view.count("instances_hit_turn_limit"),
                cell(view.get("turn_limit_hit_share_pct"), "{:.1f}"),
                judged(view, "hit_turn_limit"),
                judged(view, "other"),
                view.count("instances_hit_turn_limit_empty_patch"),
                view.count("turns_used_min_count"),
                view.count("turns_used_median_count"),
                view.count("turns_used_p90_count"),
                view.count("turns_used_max_count"),
                view.count("instances_ended_by_time"),
            ]
        )
    header = [
        "label",
        "turn limit",
        "measured",
        "hit the limit",
        "hit %",
        "resolved / judged, hit",
        "resolved / judged, others",
        "hits with empty patch",
        "turns min",
        "turns median",
        "turns p90",
        "turns max",
        "ended by time",
    ]
    return table(header, rows)


def turn_distribution(series):
    for view in reversed(series.views):
        if used := view.turns_used():
            chart = charts.xychart(
                series.title(
                    f"turns used, {series.labels[view.run_id]}, "
                    f"turn limit {view.limit or 'unknown'}"
                ),
                list(turns.BINS),
                "instances",
                [("bar", turns.distribution(used))],
            )
            return chart + "\n\nThe x-axis is turns used per instance."
    return "No data for turns used."


def turn_section(series):
    return [
        "##### Turn limit",
        turn_table(series),
        series.chart(
            "instances hitting the turn limit",
            "% of measured",
            [("bar", metric("turn_limit_hit_share_pct"))],
        ),
        series.chart(
            "resolved share, hit the limit or not",
            "% of judged",
            [
                ("bar", metric("hit_resolved_share_pct")),
                ("line", metric("other_resolved_share_pct")),
            ],
        ),
        "orange bars: instances that hit the turn limit. lilac line: the others.",
        series.chart(
            "turns used over time",
            "turns",
            [
                ("bar", metric("turns_used_median_count")),
                ("line", metric("turns_used_p90_count")),
            ],
        ),
        "orange bars: median. lilac line: 90th percentile.",
        turn_distribution(series),
        series.chart(
            "instances ended by time",
            "instances",
            [("bar", metric("instances_ended_by_time"))],
        ),
    ]


def behaviour_table(series):
    columns = (
        ("model retries", "model_retries_count", None),
        ("retry wait h", "model_retry_pause_total_s", 3600),
        ("proxy retries", "upstream_retries_count", None),
        ("proxy wait h", "upstream_retry_pause_total_s", 3600),
        ("cut-off or empty replies", "truncated_replies_count", None),
        ("nudges", "nudges_count", None),
        ("agent transcripts", "agent_transcripts_count", None),
        ("harness infra failures", "harness_infra_failures_count", None),
        ("context overflow suspected", "instances_context_overflow_suspected", None),
        ("repeating calls", "instances_repeating_calls", None),
        ("model disconnects", "instances_model_disconnects", None),
        ("tool errors", "tool_errors_count", None),
        ("model retry limit", "limit_model_retries", None),
        ("connection retry limit", "limit_model_connection_retries", None),
    )
    rows = [
        [series.labels[view.run_id]]
        + [
            view.count(name) if scale is None else cell(view.get(name, scale))
            for _, name, scale in columns
        ]
        for view in series.views
    ]
    return table(["label", *(title for title, _, _ in columns)], rows)


def footprint_tables(series):
    memory, storage = [], []
    for view in series.views:
        label = series.labels[view.run_id]
        memory.append(
            [
                label,
                cell(view.get("agent_memory_peak_bytes", GIB), "{:.3f}"),
                cell(view.get("server_memory_peak_bytes", GIB)),
                cell(view.get("server_anon_peak_bytes", GIB)),
                cell(view.get("footprint_memory_peak_bytes", GIB)),
                cell(agent_total(view, "agent_cpu_core_s", 3600), "{:.3f}"),
                cell(view.get("server_cpu_core_s", 3600)),
                cell(agent_total(view, "agent_cpu_mean_cores")),
                cell(view.get("server_cpu_mean_cores")),
                cell(view.get("model_vram_peak_bytes", GIB)),
                cell(view.get("agent_vram_peak_bytes", GIB)),
            ]
        )
        storage.append(
            [
                label,
                cell(view.get("model_storage_bytes", GIB)),
                cell(view.get("binary_peak_bytes", GIB), "{:.3f}"),
                cell(view.get("agent_images_used_peak_bytes", GIB)),
                cell(view.get("workspace_peak_bytes", GIB), "{:.3f}"),
                cell(view.get("transcript_final_bytes", GIB), "{:.3f}"),
                cell(view.get("archive_final_bytes", GIB), "{:.3f}"),
                cell(view.get("developer_storage_bytes", GIB)),
                cell(view.get("scorer_images_peak_bytes", GIB)),
            ]
        )
    return "\n\n".join(
        [
            table(
                [
                    "label",
                    "agent peak GiB",
                    "model server peak GiB",
                    "of which anonymous GiB",
                    "combined peak GiB",
                    "agent core-h",
                    "server core-h",
                    "agent mean cores",
                    "server mean cores",
                    "model VRAM GiB",
                    "agent VRAM GiB",
                ],
                memory,
            ),
            table(
                [
                    "label",
                    "model GiB",
                    "binary GiB",
                    "agent images GiB",
                    "peak workspace GiB",
                    "transcripts GiB",
                    "archive GiB",
                    "developer total GiB",
                    "scorer images GiB",
                ],
                storage,
            ),
        ]
    )


def gpu_note(series):
    view = series.views[-1]
    gpus = view.values.get("hardware_gpus") or "none"
    parts = [f"GPU present: {gpus}."]
    for who, name, evidence in (
        (
            "model server",
            "model_vram_peak_bytes",
            "the bench model's own `size_vram` in ollama `/api/ps`",
        ),
        ("agent", "agent_vram_peak_bytes", "DRM `fdinfo` of the agent's processes"),
    ):
        found = [p for v in series.views if (p := v.get(name)) is not None]
        if not found:
            parts.append(f"{who} VRAM: no data, so unknown, not zero.")
            continue
        parts.append(
            f"{who} VRAM: largest peak {charts.number(max(found) / GIB)} GiB over "
            f"{len(found)} of {len(series.views)} runs, from {evidence}."
        )
    parts.append(
        "Device-wide GPU counters include the desktop and are not attributed."
    )
    return " ".join(parts)


def curve(directory, series):
    view = series.views[-1]
    path = dataset.series_path(directory, view.run_id, view.revision)
    if not path.is_file():
        return f"No data for memory over time of run `{view.run_id}`."
    with open(path, newline="") as handle:
        points = [
            r
            for r in csv.DictReader(handle)
            if r["footprint_memory_bytes"] and r["agent_pss_bytes"]
        ]
    if len(points) < 2:
        return f"No data for memory over time of run `{view.run_id}`."
    size = -(-len(points) // TIME_BUCKETS)
    buckets = [points[i : i + size] for i in range(0, len(points), size)]
    labels, seen = [], {}
    series_hours = float(points[-1]["offset_s"]) / 3600
    for bucket in buckets:
        elapsed = float(bucket[0]["offset_s"]) / 3600
        hours = f"{elapsed:.0f}h" if series_hours >= 20 else f"{elapsed:.1f}h"
        seen[hours] = seen.get(hours, 0) + 1
        labels.append(hours if seen[hours] == 1 else f"{hours} #{seen[hours]}")
    columns = [
        ("line", [max(float(p[c]) for p in b) / GIB for b in buckets])
        for c in ("footprint_memory_bytes", "agent_pss_bytes")
    ]
    chart = charts.xychart(
        series.title(f"memory over time, {series.labels[view.run_id]}"),
        labels,
        "GiB",
        columns,
    )
    return chart + (
        "\n\norange line: agent plus model server. lilac line: agent processes only. "
        "The x-axis is active time."
    )


def figure(directory, out, device, series, base):
    rows = [
        (series.labels[v.run_id], histogram(v.durations("total")))
        for v in series.views[-RECENT_3D:]
        if v.durations("total")
    ]
    if not rows:
        return ["No data for instance durations."]
    key = f"{series.bench_set}\n{series.revision}"
    digest = hashlib.sha256(key.encode()).hexdigest()[:6]
    name = (
        f"swebench-duration-3d-{device[:8]}-{series.family}-{series.kind}-{digest}.svg"
    )
    subtitle = (
        "Total over attempts, download and scoring excluded. Oldest run at the back, "
        f"newest in front and numbered. Runs shown: {len(rows)}."
    )
    (out / name).write_text(
        svg3d.histogram(
            series.title("instance durations by run"), subtitle, BINS, rows
        )
    )
    latest_label, latest_counts = rows[-1]
    return [
        f"![{series.title('3D histogram of instance durations by run')}]({base}{name})",
        charts.xychart(
            series.title(f"duration histogram, {latest_label}"),
            BINS,
            "instances",
            [("bar", latest_counts)],
        ),
        "The x-axis is minutes per instance.",
    ]


def section(directory, out, device, series, base):
    shown = f"newest {len(series.shown)} of {len(series.views)}"
    parts = [heading(series), score_tables(series)]
    if len(series.views) > RECENT:
        parts.append(f"Charts show the {shown} runs; tables show all.")
    if series.kind != "partial":
        size = series.views[-1].values["instances_dataset"]
        parts.append(
            series.chart(
                f"resolved, % of {size}", "%", [("bar", metric("score_pct"))]
            )
        )
        if series.family == "verified":
            columns = [
                ("bar", share("resolved_lite_overlap", "instances_lite_overlap")),
                ("line", share("resolved_outside_lite", "instances_outside_lite")),
            ]
            if len(series.shown) < 2:
                parts.append(split_chart(series))
                parts.append(
                    "Lite: instances also in Lite. rest: instances only in Verified."
                )
            else:
                parts.append(
                    series.chart("resolved by Lite overlap", "% of subset", columns)
                )
                parts.append(
                    "orange bars: instances also in Lite. lilac line: the rest."
                )
    parts += ["##### Durations", time_table(series)]
    parts.append(
        series.chart(
            "active hours to run", "hours", [("bar", metric("bench_active_s", 3600))]
        )
    )
    if sum(bool(v.durations("total")) for v in series.shown) >= 2:
        parts.append(
            series.chart(
                "instance minutes over time",
                "minutes",
                [("line", spread(50)), ("line", spread(90))],
            )
        )
        parts.append("orange line: median. lilac line: 90th percentile.")
    parts += figure(directory, out, device, series, base)
    parts += turn_section(series)
    parts += ["##### Agent behaviour", behaviour_table(series)]
    parts += ["##### Developer footprint", footprint_tables(series)]
    for title, axis, name, scale in (
        ("peak agent memory", "GiB", "agent_memory_peak_bytes", GIB),
        ("peak model server memory", "GiB", "server_memory_peak_bytes", GIB),
        ("agent CPU", "core-hours", "agent_cpu_core_s", 3600),
        ("model server CPU", "core-hours", "server_cpu_core_s", 3600),
        ("developer storage", "GiB", "developer_storage_bytes", GIB),
    ):
        parts.append(series.chart(title, axis, [("bar", metric(name, scale))]))
    if any((v.get("model_vram_peak_bytes") or 0) > 0 for v in series.shown):
        parts.append(
            series.chart(
                "peak model VRAM",
                "GiB",
                [("bar", metric("model_vram_peak_bytes", GIB))],
            )
        )
    parts += [gpu_note(series), curve(directory, series)]
    return parts


def histogram_rows(views):
    out = io.StringIO()
    columns = (
        "device_fingerprint",
        "bench",
        "bench_set",
        "run_kind",
        "dataset_revision",
        "run_id",
        "run_date",
        "measure",
        "bin_low_s",
        "bin_high_s",
        "instances",
    )
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(columns)
    for view in views:
        for measure in ("final", "total"):
            counts = histogram(view.durations(measure))
            highs = [*(e * 60 for e in EDGES_MIN[1:]), ""]
            for low, high, count in zip(EDGES_MIN, highs, counts):
                writer.writerow(
                    (
                        view.meta["device_fingerprint"],
                        view.values["bench"],
                        view.values["bench_set"],
                        view.kind,
                        view.meta["dataset_revision"],
                        view.run_id,
                        view.meta["run_date"],
                        measure,
                        low * 60,
                        high,
                        count,
                    )
                )
    return out.getvalue()


def render(directory, out, asset_base=ASSET_BASE):
    runs = dataset.load(directory)
    if not runs:
        raise ValueError("the dataset has no complete export")
    views = sorted(map(View, runs.values()), key=lambda v: (v.meta["run_date"], v.run_id))
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    parts = [
        "## SWE-bench development KPIs",
        "Runs are compared only on the same device (hardware fingerprint). A score is "
        "resolved instances over the whole dataset, from the official scorer; the "
        "scorer can be spoofed, so audit flags are shown beside it and an unflagged "
        "result is not proof. A label ending in `*` marks a contended run (other CPU "
        "load, other models or other clients of the model server), `?` one without "
        "resource samples. Memory and CPU peaks are sampled, so short spikes can be "
        "missed. The model server figures cover the whole service. The chart renderer "
        "draws a short stub for a value of 0.",
    ]
    devices = {}
    for view in views:
        devices.setdefault(view.meta["device_fingerprint"], []).append(view)
    for device, mine in devices.items():
        latest = mine[-1]
        values = latest.values
        parts.append(f"### Device {latest.meta['device_label']}")
        parts.append(
            f"{values.get('hardware_cpu_model')}, "
            f"{values.get('hardware_logical_cpus')} logical CPUs, "
            f"{values.get('hardware_memory_gib')} GiB memory, fingerprint `{device}`."
        )
        grouped = {}
        for view in mine:
            key = (
                view.values["bench"],
                view.values["bench_set"],
                view.kind,
                view.meta["dataset_revision"],
            )
            grouped.setdefault(key, []).append(view)
        for key in sorted(grouped, key=lambda k: (KINDS.index(k[2]), k)):
            series = Series(key, grouped[key])
            parts += section(directory, out, device, series, asset_base)
    markdown = "\n\n".join(parts) + "\n"
    dataset.guard(markdown.split("\n"), cells=False)
    (out / "section.md").write_text(markdown)
    (out / "duration-histogram.csv").write_text(histogram_rows(views))
    return sorted(out.iterdir())
