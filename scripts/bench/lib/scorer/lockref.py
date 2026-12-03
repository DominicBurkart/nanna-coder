import json
import os
import sys

path = os.environ.get("BENCH_IMAGE_LOCKS")
if not path or not os.path.exists(path):
    sys.exit(0)
digest = json.load(open(path)).get("scoring_images", {}).get(sys.argv[1])
if not digest:
    print(f"{sys.argv[1]} has no digest in {path}", file=sys.stderr)
    sys.exit(3)
print(digest)
