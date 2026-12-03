import json
import unittest
import urllib.request

import support  # noqa: F401
from fake_model import FakeModel, edit_turn, finish_turn
from benchlib import engine


def post(url, body):
    request = urllib.request.Request(url, data=json.dumps(body).encode(), method="POST")
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.loads(response.read())


class Fake(unittest.TestCase):
    def test_it_listens_on_loopback_and_never_on_the_host_model_port(self):
        with FakeModel() as fake:
            self.assertTrue(fake.url.startswith("http://127.0.0.1:"))
            self.assertNotEqual(int(fake.url.rsplit(":", 1)[1]), 11434)
            self.assertEqual(engine.check_url(fake.url), fake.url)

    def test_the_script_is_played_in_order_and_the_last_turn_repeats(self):
        with FakeModel([edit_turn(), finish_turn("a"), finish_turn("b")]) as fake:
            seen = [post(fake.url + "/api/chat", {"messages": []})["message"] for _ in range(4)]
        self.assertIn("tool_calls", seen[0])
        self.assertEqual([m["content"] for m in seen[1:]], ["a", "b", "b"])

    def test_tags_name_the_pinned_model(self):
        with FakeModel() as fake:
            with urllib.request.urlopen(fake.url + "/api/tags", timeout=10) as response:
                tags = json.loads(response.read())
        self.assertEqual(tags["models"][0]["name"], "gemma4:e4b")

    def test_the_host_port_is_refused_by_the_url_check(self):
        for url in ("http://127.0.0.1:11434", "http://localhost:11434/api", "http://example.com:5000"):
            with self.subTest(url=url), self.assertRaises(engine.EngineError):
                engine.check_url(url)


if __name__ == "__main__":
    unittest.main()
