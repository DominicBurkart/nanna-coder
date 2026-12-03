import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "gemma4:e4b"
DIGEST = "dc35e8d9c6061baa6f0fa870975ab6932e2542b579b13ea0f199fa4bb7300c9c"


def reply(message):
    return {
        "model": MODEL, "created_at": "2026-01-01T00:00:00Z", "message": message, "done": True,
        "done_reason": "stop", "total_duration": 1, "prompt_eval_count": 10, "eval_count": 5,
    }


def edit_turn(path="BENCH_SMOKE.txt", content="written by the fake model\n"):
    return reply({
        "role": "assistant", "content": "",
        "tool_calls": [{"function": {"name": "write_file", "arguments": {"path": path, "content": content}}}],
    })


def finish_turn(text="done"):
    return reply({"role": "assistant", "content": text})


class FakeModel:
    def __init__(self, script=None, host="127.0.0.1"):
        self.script = list(script or [edit_turn(), finish_turn()])
        self.chats = []
        self.paths = []
        owner = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def send(self, value):
                data = json.dumps(value).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data + b"")

            def do_GET(self):
                owner.paths.append(("GET", self.path))
                if self.path == "/api/version":
                    self.send({"version": "0.0.0-fake"})
                elif self.path == "/api/tags":
                    self.send({"models": [{"name": MODEL, "model": MODEL, "digest": DIGEST, "size": 1}]})
                else:
                    self.send({})

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                owner.paths.append(("POST", self.path))
                if self.path == "/api/chat":
                    owner.chats.append(json.loads(body or b"{}"))
                    index = min(len(owner.chats) - 1, len(owner.script) - 1)
                    self.send(owner.script[index])
                elif self.path == "/api/show":
                    self.send({"parameters": "num_ctx 65536", "details": {}, "model_info": {}})
                else:
                    self.send({})

        self.server = ThreadingHTTPServer((host, 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://{host}:{self.server.server_address[1]}"

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()
