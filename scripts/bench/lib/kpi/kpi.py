import argparse
import json
import os
import select
import signal
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import export
import host
import kpi_report
import sampler
import store
import summary

READY_TIMEOUT_S = 20
NOT_STARTED = 127


def default_data(env):
    base = env.get("XDG_DATA_HOME") or os.path.join(env["HOME"], ".local", "share")
    return str(Path(base) / "nanna-swebench-kpi")


def build_sampler(args, root_pid):
    command = None if args.no_podman else args.podman.split()
    config = sampler.Config(
        root_pid=root_pid,
        ollama_url=args.ollama_url,
        ollama_cgroup=Path(args.ollama_cgroup),
        model=args.model,
        agent_bin=args.agent_bin,
        agent_containers=tuple(args.agent_container),
        workspaces=args.workspace,
        archives=args.archive,
        container_listing=command and sampler.podman_containers(command),
        image_listing=command and sampler.podman_images(command),
        storage_interval_s=args.storage_interval,
    )
    return sampler.Sampler(host.Host(), config)


def sitting_log(args, root_pid):
    if not export.NAME.fullmatch(args.run_id):
        raise ValueError("the run id may use letters, digits, dot, dash, underscore")
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    name = f"{stamp}-{args.kind}-{root_pid}-{time.monotonic_ns()}"
    directory = Path(args.data) / "runs" / args.run_id / "sittings" / name
    directory.mkdir(parents=True)
    return store.Log(directory / "samples.jsonl")


def sample_until_gone(args, collector, log, ready=None):
    stopped = []
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, lambda *_: stopped.append(True))
    sampler.run(
        collector,
        log,
        args.kind,
        args.interval,
        stop=lambda: bool(stopped),
        ready=ready,
    )


def detach(args, root_pid):
    collector = build_sampler(args, root_pid)
    log = sitting_log(args, root_pid)
    reading, writing = os.pipe()
    middle = os.fork()
    if middle:
        os.close(writing)
        os.waitpid(middle, 0)
        readable, _, _ = select.select([reading], [], [], READY_TIMEOUT_S)
        started = bool(readable) and os.read(reading, 1) == b"1"
        os.close(reading)
        return started
    code = 1
    try:
        os.close(reading)
        if os.fork():
            os._exit(0)
        os.setsid()
        null = os.open(os.devnull, os.O_RDWR)
        errors = os.open(
            log.path.with_name("sampler.log"), os.O_WRONLY | os.O_CREAT, 0o644
        )
        os.dup2(null, 0)
        os.dup2(null, 1)
        os.dup2(errors, 2)
        os.nice(5)

        def ready():
            os.write(writing, b"1")
            os.close(writing)

        sample_until_gone(args, collector, log, ready)
        code = 0
    finally:
        os._exit(code)


def sit(args):
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        raise ValueError("give the command to run after --")
    try:
        started = detach(args, os.getpid())
    except (OSError, ValueError) as error:
        print(f"swebench-kpi: {error}", file=sys.stderr)
        started = False
    if not started:
        print("swebench-kpi: this sitting is not sampled", file=sys.stderr)
    sys.stdout.flush()
    sys.stderr.flush()
    try:
        os.execvp(command[0], command)
    except OSError as error:
        print(f"swebench-kpi: cannot run the command: {error}", file=sys.stderr)
        return NOT_STARTED


def watch(args):
    collector = build_sampler(args, args.pid)
    if not collector.root_alive():
        raise ValueError(f"no running process {args.pid}")
    sample_until_gone(args, collector, sitting_log(args, args.pid))


def run_export(args):
    values = {
        name: getattr(args, name)
        for name in (
            "data",
            "run_id",
            "archive",
            "manifest",
            "scorer_version",
            "scorer_model",
            "device_label",
            "allow_unmeasured",
            "allow_unlinked_scores",
            "allow_removal",
            "accept_ambiguous",
            "features",
            "limits",
        )
    }
    inputs = export.Inputs(
        **values,
        manifests_dir=args.manifests_dir,
        state_dirs=args.state_dir,
        scorer_dirs=args.scorer_dir,
        audits=args.audit,
        pulls=args.pull_times,
    )
    status, revision = export.export(
        inputs, args.dataset or Path(args.data) / "dataset"
    )
    print(f"{status} revision {revision}")


