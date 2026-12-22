import json
import sys
import tarfile
from pathlib import Path

PAGE = 4096


def kilobytes(layout, tag):
    def blob(digest):
        return layout / "blobs" / digest.replace(":", "/")

    manifests = json.loads((layout / "index.json").read_text())["manifests"]
    [entry] = [m for m in manifests if m.get("annotations", {}).get("org.opencontainers.image.ref.name") == tag]
    total = 0
    for layer in json.loads(blob(entry["digest"]).read_text())["layers"]:
        with tarfile.open(blob(layer["digest"]), "r|*") as tar:
            total += sum((member.size + PAGE - 1) // PAGE * (PAGE // 1024) + 1 for member in tar)
    return total


if __name__ == "__main__":
    print(kilobytes(Path(sys.argv[1]), sys.argv[2]))
