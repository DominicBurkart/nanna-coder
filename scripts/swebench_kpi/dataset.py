import csv
import dataclasses
import fcntl
import getpass
import io
import os
import re
import socket
from pathlib import Path

SCHEMA = 1
FILE = "kpi-v1.csv"
IDENTITY = (
    "device_fingerprint",
    "nanna_commit",
    "model",
    "model_digest",
    "dataset_id",
    "dataset_revision",
)
META = (
    "run_date",
    "device_label",
    *IDENTITY,
    "scorer_version",
)
ROW = ("scope", "instance_id", "attempt", "metric", "value", "unit", "source")
COLUMNS = ("schema_version", "run_id", "revision", *META, *ROW)
KEY = ("scope", "instance_id", "attempt", "metric")
REVISION = "revision"
EMAIL = re.compile(r"[\w.+-]+@[\w-]+(\.[\w-]+)+")
PRIVATE_PATH = re.compile(r"(^|[\s=:'\"])(/|~/)|/(home|root|Users|var/tmp|tmp)/")
PRIVATE_DIRECTORY = re.compile(r"/(home|root|Users|var/tmp|tmp)/")
GENERIC_NAMES = ("localhost", "localhost.localdomain")


@dataclasses.dataclass
class Run:
    run_id: str
    revision: int
    meta: dict
    rows: list


def private_terms():
    terms = {str(Path.home())}
    host = socket.gethostname()
    terms.update((host, host.split(".")[0]))
    try:
        terms.add(getpass.getuser())
    except (KeyError, OSError):
        pass
    return {t.lower() for t in terms if len(t) > 2 and t not in GENERIC_NAMES}


def guard(values, cells=True):
    terms = private_terms()
    for value in values:
        lowered = value.lower()
        if (
            "\n" in value
            or "\r" in value
            or EMAIL.search(value)
            or (PRIVATE_PATH if cells else PRIVATE_DIRECTORY).search(value)
            or any(term in lowered for term in terms)
        ):
            raise ValueError(
                "refusing to export a value that may identify the owner or device"
            )


def text(value):
    if value is None:
        return ""
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, float):
        return str(int(value)) if value.is_integer() else repr(round(value, 6))
    return str(value)


def encode(columns, rows):
    out = io.StringIO()
    writer = csv.DictWriter(out, columns, lineterminator="\n")
    writer.writerows(rows)
    return out.getvalue()


def parse(path):
    try:
        lines = Path(path).read_text(errors="replace").split("\n")
    except OSError:
        return []
    if lines and lines[0] and lines[0] != ",".join(COLUMNS):
        raise ValueError(f"{Path(path).name} does not have the version {SCHEMA} header")
    rows = []
    for line in lines[1:]:
        try:
            fields = next(csv.reader([line], strict=True), [])
        except csv.Error:
            continue
        if len(fields) == len(COLUMNS):
            rows.append(dict(zip(COLUMNS, fields)))
    return rows


def load(directory):
    pending, runs = {}, {}
    for row in parse(Path(directory) / FILE):
        key = (row["run_id"], row["revision"])
        if row["scope"] != REVISION:
            pending.setdefault(key, {})[tuple(row[k] for k in KEY)] = row
            continue
        block = list(pending.pop(key, {}).values())
        if str(len(block)) != row["value"] or not row["revision"].isdigit():
            continue
        number = int(row["revision"])
        if row["run_id"] not in runs or runs[row["run_id"]].revision < number:
            meta = {k: row[k] for k in META}
            runs[row["run_id"]] = Run(row["run_id"], number, meta, block)
    return runs


def bench_set(rows):
    return next(
        (r["value"] for r in rows if r["scope"] == "run" and r["metric"] == "bench_set"),
        "",
    )


def series_path(directory, run_id, revision):
    return Path(directory) / "series" / f"{run_id}-r{revision}.csv"


def series_text(rows):
    if not rows:
        return ""
    columns = list(rows[0])
    cells = [{k: text(v) for k, v in row.items()} for row in rows]
    return ",".join(columns) + "\n" + encode(columns, cells)


def write_durably(handle, data):
    view = memoryview(data)
    while view:
        view = view[os.write(handle, view) :]
    os.fsync(handle)


def append(directory, run_id, meta, rows, series=(), allow_removal=False):
    directory = Path(directory)
    meta = {k: text(meta.get(k)) for k in META}
    cells = [{k: text(row.get(k)) for k in ROW} for row in rows]
    cells.sort(key=lambda r: tuple(r[k] for k in KEY))
    keys = [tuple(r[k] for k in KEY) for r in cells]
    if len(set(keys)) != len(keys):
        raise ValueError("duplicate metric keys in one export")
    curve = series_text(list(series))
    guard([run_id, *meta.values(), curve.replace("\n", " ")])
    guard(value for row in cells for value in row.values())
    directory.mkdir(parents=True, exist_ok=True)
    lock = os.open(directory / ".lock", os.O_RDWR | os.O_CREAT, 0o644)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        previous = load(directory).get(run_id)
        if previous:
            before = {**previous.meta, "bench_set": bench_set(previous.rows)}
            now = {**meta, "bench_set": bench_set(cells)}
            for name in (*IDENTITY, "bench_set", "run_date"):
                if before[name] != now[name]:
                    raise ValueError(
                        f"{name} differs from the earlier export of this run id"
                    )
            old = [{k: r[k] for k in ROW} for r in previous.rows]
            path = series_path(directory, run_id, previous.revision)
            old_curve = path.read_text() if path.is_file() else ""
            if old == cells and previous.meta == meta and old_curve == curve:
                return "unchanged", previous.revision
            lost = {tuple(r[k] for k in KEY) for r in old} - set(keys)
            if lost and not allow_removal:
                metrics = sorted({key[3] for key in lost})
                raise ValueError(f"this export would drop earlier values: {metrics}")
        used = [
            int(r["revision"])
            for r in parse(directory / FILE)
            if r["run_id"] == run_id and r["revision"].isdigit()
        ]
        revision = max(used, default=0) + 1
        if curve:
            path = series_path(directory, run_id, revision)
            path.parent.mkdir(exist_ok=True)
            partial = path.with_suffix(".partial")
            partial.write_text(curve)
            os.replace(partial, path)
        head = {"schema_version": SCHEMA, "run_id": run_id, "revision": revision}
        end = dict.fromkeys(ROW, "")
        end.update(scope=REVISION, metric="rows", value=str(len(cells)))
        block = encode(COLUMNS, [{**head, **meta, **row} for row in [*cells, end]])
        handle = os.open(directory / FILE, os.O_RDWR | os.O_APPEND | os.O_CREAT, 0o644)
        try:
            size = os.fstat(handle).st_size
            if not size:
                block = ",".join(COLUMNS) + "\n" + block
            elif os.pread(handle, 1, size - 1) != b"\n":
                block = "\n" + block
            write_durably(handle, block.encode())
        finally:
            os.close(handle)
        return "appended", revision
    finally:
        os.close(lock)
