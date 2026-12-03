import hashlib
import json
import os
import platform
import re
from collections import namedtuple
from pathlib import Path

Proc = namedtuple("Proc", "pid ppid start state comm own_s child_s")

MEMORY_STEP_GIB = 4
ENDED = ("Z", "X", "x")
CONTAINER_SCOPE = re.compile(r"libpod-([0-9a-f]{64})\.scope")
SOCKET = re.compile(r"socket:\[(\d+)\]")


def text(path):
    try:
        handle = os.open(path, os.O_RDONLY)
    except OSError:
        return None
    try:
        parts = []
        while part := os.read(handle, 65536):
            parts.append(part)
    except OSError:
        return None
    finally:
        os.close(handle)
    return b"".join(parts).decode(errors="replace")


def number(path):
    value = text(path)
    try:
        return int(value.strip())
    except (AttributeError, ValueError):
        return None


def keyed(content):
    found = {}
    for line in (content or "").splitlines():
        parts = line.replace(":", " ").split()
        if len(parts) >= 2 and parts[1].isdigit():
            scale = 1024 if parts[2:3] == ["kB"] else 1
            found[parts[0]] = int(parts[1]) * scale
    return found


def fingerprint(facts):
    canonical = json.dumps(facts, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode()).hexdigest()[:12]


