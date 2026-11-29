import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PACKAGE))

HZ = 100
GIB = 1 << 30


class TempCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)


def write(path, text):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return path


class FakeMachine:
    def __init__(self, root):
        self.proc = Path(root) / "proc"
        self.sys = Path(root) / "sys"
        self.cgroup = self.sys / "fs" / "cgroup"
        self.proc.mkdir(parents=True)
        self.cgroup.mkdir(parents=True)
        self.host_stat(0, 0)
        self.meminfo(64 * GIB, 32 * GIB)
        write(self.proc / "cpuinfo", "processor\t: 0\nmodel name\t: Fake CPU 9000\n")

    def host(self):
        import host

        return host.Host(self.proc, self.sys, self.cgroup, hz=HZ, cpus=16, arch="x86_64")

    def host_stat(self, busy_s, idle_s):
        write(
            self.proc / "stat",
            f"cpu  {int(busy_s * HZ)} 0 0 {int(idle_s * HZ)} 0 0 0 0 0 0\n",
        )

    def meminfo(self, total, available, swap_total=0, swap_free=0):
        write(
            self.proc / "meminfo",
            f"MemTotal: {total >> 10} kB\nMemAvailable: {available >> 10} kB\n"
            f"SwapTotal: {swap_total >> 10} kB\nSwapFree: {swap_free >> 10} kB\n",
        )

    def process(
        self,
        pid,
        ppid,
        comm="p",
        start=1,
        own=0.0,
        children=0.0,
        rss=0,
        pss=None,
        exe=None,
        argv=(),
        state="S",
    ):
        base = self.proc / str(pid)
        base.mkdir(parents=True, exist_ok=True)
        fields = [state, ppid] + [0] * 9
        fields += [int(own * HZ), 0, int(children * HZ), 0]
        fields += [20, 0, 1, 0, start]
        write(base / "stat", f"{pid} ({comm}) " + " ".join(map(str, fields)) + "\n")
        write(base / "status", f"Name:\t{comm}\nVmRSS:\t{rss >> 10} kB\n")
        if pss is not None:
            write(base / "smaps_rollup", f"Rss: {rss >> 10} kB\nPss: {pss >> 10} kB\n")
        (base / "cmdline").write_bytes(b"".join(a.encode() + b"\0" for a in argv))
        link = base / "exe"
        if link.is_symlink():
            link.unlink()
        if exe:
            link.symlink_to(exe)

    def exit(self, pid):
        import shutil

        shutil.rmtree(self.proc / str(pid))

    def cgroup_dir(self, relative, memory=0, anon=0, file=0, cpu=0.0, procs=()):
        base = self.cgroup / relative
        write(base / "memory.current", f"{memory}\n")
        write(base / "memory.peak", f"{memory * 2}\n")
        write(base / "memory.stat", f"anon {anon}\nfile {file}\n")
        write(base / "cpu.stat", f"usage_usec {int(cpu * 1e6)}\n")
        write(base / "cgroup.procs", "".join(f"{p}\n" for p in procs))
        return base

    def gpu(self, vendor="0x1002", device="0x1114", busy=0, vram_used=0):
        base = self.sys / "class" / "drm" / "card1" / "device"
        write(base / "vendor", vendor + "\n")
        write(base / "device", device + "\n")
        write(base / "gpu_busy_percent", f"{busy}\n")
        write(base / "mem_info_vram_used", f"{vram_used}\n")
        write(base / "mem_info_vram_total", f"{8 * GIB}\n")
        write(base / "mem_info_gtt_used", "0\n")
        write(base / "mem_info_gtt_total", f"{27 * GIB}\n")
        connector = self.sys / "class" / "drm" / "card1-DP-1" / "device"
        connector.mkdir(parents=True, exist_ok=True)


