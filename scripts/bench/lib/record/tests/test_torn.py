import contextlib
import io
import json
import os
import resource
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import FakeOllama, chat_body, message
from test_proxy import ProxyCase

import analyze
import transcript


@contextlib.contextmanager
def file_size_limit(path, extra):
    soft, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
    resource.setrlimit(resource.RLIMIT_FSIZE, (os.path.getsize(path) + extra, hard))
    try:
        with contextlib.redirect_stderr(io.StringIO()):
            yield
    finally:
        resource.setrlimit(resource.RLIMIT_FSIZE, (soft, hard))


class FailedWrites(ProxyCase):
    history = [message("system", "s" * 100), message("user", "u" * 100)]

    def body(self, turns):
        extra = [message("assistant", f"a{n}" + "x" * 100) for n in range(turns)]
        return chat_body(self.history + extra)

    def limited_reply(self, send):
        self.limit = None
        self.fail_on = None
        self.served = 0

        def reply(handler, body):
            self.served += 1
            if self.served == self.fail_on:
                self.limit = file_size_limit(self.path, 20)
                self.limit.__enter__()
            send(handler)

        return reply

    def lift(self):
        if self.limit:
            self.limit.__exit__(None, None, None)
            self.limit = None

    def features(self):
        return analyze.transcript_features(self.path, None, None, True)

    def assert_other_turns_survive(self, bodies, turns):
        events, corrupt = transcript.read_log(self.path)
        self.assertEqual(corrupt, [])
        self.assertEqual([r.body for r in transcript.reconstruct(events)], bodies)
        found = self.features()
        self.assertEqual(found["turns"], turns)
        self.assertIs(found["transcript_incomplete"], True)

    def test_a_clean_transcript_is_complete(self):
        self.start()
        self.call(body=self.body(0))
        self.assertIs(self.features()["transcript_incomplete"], False)

    def test_a_partial_request_write_loses_only_that_request(self):
        self.start()
        self.call(body=self.body(0))
        with file_size_limit(self.path, 20):
            status, _ = self.call(body=self.body(1))
        self.assertEqual(status, 507)
        self.assertEqual(self.call(body=self.body(2))[0], 200)
        self.assert_other_turns_survive([self.body(0), self.body(2)], 2)

    def test_a_partial_response_write_loses_only_that_response(self):
        def send(handler):
            FakeOllama.send_json(handler, {"message": message("assistant", "z" * 300), "done": True})

        self.start(self.limited_reply(send))
        self.addCleanup(self.lift)
        self.call(body=self.body(0))
        self.fail_on = 2
        self.assertEqual(self.call(body=self.body(1))[0], 200)
        self.lift()
        self.call(body=self.body(2))
        self.assert_other_turns_survive([self.body(n) for n in range(3)], 3)
        self.assertEqual(self.features()["responses"], 2)

    def test_a_partial_chunk_write_loses_only_that_chunk(self):
        def send(handler):
            handler.send_response(200)
            handler.send_header("Transfer-Encoding", "chunked")
            handler.end_headers()
            data = b'{"message":{"role":"assistant","content":"' + b"z" * 300 + b'"},"done":true}\n'
            handler.wfile.write(b"%x\r\n%s\r\n0\r\n\r\n" % (len(data), data))

        self.start(self.limited_reply(send))
        self.addCleanup(self.lift)
        self.call(body=self.body(0))
        self.fail_on = 2
        status, data = self.call(body=self.body(1))
        self.assertEqual(status, 200)
        self.assertIn(b"zzz", data)
        self.lift()
        self.call(body=self.body(2))
        self.assert_other_turns_survive([self.body(n) for n in range(3)], 3)


class Damaged(ProxyCase):
    def test_a_lost_base_request_does_not_hide_later_turns(self):
        path = self.root / "t.jsonl"
        log = transcript.EventLog(path)
        encoder = transcript.RequestEncoder()
        history = [message("user", "u")]
        bodies = []
        for seq in range(3):
            bodies.append(chat_body(list(history)))
            log.append({"event": "request", "seq": seq, "path": "/api/chat", **encoder.encode(seq, bodies[-1])})
            history.append(message("tool", f"r{seq}"))
        lines = path.read_bytes().split(b"\n")
        lines[1] = lines[1][:15]
        path.write_bytes(b"\n".join(lines))
        events, corrupt = transcript.read_log(path)
        self.assertEqual(corrupt, [2])
        broken = []
        self.assertEqual([r.seq for r in transcript.reconstruct(events, broken)], [0])
        self.assertEqual([seq for seq, _ in broken], [2])
        found = analyze.transcript_features(path, 4096, None, True)
        self.assertEqual(found["turns"], 2)
        self.assertIs(found["transcript_incomplete"], True)

    def test_a_finished_run_with_an_unanswered_request_is_incomplete(self):
        path = self.root / "t.jsonl"
        encoder = transcript.RequestEncoder()
        transcript.EventLog(path).append(
            {"event": "request", "seq": 0, "path": "/api/chat", **encoder.encode(0, chat_body([]))}
        )
        self.assertIs(analyze.transcript_features(path, None, None, True)["transcript_incomplete"], True)
        self.assertIs(analyze.transcript_features(path, None, None, False)["transcript_incomplete"], False)

    def test_a_missing_transcript_is_incomplete(self):
        found = analyze.transcript_features(self.root / "none.jsonl", None, None, True)
        self.assertIs(found["transcript_incomplete"], True)


del ProxyCase

if __name__ == "__main__":
    unittest.main()
