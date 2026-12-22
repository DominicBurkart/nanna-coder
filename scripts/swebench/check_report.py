import json
import sys
from pathlib import Path

report = json.loads(Path(sys.argv[1]).read_text())
expect, ids = sys.argv[2], set(sys.argv[3:])
resolved = set(report["resolved_ids"])
unresolved = set(report["unresolved_ids"])
empty = set(report["empty_patch_ids"])
errors = set(report["error_ids"])
print(
    json.dumps(
        {
            k: sorted(report[k])
            for k in ("resolved_ids", "unresolved_ids", "empty_patch_ids", "error_ids")
        }
    )
)
ok = {
    "resolved": resolved == ids and not (unresolved | empty | errors),
    "unresolved": unresolved == ids and not (resolved | empty | errors),
    "empty": empty == ids and not (resolved | unresolved | errors),
    "error": errors == ids and not (resolved | unresolved | empty),
}[expect]
print(("PASS" if ok else "FAIL"), "expected", expect, "for", len(ids))
sys.exit(0 if ok else 1)
