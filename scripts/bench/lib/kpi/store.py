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


def scan(path, start=0):
    position = start
    with open(path, "rb") as handle:
        handle.seek(start)
        for line in handle:
            offset, position = position, position + len(line)
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if isinstance(value, dict):
                yield offset, value


def read(path):
    return [value for _, value in scan(path)]
