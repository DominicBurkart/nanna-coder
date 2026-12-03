import argparse
import json
import os
import shlex
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import archive
import container
import ingest
import preflight
import proxy
import wrapper

DEFAULT_UPSTREAM = "http://localhost:11434"


def git(source, *args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    result = subprocess.run(
        ["git", "-C", str(source), *args],
        capture_output=True,
        text=True,
        env=env,
        check=True,
    )
    return result.stdout.strip()


def pauses(text):
    return [float(item) for item in text.split(",") if item]


def prepare(args):
    real = Path(args.real_bin).resolve()
    dataset = Path(args.dataset).resolve()
    out = Path(args.out).resolve()
    for path in (real, dataset):
        if not path.is_file():
            raise SystemExit(f"{path} is not a file")
    if (out / "config.json").exists():
        raise SystemExit(f"{out} is already prepared; choose a new directory")
    if not args.image:
        raise SystemExit(
            "containerisation is off: give --image, the agent never runs on the host"
        )
    engine = shlex.split(args.podman)
    try:
        image = container.Engine(engine).image(args.image)
    except (OSError, ValueError, LookupError) as error:
        raise SystemExit(f"cannot use the image {args.image}: {error}") from error
    settings = {
        "podman": engine,
        "image_id": image["image_id"],
        "run_label": container.run_label(out),
    }
    chat_options = {}
    for item in args.chat_option:
        chat_options.update(json.loads(f"{{{item}}}"))
    if args.cgroup_parent:
        settings["cgroup_parent"] = args.cgroup_parent
    chat_retry = {
        "pauses_s": args.chat_retry_pauses,
        "window_s": args.chat_retry_window_secs,
    }
    dirty = None
    commit = args.commit
    if args.source_dir:
        commit = git(args.source_dir, "rev-parse", "HEAD")
        dirty = bool(git(args.source_dir, "status", "--porcelain"))
    root = Path(args.root).resolve() if args.root else archive.default_root(os.environ)
    scenario = archive.scenario_dir(root, commit, args.bench, args.scenario)
    preflight.check(real, args.model, args.preflight_timeout_secs, settings)
    config = {
        "real_bin": str(real),
        "binary_sha256": archive.file_sha256(real),
        "dataset": str(dataset),
        "scenario_dir": str(scenario),
        "upstream": args.upstream,
        "runner_timeout_secs": args.runner_timeout_secs,
        "container": settings,
        "chat_retry": chat_retry,
        "chat_options": chat_options,
    }
    manifest = {
        "chat_retry": chat_retry,
        "chat_options": chat_options,
        "cgroup_parent": args.cgroup_parent,
        "container": {
            **image,
            "options": list(container.HARDENING),
            "label_option": container.LABEL_OPTION,
        },
        "commit": commit,
        "source_dirty": dirty,
        "bench": args.bench,
        "scenario": args.scenario,
        "binary_sha256": archive.file_sha256(real),
        "dataset_id": args.dataset_id,
        "dataset_revision": args.dataset_revision,
        "dataset_sha256": archive.file_sha256(dataset),
        "upstream": args.upstream,
        "model": args.model,
        **wrapper.model_facts(args.upstream, args.model, args.model_parameters),
        "default_client_request_timeout_secs": wrapper.CLIENT_TIMEOUT_SECONDS,
        "runner_timeout_secs": args.runner_timeout_secs,
        "settings": dict(item.split("=", 1) for item in args.setting),
    }
    scenario.mkdir(parents=True, exist_ok=True)
    written = archive.write_new(scenario, "run.json", archive.json_bytes(manifest))
    config["run_manifest"] = written.name
    archive.write_new(out, "config.json", archive.json_bytes(config))
    shim = out / "nanna"
    interpreter = sys.executable
    if any(c.isspace() for c in interpreter):
        raise SystemExit("the Python interpreter path may not contain spaces")
    shim.write_text(
        f"#!{interpreter} -I\n"
        "import sys\n"
        f"sys.path.insert(0, {str(HERE)!r})\n"
        "import wrapper\n"
        f"sys.exit(wrapper.run({str(out / 'config.json')!r}, sys.argv[1:]))\n"
    )
    shim.chmod(0o755)
    print(f"export NANNA_HARNESS_BIN={shlex.quote(str(shim))}")
    print(f"run directory: {scenario}")


def main(argv=None):
    parser = argparse.ArgumentParser(prog="record.py")
    commands = parser.add_subparsers(dest="command", required=True)
    make = commands.add_parser("prepare")
    for name in (
        "--out",
        "--real-bin",
        "--bench",
        "--scenario",
        "--dataset",
        "--dataset-id",
        "--dataset-revision",
        "--model",
    ):
        make.add_argument(name, required=True)
    source = make.add_mutually_exclusive_group(required=True)
    source.add_argument("--source-dir")
    source.add_argument("--commit")
    make.add_argument("--root")
    make.add_argument("--upstream", default=DEFAULT_UPSTREAM)
    make.add_argument(
        "--no-model-parameters",
        dest="model_parameters",
        action="store_false",
        help="send the model server only GET requests while preparing",
    )
    make.add_argument("--runner-timeout-secs", type=int)
    make.add_argument(
        "--preflight-timeout-secs", type=int, default=preflight.TIMEOUT_SECONDS
    )
    make.add_argument("--setting", action="append", default=[], metavar="KEY=VALUE")
    make.add_argument(
        "--chat-option",
        action="append",
        default=[],
        metavar='"KEY": VALUE',
        help="a model option forced into every chat request, as a JSON member",
    )
    make.add_argument("--cgroup-parent", help="the systemd slice every container runs under")
    make.add_argument("--image", help="the image the agent runs in")
    make.add_argument("--podman", default="podman", help="the container engine")
    make.add_argument(
        "--chat-retry-pauses",
        type=pauses,
        default=list(proxy.CHAT_RETRY_PAUSES),
        help="seconds to wait before each retry of a failed chat request",
    )
    make.add_argument(
        "--chat-retry-window-secs",
        type=int,
        default=proxy.CHAT_RETRY_WINDOW_SECONDS,
        help="no retry of a chat request starts after this long",
    )
    clean = commands.add_parser(
        "recover", help="remove containers left by attempts that were killed"
    )
    clean.add_argument("--shim", required=True)
    take = commands.add_parser("ingest")
    take.add_argument("--run", required=True)
    take.add_argument("--state-dir", action="append", default=[])
    take.add_argument("--scorer-dir", action="append", default=[])
    args = parser.parse_args(argv)
    if args.command == "prepare":
        prepare(args)
    elif args.command == "recover":
        config = json.loads((Path(args.shim) / "config.json").read_bytes())
        try:
            for name in container.recover(
                config["container"], config["scenario_dir"]
            ):
                print(f"recovered {name}")
        except OSError as error:
            raise SystemExit(f"recovery failed: {error}") from error
    else:
        for note in ingest.ingest(args.run, args.state_dir, args.scorer_dir):
            print(note)


if __name__ == "__main__":
    main()
