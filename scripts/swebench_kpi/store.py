import json
import os
from pathlib import Path

SYNC_EVERY = 10


class Log:
    def __init__(self, path):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.written = 0

    def append(self, event, sync=False):
        line = json.dumps(event, separators=(",", ":"), sort_keys=True) + "\n"
        handle = os.open(self.path, os.O_RDWR | os.O_APPEND | os.O_CREAT, 0o644)
        try:
            size = os.fstat(handle).st_size
            if size and os.pread(handle, 1, size - 1) != b"\n":
                line = "\n" + line
            view = memoryview(line.encode())
            while view:
                view = view[os.write(handle, view) :]
            self.written += 1
            if sync or self.written % SYNC_EVERY == 0:
                os.fsync(handle)
        finally:
            os.close(handle)


def read(path):
    events = []
    with open(path, "rb") as handle:
        for line in handle:
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if isinstance(value, dict):
                events.append(value)
    return events
