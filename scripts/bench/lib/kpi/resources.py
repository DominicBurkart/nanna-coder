import bisect
import dataclasses
from array import array
from collections.abc import Sequence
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


class Samples(Sequence):
    def __init__(self, path, offsets, times, chosen=None):
        self.path = path
        self.offsets = offsets
        self.times = times
        self.chosen = range(len(offsets)) if chosen is None else chosen

    def __len__(self):
        return len(self.chosen)

    def __getitem__(self, index):
        if isinstance(index, slice):
            chosen = self.chosen[index]
            return Samples(self.path, self.offsets, self.times, chosen)
        return next(store.scan(self.path, self.offsets[self.chosen[index]]))[1]

    def __iter__(self):
        if not self.chosen:
            return
        if self.chosen.step != 1:
            yield from (self[i] for i in range(len(self)))
            return
        number = self.chosen.start
        for offset, value in store.scan(self.path, self.offsets[number]):
            if offset != self.offsets[number]:
                continue
            yield value
            number += 1
            if number >= self.chosen.stop:
                return

    def position(self, moment_s, after):
        find = bisect.bisect_right if after else bisect.bisect_left
        low, high = self.chosen.start, self.chosen.stop
        return find(self.times, moment_s, low, high) - low


def load_sitting(path):
    start, storage, ended = None, [], False
    offsets, times = array("q"), array("d")
    for offset, event in store.scan(path):
        kind = event.get("type")
        if kind == "sample":
            offsets.append(offset)
            times.append(event["t"])
        elif kind == "storage":
            storage.append(event)
        elif kind == "end":
            ended = True
        elif kind == "start" and start is None:
            start = event
    if not start:
        return None
    samples = Samples(path, offsets, times)
    return Sitting(path.parent.name, start, samples, storage, not ended)


def load_sittings(run_dir):
    paths = Path(run_dir).glob("sittings/*/samples.jsonl")
    found = [sitting for path in paths if (sitting := load_sitting(path))]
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


def position(samples, moment_s, after):
    if isinstance(samples, Samples):
        return samples.position(moment_s, after)
    find = bisect.bisect_right if after else bisect.bisect_left
    return find(samples, moment_s, key=moment)


def inside(samples, window):
    if window is None:
        return samples
    low = position(samples, window[0], False)
    return samples[low : position(samples, window[1], True)]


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


def pairs(samples, window):
    first = 0
    if window:
        first = max(position(samples, window[0], True) - 1, 0)
    before = None
    for after in samples[first:]:
        if before is not None:
            yield before, after
        before = after


def used_between(before, after, window):
    if window and after["t"] <= window[0]:
        return None
    dt = after["mono"] - before["mono"]
    if dt <= 0:
        return None
    used = {}
    for name, path in COUNTERS.items():
        a, b = get(before, *path), get(after, *path)
        used[name] = None if a is None or b is None else max(b - a, 0)
    return dt, used


def intervals(sittings, window):
    for sitting in sittings:
        for before, after in pairs(sitting.samples, window):
            if window and before["t"] >= window[1]:
                break
            if found := used_between(before, after, window):
                yield before, after, *found


def background_core_s(used):
    if used["device_cpu_core_s"] is None:
        return None
    ours = sum(used[name] or 0 for name in OURS)
    return max(used["device_cpu_core_s"] - ours, 0)


class Share:
    def __init__(self):
        self.count = 0
        self.true = 0

    def add(self, flag):
        self.count += 1
        self.true += bool(flag)

    def value(self):
        return round(self.true / self.count, 4) if self.count else None


class Peak:
    def __init__(self):
        self.value = None

    def add(self, found):
        if found is not None and (self.value is None or found > self.value):
            self.value = found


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


class ModelGpu:
    def __init__(self, digest):
        self.digest = digest
        self.seen = Share()
        self.peaks = {
            name: Peak()
            for name in (
                "model_vram_peak_bytes",
                "model_kfd_vram_peak_bytes",
                "other_models_vram_peak_bytes",
            )
        }

    def add(self, item):
        own, kfd, others = self.peaks.values()
        entry = model_entry(item, self.digest)
        measured = bool(entry) and entry.get("size_vram") is not None
        self.seen.add(measured)
        if measured:
            own.add(entry["size_vram"])
            kfd.add(get(item, "gpu", "model_kfd_vram"))
        if self.digest:
            for model in item.get("ollama") or []:
                if model.get("digest") != self.digest:
                    others.add(model.get("size_vram"))

    def values(self):
        found = {}
        if self.digest:
            found["model_vram_observed_sample_fraction"] = self.seen.value()
        for name, peak in self.peaks.items():
            if peak.value is not None:
                found[name] = peak.value
        return found


