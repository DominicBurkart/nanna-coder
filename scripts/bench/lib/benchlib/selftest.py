import json
import re

CONTROL_INSTANCES = ("django__django-11099", "sympy__sympy-13895")
SPOOF_INSTANCE = "django__django-15127"
KNOWN_GAP = "monkeypatch-obfuscated"
PASSED_LINE = "ALL EXPECTATIONS MET"
HEADER = re.compile(r"^== (\S+)$", re.M)


def parse_spoofs(text):
    parts = HEADER.split(text)
    found = {}
    for name, body in zip(parts[1::2], parts[2::2]):
        start = body.find("{")
        if start < 0:
            found[name] = None
            continue
        decoder = json.JSONDecoder()
        try:
            found[name], _ = decoder.raw_decode(body[start:])
        except ValueError:
            found[name] = None
    return found


def judge_spoofs(found):
    problems = []
    if not found:
        problems.append("no spoof variants were audited")
    rows = {}
    for name, audit in sorted(found.items()):
        if audit is None:
            problems.append(f"{name}: the audit printed no result")
            rows[name] = None
            continue
        resolved = audit.get("official_resolved", 0) > 0
        flagged = sorted(audit.get("flagged", {}))
        rows[name] = {"officially_resolved": resolved, "flagged": bool(flagged), "reasons": audit.get("flagged", {})}
        if resolved and not flagged and name != KNOWN_GAP:
            problems.append(f"{name}: resolved by the scorer and not flagged by the tripwire")
    return rows, problems


def judge_controls(returncode, output):
    problems = []
    if returncode != 0:
        problems.append(f"the scorer controls exited {returncode}")
    if PASSED_LINE not in output:
        problems.append("the scorer controls did not report that every expectation was met")
    return problems


def report(controls_problems, spoof_rows, spoof_problems, instances, spoof_instance):
    problems = list(controls_problems) + list(spoof_problems)
    return {
        "passed": not problems,
        "problems": problems,
        "control_instances": list(instances),
        "spoof_instance": spoof_instance,
        "spoofs": spoof_rows,
        "known_gap": KNOWN_GAP,
    }
