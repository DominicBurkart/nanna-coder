import json
import os
import shlex
import subprocess
from pathlib import Path

from .settings import FORBIDDEN_PORT


class EngineError(Exception):
    pass


class Engine:
    def __init__(self, run_dir, commit, environ=None, uid=None):
        self.run_dir = Path(run_dir)
        self.uid = os.getuid() if uid is None else uid
        self.base = dict(environ if environ is not None else os.environ)
        short = commit[:8]
        self.store = self.run_dir / "store"
        self.runtime = Path(self.base.get("BENCH_RUNTIME_DIR") or f"/run/user/{self.uid}") / f"nb{short}"
        self.socket = self.run_dir / "s" / "podman.sock"
        self.tmp = self.run_dir / "tmp"

    def write_config(self):
        for path in (self.store, self.runtime, self.tmp, self.store / "config", self.store / "data-home", self.socket.parent):
            path.mkdir(parents=True, exist_ok=True, mode=0o700)
        (self.store / "storage.conf").write_text(
            f'[storage]\ndriver = "overlay"\ngraphroot = "{self.store}/root"\nrunroot = "{self.runtime}/storage"\n'
        )
        (self.store / "containers.conf").write_text(
            f'[engine]\nlock_type = "file"\ntmp_dir = "{self.runtime}/libpod/tmp"\n'
            f'events_logger = "file"\nimage_copy_tmp_dir = "{self.tmp}"\n'
        )
        (self.store / "auth.json").write_text('{"auths":{}}\n')

    def environment(self):
        env = dict(self.base)
        for name in ("DOCKER_HOST", "CONTAINER_HOST", "CONTAINER_CONNECTION", "CONTAINERS_CONF"):
            env.pop(name, None)
        env.setdefault("DBUS_SESSION_BUS_ADDRESS", f"unix:path=/run/user/{self.uid}/bus")
        env.update(
            XDG_RUNTIME_DIR=str(self.runtime),
            XDG_CONFIG_HOME=str(self.store / "config"),
            XDG_DATA_HOME=str(self.store / "data-home"),
            CONTAINERS_STORAGE_CONF=str(self.store / "storage.conf"),
            CONTAINERS_CONF_OVERRIDE=str(self.store / "containers.conf"),
            REGISTRY_AUTH_FILE=str(self.store / "auth.json"),
            TMPDIR=str(self.tmp),
        )
        return env

    def shell_exports(self):
        env = self.environment()
        names = (
            "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
            "CONTAINERS_STORAGE_CONF", "CONTAINERS_CONF_OVERRIDE", "REGISTRY_AUTH_FILE", "TMPDIR",
        )
        return [f"export {n}={shlex.quote(env[n])}" for n in names] + [
            "unset DOCKER_HOST CONTAINER_HOST CONTAINER_CONNECTION CONTAINERS_CONF"
        ]

    def remote(self):
        return ["podman", "--remote", "--url", f"unix://{self.socket}"]

    def run(self, *args, check=True, timeout=None, input=None, remote=False):
        command = [*(self.remote() if remote else ["podman"]), *args]
        result = subprocess.run(command, env=self.environment(), capture_output=True, text=True, timeout=timeout, input=input)
        if check and result.returncode != 0:
            raise EngineError(f"{' '.join(command[:4])} ... failed: {result.stderr.strip()[-2000:]}")
        return result

    def json(self, *args, remote=False):
        return json.loads(self.run(*args, remote=remote).stdout or "null")

    def image_exists(self, reference):
        return self.run("image", "exists", reference, check=False).returncode == 0

    def volume_exists(self, name):
        return self.run("volume", "exists", name, check=False).returncode == 0

    def container_state(self, name):
        result = self.run("container", "inspect", "--format", "{{.State.Status}}", name, check=False)
        return result.stdout.strip() if result.returncode == 0 else None

    def remove_container(self, name):
        self.run("rm", "-f", "-t", "5", name, check=False)

    def info_graphroot(self):
        return self.run("info", "--format", "{{.Store.GraphRoot}}").stdout.strip()


def check_url(url):
    from urllib.parse import urlsplit

    parts = urlsplit(url)
    if parts.hostname not in ("127.0.0.1", "localhost", "::1"):
        raise EngineError(f"the model server URL must be a loopback address: {url}")
    if (parts.port or 80) == FORBIDDEN_PORT:
        raise EngineError(f"port {FORBIDDEN_PORT} belongs to the host model server: refusing {url}")
    return url
