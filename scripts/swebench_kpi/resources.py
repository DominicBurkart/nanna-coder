import bisect
import dataclasses
from operator import itemgetter
from pathlib import Path

import store

BUSY_BACKGROUND_CORES = 2.0
BUSY_SERVER_CORES = 1.0
REQUEST_SLACK_S = 1.0


@dataclasses.dataclass
class Sitting:
    name: str
    start: dict
    samples: list
    storage: list
    interrupted: bool

    @property
    def kind(self):
        return self.start["kind"]

    @property
    def began(self):
        return self.start["t"]

    @property
    def ended(self):
        return self.samples[-1]["t"] if self.samples else self.began

    @property
    def active_s(self):
        if not self.samples:
            return 0
        return round(self.samples[-1]["mono"] - self.samples[0]["mono"], 3)


def load_sittings(run_dir):
    found = []
    for path in Path(run_dir).glob("sittings/*/samples.jsonl"):
        events = store.read(path)
        start = next((e for e in events if e.get("type") == "start"), None)
        if not start:
            continue
        found.append(
            Sitting(
                path.parent.name,
                start,
                [e for e in events if e.get("type") == "sample"],
                [e for e in events if e.get("type") == "storage"],
                not any(e.get("type") == "end" for e in events),
            )
        )
    return sorted(found, key=lambda s: (s.began, s.name))


def get(record, *path):
    for key in path:
        record = None if record is None else record.get(key)
    return record


def total(*values):
    return None if any(v is None for v in values) else sum(values)


def agent_memory(item):
    return total(
        get(item, "tree", "agent", "pss"),
        get(item, "containers", "agent", "memory"),
    )


def footprint(item, kind):
    server = get(item, "server", kind)
    if server is None and kind == "memory":
        server = get(item, "server", "rss")
    return total(agent_memory(item), server)


PEAKS = {
    "agent_tree_pss_peak_bytes": lambda s: get(s, "tree", "agent", "pss"),
    "agent_tree_rss_peak_bytes": lambda s: get(s, "tree", "agent", "rss"),
    "agent_containers_memory_peak_bytes": lambda s: get(
        s, "containers", "agent", "memory"
    ),
    "agent_memory_peak_bytes": agent_memory,
    "unattributed_nanna_containers_memory_peak_bytes": lambda s: get(
        s, "containers", "unattributed", "memory"
    ),
    "harness_pss_peak_bytes": lambda s: get(s, "tree", "harness", "pss"),
    "scorer_containers_memory_peak_bytes": lambda s: get(
        s, "containers", "scorer", "memory"
    ),
    "server_memory_peak_bytes": lambda s: get(s, "server", "memory"),
    "server_anon_peak_bytes": lambda s: get(s, "server", "anon"),
    "server_file_peak_bytes": lambda s: get(s, "server", "file"),
    "server_rss_peak_bytes": lambda s: get(s, "server", "rss"),
    "footprint_memory_peak_bytes": lambda s: footprint(s, "memory"),
    "footprint_anon_memory_peak_bytes": lambda s: footprint(s, "anon"),
    "device_memory_used_peak_bytes": lambda s: None
    if get(s, "device", "mem_available") is None
    else s["device"]["mem_total"] - s["device"]["mem_available"],
    "device_swap_used_peak_bytes": lambda s: get(s, "device", "swap_used"),
    "agent_vram_peak_bytes": lambda s: get(s, "gpu", "agent_vram"),
    "agent_gpu_engine_s": lambda s: get(s, "gpu", "agent_engine_s"),
    "device_gpu_busy_peak_percent": lambda s: get(s, "gpu", "device_busy_percent"),
    "device_vram_used_peak_bytes": lambda s: get(s, "gpu", "device_vram_used"),
}

COUNTERS = {
    "agent_cpu_core_s": ("tree", "agent", "cpu_s"),
    "harness_cpu_core_s": ("tree", "harness", "cpu_s"),
    "agent_containers_cpu_core_s": ("containers", "agent", "cpu_s"),
    "server_cpu_core_s": ("server", "cpu_s"),
    "scorer_containers_cpu_core_s": ("containers", "scorer", "cpu_s"),
    "device_cpu_core_s": ("device", "cpu_busy_s"),
}