class Host:
    def __init__(
        self,
        proc="/proc",
        sys="/sys",
        cgroup="/sys/fs/cgroup",
        hz=None,
        cpus=None,
        arch=None,
    ):
        self.proc = Path(proc)
        self.sys = Path(sys)
        self.cgroup = Path(cgroup)
        self.hz = hz or os.sysconf("SC_CLK_TCK")
        self.cpus = cpus or os.cpu_count()
        self.arch = arch or platform.machine()

    def process(self, pid):
        content = text(f"{self.proc}/{pid}/stat")
        if not content:
            return None
        try:
            head, tail = content.rsplit(")", 1)
            fields = tail.split()
            ticks = [int(value) for value in fields[11:15]]
            return Proc(
                int(pid),
                int(fields[1]),
                int(fields[19]),
                fields[0],
                head.split("(", 1)[1],
                (ticks[0] + ticks[1]) / self.hz,
                (ticks[2] + ticks[3]) / self.hz,
            )
        except (ValueError, IndexError):
            return None

    def processes(self):
        found = {}
        for name in os.listdir(self.proc):
            if name.isdigit() and (proc := self.process(name)):
                found[proc.pid] = proc
        return found

    def alive(self, pid, start):
        proc = self.process(pid)
        return bool(proc and proc.start == start and proc.state not in ENDED)

    def descendants(self, processes, root):
        children = {}
        for proc in processes.values():
            children.setdefault(proc.ppid, []).append(proc.pid)
        found, queue = set(), [root] if root in processes else []
        while queue:
            pid = queue.pop()
            if pid not in found:
                found.add(pid)
                queue.extend(children.get(pid, []))
        return found

    def memory(self, pid):
        status = keyed(text(self.proc / str(pid) / "status"))
        rollup = keyed(text(self.proc / str(pid) / "smaps_rollup"))
        return {"rss": status.get("VmRSS", 0), "pss": rollup.get("Pss")}

    def exe(self, pid):
        try:
            return os.readlink(self.proc / str(pid) / "exe").removesuffix(" (deleted)")
        except OSError:
            return None

    def cmdline(self, pid):
        content = text(self.proc / str(pid) / "cmdline")
        return content.split("\0")[:-1] if content else []

    def cpu_busy_s(self):
        content = text(self.proc / "stat")
        if not content:
            return None
        ticks = [int(value) for value in content.split("\n", 1)[0].split()[1:9]]
        return (sum(ticks) - ticks[3] - ticks[4]) / self.hz

    def meminfo(self):
        return keyed(text(self.proc / "meminfo"))

    def pressure(self, resource):
        match = re.search(
            r"^some avg10=([\d.]+)",
            text(self.proc / "pressure" / resource) or "",
            re.M,
        )
        return float(match.group(1)) if match else None

    def swapped_out_pages(self):
        return keyed(text(self.proc / "vmstat")).get("pswpout")

    def kernel(self):
        return (text(self.proc / "sys" / "kernel" / "osrelease") or "").strip() or None

    def cgroup_stats(self, path):
        path = Path(path)
        memory = number(path / "memory.current")
        if memory is None:
            return None
        detail = keyed(text(path / "memory.stat"))
        usage = keyed(text(path / "cpu.stat")).get("usage_usec")
        return {
            "memory": memory,
            "anon": detail.get("anon"),
            "file": detail.get("file"),
            "cpu_s": None if usage is None else usage / 1e6,
            "lifetime_peak": number(path / "memory.peak"),
            "pids": [int(p) for p in (text(path / "cgroup.procs") or "").split()],
        }

    def container_cgroups(self):
        found = {}
        for directory, names, _ in os.walk(self.cgroup):
            for name in list(names):
                if match := CONTAINER_SCOPE.fullmatch(name):
                    found[match.group(1)] = Path(directory) / name
                    names.remove(name)
        return found

    def gpus(self):
        found = []
        drm = self.sys / "class" / "drm"
        for card in sorted(drm.glob("card*")) if drm.is_dir() else []:
            if not re.fullmatch(r"card\d+", card.name):
                continue
            device = card / "device"
            vendor, model = text(device / "vendor"), text(device / "device")
            if not vendor or not model:
                continue
            found.append(
                {
                    "id": f"{vendor.strip()[2:]}:{model.strip()[2:]}",
                    "busy_percent": number(device / "gpu_busy_percent"),
                    "vram_used": number(device / "mem_info_vram_used"),
                    "vram_total": number(device / "mem_info_vram_total"),
                    "gtt_used": number(device / "mem_info_gtt_used"),
                    "gtt_total": number(device / "mem_info_gtt_total"),
                }
            )
        return found

    def process_gpu(self, pids):
        readable, clients = False, {}
        for pid in pids:
            directory = self.proc / str(pid) / "fdinfo"
            try:
                names = os.listdir(directory)
            except OSError:
                continue
            for name in names:
                content = text(directory / name)
                if content is None:
                    continue
                readable = True
                fields = dict(
                    line.split(":", 1) for line in content.splitlines() if ":" in line
                )
                if client := fields.get("drm-client-id"):
                    clients[(fields.get("drm-pdev"), client.strip())] = fields
        if not readable:
            return {"vram": None, "engine_s": None}
        vram, engine = 0, 0
        for fields in clients.values():
            memory = fields.get("drm-memory-vram") or fields.get("drm-total-vram")
            if memory:
                parts = memory.split()
                scale = {"KiB": 1 << 10, "MiB": 1 << 20}.get(parts[-1], 1)
                vram += int(parts[0]) * scale
            for key, value in fields.items():
                if key.startswith("drm-engine-") and value.strip().endswith("ns"):
                    engine += int(value.split()[0])
        return {"vram": vram, "engine_s": engine / 1e9}

    def kfd_vram(self, pids):
        base = self.sys / "class" / "kfd" / "kfd" / "proc"
        if not base.is_dir():
            return None
        total = 0
        for pid in pids:
            for entry in (base / str(pid)).glob("vram_*"):
                total += number(entry) or 0
        return total

    def socket_inodes(self, pids):
        found = set()
        for pid in pids:
            directory = self.proc / str(pid) / "fd"
            try:
                names = os.listdir(directory)
            except OSError:
                continue
            for name in names:
                try:
                    target = os.readlink(directory / name)
                except OSError:
                    continue
                if match := SOCKET.fullmatch(target):
                    found.add(match.group(1))
        return found

    def foreign_clients(self, port, own_pids):
        tables = [text(self.proc / "net" / name) for name in ("tcp", "tcp6")]
        if all(table is None for table in tables):
            return None
        own = self.socket_inodes(own_pids)
        count = 0
        for table in tables:
            for line in (table or "").splitlines()[1:]:
                fields = line.split()
                if len(fields) < 10 or fields[3] != "01":
                    continue
                if int(fields[2].rsplit(":", 1)[1], 16) == port:
                    count += fields[9] not in own
        return count

    def facts(self):
        match = re.search(
            r"^model name\s*:\s*(.+)$", text(self.proc / "cpuinfo") or "", re.M
        )
        total = self.meminfo().get("MemTotal", 0) / (1 << 30)
        return {
            "arch": self.arch,
            "cpu_model": match.group(1).strip() if match else "unknown",
            "logical_cpus": self.cpus,
            "memory_gib": round(total / MEMORY_STEP_GIB) * MEMORY_STEP_GIB,
            "gpus": sorted(gpu["id"] for gpu in self.gpus()),
        }
