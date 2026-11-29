import hashlib
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.dont_write_bytecode = True

import benchmarks


def download(name, out):
    import pyarrow.parquet as pq
    from huggingface_hub import hf_hub_download

    pin = benchmarks.benchmark(name)
    path = hf_hub_download(
        pin["repo"], benchmarks.SHARD, repo_type="dataset", revision=pin["revision"], token=False
    )
    digest = hashlib.sha256(Path(path).read_bytes()).hexdigest()
    if digest != pin["parquet_sha256"]:
        raise SystemExit(f"parquet sha256 {digest} != {pin['parquet_sha256']}")
    rows = pq.read_table(path).to_pylist()
    expected = pin["rows"]
    if len(rows) != expected or len({r["instance_id"] for r in rows}) != expected:
        raise SystemExit(f"expected {expected} unique instances, got {len(rows)} rows")
    out = Path(out)
    out.write_text("".join(json.dumps(r) + "\n" for r in rows))
    print("revision", pin["revision"])
    print("rows", len(rows))
    print("sha256", hashlib.sha256(out.read_bytes()).hexdigest(), out)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit(f"usage: {sys.argv[0]} BENCH OUT")
    download(sys.argv[1], sys.argv[2])