OURS = (
    "agent_cpu_core_s",
    "harness_cpu_core_s",
    "agent_containers_cpu_core_s",
    "server_cpu_core_s",
)


def moment(item):
    return item["t"]


def inside(samples, window):
    if window is None:
        return samples
    low = bisect.bisect_left(samples, window[0], key=moment)
    high = bisect.bisect_right(samples, window[1], key=moment)
    return samples[low:high]


def merged(pairs):
    out = []
    for start, end in sorted(pairs):
        if out and start <= out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], end))
        else:
            out.append((start, end))
    return out


def overlaps(requests, start, end):
    first = bisect.bisect_right(requests, start - REQUEST_SLACK_S, key=itemgetter(1))
    return first < len(requests) and requests[first][0] - REQUEST_SLACK_S < end


def intervals(sittings, window):
    for sitting in sittings:
        samples = sitting.samples
        first = 0
        if window:
            first = max(bisect.bisect_right(samples, window[0], key=moment) - 1, 0)
        for index in range(first, len(samples) - 1):
            before, after = samples[index], samples[index + 1]
            if window and before["t"] >= window[1]:
                break
            if window and after["t"] <= window[0]:
                continue
            dt = after["mono"] - before["mono"]
            if dt <= 0:
                continue
            used = {}
            for name, path in COUNTERS.items():
                a, b = get(before, *path), get(after, *path)
                used[name] = None if a is None or b is None else max(b - a, 0)
            yield before, after, dt, used


def background_core_s(used):
    if used["device_cpu_core_s"] is None:
        return None
    ours = sum(used[name] or 0 for name in OURS)
    return max(used["device_cpu_core_s"] - ours, 0)


def fraction(flags):
    return round(sum(flags) / len(flags), 4) if flags else None


AGENT_ONLY = ("agent_", "footprint_")


def agent_seen(item):
    return bool(
        get(item, "tree", "agent", "procs")
        or get(item, "containers", "agent", "count")
    )


def model_entry(item, digest):
    return next(
        (m for m in item.get("ollama") or [] if digest and m.get("digest") == digest),
        None,
    )


def model_gpu(samples, digest):
    own, kfd, others = [], [], []
    for item in samples:
        entry = model_entry(item, digest)
        if entry and entry.get("size_vram") is not None:
            own.append(entry["size_vram"])
            if get(item, "gpu", "model_kfd_vram") is not None:
                kfd.append(item["gpu"]["model_kfd_vram"])
        others += [
            m["size_vram"]
            for m in item.get("ollama") or []
            if m.get("digest") != digest and m.get("size_vram") is not None
        ]
    found = {}
    if digest:
        found["model_vram_observed_sample_fraction"] = round(
            len(own) / len(samples), 4
        )
    for name, values in (
        ("model_vram_peak_bytes", own),
        ("model_kfd_vram_peak_bytes", kfd),
        ("other_models_vram_peak_bytes", others if digest else []),
    ):
        if values:
            found[name] = max(values)
    return found


