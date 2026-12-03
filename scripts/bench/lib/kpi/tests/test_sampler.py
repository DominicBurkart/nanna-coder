import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import GIB, FakeMachine, FakeOllama, TempCase, write

SCORER_ID = "b" * 64
AGENT_ID = "a" * 64
OLD_ID = "c" * 64
LISTING = {
    SCORER_ID: {
        "name": "sweb.eval.django__django-1.r",
        "image": "docker.io/swebench/sweb.eval.x86_64.django_1776_django-1:latest",
    },
    AGENT_ID: {"name": "nanna-tools", "image": "localhost/nanna-dev:latest"},
    OLD_ID: {"name": "nanna-daemon", "image": "ghcr.io/x/nanna-coder/harness:latest"},
}


class Base(TempCase):
    def setUp(self):
        super().setUp()
        import sampler

        self.sampler = sampler
        self.fake = FakeMachine(self.root)
        self.ollama = FakeOllama(
            loaded=[
                {
                    "name": "gemma4:e4b",
                    "digest": "d1",
                    "size": 11 * GIB,
                    "size_vram": 0,
                    "context_length": 65536,
                }
            ]
        )
        self.addCleanup(self.ollama.close)
        self.fake.process(100, 1, comm="harness-score", own=1.0)
        self.fake.cgroup_dir(
            "system.slice/ollama.service", memory=20 * GIB, anon=11 * GIB, cpu=100
        )
        self.listed = []

    def listing(self):
        self.listed.append(1)
        return LISTING

    def make(self, **extra):
        config = self.sampler.Config(
            root_pid=100,
            ollama_url=self.ollama.url,
            ollama_cgroup=self.fake.cgroup / "system.slice" / "ollama.service",
            model="gemma4:e4b",
            container_listing=self.listing,
            **extra,
        )
        return self.sampler.Sampler(self.fake.host(), config)


class Cpu(Base):
    def test_time_spent_before_the_first_sample_is_not_counted(self):
        sampler = self.make()
        self.assertEqual(sampler.sample()["tree"]["harness"]["cpu_s"], 0)
        self.fake.process(100, 1, own=1.5)
        self.assertEqual(sampler.sample()["tree"]["harness"]["cpu_s"], 0.5)

    def test_the_agent_group_is_the_agent_binary_and_what_it_starts(self):
        sampler = self.make()
        sampler.sample()
        self.fake.process(101, 100, own=0.1, exe="/b/python3", rss=GIB, pss=GIB)
        self.fake.process(102, 101, own=2.0, exe="/b/nanna", rss=GIB, pss=GIB)
        self.fake.process(103, 102, own=3.0, exe="/b/cargo", rss=2 * GIB, pss=GIB)
        tree = sampler.sample()["tree"]
        self.assertEqual(tree["agent"]["cpu_s"], 5.0)
        self.assertEqual(
            (tree["agent"]["pss"], tree["agent"]["rss"], tree["agent"]["procs"]),
            (2 * GIB, 3 * GIB, 2),
        )
        self.assertAlmostEqual(tree["harness"]["cpu_s"], 0.1)

    def test_an_explicit_agent_binary_path_is_matched_exactly(self):
        sampler = self.make(agent_bin="/x/agent-build")
        sampler.sample()
        self.fake.process(101, 100, own=1.0, exe="/x/agent-build")
        self.fake.process(102, 100, own=1.0, exe="/y/nanna")
        tree = sampler.sample()["tree"]
        self.assertEqual(tree["agent"]["procs"], 1)

    def test_reaped_time_is_not_counted_twice(self):
        sampler = self.make()
        sampler.sample()
        self.fake.process(102, 100, own=1.0, exe="/b/nanna")
        self.fake.process(103, 102, own=3.0, exe="/b/cargo")
        sampler.sample()
        self.fake.exit(103)
        self.fake.process(102, 100, own=1.0, children=3.5, exe="/b/nanna")
        self.assertEqual(sampler.sample()["tree"]["agent"]["cpu_s"], 4.5)

    def test_the_tail_of_an_exited_agent_stays_with_the_agent(self):
        sampler = self.make()
        sampler.sample()
        self.fake.process(102, 100, own=5.0, exe="/b/nanna")
        sampler.sample()
        self.fake.exit(102)
        self.fake.process(100, 1, own=1.0, children=5.25)
        tree = sampler.sample()["tree"]
        self.assertEqual(tree["agent"]["cpu_s"], 5.25)
        self.assertEqual(tree["harness"]["cpu_s"], 0)

    def test_short_lived_children_are_counted_through_their_parent(self):
        sampler = self.make()
        sampler.sample()
        self.fake.process(102, 100, own=1.0, exe="/b/nanna")
        sampler.sample()
        self.fake.process(102, 100, own=1.0, children=0.75, exe="/b/nanna")
        self.assertEqual(sampler.sample()["tree"]["agent"]["cpu_s"], 1.75)

    def test_a_reused_pid_is_a_new_process(self):
        sampler = self.make()
        sampler.sample()
        self.fake.process(102, 100, start=5, own=4.0, exe="/b/nanna")
        sampler.sample()
        self.fake.exit(102)
        self.fake.process(102, 100, start=9, own=1.0, exe="/b/nanna")
        self.assertEqual(sampler.sample()["tree"]["agent"]["cpu_s"], 5.0)


