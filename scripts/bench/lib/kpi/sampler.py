import dataclasses
import fnmatch
import json
import os
import subprocess
import time
import urllib.parse
import urllib.request
from pathlib import Path

import host as hosts

SCHEMA = 1
OLLAMA_TIMEOUT_S = 2
PODMAN_TIMEOUT_S = 30
UNKNOWN_RETRY_S = 60
ROLES = ("agent", "scorer", "unattributed", "other", "unknown")
CHECKOUT_VOLUME = "-work/_data"
AGENT_PATTERN = "nanna"
TRANSCRIPTS = ("transcript.jsonl", "agent_transcript.jsonl")
SCORER_IMAGE = "swebench/"
SCORER_NAME = "sweb."
DEFAULT_OLLAMA_CGROUP = "/sys/fs/cgroup/system.slice/ollama.service"


@dataclasses.dataclass
class Config:
    root_pid: int
    ollama_url: str = "http://127.0.0.1:11434"
    ollama_cgroup: Path = Path(DEFAULT_OLLAMA_CGROUP)
    model: str | None = None
    agent_bin: str | None = None
    agent_containers: tuple = ()
    workspaces: list = dataclasses.field(default_factory=list)
    archives: list = dataclasses.field(default_factory=list)
    container_listing: object = None
    image_listing: object = None
    storage_interval_s: float = 60.0


def podman_json(command, *args, formatted=True):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    result = subprocess.run(
        [*command, *args, *(["--format", "json"] if formatted else [])],
        capture_output=True,
        env=env,
        timeout=PODMAN_TIMEOUT_S,
        check=True,
    )
    return json.loads(result.stdout or b"[]") or []


def podman_containers(command):
    def listing():
        found = {
            entry["Id"]: {
                "name": (entry.get("Names") or [""])[0],
                "image": entry.get("Image") or "",
                "mounts": [],
            }
            for entry in podman_json(command, "ps", "-a", "--no-trunc")
        }
        if not found:
            return found
        try:
            details = podman_json(command, "inspect", *found)
        except (OSError, ValueError, subprocess.SubprocessError):
            return found
        for entry in details:
            if entry.get("Id") in found:
                found[entry["Id"]]["mounts"] = [
                    m["Source"] for m in entry.get("Mounts") or [] if m.get("Source")
                ]
        return found

    return listing


def podman_images(command):
    def listing():
        found = {}
        for number, entry in enumerate(podman_json(command, "images")):
            identifier = entry.get("Id")
            names = list(entry.get("Names") or [])
            if identifier:
                names.append(f"sha256:{identifier}")
            found[identifier or number] = {
                "names": names,
                "size": entry.get("Size") or 0,
            }
        return list(found.values())

    return listing


def disk_usage(paths, only=None):
    total, seen, measured = 0, set(), False
    queue = [str(p) for p in paths if os.path.isdir(p)]
    measured = bool(queue)
    while queue:
        try:
            entries = list(os.scandir(queue.pop()))
        except OSError:
            continue
        for entry in entries:
            try:
                if entry.is_dir(follow_symlinks=False):
                    queue.append(entry.path)
                    continue
                if only and not entry.name.startswith(only):
                    continue
                status = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            key = (status.st_dev, status.st_ino)
            if key not in seen:
                seen.add(key)
                total += status.st_blocks * 512
    return total if measured else None


