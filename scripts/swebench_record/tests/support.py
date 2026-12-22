import json
import os
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PACKAGE))


def clean_env(**extra):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(extra)
    return env


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


def message(role, content, **extra):
    return {"content": content, "role": role, **extra}


def chat_body(messages, stream=False):
    return compact(
        {
            "messages": messages,
            "model": "m:1",
            "options": {"temperature": 0.699999988079071},
            "stream": stream,
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
        }
    )


class TempCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)


class FakeOllama:
    def __init__(self, reply=None):
        self.requests = []
        self.reply = reply or self.default_reply
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def handle_any(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length)
                outer.requests.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "headers": dict(self.headers),
                        "body": body,
                    }
                )
                outer.reply(self, body)

            do_GET = do_POST = do_DELETE = handle_any

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda *args: None
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    @staticmethod
    def send_json(handler, value, status=200):
        data = compact(value)
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(data)))
        handler.end_headers()
        handler.wfile.write(data)

    def default_reply(self, handler, body):
        if handler.path == "/api/tags":
            self.send_json(handler, {"models": [{"name": "m:1", "digest": "d1g"}]})
        elif handler.path == "/api/version":
            self.send_json(handler, {"version": "0.0.test"})
        elif handler.path == "/api/ps":
            self.send_json(
                handler, {"models": [{"name": "m:1", "context_length": 4096}]}
            )
        elif handler.path == "/api/show":
            self.send_json(handler, {"parameters": "num_ctx 4096"})
        else:
            self.send_json(
                handler,
                {
                    "message": {"role": "assistant", "content": "done"},
                    "done": True,
                    "done_reason": "stop",
                    "prompt_eval_count": 11,
                    "eval_count": 3,
                    "total_duration": 5,
                },
            )

    def close(self):
        self.server.shutdown()
        self.server.server_close()


FAKE_IMAGE = "sha256:" + "ab" * 32


class FakePodman:
    def __init__(self, root):
        self.root = Path(root) / "podman"
        self.root.mkdir(parents=True, exist_ok=True)
        script = Path(__file__).resolve().parent / "fake_podman.py"
        self.command = f"{sys.executable} -I {script} {self.root}"

    def prepare_args(self):
        return ["--image", FAKE_IMAGE, "--podman", self.command]

    def calls(self):
        path = self.root / "calls.jsonl"
        if not path.is_file():
            return []
        return [json.loads(line) for line in path.read_text().splitlines()]

    def names(self, kind):
        return sorted(p.name for p in (self.root / kind).glob("*"))

    def refuse_runs(self):
        (self.root / "refuse-run").touch()
