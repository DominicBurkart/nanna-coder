import http.client
import ipaddress
import json
import select
import socket
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import transcript

METRICS = (
    "prompt_eval_count",
    "eval_count",
    "total_duration",
    "load_duration",
    "prompt_eval_duration",
    "eval_duration",
    "done_reason",
)
HOP_BY_HOP = {"connection", "keep-alive", "transfer-encoding", "content-length"}
FIRST_PAUSE_SECONDS = 1
LONGEST_PAUSE_SECONDS = 120
ALLOWED = (("POST", "/api/chat"), ("POST", "/api/show"), ("GET", "/api/tags"))
CHAT = ("POST", "/api/chat")
CHAT_RETRY_PAUSES = (5, 15, 30, 60, 120, 240)
CHAT_RETRY_WINDOW_SECONDS = 3600
RETRIED_STATUSES = (500, 502, 503, 504)
REFUSED_PATH_CHARS = 200
DEFAULT_REQUEST_LIMIT_SECONDS = 86400
LIMIT_MARGIN = 0.95
REASON_CHARS = 500


def metrics_from(body):
    lines = body.strip().split(b"\n")
    for candidate in (body, lines[-1]):
        try:
            value = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(value, dict):
            return {k: value[k] for k in METRICS if k in value}
    return {}


def streamed(body):
    try:
        return json.loads(body).get("stream", True) is not False
    except (ValueError, AttributeError):
        return True


def merge_options(body, forced):
    try:
        request = json.loads(body)
    except ValueError:
        return body
    if not isinstance(request, dict):
        return body
    options = request.get("options")
    request["options"] = {**(options if isinstance(options, dict) else {}), **forced}
    return json.dumps(request).encode()


def warn(message):
    print(f"swebench-record: {message}", file=sys.stderr, flush=True)


class ClientWatch:
    def __init__(self, client, upstream):
        self.client = client
        self.upstream = upstream
        self.gone = threading.Event()
        self.done = threading.Event()
        self.thread = threading.Thread(target=self.watch, daemon=True)
        self.thread.start()

    def watch(self):
        while not self.done.is_set():
            try:
                readable, _, _ = select.select([self.client], [], [], 0.1)
                if not readable:
                    continue
                if self.client.recv(1, socket.MSG_PEEK):
                    return
            except (OSError, ValueError):
                pass
            if not self.done.is_set():
                self.gone.set()
                try:
                    self.upstream.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
            return

    def close(self):
        self.done.set()
        self.thread.join()


