import sys
import tracemalloc
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import GIB, TempCase, sample, sitting


class Memory(TempCase):
    def peak(self, count):
        import resources

        run = self.root / str(count)
        samples = [
            sample(
                1000 + 2 * i,
                agent_cpu=i * 0.5,
                server_cpu=i * 3.0,
                device_cpu=i * 4.0,
                agent_pss=GIB + i,
                server_memory=20 * GIB,
                anon=11 * GIB,
            )
            for i in range(count)
        ]
        sitting(run, "s1", samples)
        del samples
        tracemalloc.start()
        try:
            sittings = resources.load_sittings(run)
            whole = resources.summarize(sittings, model_digest="d1", in_flight=[])
            part = resources.summarize(
                sittings, (1100, 1000 + count), model_digest="d1", in_flight=[]
            )
            rows = resources.series(sittings, limit=100)
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        self.assertEqual(whole["samples"], count)
        self.assertEqual(whole["agent_cpu_core_s"], (count - 1) * 0.5)
        self.assertGreater(part["samples"], 0)
        self.assertLessEqual(len(rows), 100)
        return peak

    def test_memory_does_not_grow_with_the_number_of_samples(self):
        small, large = self.peak(2000), self.peak(8000)
        self.assertLess(large - small, 6000 * 300)


if __name__ == "__main__":
    unittest.main()
