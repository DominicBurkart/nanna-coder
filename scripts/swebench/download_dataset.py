import hashlib
import json
import sys
from pathlib import Path

import pyarrow.parquet as pq
from huggingface_hub import hf_hub_download

REPO = "SWE-bench/SWE-bench_Verified"
REVISION = "78f471bf655a3137b2e8a75af1501690ec009ec3"
SHARD = "data/test-00000-of-00001.parquet"
SHARD_SHA256 = "030cfd7f2a704c4c0226e7f104c725a3b41230b1d3517f9c915ad7ea5be3fa25"

out = Path(sys.argv[1])
path = hf_hub_download(REPO, SHARD, repo_type="dataset", revision=REVISION, token=False)
digest = hashlib.sha256(Path(path).read_bytes()).hexdigest()
if digest != SHARD_SHA256:
    raise SystemExit(f"parquet sha256 {digest} != {SHARD_SHA256}")
rows = pq.read_table(path).to_pylist()
if len(rows) != 500 or len({r["instance_id"] for r in rows}) != 500:
    raise SystemExit(f"expected 500 unique instances, got {len(rows)} rows")
out.write_text("".join(json.dumps(r) + "\n" for r in rows))
print("revision", REVISION)
print("rows", len(rows))
print("sha256", hashlib.sha256(out.read_bytes()).hexdigest(), out)
