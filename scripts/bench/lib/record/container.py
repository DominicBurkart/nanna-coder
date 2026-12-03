import fcntl
import hashlib
import json
import os
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / "image"))
sys.path.insert(0, str(HERE))

import archive
from relay import PLACEHOLDER, splice

IO = "/nanna-io"
SOCKET_NAME = "relay.sock"
EXIT_NAME = "exit.json"
REPORT_NAME = "report.json"
TRANSCRIPT_NAME = "agent_transcript.jsonl"
MARKER = "container.json"
LOCK = "container.lock"
RECOVERY = "recovery.json"
LABEL = "nanna.swebench.run"
BASE_LABEL = "nanna.swebench.base"
NAME_PREFIX = "nanna-swe-"
HARDENING = (
    "--network=none",
    "--cap-drop=all",
    "--security-opt=no-new-privileges",
    "--read-only",
    "--pids-limit=-1",
    "--log-driver=none",
    "--user=0:0",
    "--pull=never",
)
LABEL_OPTION = "none: named volumes only, labelled by podman"
PASSED_ENVIRONMENT = (
    "NANNA_NUM_CTX",
    "NANNA_MAX_INACTIVITY_SECS",
    "NANNA_MODEL_TIMEOUT_SECS",
    "NANNA_NO_ENSURE_POD",
    "RUST_LOG",
)
ENGINE_TIMEOUT_SECONDS = 600
IDLE_CONNECTIONS = 4
POLL_SECONDS = 0.05


class ContainerError(OSError):
    pass


def warn(message):
    print(f"swebench-record: {message}", file=sys.stderr, flush=True)


def run_label(shim):
    return hashlib.sha256(str(shim).encode()).hexdigest()[:12]


class Engine:
    def __init__(self, command):
        self.command = list(command)

    def run(self, *args):
        try:
            result = subprocess.run(
                [*self.command, *args],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=ENGINE_TIMEOUT_SECONDS,
            )
        except subprocess.SubprocessError as error:
            raise ContainerError(f"container engine: {error}") from error
        if result.returncode != 0:
            raise ContainerError(
                f"container engine failed: {' '.join(args[:3])}: "
                f"{result.stderr.strip()[-2000:]}"
            )
        return result.stdout

    def image(self, reference):
        found = json.loads(self.run("image", "inspect", reference))[0]
        identifier = "sha256:" + found["Id"].removeprefix("sha256:")
        labels = found.get("Labels") or {}
        return {
            "image_id": identifier,
            "image_digest": found.get("Digest"),
            "base_image": labels.get(BASE_LABEL),
        }

    def listed(self, label, *args):
        found = self.run(*args, "--filter", f"label={LABEL}={label}")
        return set(found.split())

    def volumes(self, label):
        return self.listed(label, "volume", "ls", "--format", "{{.Name}}")

    def containers(self, label):
        return self.listed(label, "ps", "-a", "--format", "{{.Names}}")

    def create_volume(self, name, label):
        self.run("volume", "create", "--label", f"{LABEL}={label}", name)

    def mountpoint(self, name):
        found = self.run("volume", "inspect", "--format", "{{.Mountpoint}}", name)
        return Path(found.strip())

    def remove_container(self, name):
        self.run("rm", "--force", "--ignore", name)

    def remove_volume(self, name):
        self.run("volume", "rm", "--force", name)


def sibling(work, kind):
    return work.with_name(f".{work.name}.{kind}")


def remove(path):
    if path.is_symlink() or path.is_file():
        path.unlink()
    elif path.is_dir():
        shutil.rmtree(path)


