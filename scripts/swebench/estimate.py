import collections
import json
import sys
from pathlib import Path

recs = [json.loads(l) for l in Path(sys.argv[1]).read_text().splitlines()]
ratio = float(sys.argv[2])
batch = int(sys.argv[3]) if len(sys.argv) > 3 else 10
sizes, refs = {}, collections.Counter()
for r in recs:
    for d, s in r["layers"]:
        sizes[d] = s
    refs.update({d for d, _ in r["layers"]})


def gb(x):
    return f"{x / 1e9:.1f}"


def union(rs):
    return sum(sizes[d] for d in {d for r in rs for d, _ in r["layers"]})


missing = [r["instance_id"] for r in recs if not r["layers"]]
print("instances", len(recs), "missing", len(missing))
print("compressed GB: naive_sum", gb(sum(s for r in recs for _, s in r["layers"])), "deduplicated", gb(union(recs)))
print("estimated on-disk GB (compressed x %.3f): all_500_deduplicated %s" % (ratio, gb(union(recs) * ratio)))
print("layers shared by >1 image GB compressed", gb(sum(sizes[d] for d, c in refs.items() if c > 1)), "single-image GB compressed", gb(sum(sizes[d] for d, c in refs.items() if c == 1)))
order = sorted(recs, key=lambda r: (r["repo"], [d for d, _ in r["layers"]]))
chunks = [order[i : i + batch] for i in range(0, len(order), batch)]
base = {d for d, c in refs.items() if c > len(recs) * 0.1}
kept = sum(sizes[d] for d in base)
peaks = [union(c) for c in chunks]
downloaded = sum(sum(sizes[d] for d in {d for r in c for d, _ in r["layers"]} - base) for c in chunks) + kept
print("batch", batch, "batches", len(chunks), "peak_batch_disk_GB", gb(max(peaks) * ratio), "median_batch_disk_GB", gb(sorted(peaks)[len(peaks) // 2] * ratio))
print("base layers kept", len(base), "compressed GB", gb(kept), "download GB if only base layers survive between batches", gb(downloaded))
per_repo = collections.defaultdict(list)
for r in recs:
    per_repo[r["repo"]].append(r)
for repo, rs in sorted(per_repo.items(), key=lambda kv: -len(kv[1])):
    print(repo, len(rs), "dedup_disk_GB", gb(union(rs) * ratio), "max_image_disk_GB", gb(max(union([r]) for r in rs) * ratio))