class Retry(Exception):
    def __init__(self, reason, status=None):
        super().__init__(reason)
        self.reason = reason
        self.status = status


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def read_body(self):
        if "chunked" in self.headers.get("Transfer-Encoding", "").lower():
            body = b""
            while True:
                size = int(self.rfile.readline().split(b";")[0], 16)
                if not size:
                    while self.rfile.readline() not in (b"\r\n", b"\n", b""):
                        pass
                    return body
                body += self.rfile.read(size)
                self.rfile.readline()
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        if len(body) != length:
            raise ConnectionError("client closed during the request body")
        return body

    def refuse(self, status, message):
        data = json.dumps({"error": message}).encode()
        try:
            self.send_response_only(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)
        except OSError:
            pass

    def record(self, event, sync=True):
        try:
            self.server.owner.log.append(event, sync=sync)
        except (OSError, ValueError) as error:
            warn(f"could not record {event['event']}: {error}")

    def client_gone(self):
        try:
            readable = select.select([self.connection], [], [], 0)[0]
            return bool(readable) and not self.connection.recv(1, socket.MSG_PEEK)
        except OSError:
            return True

    def reach(self, connection, seq):
        deadline = time.monotonic() + self.server.owner.connect_wait
        pause = FIRST_PAUSE_SECONDS
        while True:
            try:
                return connection.connect()
            except OSError as error:
                if time.monotonic() + pause > deadline or self.client_gone():
                    raise
                self.record(
                    {
                        "event": "upstream_retry",
                        "seq": seq,
                        "error": f"{type(error).__name__}: {error}",
                        "pause_s": pause,
                    }
                )
                time.sleep(pause)
                pause = min(pause * 2, LONGEST_PAUSE_SECONDS)

    def forward(self):
        self.close_connection = True
        owner = self.server.owner
        started = time.monotonic()
        try:
            body = self.read_body()
        except (OSError, ValueError) as error:
            self.record({"event": "client_disconnect", "seq": None, "phase": str(error)})
            return
        if (self.command, self.path) not in ALLOWED:
            path = self.path[:REFUSED_PATH_CHARS]
            self.record({"event": "refused", "method": self.command, "path": path})
            warn(f"refused {self.command} {path!r}")
            self.refuse(403, "the recording proxy does not forward this request")
            return
        if owner.chat_options and self.path == "/api/chat":
            body = merge_options(body, owner.chat_options)
        try:
            with owner.lock:
                seq = owner.sequence
                encoded = owner.encoder.encode(seq, body)
                owner.log.append(
                    {
                        "event": "request",
                        "seq": seq,
                        "method": self.command,
                        "path": self.path,
                        **encoded,
                    }
                )
                owner.sequence += 1
        except (OSError, ValueError) as error:
            with owner.lock:
                owner.encoder = transcript.RequestEncoder()
            warn(f"refusing a request that cannot be recorded: {error}")
            self.refuse(507, "request could not be recorded")
            return

        def elapsed():
            return round(time.monotonic() - started, 3)

        chat = (self.command, self.path) == CHAT
        buffered = chat and not streamed(body)
        pauses = iter(owner.retry_pauses if chat else ())
        pause = next(pauses, None)
        while True:
            began = time.monotonic()

            def room():
                if pause is None:
                    return False
                spent = time.monotonic() - started
                last = time.monotonic() - began
                if spent + pause > owner.retry_window:
                    return False
                return spent + pause + last < owner.request_limit * LIMIT_MARGIN

            try:
                self.attempt(seq, body, buffered, room, elapsed)
                return
            except Retry as retry:
                event = {
                    "event": "upstream_retry",
                    "seq": seq,
                    "reason": retry.reason[:REASON_CHARS],
                    "pause_s": pause,
                    "elapsed_s": elapsed(),
                }
                if retry.status is not None:
                    event["status"] = retry.status
                self.record(event)
                warn(f"request {seq}: {retry.reason}; trying again in {pause} s")
                if not self.wait_for_client(pause):
                    self.record(
                        {
                            "event": "client_disconnect",
                            "seq": seq,
                            "phase": "retry_pause",
                            "elapsed_s": elapsed(),
                        }
                    )
                    return
                pause = next(pauses, None)

    def wait_for_client(self, seconds):
        deadline = time.monotonic() + seconds
        while True:
            if self.client_gone():
                return False
            left = deadline - time.monotonic()
            if left <= 0:
                return True
            time.sleep(min(left, 0.1))

    def attempt(self, seq, body, buffered, room, elapsed):
        owner = self.server.owner
        connection = owner.connect()
        watch = None
        phase = "connecting"
        try:
            self.reach(connection, seq)
            phase = "waiting"
            watch = ClientWatch(self.connection, connection.sock)
            connection.putrequest(
                self.command,
                owner.prefix + self.path,
                skip_host=True,
                skip_accept_encoding=True,
            )
            connection.putheader("Host", owner.netloc)
            for name, value in self.headers.items():
                if name.lower() not in HOP_BY_HOP | {"host"}:
                    connection.putheader(name, value)
            if body or self.command in ("POST", "PUT", "PATCH"):
                connection.putheader("Content-Length", str(len(body)))
            connection.endheaders(body or None)
            response = connection.getresponse()
            phase = "streaming"
            if response.status in RETRIED_STATUSES and room():
                said = response.read(REASON_CHARS).decode("utf-8", "replace")
                raise Retry(f"HTTP {response.status}: {said}", response.status)
            self.relay(seq, response, watch, elapsed, buffered)
        except (OSError, http.client.HTTPException) as error:
            if watch and watch.gone.is_set():
                self.record(
                    {
                        "event": "client_disconnect",
                        "seq": seq,
                        "phase": phase,
                        "elapsed_s": elapsed(),
                    }
                )
            else:
                unsent = phase == "waiting" or (buffered and phase == "streaming")
                if unsent and room():
                    raise Retry(f"{type(error).__name__}: {error}") from error
                self.record(
                    {
                        "event": "upstream_error",
                        "seq": seq,
                        "phase": phase,
                        "error": f"{type(error).__name__}: {error}",
                        "elapsed_s": elapsed(),
                    }
                )
                if unsent or phase == "connecting":
                    self.refuse(502, "upstream request failed")
        finally:
            if watch:
                watch.close()
            connection.close()

    def relay(self, seq, response, watch, elapsed, buffered):
        length = response.getheader("Content-Length")
        chunked = bool(response.chunked) and not buffered
        has_body = self.command != "HEAD" and response.status not in (204, 304)
        self.record(
            {
                "event": "response_start",
                "seq": seq,
                "status": response.status,
                "content_type": response.getheader("Content-Type"),
                "elapsed_s": elapsed(),
            },
            sync=False,
        )
        client_error = None

        def to_client(action):
            nonlocal client_error
            if client_error is None:
                try:
                    action()
                except OSError as error:
                    client_error = f"{type(error).__name__}: {error}"

        def head():
            self.send_response_only(response.status, response.reason)
            for name, value in response.getheaders():
                if name.lower() not in HOP_BY_HOP:
                    self.send_header(name, value)
            if buffered and has_body:
                self.send_header("Content-Length", str(len(body)))
            elif length is not None:
                self.send_header("Content-Length", length)
            elif chunked:
                self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()

        body = bytearray()
        if chunked:
            to_client(head)
        while has_body:
            piece = response.read1(65536)
            if not piece:
                break
            body += piece
            if chunked:
                self.record(
                    {
                        "event": "response_chunk",
                        "seq": seq,
                        **transcript.encode_bytes(bytes(piece)),
                    },
                    sync=False,
                )
                to_client(lambda: self.wfile.write(b"%x\r\n%s\r\n" % (len(piece), piece)))
        unframed = length is None and not response.chunked
        if response.length or (unframed and watch.gone.is_set()):
            raise http.client.IncompleteRead(bytes(body))
        event = {
            "event": "response",
            "seq": seq,
            "status": response.status,
            "chunked": chunked,
            "bytes": len(body),
            "body_sha256": transcript.sha256(bytes(body)),
            "elapsed_s": elapsed(),
            "metrics": metrics_from(bytes(body)),
        }
        if not chunked:
            event.update(transcript.encode_bytes(bytes(body)))
        self.record(event)
        if chunked:
            to_client(lambda: self.wfile.write(b"0\r\n\r\n"))
        else:
            to_client(head)
            to_client(lambda: self.wfile.write(bytes(body)))
        if client_error:
            self.record(
                {"event": "client_write_error", "seq": seq, "error": client_error}
            )

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = forward
    do_OPTIONS = do_TRACE = do_CONNECT = forward


