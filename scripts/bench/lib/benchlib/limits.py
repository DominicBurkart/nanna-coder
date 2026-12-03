import os
import re
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation
from pathlib import Path

CGROUP_ROOT = Path("/sys/fs/cgroup")
PERIOD_US = 100000
PAGE = 4096
TOLERANCE = 0.01
CPU_PERCENT_ENV = "BENCH_CPU_PERCENT"
MEM_PERCENT_ENV = "BENCH_MEM_PERCENT"
CPUSET_ENV = "BENCH_CPUSET"
SEED_ENV = "BENCH_SEED"
THREADS_ENV = "BENCH_THREADS"
CPUSET_PATTERN = re.compile(r"^\d+(-\d+)?(,\d+(-\d+)?)*$")


class LimitError(Exception):
    pass


def percent(text, name):
    try:
        value = Decimal(str(text).strip())
    except InvalidOperation:
        raise LimitError(f"{name} must be a number, got {text!r}") from None
    if not value.is_finite() or value <= 0 or value > 100:
        raise LimitError(f"{name} must be above 0 and at most 100, got {text!r}")
    return value


def positive_int(text, name):
    try:
        value = int(str(text).strip())
    except ValueError:
        raise LimitError(f"{name} must be a whole number, got {text!r}") from None
    if value < 0 or (name == THREADS_ENV and value < 1):
        raise LimitError(f"{name} is out of range: {text!r}")
    return value


def cpuset_list(text):
    text = text.strip()
    if not CPUSET_PATTERN.match(text):
        raise LimitError(f"{CPUSET_ENV} must be a CPU list such as 0-3,8: got {text!r}")
    cpus = set()
    for part in text.split(","):
        low, _, high = part.partition("-")
        low, high = int(low), int(high or low)
        if high < low:
            raise LimitError(f"{CPUSET_ENV} has a descending range: {part!r}")
        cpus.update(range(low, high + 1))
    return text, cpus


@dataclass(frozen=True)
class Params:
    cpu_percent: Decimal
    mem_percent: Decimal
    cpuset: str = None
    seed: int = None
    threads: int = None

    def recorded(self):
        return {
            "cpu_percent": float(self.cpu_percent),
            "mem_percent": float(self.mem_percent),
            "cpuset": self.cpuset,
            "seed": self.seed,
            "threads": self.threads,
        }

    def chat_options(self):
        found = {}
        if self.seed is not None:
            found["seed"] = self.seed
        if self.threads is not None:
            found["num_thread"] = self.threads
        return found


def parse_params(env):
    def given(name):
        value = env.get(name)
        return None if value is None or value.strip() == "" else value

    cpuset = given(CPUSET_ENV)
    if cpuset is not None:
        cpuset, _ = cpuset_list(cpuset)
    seed = given(SEED_ENV)
    threads = given(THREADS_ENV)
    return Params(
        cpu_percent=percent(given(CPU_PERCENT_ENV) or "100", CPU_PERCENT_ENV),
        mem_percent=percent(given(MEM_PERCENT_ENV) or "100", MEM_PERCENT_ENV),
        cpuset=cpuset,
        seed=None if seed is None else positive_int(seed, SEED_ENV),
        threads=None if threads is None else positive_int(threads, THREADS_ENV),
    )


