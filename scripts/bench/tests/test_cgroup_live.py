import os
import subprocess
import sys
import unittest

import support  # noqa: F401
from benchlib import cgroup, limits

GIB = 2**30
NAME = f"nannabenchtest{os.getpid()}.slice"


def usable():
    try:
        return (
            subprocess.run(["systemctl", "--user", "show", "-p", "Version"], capture_output=True, timeout=20).returncode == 0
            and {"cpu", "memory"} <= limits.delegated_controllers(cgroup.user_manager_cgroup())
        )
    except (OSError, limits.LimitError, subprocess.SubprocessError):
        return False


@unittest.skipUnless(usable(), "needs a systemd user manager with cpu and memory delegated")
class LiveSlice(unittest.TestCase):
    def setUp(self):
        self.addCleanup(cgroup.stop, NAME)

    def plan(self, **env):
        return limits.make_plan(limits.parse_params(env), 2, 2 * GIB)

    def test_limits_are_applied_and_read_back_from_the_cgroup(self):
        found = self.plan()
        directory, effective = cgroup.start(found, NAME)
        self.assertEqual(effective["cpus"], 2.0)
        self.assertEqual(effective["mem_bytes"], 2 * GIB)
        self.assertEqual(effective["swap_max_bytes"], 0)
        self.assertEqual((directory / "cpu.max").read_text().split()[0], "200000")
        self.assertEqual((directory / "memory.max").read_text().strip(), str(2 * GIB))

    def test_a_smaller_cap_is_read_back_too(self):
        found = limits.make_plan(limits.parse_params({"BENCH_CPU_PERCENT": "50", "BENCH_MEM_PERCENT": "25"}), 2, 2 * GIB)
        _, effective = cgroup.start(found, NAME)
        self.assertEqual(effective["cpus"], 1.0)
        self.assertEqual(effective["mem_bytes"], GIB // 2)

    def test_cpuset_is_refused_clearly_when_not_delegated(self):
        if "cpuset" in limits.delegated_controllers(cgroup.user_manager_cgroup()):
            self.skipTest("cpuset is delegated here")
        with self.assertRaisesRegex(limits.LimitError, "cpuset controller is not delegated"):
            cgroup.start(self.plan(BENCH_CPUSET="0-1"), NAME)

    def test_work_in_the_slice_is_throttled_and_counted(self):
        found = limits.make_plan(limits.parse_params({"BENCH_CPU_PERCENT": "50"}), 2, 2 * GIB)
        directory, _ = cgroup.start(found, NAME)
        busy = "import time\nend=time.time()+2\nwhile time.time()<end: pass"
        command = ["systemd-run", "--user", "--wait", "--quiet", "--collect", f"--slice={NAME}",
                   "-p", "CPUWeight=1", sys.executable, "-I", "-c", busy]
        workers = [subprocess.Popen(command, stderr=subprocess.PIPE, text=True) for _ in range(2)]
        for worker in workers:
            self.assertEqual(worker.wait(timeout=60), 0, worker.stderr.read())
        read = limits.read_cgroup(directory)
        self.assertGreater(read["cpu_nr_periods"], 0)
        self.assertGreater(read["cpu_nr_throttled"], 0)
        self.assertGreater(read["cpu_throttled_s"], 0)
        self.assertGreater(read["memory_peak_bytes"], 0)


if __name__ == "__main__":
    unittest.main()
