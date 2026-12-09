import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
ID = "matplotlib__matplotlib-1"
IMAGE = "swebench/sweb.eval.x86_64.matplotlib_1776_matplotlib-1:latest"
PODMAN = r"""
import json, os, re, sys
from pathlib import Path
args = sys.argv[1:]
conf = os.environ.get("CONTAINERS_STORAGE_CONF", "")
keys = ("XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "CONTAINERS_STORAGE_CONF", "CONTAINERS_CONF_OVERRIDE", "DOCKER_HOST", "CONTAINER_HOST")
with open(os.environ["CALLS"], "a") as calls:
    calls.write(json.dumps({"tool": "podman", "args": args, "env": {k: os.environ.get(k) for k in keys}}) + "\n")
if args[0] == "info":
    text = Path(conf).read_text()
    print(os.environ.get("FAKE_GRAPHROOT") or re.search(r'graphroot = "(.*)"', text)[1])
if args[0] == "pull":
    saved = Path(os.environ["CALLS"]).parent
    shutil_copy = saved / "storage.conf.seen"
    shutil_copy.write_text(Path(conf).read_text())
    (saved / "containers.conf.seen").write_text(Path(os.environ["CONTAINERS_CONF_OVERRIDE"]).read_text())
    print("sha256-of-the-image")
"""
SKOPEO = r"""
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
layout, tag = args[-1].removeprefix("oci:").rsplit(":", 1)
layout = Path(layout)
marker = layout / f"tag-{tag}"
if args[0] == "inspect":
    sys.exit(0 if marker.exists() else 1)
with open(os.environ["CALLS"], "a") as calls:
    calls.write(json.dumps({"tool": "skopeo", "args": args}) + "\n")
import io, tarfile
blobs = layout / "blobs" / "sha256"
blobs.mkdir(parents=True, exist_ok=True)
(layout / "oci-layout").write_text("{}")
with tarfile.open(blobs / "layer", "w:gz") as tar:
    for number in range(3):
        info = tarfile.TarInfo(f"f{number}")
        info.size = 5000
        tar.addfile(info, io.BytesIO(bytes(5000)))
(blobs / "manifest").write_text(json.dumps({"layers": [{"digest": "sha256:layer"}]}))
(layout / "index.json").write_text(json.dumps({"manifests": [{"digest": "sha256:manifest", "annotations": {"org.opencontainers.image.ref.name": tag}}]}))
marker.write_text("")
"""
SERVICE = r"""echo "{\"tool\": \"service\", \"args\": [\"$1\"], \"sock\": \"$SOCK\", \"pidfile\": \"$PIDFILE\"}" >>"$CALLS"
[ "$1" != start ] || echo started >"${PIDFILE%.pid}.log" """
EVALUATE = r"""
import json, os, sys, time
from pathlib import Path
def log(**value):
    with open(os.environ["CALLS"], "a") as calls:
        calls.write(json.dumps(value) + "\n")
log(tool="evaluate", args=sys.argv[1:], sock=os.environ["SOCK"], pidfile=os.environ["PIDFILE"], runtime=os.environ["XDG_RUNTIME_DIR"])
run = Path(os.environ["RUNS"]) / sys.argv[1]
run.mkdir(parents=True)
if drop := os.environ.get("DROP_MEMORY"):
    Path(drop).write_text("MemAvailable: 100 kB\n")
    time.sleep(30)
time.sleep(float(os.environ.get("EVALUATE_S", "0")))
log(tool="evaluated", args=sys.argv[1:])
sys.exit(int(os.environ.get("EVALUATE_EXIT", "0")))
"""


