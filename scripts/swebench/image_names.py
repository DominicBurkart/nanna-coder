import json
import sys
from pathlib import Path

images = {r["instance_id"]: r["image"] for r in map(json.loads, Path(sys.argv[1]).read_text().splitlines())}
for iid in sys.argv[2:] or images:
    print(images[iid])