class Server(ThreadingHTTPServer):
    daemon_threads = False
    block_on_close = False

    def handle_error(self, request, client_address):
        warn(f"proxy handler failed: {sys.exc_info()[1]!r}")

    def process_request(self, request, client_address):
        thread = threading.Thread(
            target=self.process_request_thread,
            args=(request, client_address),
            daemon=True,
        )
        self.owner.handlers.append(thread)
        thread.start()


class RecordingProxy:
    def __init__(
        self,
        upstream,
        log,
        host="127.0.0.1",
        port=0,
        connect_wait=0,
        retry_pauses=(),
        retry_window=CHAT_RETRY_WINDOW_SECONDS,
        request_limit=DEFAULT_REQUEST_LIMIT_SECONDS,
        chat_options=None,
    ):
        self.chat_options = dict(chat_options or {})
        self.connect_wait = connect_wait
        self.retry_pauses = tuple(retry_pauses)
        self.retry_window = retry_window
        self.request_limit = request_limit
        try:
            loopback = ipaddress.IPv4Address(host).is_loopback
        except ValueError:
            loopback = False
        if not loopback:
            raise ValueError(f"refusing to bind a non-loopback address: {host!r}")
        parsed = urllib.parse.urlsplit(upstream)
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError("upstream must be an http or https URL")
        self.secure = parsed.scheme == "https"
        self.host = parsed.hostname
        self.port = parsed.port or (443 if self.secure else 11434)
        self.netloc = parsed.netloc.rsplit("@", 1)[-1]
        self.prefix = parsed.path.rstrip("/").removesuffix("/v1")
        self.log = log
        self.encoder = transcript.RequestEncoder()
        self.sequence = 0
        self.lock = threading.Lock()
        self.handlers = []
        self.thread = None
        self.server = Server((host, port), Handler)
        self.server.owner = self
        self.address = (host, self.server.server_address[1])
        self.url = f"http://{host}:{self.address[1]}"

    def connect(self):
        kind = http.client.HTTPSConnection if self.secure else http.client.HTTPConnection
        connection = kind(self.host, self.port)
        connection.timeout = None
        return connection

    def start(self):
        self.thread = threading.Thread(
            target=self.server.serve_forever, args=(0.1,), daemon=True
        )
        self.thread.start()

    def stop(self, grace=10.0):
        if self.thread:
            self.server.shutdown()
            self.thread = None
        deadline = time.monotonic() + grace
        for handler in list(self.handlers):
            handler.join(max(0.0, deadline - time.monotonic()))
        self.server.server_close()