def summarize(sittings, window=None, model_digest=None, in_flight=None):
    samples = [s for sitting in sittings for s in inside(sitting.samples, window)]
    if not samples:
        return {}
    values = {"samples": len(samples)}
    for name, read in PEAKS.items():
        found = [v for s in samples if (v := read(s)) is not None]
        if found:
            values[name] = max(found)
    values.update(model_gpu(samples, model_digest))
    gpus = [
        len(sitting.start["hardware"]["gpus"]) for sitting in sittings if sitting.start
    ]
    values["gpu_present_count"] = max(gpus)
    sums, spans, background, foreign_load = {}, {}, [], []
    measured = 0.0
    for before, after, dt, used in intervals(sittings, window):
        measured += dt
        for name, value in used.items():
            if value is not None:
                sums[name] = sums.get(name, 0) + value
                spans[name] = spans.get(name, 0) + dt
        other = background_core_s(used)
        if other is not None:
            background.append((other, dt))
        server = used["server_cpu_core_s"]
        if in_flight is not None and server is not None:
            asked = overlaps(in_flight, before["t"], after["t"])
            foreign_load.append(not asked and server / dt > BUSY_SERVER_CORES)
    values["measured_s"] = round(measured, 3)
    for name, value in sums.items():
        values[name] = round(value, 3)
        values[name.replace("_core_s", "_mean_cores")] = round(value / spans[name], 4)
    if background:
        span = sum(dt for _, dt in background)
        values["background_cpu_mean_cores"] = round(
            sum(v for v, _ in background) / span, 4
        )
        values["background_busy_sample_fraction"] = fraction(
            [v / dt > BUSY_BACKGROUND_CORES for v, dt in background]
        )
    seen = [agent_seen(s) for s in samples]
    if not any(seen):
        values = {k: v for k, v in values.items() if not k.startswith(AGENT_ONLY)}
    values["agent_observed_sample_fraction"] = fraction(seen)
    if foreign_load:
        values["foreign_server_load_fraction"] = fraction(foreign_load)
    listed = [s["ollama"] for s in samples if s.get("ollama") is not None]
    if listed and model_digest:
        values["other_model_sample_fraction"] = fraction(
            [any(m.get("digest") != model_digest for m in models) for models in listed]
        )
    clients = [
        s["foreign_clients"] for s in samples if s.get("foreign_clients") is not None
    ]
    if clients:
        values["foreign_client_sample_fraction"] = fraction([c > 0 for c in clients])
    return values


STORAGE = (
    "workspace_bytes",
    "archive_bytes",
    "transcript_bytes",
    "binary_bytes",
    "scorer_images_bytes",
    "agent_images_present_bytes",
    "agent_images_used_bytes",
)


def storage_peaks(sittings):
    peaks = {}
    for sitting in sittings:
        for event in sitting.storage:
            for name in STORAGE:
                if event.get(name) is not None:
                    key = name.replace("_bytes", "_peak_bytes")
                    peaks[key] = max(peaks.get(key, 0), event[name])
    return peaks


SERIES = {
    "agent_pss_bytes": "agent_tree_pss_peak_bytes",
    "agent_containers_bytes": "agent_containers_memory_peak_bytes",
    "server_memory_bytes": "server_memory_peak_bytes",
    "server_anon_bytes": "server_anon_peak_bytes",
    "footprint_memory_bytes": "footprint_memory_peak_bytes",
}


def series(sittings, limit=1000):
    points, offset = [], 0.0
    for number, sitting in enumerate(sittings, 1):
        previous = None
        for item in sitting.samples:
            point = {
                "sitting": number,
                "kind": sitting.kind,
                "offset_s": offset + item["mono"] - sitting.samples[0]["mono"],
            }
            for column, peak in SERIES.items():
                point[column] = PEAKS[peak](item)
            for column, counter in (
                ("agent_cores", "agent_cpu_core_s"),
                ("server_cores", "server_cpu_core_s"),
                ("background_cores", None),
            ):
                point[column] = None
                if previous is None:
                    continue
                pair = dataclasses.replace(sitting, samples=[previous, item])
                for _, _, dt, used in intervals([pair], None):
                    value = used[counter] if counter else background_core_s(used)
                    point[column] = None if value is None else round(value / dt, 3)
            previous = item
            points.append(point)
        offset += sitting.active_s
    size = -(-len(points) // limit) or 1
    rows = []
    for start in range(0, len(points), size):
        bucket = points[start : start + size]
        row = {k: bucket[0][k] for k in ("sitting", "kind")}
        row["offset_s"] = round(bucket[0]["offset_s"], 3)
        for column in list(bucket[0])[3:]:
            found = [p[column] for p in bucket if p[column] is not None]
            row[column] = max(found) if found else None
        rows.append(row)
    return rows