class FakeOllama:
    def __init__(self, loaded=(), tags=()):
        self.loaded = list(loaded)
        self.tags = list(tags)
        self.requests = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                outer.requests.append(("GET", self.path))
                value = {
                    "/api/ps": {"models": outer.loaded},
                    "/api/tags": {"models": outer.tags},
                    "/api/version": {"version": "0.0-fake"},
                }.get(self.path, {})
                data = json.dumps(value).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                outer.requests.append(("POST", self.path))
                self.send_response(500)
                self.end_headers()

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def sample(
    t,
    agent_cpu=0.0,
    harness_cpu=0.0,
    server_cpu=0.0,
    device_cpu=0.0,
    agent_pss=0,
    server_memory=0,
    anon=0,
    containers=0,
    scorer=0,
    loaded=("d1",),
    foreign=0,
    agent_vram=0,
    model_vram=0,
    mono=None,
):
    role = {"count": 0, "memory": 0, "cpu_s": 0.0}
    return {
        "type": "sample",
        "t": t,
        "mono": t if mono is None else mono,
        "device": {
            "cpu_busy_s": device_cpu,
            "mem_total": 64 * GIB,
            "mem_available": 32 * GIB,
            "swap_used": 0,
        },
        "tree": {
            "agent": {
                "procs": 1,
                "pss": agent_pss,
                "rss": agent_pss,
                "cpu_s": agent_cpu,
            },
            "harness": {"procs": 1, "pss": 10, "rss": 10, "cpu_s": harness_cpu},
        },
        "server": {
            "source": "cgroup",
            "memory": server_memory,
            "anon": anon,
            "file": server_memory - anon,
            "rss": anon,
            "cpu_s": server_cpu,
        },
        "ollama": None
        if loaded is None
        else [
            {
                "digest": d,
                "name": d,
                "size": 11 * GIB,
                "size_vram": model_vram,
            }
            for d in loaded
        ],
        "foreign_clients": foreign,
        "containers": {
            "agent": {**role, "memory": containers},
            "scorer": {**role, "memory": scorer},
            "other": dict(role),
            "unknown": dict(role),
        },
        "gpu": {
            "model_kfd_vram": 0,
            "agent_vram": agent_vram,
            "agent_engine_s": 0.0,
            "device_busy_percent": 3,
            "device_vram_used": GIB,
        },
    }


FACTS = {
    "arch": "x86_64",
    "cpu_model": "Fake CPU 9000",
    "logical_cpus": 16,
    "memory_gib": 56,
    "gpus": ["1002:1114"],
}


def sitting(
    run_dir, name, samples, kind="agent", storage=(), facts=FACTS, end=True, model="m:1"
):
    import host

    events = [
        {
            "type": "start",
            "schema": 1,
            "kind": kind,
            "t": samples[0]["t"],
            "mono": samples[0]["mono"],
            "interval_s": 2.0,
            "hardware": facts,
            "fingerprint": host.fingerprint(facts),
            "kernel": "7.0-fake",
            "ollama_version": "0.0-fake",
            "model": model,
            "model_tags": [{"name": model, "digest": "d1", "size": 9 * GIB}],
        },
        *samples,
        *storage,
    ]
    if end:
        events.append(
            {
                "type": "end",
                "t": samples[-1]["t"],
                "mono": samples[-1]["mono"],
                "reason": "root_exited",
                "sampler_cpu_s": 0.5,
            }
        )
    path = Path(run_dir) / "sittings" / name / "samples.jsonl"
    write(path, "".join(json.dumps(e) + "\n" for e in events))
    return path


def jsonl(path, rows):
    return write(path, "".join(json.dumps(r) + "\n" for r in rows))


def attempt(
    archive,
    instance,
    started,
    wall,
    number=1,
    patch="diff --git a/x b/x\n",
    report=None,
    finish=True,
    requests=(),
    run_manifest="run.json",
    reason="agent_finished",
    exit_code=0,
):
    path = Path(archive) / instance / f"attempt-{number:03d}"
    write(
        path / "attempt.json",
        json.dumps(
            {
                "instance_id": instance,
                "started_at": started,
                "run_manifest": run_manifest,
                "model": "m:1",
                "argv": ["agent", "--work-dir", "/home/someone/secret-work"],
                "real_bin": "/home/someone/bin/nanna",
            }
        ),
    )
    events = []
    for seq, (begin, end) in enumerate(requests):
        events.append({"t": begin, "event": "request", "seq": seq})
        if end is not None:
            events.append({"t": end, "event": "response", "seq": seq})
    if not finish and not events:
        events.append({"t": started + wall, "event": "request", "seq": 0})
    jsonl(path / "transcript.jsonl", events)
    if finish:
        write(
            path / "finish.json",
            json.dumps(
                {
                    "exit_code": exit_code,
                    "wall_s": wall,
                    "finished_at": started + wall,
                    "terminal_reason": reason,
                }
            ),
        )
    if report is not None:
        write(path / "agent_report.json", json.dumps(report))
    if patch is not None:
        write(path / "patch.diff", patch)
    return path


