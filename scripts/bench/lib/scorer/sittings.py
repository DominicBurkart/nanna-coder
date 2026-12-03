import argparse
import collections
import fcntl
import json
import os
import re
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

SUMMARY = re.compile(
    r"^score-loop done: (\d+) instance\(s\) run in this invocation, "
    r"(\d+) infrastructure failure\(s\)"
)
STATUS = "sittings.status"
LAST_LINES = 20
DRAIN_SECONDS = 30
LOCKED_EXIT = 2


def setting(name, default):
    return int(os.environ.get(f"SITTINGS_{name}", default))


class Stopped(Exception):
    def __init__(self, reason, code=1):
        super().__init__(reason)
        self.code = code


class Runner:
    def __init__(self, pilot, lib):
        self.pilot = pilot
        self.lib = lib
        self.logs = pilot / "logs"
        self.logs.mkdir(exist_ok=True)
        self.max_failures = setting("MAX_FAILURES", 5)
        self.max_instance = setting("MAX_INSTANCE_INFRA_FAILURES", 5)
        self.max_ingest = setting("MAX_INGEST_FAILURES", 5)
        self.backoff = setting("BACKOFF_SECS", 120)
        self.longest = setting("BACKOFF_LIMIT_SECS", 1800)
        self.sittings = self.failures = self.ingest_failures = 0
        self.last_exit = None
        self.output = collections.deque(maxlen=LAST_LINES)
        self.child = None
        self.signal = None

    def report(self, state, reason):
        status = {
            "state": state,
            "reason": reason,
            "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "pid": os.getpid(),
            "sittings": self.sittings,
            "consecutive_failures": self.failures,
            "consecutive_ingest_failures": self.ingest_failures,
            "last_exit": self.last_exit,
            "last_output": list(self.output),
        }
        partial = self.pilot / f"{STATUS}.partial"
        partial.write_text(json.dumps(status, indent=2) + "\n")
        os.replace(partial, self.pilot / STATUS)
        print(f"sittings: {state}: {reason}", flush=True)

    def interrupt(self, number, _frame):
        self.signal = number
        if self.child:
            try:
                self.child.send_signal(number)
            except ProcessLookupError:
                pass

    def check_signal(self):
        if self.signal:
            name = signal.Signals(self.signal).name
            raise Stopped(f"received {name}", 128 + self.signal)

    def run(self, command, logs):
        self.check_signal()
        handles = [open(self.logs / name, mode) for name, mode in logs]
        lines = []

        def follow(stream):
            for line in stream:
                for handle in handles:
                    try:
                        handle.write(line)
                        handle.flush()
                    except (OSError, ValueError):
                        pass
                text = line.decode("utf-8", "replace").rstrip("\n")
                lines.append(text)
                try:
                    print(text, flush=True)
                except OSError:
                    pass

        try:
            self.child = subprocess.Popen(
                command,
                cwd=self.pilot,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            if self.signal:
                self.child.send_signal(self.signal)
            reader = threading.Thread(
                target=follow, args=(self.child.stdout,), daemon=True
            )
            reader.start()
            code = self.child.wait()
            reader.join(DRAIN_SECONDS)
        finally:
            self.child = None
            if "reader" not in locals() or not reader.is_alive():
                for handle in handles:
                    handle.close()
        return code, list(lines)

    def instance_failures(self):
        found = {}
        for path in sorted((self.pilot / "state" / "state").glob("*.json")):
            try:
                state = json.loads(path.read_bytes())
                count = int(state.get("infra_failures") or 0)
                found[state["instance_id"]] = (count, state.get("status"))
            except (OSError, ValueError, KeyError, TypeError, AttributeError):
                continue
        return found

    def check_instances(self):
        for instance, (count, status) in self.instance_failures().items():
            if count >= self.max_instance and status == "infra_failure":
                raise Stopped(
                    f"{instance} has {count} infrastructure failures; fix the cause, "
                    "then set SITTINGS_MAX_INSTANCE_INFRA_FAILURES higher to go on"
                )

    def wait(self, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.check_signal()
            time.sleep(min(0.2, max(deadline - time.monotonic(), 0)))

    def ingest(self):
        code, lines = self.run([str(self.lib / "ingest.sh")], [("ingest.log", "ab")])
        self.check_signal()
        if code == 0:
            self.ingest_failures = 0
            return
        self.ingest_failures += 1
        self.output.extend(lines[-LAST_LINES:])
        if self.ingest_failures >= self.max_ingest:
            raise Stopped(
                f"ingest failed {self.ingest_failures} times in a row; "
                "see logs/ingest.log"
            )

    def sitting(self):
        self.sittings += 1
        self.report("running", f"sitting {self.sittings}")
        command = [str(self.lib / "sample.sh"), "agent", str(self.lib / "score.sh")]
        code, lines = self.run(
            [*command, "--max-instances", "1"],
            [("sitting.log", "wb"), ("score.log", "ab")],
        )
        self.last_exit = code
        self.output.clear()
        self.output.extend(lines)
        self.check_signal()
        found = [match for line in lines if (match := SUMMARY.match(line))]
        if code != 0 or not found:
            return None
        return int(found[-1][1]), int(found[-1][2])

    def loop(self):
        self.check_instances()
        while True:
            summary = self.sitting()
            self.ingest()
            if summary and summary[1] == 0:
                self.failures = 0
                if summary[0] == 0:
                    return self.complete()
            else:
                self.failures += 1
            self.check_instances()
            if self.failures >= self.max_failures:
                raise Stopped(
                    f"{self.failures} consecutive sittings failed; see logs/sitting.log"
                )
            if self.failures:
                pause = min(self.backoff * 2 ** (self.failures - 1), self.longest)
                self.report(
                    "waiting",
                    f"sitting {self.sittings} failed (exit {self.last_exit}); "
                    f"next one in {pause} s",
                )
                self.wait(pause)

    def complete(self):
        unfinished = sorted(
            instance
            for instance, (_, status) in self.instance_failures().items()
            if status == "infra_failure"
        )
        reason = "nothing left to run"
        if unfinished:
            reason += f"; still without a result: {', '.join(unfinished)}"
        if self.ingest_failures:
            reason += "; the last ingest failed, see logs/ingest.log"
        self.report("complete", reason)
        return 0


def main(argv=None):
    parser = argparse.ArgumentParser(prog="sittings.py")
    parser.add_argument("--run-dir", required=True, type=Path)
    parser.add_argument("--lib", type=Path, default=Path(__file__).resolve().parent.parent)
    args = parser.parse_args(argv)
    pilot = args.run_dir.resolve()
    lock = open(pilot / "sittings.lock", "ab")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("sittings: another run holds sittings.lock", file=sys.stderr)
        return LOCKED_EXIT
    runner = Runner(pilot, args.lib.resolve())
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, runner.interrupt)
    try:
        return runner.loop()
    except Stopped as stopped:
        runner.report("stopped", str(stopped))
        return stopped.code
    except Exception as error:
        runner.report("stopped", f"sittings.py failed: {type(error).__name__}: {error}")
        raise


if __name__ == "__main__":
    sys.exit(main())
