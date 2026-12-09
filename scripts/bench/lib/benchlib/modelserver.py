import json
import os
import time
import urllib.request
from pathlib import Path

from .engine import EngineError, check_url

READY_SECONDS = 180
PULL_SECONDS = 4 * 3600


def get_json(url, timeout=30):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        return json.loads(response.read())


def gpu_choice(environ=None):
    environ = os.environ if environ is None else environ
    wanted = (environ.get("BENCH_GPU") or "auto").strip().lower()
    if wanted not in ("auto", "none", "rocm"):
        raise EngineError(f"BENCH_GPU must be auto, none or rocm, got {wanted!r}")
    if wanted == "auto":
        return "rocm" if Path("/dev/kfd").exists() else "none"
    if wanted == "rocm" and not Path("/dev/kfd").exists():
        raise EngineError("BENCH_GPU=rocm was requested but /dev/kfd does not exist")
    return wanted


def image_for(pins, gpu):
    return pins["ollama"]["rocm" if gpu == "rocm" else "cpu"]["image"]


def free_port():
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def run_command(names, image, slice_name, gpu, num_ctx, port):
    command = [
        "run", "-d", "--name", names["model"], f"--cgroup-parent={slice_name}", "--pull=never",
        "-p", f"127.0.0.1:{port}:11434", "-v", f"{names['models']}:/root/.ollama",
        "-e", "OLLAMA_NUM_PARALLEL=1", "-e", f"OLLAMA_CONTEXT_LENGTH={num_ctx}", "-e", "OLLAMA_KEEP_ALIVE=-1",
        "-e", "OLLAMA_HOST=0.0.0.0:11434",
    ]
    if gpu == "rocm":
        command += ["--device", "/dev/kfd", "--device", "/dev/dri", "--group-add", "keep-groups"]
    return command + [image]


def wait_ready(url, seconds=READY_SECONDS, clock=time.monotonic, sleep=time.sleep):
    end = clock() + seconds
    while clock() < end:
        try:
            return get_json(f"{url}/api/version", timeout=5)["version"]
        except (OSError, ValueError, KeyError):
            sleep(1)
    raise EngineError(f"the model server did not answer within {seconds} s")


def model_digest(url, name):
    for item in get_json(f"{url}/api/tags").get("models", []):
        if item.get("name") == name or item.get("model") == name:
            digest = item.get("digest") or ""
            return digest if digest.startswith("sha256:") else f"sha256:{digest}"
    return None


def verify_model(url, pins):
    found = model_digest(url, pins["model"]["name"])
    if found != pins["model"]["digest"]:
        raise EngineError(
            f"the model {pins['model']['name']} has digest {found}, pinned {pins['model']['digest']}"
        )
    return found


def start(engine, pins, names, slice_name, gpu, num_ctx, logs, port):
    image = image_for(pins, gpu)
    if not engine.image_exists(image):
        engine.run("pull", "-q", image, timeout=3600)
    url = check_url(f"http://127.0.0.1:{port}")
    if engine.container_state(names["model"]) != "running":
        engine.remove_container(names["model"])
        if not engine.volume_exists(names["models"]):
            engine.run("volume", "create", names["models"])
        engine.run(*run_command(names, image, slice_name, gpu, num_ctx, port))
    version = wait_ready(url)
    if model_digest(url, pins["model"]["name"]) is None:
        with open(Path(logs) / "model-pull.log", "ab") as log:
            result = engine.run("exec", names["model"], "ollama", "pull", pins["model"]["name"], timeout=PULL_SECONDS)
            log.write((result.stdout + result.stderr).encode())
    digest = verify_model(url, pins)
    ident = engine.run("inspect", "--format", "{{.Id}}", names["model"]).stdout.strip()
    return {
        "url": url, "ollama_version": version, "model_digest": digest, "image": image, "gpu": gpu,
        "container_id": ident, "scope": f"libpod-{ident}.scope",
    }


def stop(engine, names):
    engine.remove_container(names["model"])


def write_cgroup_file(path, slice_directory, scope):
    settings_path = Path(path)
    settings_path.write_text(str(Path(slice_directory) / scope) + "\n")
