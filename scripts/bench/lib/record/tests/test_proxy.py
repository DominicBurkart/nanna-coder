import http.client
import json
import socket
import sys
import threading
import time
import unittest
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import FakeOllama, TempCase, chat_body, compact, message

import proxy
import transcript


class ProxyCase(TempCase):
    def start(self, reply=None, upstream=None, **options):
        self.fake = FakeOllama(reply)
        self.addCleanup(self.fake.close)
        self.path = self.root / "t.jsonl"
        self.proxy = proxy.RecordingProxy(
            upstream or self.fake.url, transcript.EventLog(self.path), **options
        )
        self.proxy.start()
        self.addCleanup(self.proxy.stop)

    def call(self, method="POST", path="/api/chat", body=b"", headers=None):
        parsed = urllib.parse.urlsplit(self.proxy.url)
        conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=20)
        self.addCleanup(conn.close)
        conn.request(method, path, body=body, headers=headers or {})
        response = conn.getresponse()
        return response.status, response.read()

    def events(self, kind=None):
        found = transcript.read_events(self.path)
        return [e for e in found if kind is None or e["event"] == kind]

    def wait_for(self, kind):
        deadline = time.time() + 10
        while time.time() < deadline:
            if self.path.exists() and self.events(kind):
                return self.events(kind)
            time.sleep(0.02)
        self.fail(f"no {kind} event")