class ServerAndGpu(Base):
    def test_the_model_server_comes_from_its_cgroup(self):
        server = self.make().sample()["server"]
        self.assertEqual(
            (server["source"], server["memory"], server["anon"], server["cpu_s"]),
            ("cgroup", 20 * GIB, 11 * GIB, 100),
        )

    def test_without_a_cgroup_server_processes_outside_the_tree_are_used(self):
        self.fake.process(500, 1, comm="ollama", own=2.0, rss=3 * GIB)
        sampler = self.make()
        sampler.config.ollama_cgroup = self.fake.cgroup / "missing"
        server = sampler.sample()["server"]
        self.assertEqual(
            (server["source"], server["rss"], server["memory"]),
            ("process", 3 * GIB, None),
        )

    def test_only_read_requests_reach_ollama(self):
        sampler = self.make()
        sampler.start_event("agent", 2.0)
        sampler.sample()
        self.assertTrue(self.ollama.requests)
        self.assertEqual({m for m, _ in self.ollama.requests}, {"GET"})

    def test_the_server_listing_is_stored_per_model_and_not_summed(self):
        sample = self.make().sample()
        self.assertNotIn("model_vram", sample["gpu"])
        self.assertEqual(
            (sample["ollama"][0]["digest"], sample["ollama"][0]["size_vram"]),
            ("d1", 0),
        )

    def test_an_unreachable_server_is_unknown_not_zero(self):
        sampler = self.make()
        sampler.config.ollama_url = "http://127.0.0.1:1"
        sample = sampler.sample()
        self.assertIsNone(sample["ollama"])


class Containers(Base):
    def scope(self, cid, memory, cpu):
        self.fake.cgroup_dir(f"user.slice/libpod-{cid}.scope", memory=memory, cpu=cpu)

    def listing(self):
        self.listed.append(1)
        found = {cid: dict(info, mounts=[]) for cid, info in LISTING.items()}
        found[AGENT_ID]["mounts"] = [str(self.root / "work" / "repo")]
        return found

    def agent_with_workspace(self):
        (self.root / "work" / "repo").mkdir(parents=True, exist_ok=True)
        argv = ("nanna", "agent", "--work-dir", str(self.root / "work"))
        self.fake.process(102, 100, exe="/b/nanna", argv=argv)

    def test_scorer_agent_and_preexisting_containers_are_kept_apart(self):
        self.agent_with_workspace()
        self.scope(OLD_ID, 5 * GIB, 50)
        sampler = self.make()
        sampler.sample()
        self.scope(SCORER_ID, 2 * GIB, 1)
        self.scope(AGENT_ID, GIB, 3)
        containers = sampler.sample()["containers"]
        self.assertEqual(containers["scorer"]["memory"], 2 * GIB)
        self.assertEqual(containers["agent"], {"count": 1, "memory": GIB, "cpu_s": 3})
        self.assertEqual(containers["other"]["memory"], 5 * GIB)
        self.assertEqual(containers["other"]["cpu_s"], 0)

    def test_the_checkout_volume_of_an_agent_container_is_the_workspace(self):
        data = self.root / "volumes" / "nanna-swe-x-work" / "_data"
        write(data / "file", "x" * 100_000)
        io = self.root / "volumes" / "nanna-swe-x-io" / "_data"
        write(io / "nanna", "y" * 900_000)

        def listing():
            found = {AGENT_ID: dict(LISTING[AGENT_ID], mounts=[str(io), str(data)])}
            return found

        sampler = self.make(agent_containers=(LISTING[AGENT_ID]["name"],))
        sampler.config.container_listing = listing
        sampler.config.image_listing = lambda: []
        self.scope(AGENT_ID, GIB, 1)
        sampler.sample()
        measured = sampler.storage()["workspace_bytes"]
        self.assertGreaterEqual(measured, 100_000)
        self.assertLess(measured, 500_000)

    def test_a_nanna_container_of_someone_else_is_not_charged_to_the_agent(self):
        sampler = self.make()
        sampler.sample()
        self.scope(AGENT_ID, GIB, 3)
        containers = sampler.sample()["containers"]
        self.assertEqual(containers["agent"]["count"], 0)
        self.assertEqual(containers["unattributed"]["memory"], GIB)
        self.assertEqual(sampler.used_images, set())

    def test_a_preexisting_container_counts_for_the_agent_only_when_named(self):
        self.scope(OLD_ID, 5 * GIB, 50)
        sampler = self.make(agent_containers=("nanna-daem*",))
        sampler.sample()
        self.scope(OLD_ID, 5 * GIB, 52)
        self.assertEqual(
            sampler.sample()["containers"]["agent"],
            {"count": 1, "memory": 5 * GIB, "cpu_s": 2},
        )

    def test_podman_is_asked_only_when_an_unknown_container_appears(self):
        sampler = self.make()
        for _ in range(3):
            sampler.sample()
        self.assertEqual(self.listed, [])
        self.scope(AGENT_ID, GIB, 3)
        for _ in range(3):
            sampler.sample()
        self.assertEqual(len(self.listed), 1)

    def test_a_failing_listing_leaves_containers_unclassified(self):
        def broken():
            raise OSError("no podman")

        sampler = self.make()
        sampler.config.container_listing = broken
        sampler.sample()
        self.scope(AGENT_ID, GIB, 3)
        containers = sampler.sample()["containers"]
        self.assertEqual(containers["unknown"]["count"], 1)


