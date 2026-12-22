import json
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

dataset, out = Path(sys.argv[1]), Path(sys.argv[2])
rows = [json.loads(l) for l in dataset.read_text().splitlines()]
done = {json.loads(l)["instance_id"] for l in out.read_text().splitlines()} if out.exists() else set()
with out.open("a") as f:
    for row in rows:
        iid = row["instance_id"]
        if iid in done:
            continue
        name = f"sweb.eval.x86_64.{iid.replace('__', '_1776_')}".lower()
        url = f"https://hub.docker.com/v2/repositories/swebench/{name}/tags/latest/images"
        for attempt in range(8):
            try:
                images = json.load(urllib.request.urlopen(url, timeout=60))
                break
            except urllib.error.HTTPError as e:
                if e.code == 404:
                    images = []
                    break
                time.sleep(20 * (attempt + 1))
            except OSError:
                time.sleep(20 * (attempt + 1))
        else:
            raise SystemExit(f"gave up at {iid}")
        amd = [i for i in images if i["architecture"] == "amd64"]
        layers = [[l["digest"], l["size"]] for l in amd[0]["layers"] if l.get("digest")] if amd else []
        f.write(json.dumps({"instance_id": iid, "repo": row["repo"], "version": row["version"], "layers": layers}) + "\n")
        f.flush()
        time.sleep(0.4)
