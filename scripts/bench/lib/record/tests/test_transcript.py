import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import TempCase, chat_body, compact, message

import transcript


class EventLogTest(TempCase):
    def test_events_are_durable_without_close(self):
        log = transcript.EventLog(self.root / "t.jsonl")
        log.append({"event": "a"})
        self.assertEqual(
            [e["event"] for e in transcript.read_events(self.root / "t.jsonl")], ["a"]
        )

    def test_reopening_appends_and_never_truncates(self):
        path = self.root / "t.jsonl"
        transcript.EventLog(path).append({"event": "a"})
        transcript.EventLog(path).append({"event": "b"})
        self.assertEqual(
            [e["event"] for e in transcript.read_events(path)], ["a", "b"]
        )

    def test_appending_after_a_torn_line_removes_the_fragment_and_marks_it(self):
        path = self.root / "t.jsonl"
        path.write_bytes(b'{"event":"a"}\n{"event":')
        transcript.EventLog(path).append({"event": "b"})
        self.assertEqual(transcript.read_log(path)[1], [])
        self.assertEqual([e["event"] for e in transcript.read_events(path)], ["a", "b"])
        self.assertTrue(transcript.incomplete_marker(path).exists())

    def test_appending_after_a_whole_event_without_newline_keeps_it(self):
        path = self.root / "t.jsonl"
        path.write_bytes(b'{"event":"a"}')
        transcript.EventLog(path).append({"event": "b"})
        self.assertEqual([e["event"] for e in transcript.read_events(path)], ["a", "b"])
        self.assertFalse(transcript.incomplete_marker(path).exists())

    def test_a_torn_final_line_is_skipped(self):
        path = self.root / "t.jsonl"
        path.write_bytes(b'{"event":"a"}\n{"event":"b')
        self.assertEqual([e["event"] for e in transcript.read_events(path)], ["a"])

    def test_corruption_before_the_end_is_skipped_and_reported(self):
        path = self.root / "t.jsonl"
        path.write_bytes(b'{"ev\n{"event":"b"}\n[1]\n')
        events, corrupt = transcript.read_log(path)
        self.assertEqual([e["event"] for e in events], ["b"])
        self.assertEqual(corrupt, [1, 3])


class RequestEncodingTest(TempCase):
    def record(self, bodies):
        path = self.root / "t.jsonl"
        log = transcript.EventLog(path)
        encoder = transcript.RequestEncoder()
        for seq, body in enumerate(bodies):
            log.append({"event": "request", "seq": seq, **encoder.encode(seq, body)})
        return transcript.read_events(path)

    def growing(self, turns):
        history = [message("system", "s" * 50), message("user", "fix é 中")]
        bodies = []
        for n in range(turns):
            bodies.append(chat_body(list(history)))
            history.append(message("assistant", f"a{n}" + "x" * 200))
            history.append(message("tool", f"r{n}" + "y" * 200, tool_call_id="call_0"))
        return bodies

    def test_growing_history_reconstructs_byte_for_byte(self):
        bodies = self.growing(20)
        events = self.record(bodies)
        self.assertEqual(
            [r.body for r in transcript.reconstruct(events)], bodies
        )

    def test_only_new_messages_and_changed_settings_are_stored(self):
        bodies = self.growing(100)
        events = self.record(bodies)
        stored = sum(len(compact(e)) for e in events)
        self.assertLess(stored, 3 * len(bodies[-1]) + 100 * 600)
        self.assertEqual(len(events[-1]["messages"]), 2)
        self.assertEqual(sum("rest" in e for e in events), 1)
        self.assertFalse(any(e["prefix_changed"] for e in events))

    def test_a_rewritten_prefix_is_flagged_and_still_reconstructs(self):
        first = chat_body([message("system", "s"), message("user", "u")])
        second = chat_body([message("system", "summary"), message("user", "u")])
        third = chat_body([message("system", "summary")])
        events = self.record([first, second, third])
        self.assertEqual(
            [e["prefix_changed"] for e in events], [False, True, True]
        )
        self.assertEqual(
            [r.body for r in transcript.reconstruct(events)], [first, second, third]
        )

    def test_interleaved_conversations_keep_their_own_base(self):
        a1 = chat_body([message("user", "a")])
        b1 = chat_body([message("user", "b")])
        a2 = chat_body([message("user", "a"), message("assistant", "ok")])
        events = self.record([a1, b1, a2])
        self.assertEqual((events[2]["base"], events[2]["prefix_len"]), (0, 1))
        self.assertFalse(events[2]["prefix_changed"])

    def test_non_canonical_json_is_kept_verbatim(self):
        body = b'{ "model": "m", "messages": [ {"role":"user","content":"1e-07"} ], "x": 1E-7 }'
        events = self.record([body])
        self.assertEqual(transcript.reconstruct(events)[0].body, body)

    def test_duplicate_keys_and_non_json_survive(self):
        bodies = [b'{"messages":[],"a":1,"a":2}', b"not json", b"\xff\x00", b""]
        events = self.record(bodies)
        self.assertEqual([r.body for r in transcript.reconstruct(events)], bodies)

    def test_a_tampered_transcript_is_detected(self):
        events = self.record(self.growing(3))
        events[0]["messages"][0]["content"] = "forged"
        with self.assertRaises(ValueError):
            transcript.reconstruct(events)


if __name__ == "__main__":
    unittest.main()