def run_summary(args):
    values = {
        name: getattr(args, name)
        for name in (
            "data", "run_id", "archive", "manifest", "scorer_version", "scorer_model",
            "device_label", "allow_unmeasured", "allow_unlinked_scores", "allow_removal",
            "accept_ambiguous", "features", "limits",
        )
    }
    inputs = export.Inputs(
        **values,
        manifests_dir=args.manifests_dir,
        state_dirs=args.state_dir,
        scorer_dirs=args.scorer_dir,
        audits=args.audit,
        pulls=args.pull_times,
    )
    meta, rows, _ = export.collect(inputs)
    chosen = json.loads(Path(args.manifest).read_bytes())
    settings = json.loads(Path(args.run_json).read_bytes())["settings"]["constants"] if args.run_json else {}
    settings = {**settings, "run_id": args.run_id}
    telemetry = json.loads(Path(args.limits).read_bytes()) if args.limits else None
    samples = json.loads(Path(args.samples).read_bytes()) if args.samples else []
    found = summary.build(
        meta, rows, chosen["instance_ids"], settings, telemetry,
        summary.load_gold_unscorable(args.gold_unscorable), args.release,
    )
    for path in summary.write(args.out, found, samples):
        print(path)


def run_report(args):
    written = kpi_report.render(
        args.dataset or Path(args.data) / "dataset", args.out, args.asset_base
    )
    for path in written:
        print(path.name)


def parser():
    top = argparse.ArgumentParser(
        prog="kpi.py",
        description="Measure SWE-bench runs, export their KPIs and draw them.",
    )
    commands = top.add_subparsers(dest="name", required=True)
    data = default_data(os.environ)
    for name, run, about in (
        ("sit", sit, "run a command and sample it from a separate process"),
        ("watch", watch, "sample an already running process tree"),
    ):
        sub = commands.add_parser(name, help=about, description=about)
        sub.set_defaults(run=run)
        sub.add_argument("--data", default=data)
        sub.add_argument("--run-id", required=True)
        sub.add_argument(
            "--kind", choices=("agent", "score", "download"), default="agent"
        )
        sub.add_argument("--interval", type=float, default=2.0)
        sub.add_argument("--storage-interval", type=float, default=60.0)
        sub.add_argument("--model", default="gemma4:e4b")
        sub.add_argument("--agent-bin", help="the real nanna binary")
        sub.add_argument("--agent-container", action="append", default=[])
        sub.add_argument("--workspace", action="append", default=[])
        sub.add_argument(
            "--archive",
            action="append",
            default=[],
            help="the recorder run directory and harness state directory",
        )
        sub.add_argument("--ollama-url", default="http://127.0.0.1:11434")
        sub.add_argument("--ollama-cgroup", default=sampler.DEFAULT_OLLAMA_CGROUP)
        sub.add_argument("--podman", default="podman")
        sub.add_argument("--no-podman", action="store_true")
        if name == "sit":
            sub.add_argument("command", nargs=argparse.REMAINDER)
        else:
            sub.add_argument("--pid", type=int, required=True)
    about = "append the KPIs of a run to the dataset"
    sub = commands.add_parser("export", help=about, description=about)
    sub.set_defaults(run=run_export)
    sub.add_argument("--data", default=data)
    sub.add_argument("--dataset")
    for name in ("--run-id", "--archive", "--manifest"):
        sub.add_argument(name, required=True)
    sub.add_argument("--manifests-dir", default=export.MANIFESTS)
    for name in ("--state-dir", "--scorer-dir", "--audit", "--pull-times"):
        sub.add_argument(name, action="append", default=[])
    for name in (
        "--scorer-version",
        "--scorer-model",
        "--device-label",
        "--features",
        "--limits",
    ):
        sub.add_argument(name)
    for name in (
        "--allow-unmeasured",
        "--allow-unlinked-scores",
        "--allow-removal",
        "--accept-ambiguous",
    ):
        sub.add_argument(name, action="store_true")
    about = "write summary.json (schema 1) and samples.json for the release page"
    sub = commands.add_parser("summary", help=about, description=about)
    sub.set_defaults(run=run_summary)
    sub.add_argument("--data", default=data)
    sub.add_argument("--dataset")
    for name in ("--run-id", "--archive", "--manifest", "--out"):
        sub.add_argument(name, required=True)
    sub.add_argument("--manifests-dir", default=export.MANIFESTS)
    for name in ("--state-dir", "--scorer-dir", "--audit", "--pull-times"):
        sub.add_argument(name, action="append", default=[])
    for name in (
        "--scorer-version", "--scorer-model", "--device-label", "--features", "--limits",
        "--run-json", "--samples", "--gold-unscorable", "--release",
    ):
        sub.add_argument(name)
    for name in ("--allow-unmeasured", "--allow-unlinked-scores", "--allow-removal", "--accept-ambiguous"):
        sub.add_argument(name, action="store_true")
    about = "draw the charts and the Markdown section from the dataset"
    sub = commands.add_parser("report", help=about, description=about)
    sub.set_defaults(run=run_report)
    sub.add_argument("--data", default=data)
    sub.add_argument("--dataset")
    sub.add_argument("--out", required=True)
    sub.add_argument("--asset-base", default=kpi_report.ASSET_BASE)
    return top


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        return args.run(args) or 0
    except (ValueError, OSError, KeyError) as error:
        print(f"swebench-kpi: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