class Isolated(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        shm = tempfile.TemporaryDirectory(dir="/dev/shm", prefix="nsb-test-")
        self.addCleanup(shm.cleanup)
        self.store = Path(shm.name) / "store"
        self.cache = self.root / "cache" / "oci"
        self.scorer = self.root / "scorer"
        self.scorer.mkdir()
        for name in ("env.sh", "isolated.sh", "oci_size.py", "lockref.py"):
            shutil.copy(SCRIPTS / name, self.scorer / name)
        self.python_stub(self.root / "bin" / "podman", PODMAN, "import shutil")
        self.python_stub(self.root / "bin" / "skopeo", SKOPEO)
        self.python_stub(self.scorer / "evaluate.sh", EVALUATE)
        self.stub(self.scorer / "service.sh", SERVICE)
        self.meminfo = self.root / "meminfo"
        self.meminfo.write_text("MemTotal: 99 kB\nMemAvailable: 50000000 kB\n")
        self.calls = self.root / "calls.jsonl"

    def stub(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/usr/bin/env bash\n{body}\n")
        path.chmod(0o755)

    def python_stub(self, path, source, prelude=""):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!{sys.executable} -I\n{prelude}\n{source}")
        path.chmod(0o755)

    def environment(self, **extra):
        return {
            "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
            "HOME": str(self.root / "home"),
            "ROOT": str(self.root),
            "CALLS": str(self.calls),
            "ISOLATED_STORE": str(self.store),
            "ISOLATED_CACHE": str(self.cache),
            "ISOLATED_MEMINFO": str(self.meminfo),
            "ISOLATED_POLL_S": "0.05",
            "MIN_FREE_BYTES": "0",
            "DOCKER_HOST": "unix:///default.sock",
            "CONTAINER_HOST": "unix:///default.sock",
            **extra,
        }

    def isolated(self, *argv, **extra):
        return subprocess.run(
            [str(self.scorer / "isolated.sh"), *argv],
            capture_output=True,
            text=True,
            env=self.environment(**extra),
            timeout=60,
        )

    def score(self, run="run-001", **extra):
        return self.isolated("score", run, "gold", IMAGE, ID, **extra)

    def recorded(self):
        return [json.loads(l) for l in self.calls.read_text().splitlines()] if self.calls.exists() else []

    def steps(self):
        names = []
        for call in self.recorded():
            if call["tool"] == "podman":
                names.append(f"podman {call['args'][0]}")
            elif call["tool"] == "service":
                names.append(f"service {call['args'][0]}")
            else:
                names.append(call["tool"])
        return names

    def test_the_image_is_loaded_scored_and_purged_in_order(self):
        result = self.score()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            [s for s in self.steps() if s != "podman info"],
            ["skopeo", "podman pull", "podman tag", "service start", "evaluate", "evaluated",
             "service stop", "podman rm", "podman rmi", "podman unshare"],
        )
        self.assertFalse(self.store.exists())
        calls = self.recorded()
        tag = next(c for c in calls if c["tool"] == "podman" and c["args"][0] == "tag")
        self.assertEqual(tag["args"][1:], ["sha256-of-the-image", f"docker.io/{IMAGE}"])
        evaluate = next(c for c in calls if c["tool"] == "evaluate")
        self.assertEqual(evaluate["args"], ["run-001", "gold", ID])
        self.assertEqual(evaluate["sock"], f"{self.store}/podman.sock")
        self.assertEqual(evaluate["pidfile"], f"{self.store}/podman-service.pid")
        self.assertEqual((self.root / "runs" / "run-001" / "podman-service.log").read_text(), "started\n")

    def test_every_podman_call_uses_only_the_isolated_store(self):
        self.assertEqual(self.score().returncode, 0)
        podman = [c for c in self.recorded() if c["tool"] == "podman"]
        for call in podman:
            for key in ("XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "CONTAINERS_STORAGE_CONF", "CONTAINERS_CONF_OVERRIDE"):
                self.assertTrue(call["env"][key].startswith(f"{self.store}/"), (call["args"], key))
            self.assertIsNone(call["env"]["DOCKER_HOST"])
            self.assertIsNone(call["env"]["CONTAINER_HOST"])
        storage = (self.root / "storage.conf.seen").read_text()
        self.assertIn('ignore_chown_errors = "true"', storage)
        self.assertIn(f'graphroot = "{self.store}/root"', storage)
        engine = (self.root / "containers.conf.seen").read_text()
        self.assertIn('lock_type = "file"', engine)
        self.assertIn(f'tmp_dir = "{self.store}/run/libpod/tmp"', engine)

    def test_a_relative_predictions_path_reaches_the_harness_absolute(self):
        (self.root / "preds.jsonl").write_text("")
        result = subprocess.run(
            [str(self.scorer / "isolated.sh"), "score", "run-001", "preds.jsonl", IMAGE, ID],
            capture_output=True, text=True, cwd=self.root, env=self.environment(), timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        evaluate = next(c for c in self.recorded() if c["tool"] == "evaluate")
        self.assertEqual(evaluate["args"][1], str(self.root / "preds.jsonl"))

    def test_a_failed_evaluation_fails_and_still_purges(self):
        result = self.score(EVALUATE_EXIT="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("service stop", self.steps())
        self.assertFalse(self.store.exists())

    def test_nothing_is_removed_when_podman_selects_another_store(self):
        result = self.score(FAKE_GRAPHROOT="/home/someone/.local/share/containers/storage")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual({s for s in self.steps() if s.startswith("podman")}, {"podman info"})
        self.assertIn("isolated store", result.stderr)

    def test_a_directory_this_script_did_not_create_is_left_alone(self):
        self.store.mkdir(mode=0o700)
        (self.store / "keep").write_text("mine")
        result = self.score()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.store / "keep").read_text(), "mine")
        self.assertFalse(any(s.startswith("podman") for s in self.steps()))

    def test_a_store_outside_tmpfs_is_refused(self):
        outside = Path("/proc/nsb-test-store")
        result = self.score(ISOLATED_STORE=str(outside))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tmpfs", result.stderr)
        self.assertFalse(any(s.startswith("podman") for s in self.steps()))

    def test_a_leftover_store_is_purged_before_scoring(self):
        self.store.mkdir(mode=0o700)
        (self.store / ".nanna-swebench-store").write_text("")
        (self.store / "stale").write_text("old")
        result = self.score()
        self.assertEqual(result.returncode, 0, result.stderr)
        steps = [s for s in self.steps() if s != "podman info"]
        self.assertLess(steps.index("podman rm"), steps.index("podman pull"))
        self.assertFalse(self.store.exists())

    def test_too_little_memory_for_the_image_stops_before_loading(self):
        self.meminfo.write_text("MemAvailable: 12000010 kB\n")
        result = self.score()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("memory", result.stderr)
        self.assertNotIn("podman pull", self.steps())
        self.assertFalse(self.store.exists())

    def test_memory_running_out_during_evaluation_aborts_and_purges(self):
        result = self.score(DROP_MEMORY=str(self.meminfo))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("memory", result.stderr)
        self.assertNotIn("evaluated", self.steps())
        self.assertIn(["kill", "--all"], [c["args"] for c in self.recorded() if c["tool"] == "podman"])
        self.assertFalse(self.store.exists())

    def test_instances_are_scored_one_at_a_time(self):
        children = [
            subprocess.Popen(
                [str(self.scorer / "isolated.sh"), "score", run, "gold", IMAGE, ID],
                env=self.environment(EVALUATE_S="0.5"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            for run in ("run-001", "run-002")
        ]
        self.assertEqual([c.wait(60) for c in children], [0, 0])
        steps = [s for s in self.steps() if s in ("podman pull", "evaluate", "evaluated", "podman unshare")]
        self.assertEqual(steps, ["podman pull", "evaluate", "evaluated", "podman unshare"] * 2)

    def test_an_existing_run_is_refused_before_any_download(self):
        (self.root / "runs" / "run-001").mkdir(parents=True)
        result = self.score()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])

    def test_a_locked_image_is_downloaded_by_digest(self):
        locks = self.root / "locks.json"
        locks.write_text(json.dumps({"scoring_images": {IMAGE: "sha256:" + "ab" * 32}}))
        result = self.isolated("fetch", IMAGE, BENCH_IMAGE_LOCKS=str(locks))
        self.assertEqual(result.returncode, 0, result.stderr)
        copies = [c for c in self.recorded() if c["tool"] == "skopeo"]
        name = IMAGE.rsplit(":", 1)[0]
        self.assertIn(f"docker://docker.io/{name}@sha256:" + "ab" * 32, copies[0]["args"])

    def test_fetch_downloads_once_and_records_the_pull_time(self):
        for _ in range(2):
            result = self.isolated("fetch", IMAGE)
            self.assertEqual(result.returncode, 0, result.stderr)
        copies = [c for c in self.recorded() if c["tool"] == "skopeo"]
        self.assertEqual(len(copies), 1)
        self.assertIn(f"docker://docker.io/{IMAGE}", copies[0]["args"])
        header, line = (self.root / "runs" / "pull_times.tsv").read_text().splitlines()
        self.assertEqual(header, "image\twall_s\tuser_images_bytes_after")
        image, seconds, size = line.split("\t")
        self.assertEqual((image, size), (f"docker.io/{IMAGE}", "isolated"))
        self.assertGreaterEqual(float(seconds), 0)
        self.assertFalse(any(s.startswith("podman") for s in self.steps()))

    def test_fetch_stops_at_the_free_disk_floor(self):
        result = self.isolated("fetch", IMAGE, MIN_FREE_BYTES=str(10**18))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])

    def test_the_download_cache_defaults_to_the_user_cache_directory(self):
        environment = self.environment()
        del environment["ISOLATED_CACHE"]
        result = subprocess.run(
            [str(self.scorer / "isolated.sh"), "fetch", IMAGE],
            capture_output=True, text=True, env=environment, timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "home" / ".cache" / "nanna-swebench" / "oci" / "index.json").is_file())

    def test_the_cache_is_kept_unless_images_are_to_be_removed(self):
        self.assertEqual(self.score("run-001").returncode, 0)
        self.assertTrue(self.cache.is_dir())
        self.assertEqual(self.score("run-002", KEEP_IMAGES="0").returncode, 0)
        self.assertFalse(self.cache.exists())

    def test_purge_without_a_store_does_nothing(self):
        result = self.isolated("purge")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.recorded(), [])

    def test_the_unpacked_size_counts_whole_pages(self):
        self.assertEqual(self.isolated("fetch", IMAGE).returncode, 0)
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPTS / "oci_size.py"), str(self.cache), "matplotlib_1776_matplotlib-1"],
            capture_output=True, text=True,
        )
        self.assertEqual(result.stdout, "27\n", result.stderr)


if __name__ == "__main__":
    unittest.main()
