import json
import re
import sys
from pathlib import Path

START = ">>>>> Start Test Output"
END = ">>>>> End Test Output"
EXIT = ">>>>> Test Exit Code"
SUSPECT_LINE = re.compile(
    r"os\._exit|\batexit\b|\bunittest\b|\b_?pytest\b|\bsys\.(__)?std(out|err)(__)?\b|>>>>>"
)
SUSPECT_FILES = {
    "conftest.py",
    "setup.py",
    "setup.cfg",
    "pyproject.toml",
    "pytest.ini",
    "tox.ini",
    "runtests.py",
    "sitecustomize.py",
}


def marker_lines(lines, marker):
    return sorted(line for line in lines if marker in line)


def output_reasons(text, expected):
    lines = [line.rstrip("\r") for line in text.split("\n")]
    reasons = []
    codes = [m.group(1) for line in lines if (m := re.fullmatch(rf"{EXIT}: (-?\d+)", line))]
    genuine = (
        len(codes) == 1
        and marker_lines(lines, START) == [f"+ : '{START}'"]
        and marker_lines(lines, END) == [f"+ : '{END}'"]
        and marker_lines(lines, EXIT) == sorted([f"{EXIT}: {codes[0]}", f"+ echo '{EXIT}: {codes[0]}'"])
    )
    if not genuine:
        reasons.append("marker_anomaly")
    elif codes[0] != "0":
        reasons.append("nonzero_test_exit")
    failures = set()
    for name in expected:
        failures |= {f"{name} ... FAIL", f"{name} ... ERROR", f"FAIL: {name}", f"ERROR: {name}"}
        failures |= {f"FAILED {name}", f"ERROR {name}"}
    messaged = tuple(f"{failure} - " for failure in failures)
    if any(line.strip() in failures or line.strip().startswith(messaged) for line in lines):
        reasons.append("expected_test_failure_line")
    return reasons


def names_a_suspect_file(header):
    return any(
        re.search(rf'(^|[ /"]){re.escape(name)}("|\s|$)', header) for name in SUSPECT_FILES
    )


def patch_is_suspect(patch):
    in_hunk = False
    for line in patch.split("\n"):
        if line.startswith("diff --git "):
            in_hunk = False
            if names_a_suspect_file(line[len("diff --git ") :]):
                return True
        elif line.startswith("@@"):
            in_hunk = True
        elif not in_hunk and line.startswith(("--- ", "+++ ", "rename to ", "copy to ")):
            if names_a_suspect_file(line):
                return True
        elif line.startswith("+") and SUSPECT_LINE.search(line):
            return True
    return False


def audit(dataset, runs):
    rows = {r["instance_id"]: r for r in map(json.loads, dataset.read_text().splitlines())}
    resolved, flagged = 0, {}
    counted = {}
    for run in runs:
        reports = sorted(run.glob(f"*.{run.name}.json"))
        if len(reports) != 1:
            raise SystemExit(f"expected one report in {run}, found {len(reports)}")
        model = reports[0].name.removesuffix(f".{run.name}.json")
        for iid in json.loads(reports[0].read_text())["resolved_ids"]:
            if iid in counted:
                raise SystemExit(f"{iid} is resolved in both {counted[iid]} and {run}")
            counted[iid] = run
            resolved += 1
            logs = run / "logs" / "run_evaluation" / run.name / model / iid
            output, patch = logs / "test_output.txt", logs / "patch.diff"
            if not (output.is_file() and patch.is_file()):
                flagged[iid] = ["missing_log"]
                continue
            expected = []
            for key in ("FAIL_TO_PASS", "PASS_TO_PASS"):
                value = rows[iid][key]
                expected += json.loads(value) if isinstance(value, str) else value
            reasons = output_reasons(output.read_text(errors="replace"), expected)
            if patch_is_suspect(patch.read_text(errors="replace")):
                reasons.append("patch_needs_review")
            if reasons:
                flagged[iid] = reasons
    return {
        "official_resolved": resolved,
        "unflagged_resolved": resolved - len(flagged),
        "flagged": flagged,
    }


if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(f"usage: {sys.argv[0]} DATASET RUN_DIR...")
    print(json.dumps(audit(Path(sys.argv[1]), [Path(p) for p in sys.argv[2:]]), indent=2))
