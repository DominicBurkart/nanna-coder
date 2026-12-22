import json
import os
import signal
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import container

SENTINEL = "swebench-record preflight: this task prompt must reach the model"
TIMEOUT_SECONDS = 600
TAIL_CHARS = 2000
HELP_TIMEOUT_SECONDS = 60
CONTRACT_FLAGS = ("--model-timeout-secs", "--transcript-jsonl")
MODEL_TIMEOUT_SECONDS = 86400
REPLY = {
    "model": "preflight",
    "created_at": "1970-01-01T00:00:00Z",
    "message": {"role": "assistant", "content": "done"},
    "done": True,
}


class Capture:
    def __init__(self):
        self.body = None
        self.seen = threading.Event()
        capture = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def answer(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                chat = self.path.endswith("/api/chat")
                if chat and not capture.seen.is_set():
                    capture.body = body
                    capture.seen.set()
                data = json.dumps(REPLY if chat else {}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = answer

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda *args: None
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *error):
        self.server.shutdown()
        self.server.server_close()


def without_git_variables():
    return {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}


def empty_repository(path):
    env = without_git_variables()
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    identity = ("-c", "user.name=preflight", "-c", "user.email=preflight@localhost")
    for args in (
        ("init", "--quiet"),
        (*identity, "commit", "--quiet", "--allow-empty", "-m", "preflight"),
    ):
        subprocess.run(
            ["git", "-C", str(path), *args], env=env, check=True, timeout=60
        )


def prompt_problem(body):
    try:
        messages = json.loads(body)["messages"]
        for message in messages:
            if message["role"] == "user" and SENTINEL in str(message.get("content")):
                return None
        roles = ", ".join(str(m["role"]) for m in messages) or "none"
    except (ValueError, KeyError, TypeError):
        return "its first model request could not be read"
    return (
        "no user message in its first model request contains the task prompt; "
        f"roles sent: {roles}"
    )


def observe(real_bin, model, timeout, scratch, capture, settings):
    work = scratch / "work"
    work.mkdir()
    empty_repository(work)
    argv = [
        "agent",
        "--prompt",
        SENTINEL,
        "--model",
        model,
        "--max-iterations",
        "1",
        "--work-dir",
        str(work),
        "--output-json",
        f"{container.IO}/{container.REPORT_NAME}",
        "--tools",
        "--model-timeout-secs",
        str(MODEL_TIMEOUT_SECONDS),
        "--transcript-jsonl",
        f"{container.IO}/{container.TRANSCRIPT_NAME}",
        "--ollama-url",
        container.PLACEHOLDER,
    ]
    log = scratch / "output.log"
    sandbox = container.Sandbox(settings, scratch / "record", work)
    try:
        sandbox.open(real_bin)
        with open(log, "wb") as out:
            bridge = sandbox.bridge(capture.server.server_address)
            child = subprocess.Popen(
                sandbox.command(argv, {"NANNA_NO_ENSURE_POD": "1"}),
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=out,
                start_new_session=True,
            )
            try:
                deadline = time.monotonic() + timeout
                while not capture.seen.wait(0.05):
                    if child.poll() is not None or time.monotonic() > deadline:
                        break
                code = sandbox.exit_code() if child.poll() is not None else None
            finally:
                bridge.stop()
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
    finally:
        sandbox.close()
    if capture.seen.wait(0.2):
        return prompt_problem(capture.body)
    ended = f"exit code {code}" if code is not None else f"nothing in {timeout} s"
    output = log.read_bytes().decode("utf-8", "replace")[-TAIL_CHARS:]
    return f"it made no model request ({ended}):\n{output}"


def contract_problem(real_bin, settings):
    try:
        code, result = container.invoke(
            settings,
            real_bin,
            ["agent", "--help"],
            {"NANNA_NO_ENSURE_POD": "1"},
            capture_output=True,
            timeout=HELP_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.SubprocessError) as error:
        return f"`agent --help` could not be run in the container: {error}"
    listed = result.stdout.decode("utf-8", "replace")
    if missing := [flag for flag in CONTRACT_FLAGS if flag not in listed]:
        return (
            "it predates the report schema 2 agent contract: `agent --help` "
            f"(exit code {code}) does not list {', '.join(missing)}"
        )
    return None


def check(real_bin, model, timeout, settings):
    if problem := contract_problem(real_bin, settings):
        raise SystemExit(f"preflight refused {real_bin}: {problem}")
    with tempfile.TemporaryDirectory() as scratch, Capture() as capture:
        problem = observe(
            real_bin, model, timeout, Path(scratch), capture, settings
        )
    if problem:
        raise SystemExit(f"preflight refused {real_bin}: {problem}")
