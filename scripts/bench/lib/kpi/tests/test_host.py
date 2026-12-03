import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import GIB, FakeMachine, TempCase, write


class Processes(TempCase):
    def setUp(self):
        super().setUp()
        self.fake = FakeMachine(self.root)

    def test_stat_fields_survive_a_comm_with_spaces_and_parentheses(self):
        self.fake.process(7, 1, comm="a) b (c", start=55, own=1.5, children=2.0)
        proc = self.fake.host().processes()[7]
        self.assertEqual(
            (proc.ppid, proc.start, proc.own_s, proc.child_s), (1, 55, 1.5, 2.0)
        )

    def test_a_vanished_process_is_skipped(self):
        (self.fake.proc / "9").mkdir()
        self.assertEqual(self.fake.host().processes(), {})

    def test_zombies_are_reported_as_ended(self):
        self.fake.process(7, 1, start=3, state="Z")
        host = self.fake.host()
        self.assertFalse(host.alive(7, 3))

    def test_pid_reuse_is_not_the_same_process(self):
        self.fake.process(7, 1, start=3)
        host = self.fake.host()
        self.assertTrue(host.alive(7, 3))
        self.assertFalse(host.alive(7, 4))

    def test_descendants_include_the_root_and_exclude_strangers(self):
        for pid, ppid in ((10, 1), (11, 10), (12, 11), (20, 1)):
            self.fake.process(pid, ppid)
        host = self.fake.host()
        self.assertEqual(host.descendants(host.processes(), 10), {10, 11, 12})

    def test_memory_prefers_pss_and_says_when_it_is_missing(self):
        self.fake.process(7, 1, rss=4 * GIB, pss=3 * GIB)
        self.fake.process(8, 1, rss=2 * GIB)
        host = self.fake.host()
        self.assertEqual(host.memory(7), {"rss": 4 * GIB, "pss": 3 * GIB})
        self.assertEqual(host.memory(8), {"rss": 2 * GIB, "pss": None})


class Counters(TempCase):
    def setUp(self):
        super().setUp()
        self.fake = FakeMachine(self.root)

    def test_device_cpu_and_memory(self):
        self.fake.host_stat(30, 70)
        self.fake.meminfo(64 * GIB, 16 * GIB, 8 * GIB, 6 * GIB)
        host = self.fake.host()
        self.assertEqual(host.cpu_busy_s(), 30)
        self.assertEqual(host.meminfo()["MemAvailable"], 16 * GIB)

    def test_a_cgroup_reports_current_use_and_labels_the_lifetime_peak(self):
        path = self.fake.cgroup_dir(
            "system.slice/ollama.service", memory=100, anon=60, file=30, cpu=2.5
        )
        stats = self.fake.host().cgroup_stats(path)
        self.assertEqual(
            stats,
            {
                "memory": 100,
                "anon": 60,
                "file": 30,
                "cpu_s": 2.5,
                "lifetime_peak": 200,
                "pids": [],
            },
        )

    def test_a_missing_cgroup_is_unknown_not_zero(self):
        self.assertIsNone(self.fake.host().cgroup_stats(self.fake.cgroup / "nope"))

    def test_container_cgroups_are_found_and_conmon_is_ignored(self):
        cid = "a" * 64
        self.fake.cgroup_dir(f"user.slice/u/libpod-{cid}.scope")
        self.fake.cgroup_dir(f"user.slice/u/libpod-conmon-{cid}.scope")
        self.assertEqual(list(self.fake.host().container_cgroups()), [cid])


class Gpu(TempCase):
    def setUp(self):
        super().setUp()
        self.fake = FakeMachine(self.root)

    def test_presence_is_read_from_sysfs_and_connectors_are_not_gpus(self):
        self.fake.gpu(busy=4, vram_used=GIB)
        gpus = self.fake.host().gpus()
        self.assertEqual(len(gpus), 1)
        self.assertEqual(gpus[0]["id"], "1002:1114")
        self.assertEqual((gpus[0]["busy_percent"], gpus[0]["vram_used"]), (4, GIB))

    def test_a_machine_without_a_gpu_reports_none(self):
        self.assertEqual(self.fake.host().gpus(), [])

    def test_fdinfo_counts_each_drm_client_once(self):
        self.fake.process(7, 1)
        info = (
            "drm-driver:\tamdgpu\ndrm-client-id:\t4\ndrm-memory-vram:\t2048 KiB\n"
            "drm-engine-compute:\t1500000000 ns\n"
        )
        for name in ("3", "4"):
            write(self.fake.proc / "7" / "fdinfo" / name, info)
        self.assertEqual(
            self.fake.host().process_gpu([7]),
            {"vram": 2 << 20, "engine_s": 1.5},
        )

    def test_readable_processes_without_drm_use_are_evidence_of_zero(self):
        self.fake.process(7, 1)
        write(self.fake.proc / "7" / "fdinfo" / "0", "pos:\t0\n")
        self.assertEqual(
            self.fake.host().process_gpu([7]), {"vram": 0, "engine_s": 0.0}
        )

    def test_unreadable_fdinfo_is_unknown_not_zero(self):
        self.fake.process(7, 1)
        self.assertEqual(
            self.fake.host().process_gpu([7]), {"vram": None, "engine_s": None}
        )

    def test_kfd_lists_no_vram_for_processes_it_does_not_know(self):
        base = self.fake.sys / "class" / "kfd" / "kfd" / "proc"
        base.mkdir(parents=True)
        self.assertEqual(self.fake.host().kfd_vram([7]), 0)
        write(base / "7" / "vram_123", "4096\n")
        self.assertEqual(self.fake.host().kfd_vram([7]), 4096)

    def test_no_kfd_is_unknown(self):
        self.assertIsNone(self.fake.host().kfd_vram([7]))


class Connections(TempCase):
    def test_only_foreign_established_clients_of_the_port_are_counted(self):
        fake = FakeMachine(self.root)
        port = f"{11434:04X}"
        header = "sl local rem st tx rx tr tm retr uid timeout inode\n"
        row = "0: 0100007F:{l} 0100007F:{r} {st} 0:0 0:0 0 0 0 {inode} 1\n"
        write(
            fake.proc / "net" / "tcp",
            header
            + row.format(l="C000", r=port, st="01", inode=111)
            + row.format(l="C001", r=port, st="01", inode=222)
            + row.format(l="C002", r=port, st="06", inode=333)
            + row.format(l=port, r="C001", st="01", inode=444),
        )
        fake.process(7, 1)
        fd = fake.proc / "7" / "fd"
        fd.mkdir()
        (fd / "3").symlink_to("socket:[111]")
        self.assertEqual(fake.host().foreign_clients(11434, [7]), 1)


class Fingerprint(TempCase):
    def test_it_depends_on_hardware_and_not_on_small_memory_changes(self):
        fake = FakeMachine(self.root)
        fake.gpu()
        import host

        fake.meminfo(58727448576, 1)
        first = fake.host().facts()
        fake.meminfo(58727448576 - (200 << 20), 1)
        second = fake.host().facts()
        self.assertEqual(host.fingerprint(first), host.fingerprint(second))
        self.assertEqual(first["gpus"], ["1002:1114"])
        self.assertEqual(
            sorted(first), ["arch", "cpu_model", "gpus", "logical_cpus", "memory_gib"]
        )
        self.assertNotEqual(
            host.fingerprint(first),
            host.fingerprint({**first, "memory_gib": 128}),
        )


if __name__ == "__main__":
    unittest.main()
