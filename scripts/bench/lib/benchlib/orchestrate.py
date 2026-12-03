import argparse
import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

from . import cgroup, checks, limits, modelserver, pipeline, runenv, settings
from .engine import Engine, EngineError

LIB = runenv.LIB
REPO = LIB.parent.parent.parent
DEFAULT_ROOT_NAME = "nanna-bench"
TEST_FLAGS = ("test_fake_model", "test_prebuilt", "test_instances")


class UsageError(Exception):
    pass


def parser():
    p = argparse.ArgumentParser(
        prog="lite.sh",
        description="Run SWE-bench Lite at one commit on main, in containers, and collect the metrics.",
        epilog="Parameters (environment): BENCH_CPU_PERCENT, BENCH_MEM_PERCENT, BENCH_CPUSET, BENCH_SEED, "
        "BENCH_THREADS, BENCH_GPU, BENCH_ROOT, BENCH_RELEASE.",
    )
    p.add_argument("commit", help="full 40-digit SHA, an ancestor of origin/main, checked out here and clean")
    p.add_argument("--self-test", action="store_true", help="scorer controls and spoof tripwire on 2 instances")
    p.add_argument("--root", help="directory for run directories (default BENCH_ROOT or the user data directory)")
    p.add_argument("--release", help="release label written into summary.json (default BENCH_RELEASE)")
    p.add_argument("--test-fake-model", metavar="URL", help=argparse.SUPPRESS)
    p.add_argument("--test-prebuilt", metavar="DIR", help=argparse.SUPPRESS)
    p.add_argument("--test-instances", metavar="IDS", help=argparse.SUPPRESS)
    p.add_argument("--no-fetch", action="store_true", help=argparse.SUPPRESS)
    return p


def data_root(args, environ):
    explicit = args.root or environ.get("BENCH_ROOT")
    if explicit:
        return Path(explicit).resolve()
    base = environ.get("XDG_DATA_HOME") or os.path.join(environ["HOME"], ".local", "share")
    return Path(base) / DEFAULT_ROOT_NAME


def load_pins():
    return json.loads((LIB / "pins.json").read_text())


def make_manifest(run_dir, args):
    source = LIB / "record" / "manifests" / "lite.json"
    if not args.test_instances:
        return str(source)
    full = json.loads(source.read_text())
    wanted = [i for i in args.test_instances.split(",") if i]
    unknown = sorted(set(wanted) - set(full["instance_ids"]))
    if unknown:
        raise UsageError(f"not Lite instances: {unknown}")
    full.update(instance_ids=sorted(wanted), count=len(wanted), name="swe-bench-lite-test-subset")
    path = Path(run_dir) / "manifest.json"
    settings.write_json(path, full)
    return str(path)


def launch_driver(unit, slice_name, command, workdir, environ, runner=subprocess.run):
    argv = [
        "systemd-run", "--user", "--pipe", "--wait", "--collect", f"--unit={unit}", f"--slice={slice_name}",
        f"--working-directory={workdir}", "-p", "OOMPolicy=continue", "-p", "TimeoutStopSec=120",
        f"--setenv=PATH={environ.get('PATH', '/usr/bin')}",
        "--", "systemd-inhibit", "--what=sleep:idle", "--who=nannabench", "--why=SWE-bench Lite run", *command,
    ]
    return runner(argv).returncode


def stop_unit(unit):
    subprocess.run(["systemctl", "--user", "stop", f"{unit}.service"], capture_output=True)


def host_gpu(environ):
    return modelserver.gpu_choice(environ)


def prepare(args, environ):
    try:
        params = limits.parse_params(environ)
    except limits.LimitError as error:
        raise UsageError(str(error)) from error
    if any(getattr(args, flag) for flag in TEST_FLAGS) and (args.release or environ.get("BENCH_RELEASE")):
        raise UsageError("test flags cannot be combined with a release label")
    checks.check_tools()
    git = checks.check_commit(REPO, args.commit, fetch=not args.no_fetch)
    cpus, mem = limits.host_facts()
    plan = limits.make_plan(params, cpus, mem)
    root = data_root(args, environ)
    root.mkdir(parents=True, exist_ok=True)
    checks.check_disk(root)
    return params, plan, git, root


def run_directory(root, commit, selftest):
    if selftest:
        return Path(root) / f"selftest-{commit[:12]}-{time.strftime('%Y%m%dT%H%M%S')}"
    return Path(root) / f"lite-{commit[:12]}"


def main(argv=None, environ=None):
    environ = dict(os.environ if environ is None else environ)
    args = parser().parse_args(argv)
    try:
        params, plan, git, root = prepare(args, environ)
        return execute(args, environ, params, plan, git, root)
    except (checks.CheckError, limits.LimitError, UsageError, EngineError, cgroup.SliceError) as error:
        print(f"lite.sh: {error}", file=sys.stderr)
        return 2
    except (settings.SettingsMismatch, pipeline.locks.LockMismatch) as error:
        print(f"lite.sh: {error}", file=sys.stderr)
        return 3