def run_manifest(archive, name="run.json", **changes):
    value = {
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "source_dirty": False,
        "bench": "swe-bench-lite",
        "model": "m:1",
        "model_digest": "d1",
        "binary_sha256": "ab" * 32,
        "dataset_id": "SWE-bench/SWE-bench_Lite",
        "dataset_revision": "rev-lite",
        "ollama_version": "0.0-fake",
        "settings": {},
        **changes,
    }
    write(Path(archive) / name, json.dumps(value))
    return value


def manifests(root, lite=6, verified=8, overlap=3, pilot=3):
    out = Path(root) / "manifests"
    lite_ids = [f"r__r-{n}" for n in range(1, lite + 1)]
    verified_ids = lite_ids[:overlap] + [
        f"v__v-{n}" for n in range(1, verified - overlap + 1)
    ]
    for name, ids, dataset, revision in (
        ("lite", lite_ids, "SWE-bench/SWE-bench_Lite", "rev-lite"),
        ("verified", verified_ids, "SWE-bench/SWE-bench_Verified", "rev-verified"),
        (
            f"lite-pilot-{pilot}",
            lite_ids[:pilot],
            "SWE-bench/SWE-bench_Lite",
            "rev-lite",
        ),
    ):
        write(
            out / f"{name}.json",
            json.dumps(
                {
                    "name": f"swe-bench-{name}",
                    "count": len(ids),
                    "source": {"dataset_id": dataset, "dataset_revision": revision},
                    "instance_ids": ids,
                }
            ),
        )
    write(
        out / "lite-verified-overlap.json",
        json.dumps({"count": overlap, "instance_ids": lite_ids[:overlap]}),
    )
    return out


def scorer_run(
    root,
    run_id,
    resolved=(),
    unresolved=(),
    empty=(),
    error=(),
    model="nanna",
    patches=None,
    seconds=20,
    infra=(),
    ambiguous=(),
    hour=11,
):
    run = Path(root) / run_id
    everything = list(
        dict.fromkeys(
            [*resolved, *unresolved, *empty, *error, *infra, *ambiguous]
        )
    )
    write(
        run / f"{model}.{run_id}.json",
        json.dumps(
            {
                "schema_version": 2,
                "total_instances": len(everything),
                "submitted_ids": everything,
                "resolved_ids": list(resolved),
                "unresolved_ids": list(unresolved),
                "empty_patch_ids": list(empty),
                "error_ids": list(error),
                "infra_failure_ids": list(infra),
                "ambiguous_failure_ids": list(ambiguous),
            }
        ),
    )
    for instance in everything:
        logs = (
            run
            / "logs"
            / "run_evaluation"
            / run_id
            / model.replace("/", "__")
            / instance
        )
        text = (patches or {}).get(instance, "diff --git a/x b/x\n")
        write(logs / "patch.diff", text)
        write(
            logs / "run_instance.log",
            f"2026-11-28 {hour}:00:00,000 - INFO - start\nTraceback line\n"
            f"2026-11-28 {hour}:00:{seconds:02d},500 - INFO - removed\n",
        )
    return run


def harness_state(
    state_dir,
    instance,
    status="completed_diff",
    reason="agent_finished",
    patch="d\n",
    **counters,
):
    state_dir = Path(state_dir)
    write(
        state_dir / "state" / f"{instance}.json",
        json.dumps(
            {
                "schema_version": 2,
                "instance_id": instance,
                "status": status,
                "terminal_reason": reason,
                "diff_path": str(state_dir / "predictions" / f"{instance}.diff"),
                "agent_metrics": {"wall_secs": 3},
                **counters,
            }
        ),
    )
    if patch is not None:
        write(state_dir / "predictions" / f"{instance}.diff", patch)


