import os
import shlex
from pathlib import Path

LIB = Path(__file__).resolve().parent.parent


def names_for(commit):
    base = f"nannabench-{commit[:12]}"
    return {
        "base": base,
        "builder": f"{base}-build",
        "src": f"{base}-src",
        "target": f"{base}-target",
        "out": f"{base}-out",
        "model": f"{base}-model",
        "models": f"{base}-models",
    }


def render(config, engine, url, timeouts):
    run = Path(config["run_dir"])
    uid = os.getuid()
    values = {
        "BENCH_RUN_DIR": run,
        "RUN": run,
        "ROOT": run / "s",
        "BENCH": "lite",
        "SC": LIB / "scorer",
        "REC": LIB / "record",
        "KPI": LIB / "kpi" / "kpi.py",
        "MANIFEST": config["manifest"],
        "MODEL": config["model"],
        "URL": url,
        "RUNID": f"lite-{config['commit'][:12]}",
        "KPI_DATASET": run / "kpi-dataset",
        "NANNA_NUM_CTX": config["num_ctx"],
        "BENCH_TIMEOUT_SECS": timeouts["instance_timeout_secs"],
        "BENCH_MAX_TURNS": timeouts["max_turns"],
        "BENCH_CGROUP_PARENT": config["slice"],
        "BENCH_IMAGE_LOCKS": run / "locks.json",
        "BENCH_GIT_DIR": Path(config["repo"]) / ".git",
        "ISOLATED_STORE": f"/dev/shm/nb{uid}-{config['commit'][:8]}",
        "ISOLATED_CACHE": run / "oci-cache",
        "SOCK": engine.socket,
        "PIDFILE": run / "s" / "podman-service.pid",
        "TMPDIR": engine.tmp,
        "PYTHONDONTWRITEBYTECODE": 1,
    }
    lines = ["#!/usr/bin/env bash"]
    lines += [f"export {k}={shlex.quote(str(v))}" for k, v in values.items()]
    lines += engine.shell_exports()
    lines.append("for v in $(env | grep -o '^GIT_[A-Z0-9_]*'); do unset \"$v\"; done")
    return "\n".join(lines) + "\n"


def write(config, engine, url, timeouts):
    path = Path(config["run_dir"]) / "run.env"
    partial = path.with_name("run.env.partial")
    partial.write_text(render(config, engine, url, timeouts))
    os.replace(partial, path)
    return path
