import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import GIB, TempCase, sample, sitting


class Base(TempCase):
    def load(self):
        import resources

        self.resources = resources
        return resources.load_sittings(self.root)


class Loading(Base):
    def test_sittings_are_ordered_and_an_interrupted_one_ends_at_its_last_sample(self):
        sitting(self.root, "b", [sample(1000), sample(1060)], end=False)
        sitting(self.root, "a", [sample(10), sample(40)])
        found = self.load()
        self.assertEqual([s.start["t"] for s in found], [10, 1000])
        self.assertEqual([s.active_s for s in found], [30, 60])
        self.assertEqual([s.interrupted for s in found], [False, True])

    def test_suspended_time_is_not_active_time(self):
        sitting(self.root, "a", [sample(10, mono=10), sample(4000, mono=20)])
        self.assertEqual(self.load()[0].active_s, 10)


class Summary(Base):
    def test_peaks_and_cpu_over_a_window(self):
        sitting(
            self.root,
            "a",
            [
                sample(100, agent_cpu=0, server_cpu=1000, agent_pss=GIB),
                sample(
                    102,
                    agent_cpu=1,
                    server_cpu=1016,
                    agent_pss=3 * GIB,
                    server_memory=20 * GIB,
                    anon=11 * GIB,
                    containers=GIB,
                    device_cpu=17,
                ),
                sample(
                    104,
                    agent_cpu=2,
                    server_cpu=1030,
                    agent_pss=2 * GIB,
                    server_memory=22 * GIB,
                    anon=11 * GIB,
                    device_cpu=32,
                ),
                sample(900, agent_cpu=500, server_cpu=2000, agent_pss=40 * GIB),
            ],
        )
        found = self.load()
        values = self.resources.summarize(found, window=(100, 104), model_digest="d1")
        self.assertEqual(values["agent_tree_pss_peak_bytes"], 3 * GIB)
        self.assertEqual(values["server_memory_peak_bytes"], 22 * GIB)
        self.assertEqual(values["server_anon_peak_bytes"], 11 * GIB)
        self.assertEqual(values["footprint_memory_peak_bytes"], 24 * GIB)
        self.assertEqual(values["footprint_anon_memory_peak_bytes"], 15 * GIB)
        self.assertEqual(values["agent_cpu_core_s"], 2)
        self.assertEqual(values["server_cpu_core_s"], 30)
        self.assertEqual(values["measured_s"], 4)
        self.assertEqual(values["server_cpu_mean_cores"], 7.5)
        self.assertEqual(values["samples"], 3)

    def test_cpu_between_sittings_is_not_counted(self):
        sitting(self.root, "a", [sample(10, server_cpu=1), sample(12, server_cpu=3)])
        sitting(
            self.root, "b", [sample(100, server_cpu=900), sample(102, server_cpu=901)]
        )
        values = self.resources_values()
        self.assertEqual(values["server_cpu_core_s"], 3)

    def resources_values(self, **extra):
        found = self.load()
        return self.resources.summarize(found, model_digest="d1", **extra)

    def test_no_samples_means_unknown_not_zero(self):
        sitting(self.root, "a", [sample(10), sample(12)])
        found = self.load()
        self.assertEqual(self.resources.summarize(found, window=(500, 600)), {})

    def test_unmeasured_sources_are_left_out(self):
        one, two = sample(10), sample(12)
        for item in (one, two):
            item["server"] = dict.fromkeys(item["server"])
            item["gpu"] = dict.fromkeys(item["gpu"])
            item["ollama"] = None
        sitting(self.root, "a", [one, two])
        values = self.resources_values()
        for name in (
            "server_memory_peak_bytes",
            "server_cpu_core_s",
            "model_vram_peak_bytes",
            "agent_vram_peak_bytes",
            "footprint_memory_peak_bytes",
            "other_model_sample_fraction",
        ):
            self.assertNotIn(name, values)

    def test_model_vram_is_unknown_while_the_bench_model_is_not_loaded(self):
        sitting(
            self.root,
            "a",
            [sample(10, loaded=()), sample(12, loaded=("zz",), model_vram=5 * GIB)],
        )
        values = self.resources_values()
        self.assertNotIn("model_vram_peak_bytes", values)
        self.assertNotIn("model_kfd_vram_peak_bytes", values)
        self.assertEqual(values["model_vram_observed_sample_fraction"], 0)
        self.assertEqual(values["other_models_vram_peak_bytes"], 5 * GIB)

    def test_model_vram_comes_only_from_the_bench_models_own_entry(self):
        one = sample(10, loaded=("d1", "zz"), model_vram=0)
        one["ollama"][1]["size_vram"] = 7 * GIB
        two = sample(12, loaded=("d1",))
        del two["ollama"][0]["size_vram"]
        sitting(self.root, "a", [one, two])
        values = self.resources_values()
        self.assertEqual(values["model_vram_peak_bytes"], 0)
        self.assertEqual(values["model_vram_observed_sample_fraction"], 0.5)

    def test_an_agent_that_was_never_seen_is_unknown_not_zero(self):
        one, two = sample(10), sample(12, server_memory=GIB)
        for item in (one, two):
            item["tree"]["agent"] = dict(item["tree"]["agent"], procs=0, pss=0, rss=0)
        sitting(self.root, "a", [one, two])
        values = self.resources_values()
        for name in (
            "agent_memory_peak_bytes",
            "agent_tree_pss_peak_bytes",
            "agent_cpu_core_s",
            "agent_vram_peak_bytes",
            "footprint_memory_peak_bytes",
        ):
            self.assertNotIn(name, values)
        self.assertEqual(values["agent_observed_sample_fraction"], 0)
        self.assertEqual(values["server_memory_peak_bytes"], GIB)

    def test_gpu_zero_is_kept_as_a_measured_zero(self):
        sitting(self.root, "a", [sample(10), sample(12)])
        values = self.resources_values()
        self.assertEqual(values["model_vram_peak_bytes"], 0)
        self.assertEqual(values["agent_vram_peak_bytes"], 0)
        self.assertEqual(values["gpu_present_count"], 1)
        self.assertEqual(values["device_vram_used_peak_bytes"], GIB)

    def test_background_cpu_is_what_neither_the_agent_nor_the_server_used(self):
        sitting(
            self.root,
            "a",
            [
                sample(10),
                sample(12, agent_cpu=2, server_cpu=14, device_cpu=16),
                sample(14, agent_cpu=2, server_cpu=28, device_cpu=40),
            ],
        )
        values = self.resources_values()
        self.assertEqual(values["background_cpu_mean_cores"], 2.5)
        self.assertEqual(values["background_busy_sample_fraction"], 0.5)

    def test_other_models_and_foreign_clients_are_counted(self):
        sitting(
            self.root,
            "a",
            [
                sample(10),
                sample(12, loaded=("d1", "zz"), foreign=2),
                sample(14),
                sample(16),
            ],
        )
        values = self.resources_values()
        self.assertEqual(values["other_model_sample_fraction"], 0.25)
        self.assertEqual(values["foreign_client_sample_fraction"], 0.25)

    def test_server_load_without_a_bench_request_is_foreign(self):
        sitting(
            self.root,
            "a",
            [
                sample(10),
                sample(20, server_cpu=80),
                sample(30, server_cpu=160),
                sample(40, server_cpu=160),
            ],
        )
        values = self.resources_values(in_flight=[(12, 18)])
        self.assertAlmostEqual(values["foreign_server_load_fraction"], 1 / 3, 3)
        self.assertNotIn("foreign_server_load_fraction", self.resources_values())

    def test_scoring_sittings_are_summarised_separately(self):
        sitting(self.root, "a", [sample(10), sample(12)])
        sitting(
            self.root,
            "s",
            [sample(100, scorer=7 * GIB), sample(102, scorer=8 * GIB)],
            kind="score",
        )
        found = self.load()
        values = self.resources.summarize(
            [s for s in found if s.kind == "score"], model_digest="d1"
        )
        self.assertEqual(values["scorer_containers_memory_peak_bytes"], 8 * GIB)