def copy_tree(source, destination):
    destination.mkdir(exist_ok=True)
    result = subprocess.run(
        [
            "cp",
            "-dR",
            "--preserve=mode,timestamps,links",
            "--",
            f"{source}/.",
            str(destination),
        ],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise ContainerError(f"cannot copy {source}: {result.stderr.strip()[-2000:]}")


def adopt(work, data):
    aside, link = sibling(work, "before-container"), sibling(work, "link")
    for leftover in (aside, link, sibling(work, "restore")):
        remove(leftover)
    copy_tree(work, data)
    link.symlink_to(data)
    work.rename(aside)
    link.rename(work)


def restore(work, data):
    aside, link = sibling(work, "before-container"), sibling(work, "link")
    partial = sibling(work, "restore")
    lost = work.is_symlink() and not work.exists()
    if lost:
        work.unlink()
        work.mkdir()
    elif work.is_symlink():
        if os.readlink(work) == str(data):
            remove(partial)
            copy_tree(data, partial)
            work.unlink()
            partial.rename(work)
    elif not work.exists():
        if link.is_symlink() and aside.is_dir():
            aside.rename(work)
        elif partial.is_dir():
            partial.rename(work)
    for leftover in (aside, link, partial):
        remove(leftover)
    return lost


def read_regular(path):
    try:
        handle = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None
    with open(handle, "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            return None
        return source.read()


class Mirror:
    def __init__(self, source, target):
        self.source, self.target = source, target
        self.copied = 0

    def update(self):
        try:
            handle = os.open(self.source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except OSError:
            return
        with open(handle, "rb") as source:
            if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                return
            source.seek(self.copied)
            data = source.read()
        if data or not self.target.exists():
            with open(self.target, "ab" if self.copied else "wb") as target:
                target.write(data)
            self.copied += len(data)


class Bridge:
    def __init__(self, directory, upstream):
        self.directory = directory
        self.upstream = upstream
        self.stopped = threading.Event()
        self.sockets = []
        self.lock = threading.Lock()
        threading.Thread(target=self.start, daemon=True).start()

    def connect(self, greeting):
        directory = os.open(self.directory, os.O_PATH | os.O_DIRECTORY)
        try:
            path = f"/proc/self/fd/{directory}/{SOCKET_NAME}"
            if not stat.S_ISSOCK(os.lstat(path).st_mode):
                raise ContainerError("the relay socket is not a socket")
            connection = socket.socket(socket.AF_UNIX)
            connection.connect(path)
        finally:
            os.close(directory)
        with self.lock:
            if self.stopped.is_set():
                connection.close()
                raise ContainerError("the bridge is stopped")
            self.sockets.append(connection)
        connection.sendall(greeting)
        return connection

    def start(self):
        while not self.stopped.is_set():
            try:
                self.connect(b"control\n")
                break
            except OSError:
                self.stopped.wait(POLL_SECONDS)
        for _ in range(IDLE_CONNECTIONS if self.upstream else 0):
            self.offer()

    def offer(self):
        if not self.stopped.is_set():
            threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        replaced = False
        try:
            connection = self.connect(b"data\n")
            try:
                first = connection.recv(65536)
                self.offer()
                replaced = True
                if not first:
                    return
                with socket.create_connection(self.upstream) as upstream:
                    upstream.sendall(first)
                    splice(connection, upstream)
            finally:
                if not replaced:
                    self.offer()
        except OSError as error:
            if not self.stopped.is_set():
                warn(f"relay connection failed: {error}")

    def stop(self):
        with self.lock:
            self.stopped.set()
            for connection in self.sockets:
                try:
                    connection.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                connection.close()


class Sandbox:
    def __init__(self, settings, record, work=None):
        self.engine = Engine(settings["podman"])
        self.image_id = settings["image_id"]
        self.label = settings["run_label"]
        self.parent = (
            [f"--cgroup-parent={settings['cgroup_parent']}"]
            if settings.get("cgroup_parent")
            else []
        )
        self.record = Path(record)
        self.work = Path(os.path.abspath(work)) if work else None
        self.name = f"{NAME_PREFIX}{self.label}-{secrets.token_hex(6)}"
        self.marker = {
            "name": self.name,
            "image_id": self.image_id,
            "io_volume": f"{self.name}-io",
            "work_volume": f"{self.name}-work" if work else None,
            "work_dir": str(self.work) if work else None,
        }
        self.lock = None
        self.io = None

    def open(self, binary, sha256=None):
        if self.engine.image(self.image_id)["image_id"] != self.image_id:
            raise ContainerError(f"the image {self.image_id} changed")
        self.record.mkdir(parents=True, exist_ok=True)
        self.lock = open(self.record / LOCK, "ab")
        fcntl.flock(self.lock, fcntl.LOCK_EX)
        archive.write_new(self.record, MARKER, archive.json_bytes(self.marker))
        self.engine.create_volume(self.marker["io_volume"], self.label)
        self.io = self.engine.mountpoint(self.marker["io_volume"])
        copied = self.io / "nanna"
        shutil.copyfile(binary, copied)
        copied.chmod(0o755)
        if sha256 and archive.file_sha256(copied) != sha256:
            raise ContainerError(f"{binary} changed while it was copied")
        shutil.copyfile(HERE / "image" / "relay.py", self.io / "relay.py")
        if self.work:
            self.engine.create_volume(self.marker["work_volume"], self.label)
            adopt(self.work, self.engine.mountpoint(self.marker["work_volume"]))

    def command(self, argv, environment):
        passed = {k: environment[k] for k in PASSED_ENVIRONMENT if k in environment}
        passed["HOME"] = "/tmp"
        mounts = ["-v", f"{self.marker['io_volume']}:{IO}"]
        if self.work:
            mounts += ["-v", f"{self.marker['work_volume']}:{self.work}"]
        return [
            *self.engine.command,
            "run",
            "--name",
            self.name,
            "--label",
            f"{LABEL}={self.label}",
            *HARDENING,
            *self.parent,
            *(x for k, v in sorted(passed.items()) for x in ("--env", f"{k}={v}")),
            "--workdir=/tmp",
            *mounts,
            "--entrypoint=python3",
            self.image_id,
            "-I",
            f"{IO}/relay.py",
            "--socket",
            f"{IO}/{SOCKET_NAME}",
            "--exit-file",
            f"{IO}/{EXIT_NAME}",
            "--",
            f"{IO}/nanna",
            *argv,
        ]

    def bridge(self, upstream=None):
        return Bridge(self.io, upstream)

    def mirror(self):
        return Mirror(self.io / TRANSCRIPT_NAME, self.record / TRANSCRIPT_NAME)

    def exit_code(self):
        data = read_regular(self.io / EXIT_NAME)
        try:
            return int(json.loads(data)["code"])
        except (TypeError, ValueError, KeyError):
            return None

    def report(self):
        return read_regular(self.io / REPORT_NAME)

    def close(self):
        try:
            if self.lock:
                clear(self.engine, self.marker, self.record)
        finally:
            if self.lock:
                self.lock.close()
                self.lock = None


def report_lost(record, marker):
    warn(
        f"{marker['work_volume']} is gone, so the partial diff is lost; "
        f"left an empty directory at {marker['work_dir']}"
    )
    if record:
        found = {
            "partial_diff_lost": True,
            "work_dir": marker["work_dir"],
            "volume": marker["work_volume"],
            "recovered_at": time.time(),
        }
        archive.write_new(record, RECOVERY, archive.json_bytes(found))


def volume_lost(marker):
    work, volume = marker.get("work_dir"), marker.get("work_volume")
    if not volume or not os.path.islink(work) or os.path.exists(work):
        return False
    return Path(os.readlink(work)).parts[-2:] == (volume, "_data")


def clear(engine, marker, record=None):
    engine.remove_container(marker["name"])
    present = engine.volumes(marker["name"].removeprefix(NAME_PREFIX).split("-")[0])
    work = marker.get("work_volume")
    if work:
        data = engine.mountpoint(work) if work in present else None
        lost = volume_lost(marker)
        if lost or not os.path.islink(marker["work_dir"]) or data:
            restore(Path(marker["work_dir"]), data)
        if lost:
            report_lost(record, marker)
    for volume in (work, marker["io_volume"]):
        if volume in present:
            engine.remove_volume(volume)


def salvage(engine, record, marker, present):
    if marker["io_volume"] not in present:
        return
    io = engine.mountpoint(marker["io_volume"])
    if (data := read_regular(io / TRANSCRIPT_NAME)) is not None:
        kept = record / TRANSCRIPT_NAME
        if not kept.is_file() or len(data) >= kept.stat().st_size:
            kept.write_bytes(data)
    if (data := read_regular(io / REPORT_NAME)) is not None:
        archive.write_new(record, "agent_report.json", data)


def markers(scenario):
    scenario = Path(scenario)
    for path in scenario.glob(f"*/attempt-*/{MARKER}"):
        try:
            yield path.parent, json.loads(path.read_bytes())
        except (OSError, ValueError):
            warn(f"unreadable container record {path}")


def recover(settings, scenario):
    engine = Engine(settings["podman"])
    label = settings["run_label"]
    volumes = engine.volumes(label)
    containers = engine.containers(label)
    recovered, claimed = [], set()
    for record, marker in markers(scenario):
        names = {marker["io_volume"], marker.get("work_volume")}
        present = marker["name"] in containers or names & volumes
        if not present and not volume_lost(marker):
            continue
        claimed |= names | {marker["name"]}
        with open(record / LOCK, "ab") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                continue
            engine.remove_container(marker["name"])
            salvage(engine, record, marker, volumes)
            clear(engine, marker, record)
            recovered.append(marker["name"])
    for name in sorted(containers - claimed):
        engine.remove_container(name)
        recovered.append(name)
    for name in sorted(volumes - claimed):
        engine.remove_volume(name)
        recovered.append(name)
    return recovered


def invoke(settings, binary, argv, environment, **streams):
    with tempfile.TemporaryDirectory() as record:
        return invoke_in(
            Sandbox(settings, record), binary, argv, environment, **streams
        )


def invoke_in(sandbox, binary, argv, environment, **streams):
    try:
        sandbox.open(binary)
        bridge = sandbox.bridge()
        try:
            result = subprocess.run(
                sandbox.command(argv, environment),
                stdin=subprocess.DEVNULL,
                **streams,
            )
        finally:
            bridge.stop()
        code = sandbox.exit_code()
        if code is None:
            raise ContainerError(
                f"the container did not run the agent (engine exit {result.returncode})"
            )
        return code, result
    finally:
        sandbox.close()
