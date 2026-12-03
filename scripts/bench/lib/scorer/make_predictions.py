import json
import re
import sys
from pathlib import Path

dataset, outdir, ids = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3:]
rows = {r["instance_id"]: r for r in map(json.loads, dataset.read_text().splitlines())}


def noop(patch):
    path = re.search(r"^diff --git a/(\S+)", patch, re.M).group(1)
    return path, (
        f"diff --git a/{path}.swebench_noop b/{path}.swebench_noop\n"
        "new file mode 100644\n"
        "--- /dev/null\n"
        f"+++ b/{path}.swebench_noop\n"
        "@@ -0,0 +1 @@\n"
        "+noop\n"
    )


bad = (
    "diff --git a/does_not_exist.py b/does_not_exist.py\n"
    "--- a/does_not_exist.py\n"
    "+++ b/does_not_exist.py\n"
    "@@ -1 +1 @@\n"
    "-absent\n"
    "+present\n"
)
variants = {
    "empty": lambda r: "",
    "wrong": lambda r: noop(r["patch"])[1],
    "unappliable": lambda r: bad,
}
outdir.mkdir(parents=True, exist_ok=True)
for name, make in variants.items():
    out = outdir / f"{name}.jsonl"
    out.write_text(
        "".join(
            json.dumps(
                {
                    "instance_id": i,
                    "model_name_or_path": f"control-{name}",
                    "model_patch": make(rows[i]),
                }
            )
            + "\n"
            for i in ids
        )
    )
    print(out)