@dataclass(frozen=True)
class Plan:
    params: Params
    logical_cpus: int
    mem_total_bytes: int

    @property
    def cpu_quota_percent(self):
        return self.params.cpu_percent * self.logical_cpus

    @property
    def cpus(self):
        return float(self.cpu_quota_percent) / 100

    @property
    def quota_us(self):
        return int(self.cpu_quota_percent * PERIOD_US / 100)

    @property
    def mem_bytes(self):
        raw = int(self.params.mem_percent * self.mem_total_bytes / 100)
        return max(raw // PAGE * PAGE, PAGE)

    def properties(self):
        quota = format(self.cpu_quota_percent.normalize(), "f")
        found = [
            f"CPUQuota={quota}%",
            f"MemoryMax={self.mem_bytes}",
            "MemorySwapMax=0",
        ]
        if self.params.cpuset:
            found.append(f"AllowedCPUs={self.params.cpuset}")
        return found

    def requested(self):
        return {
            **{"cpu_percent": float(self.params.cpu_percent), "mem_percent": float(self.params.mem_percent)},
            "logical_cpus": self.logical_cpus,
            "mem_total_bytes": self.mem_total_bytes,
            "cpu_quota_percent": float(self.cpu_quota_percent),
            "cpus": self.cpus,
            "mem_bytes": self.mem_bytes,
        }


def host_facts(meminfo="/proc/meminfo"):
    total = None
    with open(meminfo) as handle:
        for line in handle:
            if line.startswith("MemTotal:"):
                total = int(line.split()[1]) * 1024
    if total is None:
        raise LimitError("MemTotal is missing from /proc/meminfo")
    return len(os.sched_getaffinity(0)), total


def make_plan(params, logical_cpus, mem_total_bytes):
    if params.cpuset:
        _, cpus = cpuset_list(params.cpuset)
        if len(cpus) > logical_cpus:
            raise LimitError(f"{CPUSET_ENV} names more CPUs than the host has")
    return Plan(params, logical_cpus, mem_total_bytes)


def delegated_controllers(user_manager_cgroup):
    path = Path(user_manager_cgroup) / "cgroup.controllers"
    try:
        return set(path.read_text().split())
    except OSError as error:
        raise LimitError(f"cannot read {path}: {error}") from error


def require_delegation(plan, user_manager_cgroup):
    have = delegated_controllers(user_manager_cgroup)
    needed = {"cpu", "memory"}
    if plan.params.cpuset:
        needed.add("cpuset")
    missing = sorted(needed - have)
    if missing == ["cpuset"]:
        raise LimitError(
            f"{CPUSET_ENV} was requested but the cpuset controller is not delegated to the "
            "user manager; a root-owned drop-in with Delegate=cpu cpuset memory io pids "
            "for user@.service is needed"
        )
    if missing:
        raise LimitError(f"the controllers {', '.join(missing)} are not delegated to the user manager")


def keyed(path):
    found = {}
    for line in Path(path).read_text().splitlines():
        parts = line.split()
        if len(parts) >= 2:
            found[parts[0]] = parts[1]
    return found


def pressure(path):
    found = {}
    try:
        text = Path(path).read_text()
    except OSError:
        return found
    for line in text.splitlines():
        kind, *fields = line.split()
        values = dict(item.split("=") for item in fields)
        found[kind] = {"avg10": float(values["avg10"]), "total_us": int(values["total"])}
    return found


def maybe(path):
    try:
        return Path(path).read_text().strip()
    except OSError:
        return None


def read_cgroup(directory):
    d = Path(directory)
    cpu_max = (maybe(d / "cpu.max") or "max 100000").split()
    quota = None if cpu_max[0] == "max" else int(cpu_max[0])
    period = int(cpu_max[1])
    memory_max = maybe(d / "memory.max")
    swap_max = maybe(d / "memory.swap.max")
    stat = keyed(d / "cpu.stat") if (d / "cpu.stat").exists() else {}
    events = keyed(d / "memory.events") if (d / "memory.events").exists() else {}
    peak = maybe(d / "memory.peak")
    return {
        "cpu_quota_us": quota,
        "cpu_period_us": period,
        "cpus": None if quota is None else quota / period,
        "mem_bytes": None if memory_max in (None, "max") else int(memory_max),
        "swap_max_bytes": None if swap_max in (None, "max") else int(swap_max),
        "cpuset_effective": maybe(d / "cpuset.cpus.effective"),
        "cpu_usage_usec": int(stat.get("usage_usec", 0)),
        "cpu_nr_periods": int(stat.get("nr_periods", 0)),
        "cpu_nr_throttled": int(stat.get("nr_throttled", 0)),
        "cpu_throttled_s": int(stat.get("throttled_usec", 0)) / 1e6,
        "memory_current": int(maybe(d / "memory.current") or 0),
        "memory_peak_bytes": None if peak is None else int(peak),
        "oom_kills": int(events.get("oom_kill", 0)),
        "oom_events": int(events.get("oom", 0)),
        "psi": {
            "cpu": pressure(d / "cpu.pressure"),
            "memory": pressure(d / "memory.pressure"),
            "io": pressure(d / "io.pressure"),
        },
    }


def close(wanted, found):
    return found is not None and abs(found - wanted) <= max(wanted * TOLERANCE, PAGE)


def verify(plan, read):
    problems = []
    if read["cpu_quota_us"] is None:
        problems.append("cpu.max has no quota")
    else:
        wanted = plan.cpus
        if abs(read["cpus"] - wanted) > max(wanted * TOLERANCE, 0.01):
            problems.append(f"cpu.max gives {read['cpus']:.3f} CPUs, wanted {wanted:.3f}")
    if not close(plan.mem_bytes, read["mem_bytes"]):
        problems.append(f"memory.max is {read['mem_bytes']}, wanted {plan.mem_bytes}")
    if read["swap_max_bytes"] != 0:
        problems.append(f"memory.swap.max is {read['swap_max_bytes']}, wanted 0")
    if plan.params.cpuset:
        _, wanted_cpus = cpuset_list(plan.params.cpuset)
        got = read["cpuset_effective"]
        if not got or cpuset_list(got)[1] != wanted_cpus:
            problems.append(f"cpuset.cpus.effective is {got!r}, wanted {plan.params.cpuset}")
    if problems:
        raise LimitError("the cgroup does not carry the requested limits: " + "; ".join(problems))
    return read


PSI_KEYS = (
    ("cpu_some", "cpu", "some"),
    ("memory_some", "memory", "some"),
    ("memory_full", "memory", "full"),
    ("io_some", "io", "some"),
)


def sample(directory, epoch, clock):
    read = read_cgroup(directory)
    out = {
        "t": clock,
        "epoch": epoch,
        "cpu_usage_usec": read["cpu_usage_usec"],
        "throttled_usec": int(read["cpu_throttled_s"] * 1e6),
        "cpu_nr_periods": read["cpu_nr_periods"],
        "cpu_nr_throttled": read["cpu_nr_throttled"],
        "memory_current": read["memory_current"],
        "memory_peak": read["memory_peak_bytes"],
        "oom_kills": read["oom_kills"],
        "oom_events": read["oom_events"],
    }
    for name, group, kind in PSI_KEYS:
        found = read["psi"][group].get(kind, {"avg10": 0.0, "total_us": 0})
        out[f"psi_{name}_avg10"] = found["avg10"]
        out[f"psi_{name}_total_us"] = found["total_us"]
    return out


def aggregate(samples):
    epochs = {}
    for item in samples:
        epochs.setdefault(item["epoch"], []).append(item)

    def total(key):
        return sum(max(i[key] for i in group) for group in epochs.values())

    peaks = [i["memory_peak"] for i in samples if i.get("memory_peak") is not None]
    result = {
        "cpu_nr_periods": total("cpu_nr_periods"),
        "cpu_nr_throttled": total("cpu_nr_throttled"),
        "cpu_throttled_s": total("throttled_usec") / 1e6,
        "cpu_usage_s": total("cpu_usage_usec") / 1e6,
        "memory_peak_bytes": max(peaks) if peaks else None,
        "oom_kills": total("oom_kills"),
        "oom_events": total("oom_events"),
        "sample_count": len(samples),
        "epochs": len(epochs),
        "psi": {},
    }
    for name, _, _ in PSI_KEYS:
        values = [i[f"psi_{name}_avg10"] for i in samples]
        result["psi"][f"{name}_avg10_max"] = max(values) if values else 0.0
        result["psi"][f"{name}_total_us"] = total(f"psi_{name}_total_us")
    return result


def telemetry(plan, effective, samples):
    return {
        "params": plan.params.recorded(),
        "limits": {
            "cpu_percent": float(plan.params.cpu_percent),
            "mem_percent": float(plan.params.mem_percent),
            "cpus": effective["cpus"],
            "cpu_quota_us": effective["cpu_quota_us"],
            "cpu_period_us": effective["cpu_period_us"],
            "mem_bytes": effective["mem_bytes"],
            "swap_max_bytes": effective["swap_max_bytes"],
            "cpuset_effective": effective["cpuset_effective"],
            "logical_cpus": plan.logical_cpus,
            "mem_total_bytes": plan.mem_total_bytes,
            **{k: v for k, v in aggregate(samples).items() if k != "psi"},
            "psi": aggregate(samples)["psi"],
        },
    }