class Forwarding(ProxyCase):
    def test_request_bytes_and_headers_arrive_unaltered(self):
        self.start()
        body = chat_body([message("user", "é 中")])
        status, _ = self.call(
            body=body, headers={"Content-Type": "application/json", "X-Mark": "7"}
        )
        self.assertEqual(status, 200)
        seen = self.fake.requests[0]
        self.assertEqual(seen["body"], body)
        self.assertEqual(seen["headers"]["X-Mark"], "7")
        self.assertEqual(seen["path"], "/api/chat")

    def test_response_status_and_body_are_returned_and_recorded(self):
        self.start(
            lambda h, b: FakeOllama.send_json(h, {"error": "context exceeded"}, 500)
        )
        status, data = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual((status, json.loads(data)), (500, {"error": "context exceeded"}))
        (event,) = self.wait_for("response")
        self.assertEqual(event["status"], 500)
        self.assertEqual(json.loads(event["body"]), {"error": "context exceeded"})

    def test_token_counts_and_timing_are_recorded(self):
        self.start()
        self.call(body=chat_body([message("user", "u")]))
        (event,) = self.wait_for("response")
        self.assertEqual(event["metrics"]["prompt_eval_count"], 11)
        self.assertEqual(event["metrics"]["eval_count"], 3)
        self.assertEqual(event["metrics"]["done_reason"], "stop")
        self.assertGreaterEqual(event["elapsed_s"], 0)

    def test_get_requests_are_forwarded(self):
        self.start()
        status, data = self.call("GET", "/api/tags")
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(data)["models"][0]["digest"], "d1g")

    def test_the_request_is_persisted_before_it_reaches_upstream(self):
        persisted = []

        def reply(handler, body):
            persisted.append(len(self.events("request")))
            FakeOllama.send_json(handler, {"done": True})

        self.start(reply)
        self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(persisted, [1])

    def test_an_unwritable_log_refuses_rather_than_forwarding_unrecorded(self):
        self.start()

        def fail(event, sync=True):
            raise OSError("disk full")

        self.proxy.log.append = fail
        status, _ = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(status, 507)
        self.assertEqual(self.fake.requests, [])

    def test_streaming_chunks_pass_through_before_the_stream_ends(self):
        release = threading.Event()
        lines = [
            compact({"message": {"content": "a"}, "done": False}) + b"\n",
            compact({"done": True, "eval_count": 2, "prompt_eval_count": 9}) + b"\n",
        ]

        def reply(handler, body):
            handler.send_response(200)
            handler.send_header("Content-Type", "application/x-ndjson")
            handler.send_header("Transfer-Encoding", "chunked")
            handler.end_headers()
            for index, line in enumerate(lines):
                if index:
                    release.wait(10)
                handler.wfile.write(b"%x\r\n%s\r\n" % (len(line), line))
                handler.wfile.flush()
            handler.wfile.write(b"0\r\n\r\n")

        self.start(reply)
        parsed = urllib.parse.urlsplit(self.proxy.url)
        conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=20)
        self.addCleanup(conn.close)
        conn.request("POST", "/api/chat", body=chat_body([message("user", "u")], True))
        response = conn.getresponse()
        self.assertEqual(response.readline(), lines[0])
        self.assertFalse(release.is_set())
        self.assertEqual(len(self.wait_for("response_chunk")), 1)
        release.set()
        self.assertEqual(response.read(), lines[1])
        (event,) = self.wait_for("response")
        self.assertEqual(event["metrics"]["eval_count"], 2)
        self.assertEqual(
            transcript.response_bodies(self.events())[0], b"".join(lines)
        )

    def test_a_slow_upstream_is_waited_for_without_a_timeout(self):
        def reply(handler, body):
            time.sleep(1.5)
            FakeOllama.send_json(handler, {"done": True})

        self.start(reply)
        previous = socket.getdefaulttimeout()
        socket.setdefaulttimeout(0.3)
        self.addCleanup(socket.setdefaulttimeout, previous)
        status, _ = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(status, 200)

    def test_client_disconnect_closes_the_upstream_connection(self):
        closed = threading.Event()

        def reply(handler, body):
            handler.connection.settimeout(10)
            if handler.connection.recv(1) == b"":
                closed.set()
            handler.close_connection = True

        self.start(reply)
        parsed = urllib.parse.urlsplit(self.proxy.url)
        client = socket.create_connection((parsed.hostname, parsed.port), timeout=10)
        body = chat_body([message("user", "u")])
        client.sendall(
            b"POST /api/chat HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n\r\n%s"
            % (len(body), body)
        )
        self.wait_for("request")
        deadline = time.time() + 10
        while not self.fake.requests and time.time() < deadline:
            time.sleep(0.02)
        client.close()
        self.assertTrue(closed.wait(10))
        (event,) = self.wait_for("client_disconnect")
        self.assertEqual(event["seq"], 0)

    def test_unreachable_upstream_is_recorded(self):
        spare = socket.socket()
        spare.bind(("127.0.0.1", 0))
        port = spare.getsockname()[1]
        spare.close()
        self.start(upstream=f"http://127.0.0.1:{port}")
        status, _ = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(status, 502)
        self.assertIn("refused", self.wait_for("upstream_error")[0]["error"].lower())

    def spare_port(self):
        spare = socket.socket()
        spare.bind(("127.0.0.1", 0))
        port = spare.getsockname()[1]
        spare.close()
        return port

    def test_an_upstream_that_comes_back_within_the_wait_is_not_an_error(self):
        port = self.spare_port()
        self.start(upstream=f"http://127.0.0.1:{port}", connect_wait=30)
        listener = socket.socket()
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.addCleanup(listener.close)

        def come_back():
            time.sleep(1.5)
            listener.bind(("127.0.0.1", port))
            listener.listen()
            client, _ = listener.accept()
            client.recv(65536)
            client.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            client.close()

        threading.Thread(target=come_back, daemon=True).start()
        status, _ = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(status, 200)
        retries = self.wait_for("upstream_retry")
        self.assertEqual((retries[0]["seq"], retries[0]["pause_s"]), (0, 1))
        self.assertEqual([e for e in transcript.read_events(self.path) if e["event"] == "upstream_error"], [])

    def test_the_wait_for_an_upstream_is_bounded(self):
        self.start(upstream=f"http://127.0.0.1:{self.spare_port()}", connect_wait=1.5)
        began = time.monotonic()
        status, _ = self.call(body=chat_body([message("user", "u")]))
        self.assertEqual(status, 502)
        self.assertLess(time.monotonic() - began, 10)
        self.assertEqual(len(self.wait_for("upstream_retry")), 1)


class Binding(TempCase):
    def test_only_loopback_addresses_may_be_bound(self):
        log = transcript.EventLog(self.root / "t.jsonl")
        for host in ("0.0.0.0", "", "192.0.2.1", "::"):
            with self.subTest(host=host), self.assertRaises(ValueError):
                proxy.RecordingProxy("http://127.0.0.1:1", log, host=host)

    def test_the_default_bind_is_loopback(self):
        server = proxy.RecordingProxy(
            "http://127.0.0.1:1", transcript.EventLog(self.root / "t.jsonl")
        )
        self.addCleanup(server.stop)
        self.assertTrue(server.url.startswith("http://127.0.0.1:"))


if __name__ == "__main__":
    unittest.main()