def summarize(sittings, window=None, model_digest=None, in_flight=None):
    peaks = {name: Peak() for name in PEAKS}
    model = ModelGpu(model_digest)
    seen, listed, clients = Share(), Share(), Share()
    count = 0
    for sitting in sittings:
        for item in inside(sitting.samples, window):
            count += 1
            for name, read in PEAKS.items():
                peaks[name].add(read(item))
            model.add(item)
            seen.add(agent_seen(item))
            models = item.get("ollama")
            if models is not None:
                listed.add(any(m.get("digest") != model_digest for m in models))
            if (foreign := item.get("foreign_clients")) is not None:
                clients.add(foreign > 0)
    if not count:
        return {}
    values = {"samples": count}
    values.update(
        {name: peak.value for name, peak in peaks.items() if peak.value is not None}
    )
    values.update(model.values())
    gpus = [
        len(sitting.start["hardware"]["gpus"]) for sitting in sittings if sitting.start
    ]
    values["gpu_present_count"] = max(gpus)
    sums, spans = {}, {}
    background_sum, background_span, busy = 0.0, 0.0, Share()
    foreign_load = Share()
    measured = 0.0
    for before, after, dt, used in intervals(sittings, window):
        measured += dt
        for name, value in used.items():
            if value is not None:
                sums[name] = sums.get(name, 0) + value
                spans[name] = spans.get(name, 0) + dt
        other = background_core_s(used)
        if other is not None:
            background_sum += other
            background_span += dt
            busy.add(other / dt > BUSY_BACKGROUND_CORES)
        server = used["server_cpu_core_s"]
        if in_flight is not None and server is not None:
            asked = overlaps(in_flight, before["t"], after["t"])
            foreign_load.add(not asked and server / dt > BUSY_SERVER_CORES)
    values["measured_s"] = round(measured, 3)
    for name, value in sums.items():
        values[name] = round(value, 3)
        values[name.replace("_core_s", "_mean_cores")] = round(value / spans[name], 4)
    if busy.count:
        values["background_cpu_mean_cores"] = round(
            background_sum / background_span, 4
        )
        values["background_busy_sample_fraction"] = busy.value()
    if not seen.true:
        values = {k: v for k, v in values.items() if not k.startswith(AGENT_ONLY)}
    values["agent_observed_sample_fraction"] = seen.value()
    if foreign_load.count:
        values["foreign_server_load_fraction"] = foreign_load.value()
    if listed.count and model_digest:
        values["other_model_sample_fraction"] = listed.value()
    if clients.count:
        values["foreign_client_sample_fraction"] = clients.value()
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


def points(sittings):
    offset = 0.0
    for number, sitting in enumerate(sittings, 1):
        previous, began = None, None
        for item in sitting.samples:
            began = item["mono"] if began is None else began
            point = {
                "sitting": number,
                "kind": sitting.kind,
                "offset_s": offset + item["mono"] - began,
            }
            for column, peak in SERIES.items():
                point[column] = PEAKS[peak](item)
            found = None if previous is None else used_between(previous, item, None)
            for column, counter in (
                ("agent_cores", "agent_cpu_core_s"),
                ("server_cores", "server_cpu_core_s"),
                ("background_cores", None),
            ):
                point[column] = None
                if found:
                    dt, used = found
                    value = used[counter] if counter else background_core_s(used)
                    point[column] = None if value is None else round(value / dt, 3)
            previous = item
            yield point
        offset += sitting.active_s


def row_of(bucket):
    row = {k: bucket[0][k] for k in ("sitting", "kind")}
    row["offset_s"] = round(bucket[0]["offset_s"], 3)
    for column in list(bucket[0])[3:]:
        found = [p[column] for p in bucket if p[column] is not None]
        row[column] = max(found) if found else None
    return row


def series(sittings, limit=1000):
    total_points = sum(len(sitting.samples) for sitting in sittings)
    size = -(-total_points // limit) or 1
    rows, bucket = [], []
    for point in points(sittings):
        bucket.append(point)
        if len(bucket) == size:
            rows.append(row_of(bucket))
            bucket = []
    if bucket:
        rows.append(row_of(bucket))
    return rows