DAY = 86400
EPOCH = 1_795_000_000


class Fixture:
    def __init__(
        self,
        root,
        run_id="run-1",
        day=0,
        bench="lite",
        ids=None,
        resolved=1,
        wall=60.0,
        memory=1.0,
        audit=True,
        scored=True,
        measured=True,
        facts=FACTS,
        loaded=("d1",),
    ):
        self.root = Path(root)
        self.run_id = run_id
        base = self.root / run_id
        self.data = self.root / "data"
        self.manifests = self.root / "manifests"
        if not self.manifests.is_dir():
            manifests(self.root)
        self.manifest = self.manifests / f"{bench}.json"
        known = json.loads(self.manifest.read_text())
        self.ids = known["instance_ids"] if ids is None else ids
        self.archive = base / "archive"
        self.state = base / "state"
        self.scorer = base / "scorer"
        start = EPOCH + day * DAY
        self.start = start
        run_manifest(
            self.archive, dataset_revision=known["source"]["dataset_revision"],
            dataset_id=known["source"]["dataset_id"],
        )
        samples = [sample(start, loaded=loaded)]
        clock = start + 10
        for index, instance in enumerate(self.ids):
            length = wall * (index + 1)
            attempt(
                self.archive,
                instance,
                clock,
                length,
                requests=[(clock + 1, clock + length - 1)],
                report={
                    "schema_version": 2,
                    "iterations": index + 2,
                    "terminal_reason": "completed",
                    "token_usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 10,
                        "total_tokens": 110,
                    },
                },
            )
            harness_state(self.state, instance, patch="diff --git a/x b/x\n")
            for step in (0.25, 0.75):
                moment = clock + length * step
                done = len(samples)
                samples.append(
                    sample(
                        moment,
                        agent_cpu=done * 2.0,
                        server_cpu=done * 50.0,
                        device_cpu=done * 53.0,
                        agent_pss=int(memory * GIB),
                        server_memory=int((19 + memory) * GIB),
                        anon=11 * GIB,
                        loaded=loaded,
                    )
                )
            clock += length + 10
        samples.append(
            sample(
                clock,
                agent_cpu=len(samples) * 2.0,
                server_cpu=len(samples) * 50.0,
                device_cpu=len(samples) * 53.0,
                loaded=loaded,
            )
        )
        if measured:
            storage = [
                {
                    "type": "storage",
                    "t": start + 5,
                    "workspace_bytes": int(memory * GIB / 2),
                    "archive_bytes": 1000,
                    "binary_bytes": 40_000_000,
                    "agent_images_used_bytes": 0,
                    "scorer_images_bytes": 3 * GIB,
                }
            ]
            sitting(
                self.data / "runs" / run_id,
                "s1",
                samples,
                storage=storage,
                facts=facts,
            )
        self.audit = None
        if scored:
            good = self.ids[:resolved]
            scorer_run(
                self.scorer, "full-000", resolved=good, unresolved=self.ids[resolved:]
            )
            if audit:
                flagged = {good[0]: ["patch_needs_review"]} if good else {}
                self.audit = write(
                    base / "audit.json",
                    json.dumps({"official_resolved": len(good), "flagged": flagged}),
                )

    def inputs(self, **changes):
        import export

        values = dict(
            data=self.data,
            run_id=self.run_id,
            archive=self.archive,
            manifest=self.manifest,
            manifests_dir=self.manifests,
            state_dirs=[self.state],
        )
        if self.scorer.is_dir():
            values.update(scorer_dirs=[self.scorer], scorer_version="swebench-5.0.2")
        if self.audit:
            values["audits"] = [self.audit]
        values.update(changes)
        return export.Inputs(**values)

    def export(self, dataset, **changes):
        import export

        return export.export(self.inputs(**changes), dataset)
