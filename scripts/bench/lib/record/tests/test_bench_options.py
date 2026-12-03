import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import container
import proxy


class ForcedOptions(unittest.TestCase):
    def test_options_are_added_and_override_the_agents(self):
        body = json.dumps({"model": "m", "options": {"seed": 1, "num_ctx": 65536}}).encode()
        merged = json.loads(proxy.merge_options(body, {"seed": 7, "num_thread": 3}))
        self.assertEqual(merged["options"], {"seed": 7, "num_ctx": 65536, "num_thread": 3})
        self.assertEqual(merged["model"], "m")

    def test_a_request_without_options_gets_them(self):
        merged = json.loads(proxy.merge_options(b'{"model": "m"}', {"seed": 0}))
        self.assertEqual(merged["options"], {"seed": 0})

    def test_bodies_that_are_not_json_objects_are_left_alone(self):
        for body in (b"not json", b"[1]", b""):
            self.assertEqual(proxy.merge_options(body, {"seed": 1}), body)

    def test_the_proxy_keeps_no_options_by_default(self):
        with tempfile.TemporaryDirectory() as tmp:
            made = proxy.RecordingProxy("http://127.0.0.1:1", [], port=0)
            self.assertEqual(made.chat_options, {})
            made.server.server_close()
            forced = proxy.RecordingProxy("http://127.0.0.1:1", [], port=0, chat_options={"seed": 2})
            self.assertEqual(forced.chat_options, {"seed": 2})
            forced.server.server_close()


class CgroupParent(unittest.TestCase):
    def command(self, **extra):
        settings = {"podman": ["podman"], "image_id": "sha256:" + "ab" * 32, "run_label": "r", **extra}
        with tempfile.TemporaryDirectory() as tmp:
            return container.Sandbox(settings, Path(tmp)).command(["agent"], {})

    def test_the_slice_is_passed_to_every_agent_container(self):
        self.assertIn("--cgroup-parent=nannabench_x.slice", self.command(cgroup_parent="nannabench_x.slice"))

    def test_without_a_slice_nothing_changes(self):
        self.assertFalse([a for a in self.command() if a.startswith("--cgroup-parent")])

    def test_the_hardening_flags_are_still_there(self):
        command = self.command(cgroup_parent="s.slice")
        for flag in container.HARDENING:
            self.assertIn(flag, command)


if __name__ == "__main__":
    unittest.main()