def execute(args, environ, params, plan, git, root, launcher=launch_driver):
    pins = load_pins()
    run_dir = run_directory(root, args.commit, args.self_test)
    run_dir.mkdir(parents=True, exist_ok=True)
    for sub in ("logs", "tmp", "cwd", "s", "data"):
        (run_dir / sub).mkdir(exist_ok=True)
    gpu = host_gpu(environ)
    manifest = "" if args.self_test else make_manifest(run_dir, args)
    fake = args.test_fake_model
    if fake:
        from .engine import check_url

        check_url(fake)
    frozen = settings.frozen(args.commit, plan, pins, gpu, "external-test" if fake else "private-container")
    frozen["mode"] = "self-test" if args.self_test else "run"
    frozen["test"] = {
        "fake_model": fake, "prebuilt": bool(args.test_prebuilt), "instances": args.test_instances,
    }
    status = settings.freeze(run_dir, frozen)
    slice_name = cgroup.slice_name(args.commit)
    directory, effective = cgroup.start(plan, slice_name)
    epoch = settings.add_epoch(
        run_dir,
        {"started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "effective": effective, "origin_main": git["origin_main"]},
    )
    settings.update(run_dir, origin_main=git["origin_main"], status=status)
    config = {
        "run_dir": str(run_dir), "repo": str(REPO), "commit": args.commit, "bench": "lite", "manifest": manifest,
        "model": pins["model"]["name"], "num_ctx": settings.CONSTANTS["num_ctx"], "constants": settings.CONSTANTS,
        "slice": slice_name, "slice_directory": str(directory), "pins": pins, "gpu": gpu,
        "params": params.recorded(), "logical_cpus": plan.logical_cpus, "mem_total_bytes": plan.mem_total_bytes,
        "fake_model_url": fake, "prebuilt": args.test_prebuilt,
        "dataset_revision": pins["dataset"]["revision"],
    }
    config_path = run_dir / "run-config.json"
    settings.write_json(config_path, config)
    unit = f"nannabench-{args.commit[:12]}-driver"
    if cgroup.systemctl("is-active", f"{unit}.service", check=False).stdout.strip() in ("active", "activating"):
        raise cgroup.SliceError(f"{unit} is already running")
    sampler = cgroup.Sampler(directory, run_dir / "samples.jsonl", epoch).start()
    stopping = []

    def interrupt(number, _frame):
        stopping.append(number)
        stop_unit(unit)

    previous = {n: signal.signal(n, interrupt) for n in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    entry = "inside_selftest" if args.self_test else "inside"
    command = [sys.executable, "-I", "-B", str(LIB / "main.py"), "--inside", entry, str(config_path)]
    try:
        code = launcher(unit, slice_name, command, run_dir, environ)
    finally:
        sampler.stop()
        for number, handler in previous.items():
            signal.signal(number, handler)
    telemetry = limits.telemetry(plan, limits.read_cgroup(directory), cgroup.load_samples(run_dir / "samples.jsonl"))
    settings.write_json(run_dir / "limits.json", telemetry)
    settings.write_json(run_dir / "samples.json", cgroup.load_samples(run_dir / "samples.jsonl"))
    try:
        if stopping:
            return 128 + stopping[0]
        if code == 0 and not args.self_test:
            code = publish(run_dir, args, environ)
        return code
    finally:
        teardown(run_dir, args.commit, slice_name)


def publish(run_dir, args, environ):
    env = {k: v for k, v in environ.items() if not k.startswith("GIT_")}
    env["BENCH_RUN_DIR"] = str(run_dir)
    release = args.release or environ.get("BENCH_RELEASE")
    summary = ["--out", str(run_dir / "summary"), "--run-json", str(run_dir / "run.json"),
               "--samples", str(run_dir / "samples.json"),
               "--gold-unscorable", str(REPO / "scripts" / "bench" / "gold_unscorable.json")]
    if release:
        summary += ["--release", release]
    for mode, extra in (("export", []), ("summary", summary)):
        result = subprocess.run([str(LIB / "kpi-export.sh"), mode, *extra], env=env, cwd=run_dir)
        if result.returncode != 0:
            print(f"lite.sh: kpi {mode} failed", file=sys.stderr)
            return result.returncode
    return 0


def teardown(run_dir, commit, slice_name):
    try:
        engine = Engine(run_dir, commit)
        names = runenv.names_for(commit)
        if engine.store.exists():
            modelserver.stop(engine, names)
            pipeline.bash(run_dir, '"$SC/service.sh" stop', check=False)
    except (EngineError, OSError, subprocess.SubprocessError, KeyError):
        pass
    cgroup.stop(slice_name)