class Scale(Base):
    def test_a_long_run_with_many_attempts_is_summarised_quickly(self):
        samples = [sample(10 + 2 * i, server_cpu=8.0 * i) for i in range(30000)]
        sitting(self.root, "a", samples)
        found = self.load()
        requests = [(10 + 20 * i, 12 + 20 * i) for i in range(3000)]
        began = time.process_time()
        asked = self.resources.merged(requests)
        for number in range(400):
            start = 10 + 150 * number
            self.resources.summarize(found, window=(start, start + 100), in_flight=asked)
        whole = self.resources.summarize(found, in_flight=asked)
        self.assertLess(time.process_time() - began, 20)
        self.assertGreater(whole["foreign_server_load_fraction"], 0)

    def test_overlapping_requests_are_merged(self):
        self.load()
        self.assertEqual(
            self.resources.merged([(5, 9), (1, 3), (2, 6), (20, 21)]),
            [(1, 9), (20, 21)],
        )


class Storage(Base):
    def test_storage_peaks_ignore_unmeasured_values(self):
        events = [
            {"type": "storage", "t": 10, "workspace_bytes": 5, "binary_bytes": None},
            {"type": "storage", "t": 12, "workspace_bytes": 3, "binary_bytes": None},
        ]
        sitting(self.root, "a", [sample(10), sample(12)], storage=events)
        found = self.load()
        self.assertEqual(
            self.resources.storage_peaks(found), {"workspace_peak_bytes": 5}
        )


class Series(Base):
    def test_downsampling_keeps_peaks_and_bounds_length(self):
        samples = [
            sample(10 + i, agent_pss=(50 if i == 137 else 1) * GIB) for i in range(1000)
        ]
        sitting(self.root, "a", samples)
        found = self.load()
        rows = self.resources.series(found, limit=100)
        self.assertLessEqual(len(rows), 100)
        self.assertEqual(max(r["agent_pss_bytes"] for r in rows), 50 * GIB)
        self.assertEqual(rows[0]["offset_s"], 0)


if __name__ == "__main__":
    unittest.main()
