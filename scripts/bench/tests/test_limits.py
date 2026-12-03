import tempfile
import unittest
from decimal import Decimal
from pathlib import Path

import support  # noqa: F401
from benchlib import limits

GIB = 2**30


def plan(env=None, cpus=16, mem=64 * GIB):
    return limits.make_plan(limits.parse_params(env or {}), cpus, mem)


class Parameters(unittest.TestCase):
    def test_defaults_use_everything_and_leave_the_rest_unset(self):
        found = limits.parse_params({})
        self.assertEqual((found.cpu_percent, found.mem_percent), (100, 100))
        self.assertEqual((found.cpuset, found.seed, found.threads), (None, None, None))
        self.assertEqual(found.chat_options(), {})

    def test_default_is_not_fifty(self):
        self.assertNotEqual(limits.parse_params({}).cpu_percent, 50)

    def test_decimals_are_accepted(self):
        self.assertEqual(limits.parse_params({"BENCH_CPU_PERCENT": "12.5"}).cpu_percent, Decimal("12.5"))

    def test_bad_values_are_refused(self):
        for name, value in (
            ("BENCH_CPU_PERCENT", "0"),
            ("BENCH_CPU_PERCENT", "101"),
            ("BENCH_CPU_PERCENT", "-5"),
            ("BENCH_CPU_PERCENT", "abc"),
            ("BENCH_CPU_PERCENT", "nan"),
            ("BENCH_MEM_PERCENT", "0"),
            ("BENCH_MEM_PERCENT", "150"),
            ("BENCH_THREADS", "0"),
            ("BENCH_SEED", "x"),
            ("BENCH_CPUSET", "a-b"),
            ("BENCH_CPUSET", "3-1"),
        ):
            with self.subTest(name=name, value=value), self.assertRaises(limits.LimitError):
                limits.parse_params({name: value})

    def test_empty_values_count_as_unset(self):
        found = limits.parse_params({"BENCH_SEED": "", "BENCH_THREADS": " ", "BENCH_CPUSET": ""})
        self.assertEqual((found.seed, found.threads, found.cpuset), (None, None, None))

    def test_seed_and_threads_become_chat_options(self):
        found = limits.parse_params({"BENCH_SEED": "7", "BENCH_THREADS": "4"})
        self.assertEqual(found.chat_options(), {"seed": 7, "num_thread": 4})
        self.assertEqual(found.recorded()["seed"], 7)

    def test_a_zero_seed_is_a_seed(self):
        self.assertEqual(limits.parse_params({"BENCH_SEED": "0"}).chat_options(), {"seed": 0})

    def test_cpuset_must_fit_the_host(self):
        with self.assertRaises(limits.LimitError):
            plan({"BENCH_CPUSET": "0-31"}, cpus=16)
        self.assertEqual(plan({"BENCH_CPUSET": "0-3,8"}).params.cpuset, "0-3,8")


class Arithmetic(unittest.TestCase):
    def test_full_machine(self):
        found = plan()
        self.assertEqual(found.properties()[:3], ["CPUQuota=1600%", f"MemoryMax={64 * GIB}", "MemorySwapMax=0"])
        self.assertEqual(found.quota_us, 1600000)

    def test_quota_is_percent_times_logical_cpus(self):
        found = plan({"BENCH_CPU_PERCENT": "50"}, cpus=8)
        self.assertEqual(found.properties()[0], "CPUQuota=400%")
        self.assertEqual(found.cpus, 4.0)

    def test_fractional_percent_giving_two_cpus(self):
        found = plan({"BENCH_CPU_PERCENT": "12.5"})
        self.assertEqual(found.properties()[0], "CPUQuota=200%")

    def test_memory_is_page_aligned_and_never_zero(self):
        found = plan({"BENCH_MEM_PERCENT": "33.3"}, mem=10**10)
        self.assertEqual(found.mem_bytes % 4096, 0)
        self.assertAlmostEqual(found.mem_bytes, 0.333 * 10**10, delta=4096)
        self.assertGreater(plan({"BENCH_MEM_PERCENT": "0.0000001"}, mem=10**6).mem_bytes, 0)

    def test_swap_is_always_off(self):
        for env in ({}, {"BENCH_MEM_PERCENT": "10"}):
            self.assertIn("MemorySwapMax=0", plan(env).properties())

    def test_cpuset_adds_allowed_cpus_only_when_requested(self):
        self.assertFalse([p for p in plan().properties() if p.startswith("AllowedCPUs")])
        self.assertIn("AllowedCPUs=0-3", plan({"BENCH_CPUSET": "0-3"}).properties())

    def test_requested_block_records_the_inputs(self):
        found = plan({"BENCH_CPU_PERCENT": "50"}, cpus=4, mem=8 * GIB).requested()
        self.assertEqual((found["cpus"], found["logical_cpus"], found["mem_bytes"]), (2.0, 4, 8 * GIB))


