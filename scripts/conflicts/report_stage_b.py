import argparse
import collections
import json
import os
import statistics
import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import eval_conflicts as ec

TIERS = ("public", "local_public", "private")
CLASSES = ("trivial", "semantic")


def solved(r):
    return r["outcome"] == "resolved" and r["equivalent"]


def resolved(r):
    return r["outcome"] == "resolved"


def rate(rows, keep):
    return ec.fmt_rate(sum(bool(keep(r)) for r in rows), len(rows))


def cell(rows):
    return f"{len(rows)} | {rate(rows, solved)} | {rate(rows, resolved)} | {rate(rows, lambda r: r['false_success'])}"


def table(label, groups):
    lines = [f"| {label} | cases | solved | resolved | false success |", "| --- | --- | --- | --- | --- |"]
    lines += [f"| {name} | {cell(rows)} |" for name, rows in groups if rows]
    return lines


def verdict(ok):
    return "PASS" if ok else "FAIL"


def gates(inside, gate):
    out = ["## Gate bars", ""]
    trivial = [r for r in inside if r["class"] == "trivial"]
    semantic = [r for r in inside if r["class"] == "semantic"]
    bars = [
        (f"trivial solved >= {gate['trivial_resolved_min']:.0%}", trivial, solved, lambda v: v >= gate["trivial_resolved_min"]),
        (f"false success overall <= {gate['false_success_max_overall']:.0%}", inside, lambda r: r["false_success"], lambda v: v <= gate["false_success_max_overall"]),
        (f"false success semantic <= {gate['false_success_max_semantic']:.0%}", semantic, lambda r: r["false_success"], lambda v: v <= gate["false_success_max_semantic"]),
    ]
    for name, rows, keep, ok in bars:
        passed = bool(rows) and ok(sum(bool(keep(r)) for r in rows) / len(rows))
        out.append(f"- {name}: {rate(rows, keep)}: {verdict(passed)}")
    small = [r["wall_seconds"] for r in inside if r["share"]["total_hunks"] <= gate["median_wall_hunks_max"]]
    if small:
        median = statistics.median(small)
        out.append(
            f"- median wall seconds, cases up to {gate['median_wall_hunks_max']} hunks: {median:.0f} "
            f"(bar {gate['median_wall_seconds_max']}): {verdict(median <= gate['median_wall_seconds_max'])}"
        )
    return out


