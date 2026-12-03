import json
import socket
import struct
import sys
import threading
import time
import unittest
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import FakeOllama, TempCase, chat_body, compact, message
from test_proxy import ProxyCase

import container
import relay

SHORT = (0.05, 0.05, 0.05)
OK = {"message": {"role": "assistant", "content": "done"}, "done": True}


def script(*steps):
    remaining = list(steps)

    def reply(handler, body):
        step = remaining.pop(0) if len(remaining) > 1 else remaining[0]
        if step == "reset":
            handler.connection.setsockopt(
                socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)
            )
            handler.close_connection = True
            handler.connection.close()
        elif step == "cut":
            handler.send_response_only(200)
            handler.send_header("Transfer-Encoding", "chunked")
            handler.end_headers()
            handler.wfile.write(b'4\r\n{"do\r\n')
            handler.wfile.flush()
            handler.close_connection = True
        elif step == "chunked":
            data = compact(OK)
            handler.send_response_only(200)
            handler.send_header("Transfer-Encoding", "chunked")
            handler.end_headers()
            handler.wfile.write(b"%x\r\n%s\r\n0\r\n\r\n" % (len(data), data))
        else:
            FakeOllama.send_json(handler, OK if step == 200 else {"error": "x"}, step)

    return reply


ASK = chat_body([message("user", "u")])


class Retries(ProxyCase):
    def test_a_server_error_is_retried_and_each_retry_recorded(self):
        self.start(script(500, 503, 200), retry_pauses=SHORT)
        status, data = self.call(body=ASK)
        self.assertEqual((status, json.loads(data)), (200, OK))
        self.assertEqual(len(self.fake.requests), 3)
        retries = self.events("upstream_retry")
        self.assertEqual(
            [(e["seq"], e["status"], e["pause_s"]) for e in retries],
            [(0, 500, 0.05), (0, 503, 0.05)],
        )
        (response,) = self.wait_for("response")
        self.assertEqual(response["status"], 200)

    def test_a_reset_and_a_cut_reply_are_retried_before_the_client_sees_anything(self):
        for step in ("reset", "cut"):
            with self.subTest(step=step):
                self.root = self.root / step
                self.root.mkdir()
                self.start(script(step, "chunked"), retry_pauses=SHORT)
                status, data = self.call(body=ASK)
                self.assertEqual((status, json.loads(data)), (200, OK))
                self.assertEqual(len(self.events("upstream_retry")), 1)
                self.assertIn("reason", self.events("upstream_retry")[0])
                self.assertEqual(self.events("upstream_error"), [])
                self.assertEqual(
                    self.events("response")[0]["bytes"], len(compact(OK))
                )

    def test_the_retries_are_bounded_and_the_last_answer_is_passed_on(self):
        self.start(script(500), retry_pauses=SHORT)
        status, _ = self.call(body=ASK)
        self.assertEqual(status, 500)
        self.assertEqual(len(self.fake.requests), 4)
        self.assertEqual(len(self.events("upstream_retry")), 3)

    def test_no_retry_starts_when_the_request_limit_leaves_no_room(self):
        self.start(script(500, 200), retry_pauses=(5,), request_limit=4)
        began = time.monotonic()
        status, _ = self.call(body=ASK)
        self.assertEqual(status, 500)
        self.assertLess(time.monotonic() - began, 3)
        self.assertEqual(len(self.fake.requests), 1)

    def test_a_client_error_is_not_retried(self):
        self.start(script(404, 200), retry_pauses=SHORT)
        self.assertEqual(self.call(body=ASK)[0], 404)
        self.assertEqual(len(self.fake.requests), 1)

    def test_a_client_that_leaves_ends_the_retries(self):
        self.start(script(500), retry_pauses=(30,))
        parsed = urllib.parse.urlsplit(self.proxy.url)
        client = socket.create_connection((parsed.hostname, parsed.port), timeout=10)
        client.sendall(
            b"POST /api/chat HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n\r\n%s"
            % (len(ASK), ASK)
        )
        self.wait_for("upstream_retry")
        client.close()
        self.wait_for("client_disconnect")
        self.assertEqual(len(self.fake.requests), 1)

    def test_only_chat_requests_are_retried(self):
        self.start(script(500, 200), retry_pauses=SHORT)
        self.assertEqual(self.call("GET", "/api/tags")[0], 500)
        self.assertEqual(len(self.fake.requests), 1)


class Allowlist(ProxyCase):
    def test_the_three_agent_endpoints_are_forwarded(self):
        self.start()
        for method, path in (
            ("POST", "/api/chat"),
            ("POST", "/api/show"),
            ("GET", "/api/tags"),
        ):
            self.assertEqual(self.call(method, path, ASK if method == "POST" else b"")[0], 200)
        self.assertEqual(len(self.fake.requests), 3)

    def test_everything_else_is_refused_recorded_and_never_forwarded(self):
        self.start()
        asked = [
            ("DELETE", "/api/delete"),
            ("POST", "/api/pull"),
            ("POST", "/api/generate"),
            ("GET", "/api/chat"),
            ("POST", "/api/tags"),
            ("POST", "/api/chat/"),
            ("POST", "/api/chat?x=1"),
            ("POST", "/api/%63hat"),
            ("POST", "/api/show/../delete"),
            ("PUT", "/api/chat"),
            ("HEAD", "/api/tags"),
        ]
        for method, path in asked:
            with self.subTest(method=method, path=path):
                self.assertEqual(self.call(method, path, b"{}")[0], 403)
        self.assertEqual(self.fake.requests, [])
        self.assertEqual(
            [(e["method"], e["path"]) for e in self.events("refused")], asked
        )


class EmptyConnections(TempCase):
    def setUp(self):
        super().setUp()
        self.upstream = socket.create_server(("127.0.0.1", 0))
        self.addCleanup(self.upstream.close)
        threading.Thread(target=self.echo, daemon=True).start()
        self.relay = relay.Relay(str(self.root / "relay.sock"))
        self.bridge = container.Bridge(self.root, self.upstream.getsockname())
        self.addCleanup(self.bridge.stop)
        self.assertTrue(self.relay.connected.wait(10))

    def echo(self):
        while True:
            try:
                client, _ = self.upstream.accept()
            except OSError:
                return
            with client:
                client.sendall(client.recv(100))

    def address(self):
        parsed = urllib.parse.urlsplit(self.relay.url)
        return parsed.hostname, parsed.port

    def ask(self):
        with socket.create_connection(self.address(), timeout=5) as client:
            client.sendall(b"ping")
            return client.recv(100)

    def test_connections_closed_without_a_byte_do_not_starve_the_next_one(self):
        for _ in range(3 * container.IDLE_CONNECTIONS):
            socket.create_connection(self.address(), timeout=5).close()
            time.sleep(0.02)
        self.assertEqual(self.ask(), b"ping")

    def test_silent_open_connections_do_not_starve_the_next_one(self):
        held = [
            socket.create_connection(self.address(), timeout=5)
            for _ in range(3 * container.IDLE_CONNECTIONS)
        ]
        for client in held:
            self.addCleanup(client.close)
        time.sleep(0.3)
        self.assertEqual(self.ask(), b"ping")

    def test_a_host_side_connection_is_replaced_however_it_ends(self):
        for _ in range(3 * container.IDLE_CONNECTIONS):
            self.relay.idle.get(timeout=5).close()
        self.assertEqual(self.ask(), b"ping")


if __name__ == "__main__":
    unittest.main()
