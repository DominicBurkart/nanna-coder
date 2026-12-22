import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent


class Stop(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.pidfile = self.root / "podman-service.pid"

    def process(self, *argv):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)", *argv])
        self.addCleanup(child.wait)
        self.addCleanup(child.kill)
        self.pidfile.write_text(f"{child.pid}\n")
        return child

    def stop(self):
        return subprocess.run(
            [str(SCRIPTS / "service.sh"), "stop"],
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"], "ROOT": str(self.root)},
        )

    def test_a_recycled_pid_is_left_alone(self):
        for argv in ((), ("system", "service", "--time=0", "unix:///elsewhere/podman.sock")):
            child = self.process(*argv)
            result = self.stop()
            self.assertEqual(result.returncode, 0, result.stderr)
            with self.assertRaises(subprocess.TimeoutExpired):
                child.wait(0.5)
            self.assertFalse(self.pidfile.exists())

    def test_the_service_for_this_socket_is_stopped(self):
        child = self.process("system", "service", "--time=0", f"unix://{self.root}/podman.sock")
        self.assertEqual(self.stop().returncode, 0)
        child.wait(5)

    def test_another_pid_file_and_socket_can_be_named(self):
        self.pidfile = self.root / "other.pid"
        socket = f"{self.root}/other.sock"
        child = self.process("system", "service", "--time=0", f"unix://{socket}")
        result = subprocess.run(
            [str(SCRIPTS / "service.sh"), "stop"],
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"], "ROOT": str(self.root), "SOCK": socket, "PIDFILE": str(self.pidfile)},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        child.wait(5)
        self.assertFalse(self.pidfile.exists())


if __name__ == "__main__":
    unittest.main()
