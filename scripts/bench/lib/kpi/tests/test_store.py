import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from support import TempCase


class Log(TempCase):
    def test_lines_are_appended_across_reopening(self):
        import store

        path = self.root / "a" / "log.jsonl"
        store.Log(path).append({"n": 1})
        store.Log(path).append({"n": 2})
        self.assertEqual([e["n"] for e in store.read(path)], [1, 2])

    def test_a_torn_last_line_is_skipped_and_never_joined_to_the_next(self):
        import store

        path = self.root / "log.jsonl"
        path.write_bytes(b'{"n":1}\n{"n":')
        store.Log(path).append({"n": 3})
        self.assertEqual([e["n"] for e in store.read(path)], [1, 3])
        self.assertTrue(path.read_bytes().startswith(b'{"n":1}\n{"n":\n'))


if __name__ == "__main__":
    unittest.main()