def fake_cgroup(root, **files):
    root = Path(root)
    defaults = {
        "cpu.max": "200000 100000",
        "memory.max": str(2 * GIB),
        "memory.swap.max": "0",
        "cpu.stat": "usage_usec 10\nnr_periods 5\nnr_throttled 2\nthrottled_usec 3000000\n",
        "memory.current": "100",
        "memory.peak": "999",
        "memory.events": "low 0\nhigh 0\nmax 0\noom 1\noom_kill 1\n",
        "cpu.pressure": "some avg10=1.50 avg60=0 avg300=0 total=11\nfull avg10=0 avg60=0 avg300=0 total=0\n",
        "memory.pressure": "some avg10=2.50 avg60=0 avg300=0 total=22\nfull avg10=0.50 avg60=0 avg300=0 total=33\n",
        "io.pressure": "some avg10=0 avg60=0 avg300=0 total=44\nfull avg10=0 avg60=0 avg300=0 total=0\n",
    }
    defaults.update(files)
    for name, text in defaults.items():
        if text is not None:
            (root / name).write_text(text)
    return root


class ReadBack(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_reading_a_cgroup(self):
        fake_cgroup(self.dir)
        read = limits.read_cgroup(self.dir)
        self.assertEqual(read["cpus"], 2.0)
        self.assertEqual(read["mem_bytes"], 2 * GIB)
        self.assertEqual((read["cpu_nr_throttled"], read["cpu_throttled_s"]), (2, 3.0))
        self.assertEqual((read["memory_peak_bytes"], read["oom_kills"]), (999, 1))
        self.assertEqual(read["psi"]["memory"]["full"], {"avg10": 0.5, "total_us": 33})

    def test_matching_limits_verify(self):
        fake_cgroup(self.dir)
        found = plan({"BENCH_CPU_PERCENT": "100", "BENCH_MEM_PERCENT": "100"}, cpus=2, mem=2 * GIB)
        self.assertEqual(limits.verify(found, limits.read_cgroup(self.dir))["cpus"], 2.0)

    def test_a_wrong_cpu_quota_is_caught(self):
        fake_cgroup(self.dir, **{"cpu.max": "400000 100000"})
        with self.assertRaisesRegex(limits.LimitError, "cpu.max"):
            limits.verify(plan(cpus=2, mem=2 * GIB), limits.read_cgroup(self.dir))

    def test_no_quota_is_caught(self):
        fake_cgroup(self.dir, **{"cpu.max": "max 100000"})
        with self.assertRaisesRegex(limits.LimitError, "no quota"):
            limits.verify(plan(cpus=2, mem=2 * GIB), limits.read_cgroup(self.dir))

    def test_unlimited_memory_and_swap_are_caught(self):
        fake_cgroup(self.dir, **{"memory.max": "max", "memory.swap.max": "max"})
        with self.assertRaises(limits.LimitError) as raised:
            limits.verify(plan(cpus=2, mem=2 * GIB), limits.read_cgroup(self.dir))
        self.assertIn("memory.max", str(raised.exception))
        self.assertIn("swap", str(raised.exception))

    def test_systemd_rounding_is_tolerated(self):
        fake_cgroup(self.dir, **{"cpu.max": "199990 100000", "memory.max": str(2 * GIB - 4096)})
        limits.verify(plan(cpus=2, mem=2 * GIB), limits.read_cgroup(self.dir))

    def test_cpuset_mismatch_is_caught(self):
        fake_cgroup(self.dir, **{"cpuset.cpus.effective": "0-7"})
        found = limits.make_plan(limits.parse_params({"BENCH_CPUSET": "0-1"}), 2, 2 * GIB)
        with self.assertRaisesRegex(limits.LimitError, "cpuset"):
            limits.verify(found, limits.read_cgroup(self.dir))

    def test_cpuset_match_passes(self):
        fake_cgroup(self.dir, **{"cpuset.cpus.effective": "0-1"})
        found = limits.make_plan(limits.parse_params({"BENCH_CPUSET": "0-1"}), 2, 2 * GIB)
        limits.verify(found, limits.read_cgroup(self.dir))


class Delegation(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_cpuset_requested_but_not_delegated_fails_clearly(self):
        (self.dir / "cgroup.controllers").write_text("cpu io memory pids\n")
        with self.assertRaisesRegex(limits.LimitError, "BENCH_CPUSET was requested but the cpuset controller is not delegated"):
            limits.require_delegation(plan({"BENCH_CPUSET": "0-1"}), self.dir)

    def test_cpuset_delegated_passes(self):
        (self.dir / "cgroup.controllers").write_text("cpuset cpu io memory pids\n")
        limits.require_delegation(plan({"BENCH_CPUSET": "0-1"}), self.dir)

    def test_cpuset_is_not_needed_when_not_requested(self):
        (self.dir / "cgroup.controllers").write_text("cpu memory\n")
        limits.require_delegation(plan(), self.dir)

    def test_missing_memory_controller_fails(self):
        (self.dir / "cgroup.controllers").write_text("cpu\n")
        with self.assertRaisesRegex(limits.LimitError, "memory"):
            limits.require_delegation(plan(), self.dir)


def entry(epoch, t, **kw):
    base = {
        "t": t, "epoch": epoch, "cpu_usage_usec": 0, "throttled_usec": 0, "cpu_nr_periods": 0,
        "cpu_nr_throttled": 0, "memory_current": 0, "memory_peak": 0, "oom_kills": 0, "oom_events": 0,
    }
    for name, _, _ in limits.PSI_KEYS:
        base[f"psi_{name}_avg10"] = 0.0
        base[f"psi_{name}_total_us"] = 0
    base.update(kw)
    return base


class Aggregation(unittest.TestCase):
    def test_counters_sum_across_epochs_and_peaks_take_the_maximum(self):
        samples = [
            entry(1, 1, cpu_nr_throttled=3, throttled_usec=1000000, memory_peak=5, psi_memory_full_avg10=1.0, psi_memory_full_total_us=7),
            entry(1, 2, cpu_nr_throttled=9, throttled_usec=2000000, memory_peak=9, psi_memory_full_avg10=4.0, psi_memory_full_total_us=20),
            entry(2, 3, cpu_nr_throttled=2, throttled_usec=500000, memory_peak=6, oom_kills=1),
        ]
        found = limits.aggregate(samples)
        self.assertEqual(found["cpu_nr_throttled"], 11)
        self.assertEqual(found["cpu_throttled_s"], 2.5)
        self.assertEqual(found["memory_peak_bytes"], 9)
        self.assertEqual((found["oom_kills"], found["epochs"]), (1, 2))
        self.assertEqual(found["psi"]["memory_full_avg10_max"], 4.0)
        self.assertEqual(found["psi"]["memory_full_total_us"], 20)

    def test_no_samples_is_all_zero(self):
        found = limits.aggregate([])
        self.assertEqual((found["cpu_nr_throttled"], found["memory_peak_bytes"], found["sample_count"]), (0, None, 0))

    def test_telemetry_has_the_agreed_names(self):
        found = plan({}, cpus=2, mem=2 * GIB)
        fake = {"cpus": 2.0, "cpu_quota_us": 200000, "cpu_period_us": 100000, "mem_bytes": 2 * GIB,
                "swap_max_bytes": 0, "cpuset_effective": None}
        out = limits.telemetry(found, fake, [entry(1, 1)])
        for key in ("cpu_percent", "mem_percent", "cpus", "mem_bytes", "cpu_nr_periods", "cpu_nr_throttled",
                    "cpu_throttled_s", "memory_peak_bytes", "oom_kills", "psi"):
            self.assertIn(key, out["limits"])
        self.assertNotIn("samples", out["limits"])
        self.assertEqual(set(out["params"]), {"cpu_percent", "mem_percent", "cpuset", "seed", "threads"})


if __name__ == "__main__":
    unittest.main()