class PodmanListing(TempCase):
    def stub(self, inspect_status=0):
        script = self.root / "podman"
        script.write_text(
            "#!/bin/sh\n"
            f'echo "$@" >>{self.root}/calls\n'
            'case "$1" in\n'
            """ps) echo '[{"Id":"i1","Names":["n1"],"Image":"img"}]';;\n"""
            """inspect) echo '[{"Id":"i1","Mounts":[{"Source":"/w"}]}]';"""
            f" exit {inspect_status};;\n"
            "esac\n"
        )
        script.chmod(0o755)
        import sampler

        return sampler.podman_containers([str(script)])()

    def test_names_images_and_mount_sources_are_read(self):
        self.assertEqual(
            self.stub(), {"i1": {"name": "n1", "image": "img", "mounts": ["/w"]}}
        )
        calls = (self.root / "calls").read_text().split("\n")
        self.assertEqual({c.split()[0] for c in calls if c}, {"ps", "inspect"})

    def test_a_failing_inspect_keeps_the_listing_without_mounts(self):
        self.assertEqual(self.stub(inspect_status=1)["i1"]["mounts"], [])


class Storage(Base):
    def test_workspaces_are_found_from_the_agent_command_line_and_measured(self):
        work = self.root / "work"
        write(work / "a" / "file", "x" * 100_000)
        (work / "link").symlink_to("/usr")
        archive = self.root / "archive"
        write(archive / "i" / "attempt-001" / "transcript.jsonl", "y" * 50_000)
        write(archive / "i" / "attempt-001" / "agent_transcript.jsonl", "z" * 50_000)
        sampler = self.make(archives=[archive], image_listing=lambda: [])
        self.fake.process(
            102, 100, exe="/b/nanna", argv=("nanna", "agent", "--work-dir", str(work))
        )
        sampler.sample()
        storage = sampler.storage()
        self.assertGreaterEqual(storage["workspace_bytes"], 100_000)
        self.assertLess(storage["workspace_bytes"], 1_000_000)
        self.assertGreaterEqual(storage["archive_bytes"], 50_000)
        self.assertGreaterEqual(storage["transcript_bytes"], 100_000)
        self.assertNotIn(str(self.root), json.dumps(storage))

    def test_agent_and_scorer_images_are_separate(self):
        images = [
            {"names": ["docker.io/swebench/sweb.eval.x:latest"], "size": 30},
            {"names": ["localhost/nanna-dev:latest"], "size": 7},
            {"names": ["docker.io/library/alpine"], "size": 1},
        ]
        storage = self.make(image_listing=lambda: images).storage()
        self.assertEqual(storage["scorer_images_bytes"], 30)
        self.assertEqual(storage["agent_images_present_bytes"], 7)
        self.assertEqual(storage["agent_images_used_bytes"], 0)

    def test_without_a_workspace_or_images_the_values_are_unknown(self):
        storage = self.make().storage()
        self.assertIsNone(storage["workspace_bytes"])
        self.assertIsNone(storage["scorer_images_bytes"])


class Loop(Base):
    def test_a_sitting_has_a_start_samples_and_an_end(self):
        import store

        sampler = self.make()
        path = self.root / "out" / "samples.jsonl"
        ticks = []

        def sleep(_):
            ticks.append(1)
            if len(ticks) == 2:
                self.fake.process(100, 1, state="Z")

        self.sampler.run(sampler, store.Log(path), "agent", 2.0, sleep=sleep)
        events = store.read(path)
        types = [e["type"] for e in events if e["type"] != "storage"]
        self.assertEqual(types[0], "start")
        self.assertEqual(types[-1], "end")
        self.assertEqual(events[-1]["reason"], "root_exited")
        self.assertEqual(types.count("sample"), 3)
        self.assertEqual(events[0]["kind"], "agent")
        self.assertGreaterEqual(events[-1]["sampler_cpu_s"], 0)

    def test_a_failing_probe_is_recorded_and_sampling_goes_on(self):
        import store

        sampler = self.make()
        original, calls = sampler.sample, []

        def flaky():
            calls.append(1)
            if len(calls) == 1:
                raise ValueError("boom")
            return original()

        sampler.sample = flaky
        path = self.root / "samples.jsonl"

        def sleep(_):
            if len(calls) >= 2:
                self.fake.exit(100)

        self.sampler.run(sampler, store.Log(path), "agent", 2.0, sleep=sleep)
        types = [e["type"] for e in store.read(path)]
        self.assertIn("error", types)
        self.assertIn("sample", types)


if __name__ == "__main__":
    unittest.main()
