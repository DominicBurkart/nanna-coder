import os
import runpy
from pathlib import Path

from docker.models.containers import ContainerCollection

original = ContainerCollection.create


def score(pid):
    return int(Path(f"/proc/{pid}/oom_score_adj").read_text())


def floor():
    pidfile = Path(os.environ["PIDFILE"])
    try:
        return max(score("self"), score(int(pidfile.read_text())))
    except (OSError, ValueError):
        return score("self")


def create(self, image, command=None, **kwargs):
    kwargs.setdefault("oom_score_adj", floor())
    parent = os.environ.get("BENCH_CGROUP_PARENT")
    if parent:
        kwargs.setdefault("cgroup_parent", parent)
    return original(self, image, command, **kwargs)


ContainerCollection.create = create
runpy.run_module("swebench.harness.run_evaluation", run_name="__main__", alter_sys=True)
