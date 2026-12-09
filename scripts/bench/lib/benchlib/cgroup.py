import json
import os
import subprocess
import threading
import time
from pathlib import Path

from . import limits

SAMPLE_SECONDS = 5.0


class SliceError(Exception):
    pass


def systemctl(*args, check=True):
    result = subprocess.run(
        ["systemctl", "--user", *args], capture_output=True, text=True, timeout=60
    )
    if check and result.returncode != 0:
        raise SliceError(f"systemctl --user {' '.join(args)}: {result.stderr.strip()}")
    return result


def slice_name(commit):
    return f"nannabench_{commit[:12]}.slice"


def user_manager_cgroup(root=limits.CGROUP_ROOT):
    uid = os.getuid()
    return Path(root) / f"user.slice/user-{uid}.slice/user@{uid}.service"


def slice_directory(name, root=limits.CGROUP_ROOT):
    shown = systemctl("show", name, "-p", "ControlGroup", "--value").stdout.strip()
    if not shown:
        raise SliceError(f"{name} has no control group")
    return Path(root) / shown.lstrip("/")


def is_active(name):
    return systemctl("is-active", name, check=False).stdout.strip() == "active"


def members(directory):
    try:
        return [p for p in (Path(directory) / "cgroup.procs").read_text().split() if p]
    except OSError:
        return []


def start(plan, name, root=limits.CGROUP_ROOT):
    limits.require_delegation(plan, user_manager_cgroup(root))
    if is_active(name):
        if members(slice_directory(name, root)):
            raise SliceError(f"{name} is active and holds processes: another run is using it")
    systemctl("start", name)
    systemctl("set-property", "--runtime", name, *plan.properties())
    directory = slice_directory(name, root)
    effective = limits.verify(plan, limits.read_cgroup(directory))
    return directory, effective


def stop(name):
    systemctl("stop", name, check=False)


class Sampler:
    def __init__(self, directory, path, epoch, interval=SAMPLE_SECONDS):
        self.directory = Path(directory)
        self.path = Path(path)
        self.epoch = epoch
        self.interval = interval
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.loop, daemon=True)

    def once(self):
        entry = limits.sample(self.directory, self.epoch, time.time())
        with open(self.path, "a") as handle:
            handle.write(json.dumps(entry, sort_keys=True) + "\n")
        return entry

    def loop(self):
        while not self.stopping.is_set():
            try:
                self.once()
            except (OSError, ValueError):
                pass
            self.stopping.wait(self.interval)

    def start(self):
        self.thread.start()
        return self

    def stop(self):
        self.stopping.set()
        self.thread.join(timeout=10)
        try:
            self.once()
        except (OSError, ValueError):
            pass


def load_samples(path):
    try:
        lines = Path(path).read_text().splitlines()
    except OSError:
        return []
    found = []
    for line in lines:
        try:
            found.append(json.loads(line))
        except ValueError:
            continue
    return found
