import json
import os
import re
import signal
import subprocess
import sys
import threading
import time

repo, script, log, errors = sys.argv[1:]
SLOW = "#[test]\nfn slow() { std::thread::sleep(std::time::Duration::from_secs(%d)); }\n"
ALONE = """#[test]
fn a_check_sees_one_worktree() {
    assert!(!std::path::Path::new("/nanna-dev").exists());
    let volume: Vec<_> = std::fs::read_dir("/workspace").unwrap().collect();
    assert_eq!(volume.len(), 1, "{volume:?}");
    assert!(std::path::Path::new("src/MARK.rs").exists());
    std::fs::write("../left-by-a-check", "").unwrap();
}
"""

with open(f"{repo}/src/lib.rs") as f:
    LIBRARY = f.read()


class Server:
    def __init__(self):
        command = ["nanna", "mcp-serve", "--audit-model", "gemma4:e4b"]
        pipe = subprocess.PIPE
        with open(errors, "a") as stderr:
            self.process = subprocess.Popen(command, stdin=pipe, stdout=pipe, stderr=stderr, cwd=repo)
        self.replies = {}
        self.arrived = threading.Condition()
        self.foreign = []
        self.ended = False
        self.last = 0
        threading.Thread(target=self.read, daemon=True).start()
        self.result(self.request("initialize", {}))
        self.notify("notifications/initialized", {})

    def read(self):
        for line in self.process.stdout:
            try:
                message = json.loads(line)
                ours = message["jsonrpc"] == "2.0"
            except (ValueError, TypeError, KeyError):
                ours = False
            with self.arrived:
                if not ours:
                    self.foreign.append(line)
                elif "id" in message:
                    self.replies[message["id"]] = message
                self.arrived.notify_all()
        with self.arrived:
            self.ended = True
            self.arrived.notify_all()

    def notify(self, method, params, **extra):
        message = {"jsonrpc": "2.0", "method": method, "params": params, **extra}
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.last += 1
        self.notify(method, params, id=self.last)
        return self.last

    def result(self, number, limit=900):
        with self.arrived:
            done = self.arrived.wait_for(lambda: number in self.replies or self.ended, limit)
            assert done and number in self.replies, f"no reply to request {number}"
            reply = self.replies.pop(number)
        assert "result" in reply, reply
        return reply["result"]

    def assign(self, name, branch):
        arguments = {
            "description": f"{name}: change src/lib.rs",
            "repo_path": repo,
            "identity": "implementer",
            "branch": branch,
        }
        return self.request("tools/call", {"name": "assign_task", "arguments": arguments})

    def task(self, number):
        result = self.result(number)
        assert not result.get("isError"), result
        return json.loads(result["content"][0]["text"])

    def closed(self):
        with self.arrived:
            assert self.arrived.wait_for(lambda: self.ended, 120), "the server's output stayed open"
        assert not self.foreign, self.foreign
        return self.process.wait(60)


def heard(name):
    with open(log) as f:
        requests = [json.loads(line) for line in f]
    mine = [r["messages"] for r in requests if r.get("tools") and f"{name}: change" in json.dumps(r["messages"])]
    longest = max(mine, key=len, default=[])
    return "\n".join(m["content"] for m in longest if m.get("role") == "tool")


def checks():
    names = subprocess.run(["podman", "ps", "--format", "{{.Names}}"], capture_output=True, text=True, check=True)
    return re.findall(r"^nanna-dev-[0-9a-f]{16}-([0-9]+)-check$", names.stdout, re.M)


def until(what, done, limit=600):
    started = time.monotonic()
    while not done():
        assert time.monotonic() - started < limit, what
        time.sleep(0.2)


def git(*arguments):
    identity = ["-c", "commit.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    out = subprocess.run(["git", *identity, *arguments], cwd=repo, capture_output=True, text=True, check=True)
    return out.stdout.strip()


def write(path, content):
    return ["write_file", {"path": path, "content": content}]


def steps(name, body):
    return [
        write(f"src/{name}.rs", body),
        write("src/lib.rs", f"pub mod {name};\n{LIBRARY}"),
        ["cargo_check", {}],
        write(f"src/{name}.rs", "pub fn fixed() {}\n"),
        write("tests/alone.rs", ALONE.replace("MARK", name)),
        write("tests/slow.rs", SLOW % 20),
        ["cargo_test", {}],
    ]


scripts = {
    "alpha": steps("alpha", "pub fn alpha() -> u64 { \"text\" }\n"),
    "beta": steps("beta", "pub fn beta() -> u64 { missing_in_beta }\n"),
    "unbuilt": [["git_status", {}]],
    "endless": [write("tests/slow.rs", SLOW % 600), ["cargo_test", {"test_filter": "slow"}]],
    "after": [["cargo_check", {}]],
}
with open(script, "w") as f:
    json.dump(scripts, f)
open(log, "w").close()

server = Server()

first = git("rev-parse", "HEAD")
git("commit", "-q", "--allow-empty", "-m", "made while the server runs")
second = git("rev-parse", "HEAD")

print("== a commit without an image runs, and its result names the build command")
result = server.task(server.assign("unbuilt", second))
assert f"nanna dev-image build --commit {second}" in result["no_cargo_tools"], result
subprocess.run(["nanna", "dev-image", "build", "--commit", second], cwd=repo, check=True)

print("== two tasks at once each get their own compiler error and their own worktree")
alpha = server.assign("alpha", first)
beta = server.assign("beta", second)
until("the checks never overlapped", lambda: sorted(checks()) == ["0", "1"])
for name, number, code, other in [("alpha", alpha, "E0308", "E0425"), ("beta", beta, "E0425", "E0308")]:
    result = server.task(number)
    said = heard(name)
    print(said)
    assert "no_cargo_tools" not in result, result
    assert f"error[{code}]" in said and f"src/{name}.rs" in said, said
    assert other not in said, said
    assert "test a_check_sees_one_worktree ... ok" in said and "test slow ... ok" in said, said
    changed = {"src/lib.rs", f"src/{name}.rs", "tests/alone.rs", "tests/slow.rs"}
    assert set(result["files_modified"]) == changed, result

print("== a cancelled task's check is stopped, and both slots serve again")
number = server.assign("endless", first)
until("the endless check never ran", lambda: len(checks()) == 1)
server.notify("notifications/cancelled", {"requestId": number})
until("the cancelled check still runs", lambda: not checks(), 60)
for number in [server.assign("after", first), server.assign("after", second)]:
    result = server.task(number)
    assert "no_cargo_tools" not in result, result
    assert [call["tool_name"] for call in result["tool_calls_made"]] == ["cargo_check"], result
assert '"success":true' in heard("after").replace(" ", "").replace("\\", ""), heard("after")

print("== closing the client's end during a check ends the server")
server.assign("endless", second)
until("the last check never ran", lambda: len(checks()) == 1)
server.process.stdin.close()
assert server.closed() == 0
until("a check outlived the server", lambda: not checks(), 60)

print("== so does killing the server")
server = Server()
server.assign("endless", second)
until("the killed server's check never ran", lambda: len(checks()) == 1)
os.kill(server.process.pid, signal.SIGKILL)
assert server.closed() == -signal.SIGKILL
until("a check outlived the killed server", lambda: not checks(), 60)
