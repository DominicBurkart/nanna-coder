import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, script, log = sys.argv[1:]


def reply(request):
    with open(script) as f:
        steps = json.load(f)
    if isinstance(steps, dict):
        sent = json.dumps(request.get("messages", []))
        steps = next((steps[name] for name in steps if f"{name}: change" in sent), [])
    answered = sum(m.get("role") == "tool" for m in request.get("messages", []))
    if not request.get("tools"):
        message = {"role": "assistant", "content": '{"verdict":"allow"}'}
    elif answered < len(steps):
        name, arguments = steps[answered]
        call = {"name": name, "arguments": arguments}
        message = {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}
    else:
        message = {"role": "assistant", "content": "done"}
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
        with open(log, "a") as f:
            f.write(json.dumps(request) + "\n")
        self.answer(reply(request))

    def answer(self, value):
        data = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


ThreadingHTTPServer(("0.0.0.0", int(port)), Handler).serve_forever()
