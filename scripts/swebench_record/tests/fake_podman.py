import json
import os
import shutil
import signal
import subprocess
import sys
from pathlib import Path

ROOT = Path(sys.argv[1])
ARGS = sys.argv[2:]
IMAGE = "sha256:" + "ab" * 32
FLAGS_WITH_VALUE = ("--name", "--label", "--env", "-v", "--workdir")


def log(entry):
    with open(ROOT / "calls.jsonl", "a") as handle:
        handle.write(json.dumps(entry) + "\n")


def volume(name):
    return ROOT / "volumes" / name


def labels(path):
    return json.loads(path.read_text())


def matches(found, wanted):
    key, _, value = wanted.partition("=")
    return found.get(key) == value


def option(name, default=None):
    return ARGS[ARGS.index(name) + 1] if name in ARGS else default


def image():
    if ARGS[2] not in (IMAGE, IMAGE.removeprefix("sha256:")):
        sys.exit("Error: image not known")
    print(
        json.dumps(
            [
                {
                    "Id": IMAGE.removeprefix("sha256:"),
                    "Digest": "sha256:" + "cd" * 32,
                    "Labels": {"nanna.swebench.base": "base@sha256:ee"},
                }
            ]
        )
    )


def volumes():
    action = ARGS[1]
    if action == "create":
        name = ARGS[-1]
        (volume(name) / "_data").mkdir(parents=True)
        found = dict(
            ARGS[i + 1].split("=", 1) for i, a in enumerate(ARGS) if a == "--label"
        )
        (volume(name) / "labels.json").write_text(json.dumps(found))
        print(name)
    elif action == "inspect":
        if not volume(ARGS[-1]).is_dir():
            sys.exit("Error: no such volume")
        print(volume(ARGS[-1]) / "_data")
    elif action == "ls":
        wanted = option("--filter").removeprefix("label=")
        for path in sorted((ROOT / "volumes").glob("*")):
            found = labels(path / "labels.json")
            if matches(found, wanted):
                print(path.name)
    elif action == "rm":
        shutil.rmtree(volume(ARGS[-1]), ignore_errors=True)


def container(name):
    return ROOT / "containers" / f"{name}.json"


def run():
    if (ROOT / "refuse-run").exists():
        sys.exit("Error: crun: cannot start the container")
    index, env, mounts, found = 1, {}, [], {}
    name = entrypoint = None
    while ARGS[index].startswith("-"):
        flag = ARGS[index]
        if flag in FLAGS_WITH_VALUE:
            value = ARGS[index + 1]
            if flag == "--name":
                name = value
            elif flag == "--env":
                key, _, text = value.partition("=")
                env[key] = text
            elif flag == "-v":
                mounts.append(value.split(":")[:2])
            elif flag == "--label":
                key, _, text = value.partition("=")
                found[key] = text
            index += 2
            continue
        if flag.startswith("--entrypoint="):
            entrypoint = flag.split("=", 1)[1]
        index += 1
    command = [entrypoint, *ARGS[index + 1 :]]
    for source, target in mounts:
        data = str(volume(source) / "_data")
        if not Path(target).exists() or target == "/nanna-io":
            command = [c.replace(target, data) for c in command]
        elif os.path.realpath(target) != os.path.realpath(data):
            sys.exit(f"Error: {target} is not backed by volume {source}")
    if command[0] == "python3":
        command[0] = sys.executable
    log({"run": name, "env": env, "mounts": mounts})
    env["PATH"] = os.environ.get("PATH", "")
    child = subprocess.Popen(command, env=env, start_new_session=True)
    container(name).parent.mkdir(exist_ok=True)
    container(name).write_text(json.dumps({"labels": found, "pid": child.pid}))
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, lambda n, _: child.send_signal(n))
    code = child.wait()
    sys.exit(code if code >= 0 else 128 - code)


def containers():
    if ARGS[0] == "ps":
        wanted = option("--filter").removeprefix("label=")
        for path in sorted((ROOT / "containers").glob("*.json")):
            if matches(labels(path)["labels"], wanted):
                print(path.stem)
    else:
        path = container(ARGS[-1])
        if path.is_file():
            try:
                os.killpg(labels(path)["pid"], signal.SIGKILL)
            except (KeyError, ProcessLookupError):
                pass
            path.unlink()


(ROOT / "volumes").mkdir(parents=True, exist_ok=True)
log({"argv": ARGS})
if ARGS[:2] == ["image", "inspect"]:
    image()
elif ARGS[0] == "volume":
    volumes()
elif ARGS[0] == "run":
    run()
elif ARGS[0] in ("ps", "rm"):
    containers()
else:
    sys.exit(f"fake podman does not know {ARGS}")
