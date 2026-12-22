import json
import re
import sys
from datetime import datetime
from pathlib import Path

for log in sorted(Path(sys.argv[1]).glob("logs/run_evaluation/*/*/*/run_instance.log")):
    text = log.read_text()
    stamps = re.findall(r"^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d,\d{3})", text, re.M)
    first, last = (datetime.strptime(s, "%Y-%m-%d %H:%M:%S,%f") for s in (stamps[0], stamps[-1]))
    test = re.search(r"Test runtime: ([\d_.]+) seconds", text)
    print(
        log.parent.name,
        f"instance_wall_s={(last - first).total_seconds():.1f}",
        f"test_s={test.group(1) if test else '-'}",
    )
for report in sorted(Path(sys.argv[1]).glob("logs/run_evaluation/*/*/*/report.json")):
    for iid, r in json.loads(report.read_text()).items():
        counts = " ".join(
            f"{kind}={len(v['success'])}ok/{len(v['failure'])}fail"
            for kind, v in r["tests_status"].items()
        )
        print(iid, f"applied={r['patch_successfully_applied']}", f"resolved={r['resolved']}", counts)
