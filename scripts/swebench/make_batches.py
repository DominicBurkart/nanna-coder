import json
import sys
from pathlib import Path

DISK_PER_COMPRESSED_BYTE = 3.47
layers_file, outdir, cap = Path(sys.argv[1]), Path(sys.argv[2]), float(sys.argv[3]) * 1e9
recs = [json.loads(l) for l in layers_file.read_text().splitlines()]
recs.sort(key=lambda r: (r["repo"], [d for d, _ in r["layers"]]))


def disk(layers):
    return sum(layers.values()) * DISK_PER_COMPRESSED_BYTE


batches, current, layers = [], [], {}
for r in recs:
    merged = {**layers, **dict(r["layers"])}
    if current and disk(merged) > cap:
        batches.append((current, disk(layers)))
        current, merged = [], dict(r["layers"])
    current.append(r["instance_id"])
    layers = merged
batches.append((current, disk(layers)))
outdir.mkdir(parents=True, exist_ok=True)
for n, (ids, _) in enumerate(batches):
    (outdir / f"batch-{n:03d}.txt").write_text(
        "".join(f"swebench/sweb.eval.x86_64.{i.replace('__', '_1776_')}:latest\n".lower() for i in ids)
    )
sizes = [b for _, b in batches]
counts = [len(i) for i, _ in batches]
print("batches", len(batches), "instances", sum(counts), "per_batch", min(counts), max(counts), "est_peak_GB %.1f" % (max(sizes) / 1e9))
