import argparse
import json
import os
import queue
import signal
import socket
import subprocess
import sys
import threading

PLACEHOLDER = "{relay}"
CONTROL_WAIT_SECONDS = 120
NOT_CONNECTED_EXIT = 70


def pump(source, sink):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
    except OSError:
        pass
    try:
        sink.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def splice(client, host):
    back = threading.Thread(target=pump, args=(host, client), daemon=True)
    back.start()
    pump(client, host)
    back.join()
    client.close()
    host.close()


class Relay:
    def __init__(self, path):
        directory, name = os.path.split(path)
        before = os.getcwd()
        self.unix = socket.socket(socket.AF_UNIX)
        os.chdir(directory)
        try:
            self.unix.bind(name)
        finally:
            os.chdir(before)
        self.unix.listen(32)
        self.tcp = socket.create_server(("127.0.0.1", 0))
        self.url = f"http://127.0.0.1:{self.tcp.getsockname()[1]}"
        self.idle = queue.Queue()
        self.connected = threading.Event()
        self.lost = threading.Event()
        self.child = None
        self.lock = threading.Lock()
        for target in (self.accept_host, self.accept_agent):
            threading.Thread(target=target, daemon=True).start()

    def accept_host(self):
        while True:
            connection, _ = self.unix.accept()
            threading.Thread(
                target=self.greet, args=(connection,), daemon=True
            ).start()

    def greet(self, connection):
        line = b""
        while not line.endswith(b"\n"):
            piece = connection.recv(1)
            if not piece:
                return
            line += piece
        if line == b"data\n":
            self.idle.put(connection)
        elif line == b"control\n" and not self.connected.is_set():
            self.connected.set()
            try:
                while connection.recv(4096):
                    pass
            except OSError:
                pass
            self.abandon()

    def abandon(self):
        with self.lock:
            self.lost.set()
            if self.child:
                self.child.kill()

    def accept_agent(self):
        while True:
            client, _ = self.tcp.accept()
            threading.Thread(target=self.serve, args=(client,), daemon=True).start()

    def serve(self, client):
        try:
            spoke = client.recv(1, socket.MSG_PEEK)
        except OSError:
            spoke = b""
        if not spoke:
            client.close()
            return
        splice(client, self.idle.get())


def main(argv=None):
    parser = argparse.ArgumentParser(prog="relay.py")
    parser.add_argument("--socket", required=True)
    parser.add_argument("--exit-file", required=True)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    relay = Relay(args.socket)

    def forward(number, _frame):
        if relay.child is None:
            os._exit(128 + number)
        relay.child.send_signal(number)

    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
        signal.signal(number, forward)
    if not relay.connected.wait(CONTROL_WAIT_SECONDS):
        print("relay: the host never connected", file=sys.stderr)
        return NOT_CONNECTED_EXIT
    child = subprocess.Popen(
        [item.replace(PLACEHOLDER, relay.url) for item in command]
    )
    with relay.lock:
        relay.child = child
        if relay.lost.is_set():
            child.kill()
    code = child.wait()
    partial = args.exit_file + ".partial"
    with open(partial, "w") as handle:
        json.dump({"code": code}, handle)
    os.replace(partial, args.exit_file)
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    status = main()
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(status)
