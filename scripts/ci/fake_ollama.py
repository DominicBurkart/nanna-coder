import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PATCHED = "pub fn add() {}\npub fn sub() {}\n"


def reply(request):
    tools_offered = bool(request.get("tools"))
    tool_answered = any(m.get("role") == "tool" for m in request.get("messages", []))
    if not tools_offered:
        message = {"role": "assistant", "content": '{"verdict":"allow"}'}
    elif tool_answered:
        message = {"role": "assistant", "content": "done"}
    else:
        call = {"name": "write_file", "arguments": {"path": "src/lib.rs", "content": PATCHED}}
        message = {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}
    return {"model": request.get("model"), "message": message, "done": True}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.answer({"models": []})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        try:
            request = json.loads(body)
        except ValueError:
            self.answer({"models": []})
            return
        self.answer(reply(request))

    def answer(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), Handler).serve_forever()