class Sampler:
    def __init__(self, host, config):
        self.host = host
        self.config = config
        root = host.process(config.root_pid)
        self.root_start = root.start if root else None
        self.first = True
        self.known = {}
        self.tree_cpu = {"agent": 0.0, "harness": 0.0}
        self.container_info = {}
        self.container_asked = {}
        self.container_baseline = None
        self.container_seen = {}
        self.container_cpu = {role: 0.0 for role in ROLES}
        self.used_images = set()
        self.workspaces = {str(p) for p in config.workspaces}
        self.binaries = set()
        if config.agent_bin:
            self.binaries.add(str(Path(config.agent_bin).resolve()))

    def root_alive(self):
        return self.root_start is not None and self.host.alive(
            self.config.root_pid, self.root_start
        )

    def ollama(self, path):
        url = self.config.ollama_url.rstrip("/") + path
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(url, timeout=OLLAMA_TIMEOUT_S) as reply:
                return json.load(reply)
        except (OSError, ValueError):
            return None

    def is_agent(self, exe):
        if not exe:
            return False
        if self.config.agent_bin:
            return exe in self.binaries or exe == str(self.config.agent_bin)
        return os.path.basename(exe) == AGENT_PATTERN

    def tree(self):
        processes = self.host.processes()
        members = self.host.descendants(processes, self.config.root_pid)
        agent = set()
        for pid in members:
            exe = self.host.exe(pid)
            if self.is_agent(exe):
                self.binaries.add(exe)
                agent |= self.host.descendants(processes, pid)
                self.note_workspace(pid)
        return processes, members, agent

    def note_workspace(self, pid):
        argv = self.host.cmdline(pid)
        for flag, value in zip(argv, argv[1:]):
            if flag == "--work-dir":
                self.workspaces.add(value)

    def account_cpu(self, processes, members, agent):
        current = {}
        for pid in members:
            proc = processes[pid]
            parent = processes.get(proc.ppid)
            current[(pid, proc.start)] = {
                "own": proc.own_s,
                "child": proc.child_s,
                "group": "agent" if pid in agent else "harness",
                "parent": (parent.pid, parent.start) if parent else None,
            }
        reaped = {}
        for key, old in self.known.items():
            if key not in current:
                reaped.setdefault(old["parent"], []).append(old)
        for key, now in current.items():
            old = self.known.get(key)
            if old is None:
                old = now if self.first else {"own": 0.0, "child": 0.0}
            self.tree_cpu[now["group"]] += max(now["own"] - old["own"], 0)
            remaining = max(now["child"] - old["child"], 0)
            group = now["group"]
            for child in reaped.get(key, []):
                remaining -= min(child["own"] + child["child"], remaining)
                if child["group"] != now["group"]:
                    group = child["group"]
            self.tree_cpu[group] += remaining
        self.known = current

    def tree_sample(self, members, agent):
        groups = {}
        for group, pids in (("agent", agent), ("harness", members - agent)):
            rss, pss, complete = 0, 0, True
            for pid in pids:
                memory = self.host.memory(pid)
                rss += memory["rss"]
                complete = complete and memory["pss"] is not None
                pss += memory["rss"] if memory["pss"] is None else memory["pss"]
            groups[group] = {
                "procs": len(pids),
                "rss": rss,
                "pss": pss,
                "pss_complete": complete,
                "cpu_s": round(self.tree_cpu[group], 3),
            }
        return groups

    def server_sample(self, processes, members):
        stats = self.host.cgroup_stats(self.config.ollama_cgroup)
        if stats:
            pids, source = stats["pids"], "cgroup"
        else:
            pids = [
                p.pid
                for p in processes.values()
                if p.comm.startswith("ollama") and p.pid not in members
            ]
            source = "process" if pids else None
        rss = sum(self.host.memory(pid)["rss"] for pid in pids) if source else None
        cpu = stats["cpu_s"] if stats else None
        if source == "process":
            cpu = sum(processes[p].own_s + processes[p].child_s for p in pids)
        sample = {"source": source, "procs": len(pids), "rss": rss, "cpu_s": cpu}
        for key in ("memory", "anon", "file", "lifetime_peak"):
            sample[key] = stats[key] if stats else None
        return sample, pids

    def mounts_a_workspace(self, mounts):
        roots = [os.path.realpath(w) + os.sep for w in self.workspaces]
        return any(
            (os.path.realpath(source) + os.sep).startswith(root)
            for source in mounts
            for root in roots
        )

    def classify(self, cid):
        info = self.container_info.get(cid)
        if info is None:
            return "unknown"
        name, image = info["name"], info["image"]
        if SCORER_IMAGE in image or name.startswith(SCORER_NAME):
            return "scorer"
        named = any(fnmatch.fnmatch(name, p) for p in self.config.agent_containers)
        if named or self.mounts_a_workspace(info.get("mounts") or []):
            return "agent"
        matches = AGENT_PATTERN in name or AGENT_PATTERN in image
        if matches and cid not in self.container_baseline:
            return "unattributed"
        return "other"

    def identify(self, cids):
        now = time.monotonic()
        wanted = [
            cid
            for cid in cids
            if cid not in self.container_info
            and now - self.container_asked.get(cid, -UNKNOWN_RETRY_S)
            >= UNKNOWN_RETRY_S
        ]
        if not wanted or not self.config.container_listing:
            return
        for cid in wanted:
            self.container_asked[cid] = now
        try:
            self.container_info.update(self.config.container_listing())
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
            pass

    def container_sample(self):
        scopes = self.host.container_cgroups()
        if self.container_baseline is None:
            self.container_baseline = set(scopes)
        if any(cid not in self.container_baseline for cid in scopes) or (
            self.config.agent_containers and scopes
        ):
            self.identify(scopes)
        roles = {role: {"count": 0, "memory": 0} for role in ROLES}
        for cid, path in scopes.items():
            stats = self.host.cgroup_stats(path)
            if not stats:
                continue
            role = self.classify(cid)
            roles[role]["count"] += 1
            roles[role]["memory"] += stats["memory"]
            if role == "agent":
                self.used_images.add(self.container_info[cid]["image"])
                self.workspaces.update(
                    source
                    for source in self.container_info[cid].get("mounts") or []
                    if source.endswith(CHECKOUT_VOLUME)
                )
            usage = stats["cpu_s"] or 0
            before = self.container_seen.get(cid, usage if self.first else 0)
            self.container_cpu[role] += max(usage - before, 0)
            self.container_seen[cid] = usage
        for role, value in roles.items():
            value["cpu_s"] = round(self.container_cpu[role], 3)
        return roles

    def loaded_models(self):
        reply = self.ollama("/api/ps")
        if reply is None:
            return None
        keys = ("name", "digest", "size", "size_vram", "context_length")
        return [{k: m.get(k) for k in keys} for m in reply.get("models") or []]

    def device_sample(self):
        memory = self.host.meminfo()
        return {
            "cpu_busy_s": self.host.cpu_busy_s(),
            "mem_total": memory.get("MemTotal"),
            "mem_available": memory.get("MemAvailable"),
            "swap_used": memory.get("SwapTotal", 0) - memory.get("SwapFree", 0),
            "psi_cpu": self.host.pressure("cpu"),
            "psi_memory": self.host.pressure("memory"),
            "pswpout": self.host.swapped_out_pages(),
        }

    def sample(self):
        began, mono = time.time(), time.monotonic()
        processes, members, agent = self.tree()
        self.account_cpu(processes, members, agent)
        server, server_pids = self.server_sample(processes, members)
        port = urllib.parse.urlsplit(self.config.ollama_url).port or 11434
        foreign = self.host.foreign_clients(port, members | {os.getpid()})
        containers = self.container_sample()
        loaded = self.loaded_models()
        gpus = self.host.gpus()
        agent_gpu = self.host.process_gpu(sorted(agent))
        busy = [g["busy_percent"] for g in gpus if g["busy_percent"] is not None]
        gpu = {
            "model_kfd_vram": self.host.kfd_vram(server_pids)
            if server_pids
            else None,
            "agent_vram": agent_gpu["vram"],
            "agent_engine_s": agent_gpu["engine_s"],
            "device_busy_percent": max(busy) if busy else None,
            "device_vram_used": sum(g["vram_used"] or 0 for g in gpus)
            if gpus
            else None,
            "device_gtt_used": sum(g["gtt_used"] or 0 for g in gpus) if gpus else None,
        }
        sample = {
            "type": "sample",
            "t": round(began, 3),
            "mono": round(mono, 3),
            "device": self.device_sample(),
            "tree": self.tree_sample(members, agent),
            "server": server,
            "ollama": loaded,
            "foreign_clients": foreign,
            "containers": containers,
            "gpu": gpu,
            "sampler_cpu_s": round(time.process_time(), 3),
        }
        self.first = False
        return sample

    def storage(self):
        images = None
        if self.config.image_listing:
            try:
                images = self.config.image_listing()
            except (OSError, ValueError, KeyError, subprocess.SubprocessError):
                images = None
        sizes = dict.fromkeys(
            (
                "scorer_images_bytes",
                "agent_images_present_bytes",
                "agent_images_used_bytes",
            )
        )
        if images is not None:
            sizes = dict.fromkeys(sizes, 0)
            for image in images:
                names = image["names"]
                if any(SCORER_IMAGE in n for n in names):
                    sizes["scorer_images_bytes"] += image["size"]
                elif any(AGENT_PATTERN in n for n in names):
                    sizes["agent_images_present_bytes"] += image["size"]
                if self.used_images.intersection(names):
                    sizes["agent_images_used_bytes"] += image["size"]
        binaries = [os.stat(b).st_size for b in self.binaries if os.path.isfile(b)]
        return {
            "type": "storage",
            "t": round(time.time(), 3),
            "workspace_bytes": disk_usage(self.workspaces),
            "archive_bytes": disk_usage(self.config.archives),
            "transcript_bytes": disk_usage(self.config.archives, TRANSCRIPTS),
            "binary_bytes": max(binaries) if binaries else None,
            **sizes,
        }

    def start_event(self, kind, interval):
        facts = self.host.facts()
        tags = self.ollama("/api/tags") or {}
        version = self.ollama("/api/version") or {}
        return {
            "type": "start",
            "schema": SCHEMA,
            "kind": kind,
            "t": round(time.time(), 3),
            "mono": round(time.monotonic(), 3),
            "interval_s": interval,
            "hardware": facts,
            "fingerprint": hosts.fingerprint(facts),
            "kernel": self.host.kernel(),
            "gpu_detail": self.host.gpus(),
            "ollama_version": version.get("version"),
            "model": self.config.model,
            "model_tags": [
                {k: m.get(k) for k in ("name", "digest", "size")}
                for m in tags.get("models") or []
            ],
        }


def run(
    sampler, log, kind, interval, sleep=time.sleep, stop=lambda: False, ready=None
):
    log.append(sampler.start_event(kind, interval), sync=True)
    next_storage = time.monotonic()

    def take(final=False):
        nonlocal next_storage
        try:
            log.append(sampler.sample())
            if final or time.monotonic() >= next_storage:
                log.append(sampler.storage())
                next_storage = time.monotonic() + sampler.config.storage_interval_s
        except Exception as error:
            log.append(
                {"type": "error", "t": time.time(), "error": type(error).__name__}
            )

    take()
    if ready:
        ready()
    while sampler.root_alive() and not stop():
        sleep(interval)
        if sampler.root_alive() and not stop():
            take()
    reason = "sampler_signal" if stop() else "root_exited"
    take(final=True)
    log.append(
        {
            "type": "end",
            "t": round(time.time(), 3),
            "mono": round(time.monotonic(), 3),
            "reason": reason,
            "sampler_cpu_s": round(time.process_time(), 3),
        },
        sync=True,
    )