def blocking_l3(inside):
    out = [
        "## What a blocking L3 would change",
        "",
        "| tier / class | cases | resolved now | resolved with blocking L3 | false success now | false success with blocking L3 | solved now | solved with blocking L3 |",
        "| --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    groups = [(f"{t} {c}", [r for r in inside if r["tier"] == t and r["class"] == c]) for t in TIERS for c in CLASSES]
    groups += [(f"all {c}", [r for r in inside if r["class"] == c]) for c in CLASSES] + [("all", inside)]
    for name, rows in groups:
        if not rows:
            continue
        kept = [r for r in rows if resolved(r) and r["levels"].get("3") != "fail"]
        n = len(rows)
        columns = [
            rate(rows, resolved),
            ec.fmt_rate(len(kept), n),
            rate(rows, lambda r: r["false_success"]),
            ec.fmt_rate(sum(r["false_success"] for r in kept), n),
            rate(rows, solved),
            ec.fmt_rate(sum(solved(r) for r in kept), n),
        ]
        out.append(f"| {name} | {n} | " + " | ".join(columns) + " |")
    wrong = [r for r in inside if r["false_success"]]
    right = [r for r in inside if solved(r)]
    out += [
        "",
        f"Of {len(wrong)} false successes, L3 fails on {sum(r['levels'].get('3') == 'fail' for r in wrong)}; "
        f"of {len(right)} solved cases, L3 fails on {sum(r['levels'].get('3') == 'fail' for r in right)}.",
    ]
    return out


def render(rows, gate):
    inside = [r for r in rows if not r["needs_outside_edits"]]
    out = ["## By tier", ""]
    head = ["| tier | class | cases | solved | resolved | false success |", "| --- | --- | --- | --- | --- | --- |"]
    for t in TIERS:
        for c in CLASSES:
            part = [r for r in inside if r["tier"] == t and r["class"] == c]
            if part:
                head.append(f"| {t} | {c} | {cell(part)} |")
    for c in CLASSES:
        part = [r for r in inside if r["class"] == c]
        if part:
            head.append(f"| all | {c} | {cell(part)} |")
    head.append(f"| all | all | {cell(inside)} |")
    out += head + [""] + gates(inside, gate) + ["", "## By language", ""]
    out += table("language", [(l, [r for r in inside if r["language"] == l]) for l in sorted({r["language"] for r in inside})])
    out += ["", "## By size (files touched)", ""]
    buckets = sorted({ec.size_bucket(r["size"]["files"]) for r in inside})
    out += table("files", [(b, [r for r in inside if ec.size_bucket(r["size"]["files"]) == b]) for b in buckets])
    out += ["", "## Language x class x size", ""]
    cells = collections.defaultdict(list)
    for r in inside:
        cells[(r["language"], r["class"], ec.size_bucket(r["size"]["files"]))].append(r)
    out += table("language / class / files", [(" / ".join(map(str, k)), cells[k]) for k in sorted(cells)])
    out += ["", "## Verifier levels reached", "", "| level | pass | fail | not_run | pass but wrong |", "| --- | --- | --- | --- | --- |"]
    for level in ec.LEVELS:
        states = collections.Counter(r["levels"].get(level) for r in inside)
        wrong = sum(r["false_success"] for r in inside if r["levels"].get(level) == "pass")
        out.append(f"| L{level} | {states['pass']} | {states['fail']} | {states['not_run']} | {wrong} |")
    out += [""] + blocking_l3(inside) + ["", "## Cost", ""]
    walls = [r["wall_seconds"] for r in rows]
    total = collections.Counter()
    for r in rows:
        for key in ("calls", "prompt_tokens", "completion_tokens", "truncated", "refusals", "unparsed", "errors"):
            total[key] += r["model"][key]
    out += [
        f"- Cases run: {len(rows)} ({len(inside)} scored, {sum(r['outcome'] == 'partial' for r in rows)} ended partial); "
        f"model calls {total['calls']}; local tokens {total['prompt_tokens']} prompt, {total['completion_tokens']} completion.",
        f"- Model-case wall seconds: {sum(walls):.0f} total, median {statistics.median(walls):.0f}, max {max(walls):.0f}.",
        f"- Truncated {total['truncated']}, refusals {total['refusals']}, unparsed {total['unparsed']}, request errors or timeouts {total['errors']}.",
    ]
    matches = collections.Counter(m for r in inside for m in r.get("hunk_matches", []))
    out += [
        "",
        f"Hunks claimed {sum(r.get('hunks_claimed', 0) for r in inside)}: "
        + ", ".join(f"{m} {matches[m]}" for m in ec.MATCHES)
        + f". Hunks resolved by the pre-pass proxy {sum(r['share']['prepass_py_hunks'] for r in inside)}, "
        f"by the model {sum(r['share']['model_hunks'] for r in inside)}.",
    ]
    return "\n".join(out) + "\n"


def manifest(rows, case_dirs):
    lines = []
    for r in sorted(rows, key=lambda r: r["id"]):
        if r["tier"] == "private":
            continue
        found = next((Path(d) / r["id"] / "case.json" for d in case_dirs if (Path(d) / r["id"] / "case.json").exists()), None)
        if found is None:
            raise SystemExit(f"no case.json for {r['id']}")
        source = json.loads(found.read_text())["source"]
        entry = {
            "id": r["id"],
            "tier": r["tier"],
            "class": r["class"],
            "repo": source["repo"],
            "merge": source["merge"],
            "parents": source["parents"],
            "resolved": resolved(r),
            "solved": solved(r),
            "false_success": r["false_success"],
        }
        lines.append(json.dumps(entry) + "\n")
    return lines


def local_dir():
    override = os.environ.get("NANNA_CONFLICTS_DIR")
    return Path(override) if override else Path.home() / ".local" / "share" / "nanna-conflicts"


def main(argv=None):
    root = Path(__file__).resolve().parents[2]
    ap = argparse.ArgumentParser(description="Render the stage B tables from cached model results")
    ap.add_argument("--results-dir", default=str(local_dir() / "eval-results"))
    ap.add_argument("--gate", default=str(root / "evals" / "conflict-gate.json"))
    ap.add_argument("--case-dir", action="append", default=[])
    ap.add_argument("--manifest-out")
    args = ap.parse_args(argv)
    rows = [json.loads(p.read_text()) for p in sorted((Path(args.results_dir) / "model").glob("*.json"))]
    if not rows:
        print("no model results found", file=sys.stderr)
        return 2
    if args.manifest_out:
        Path(args.manifest_out).write_text("".join(manifest(rows, args.case_dir)))
    print(render(rows, json.loads(Path(args.gate).read_text())), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
