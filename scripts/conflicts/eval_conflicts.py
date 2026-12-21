import argparse
import collections
import json
import math
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True

RUNNER_VERSION = "1"
PROMPT_VERSION = "hunk-v1"
IDENTITY = "none"
CONTEXT_LINES = 30
MAX_COMPLETION_TOKENS = 16384
DEFAULT_ENDPOINT = "http://127.0.0.1:11434"
DEFAULT_VERIFIER = "/var/tmp/nanna-conflict/target/debug/conflict-verify"
LEVEL_NAMES = {"unresolved": "1", "parse": "2", "preservation": "3", "scope": "4", "oracles": "5"}
LEVELS = ("1", "2", "3", "4", "5")
MATCHES = ("exact", "normalised", "reordered", "differs", "unaligned")
EQUIVALENT = ("exact", "normalised", "reordered")
NO_WHITESPACE_RULE = {"markdown", "yaml", "other", "text"}
REFUSAL = re.compile(r"\b(i can(?:'|no)t|i cannot|i'm sorry|i am sorry|unable to|REFUSE)", re.I)
FIXED = ("take_ours", "take_theirs", "union_ot", "union_to")
HUNK_STRATEGIES = FIXED + ("prepass_py", "prepass_py_unrestricted", "model")
ALL_STRATEGIES = FIXED + ("prepass_py", "prepass_py_unrestricted", "oracle", "model")


def git_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, LC_ALL="C")
    return env


def run_git(args, cwd=None, data=None):
    return subprocess.run(
        ["git", *args], cwd=cwd, input=data, capture_output=True, env=git_env()
    )


def merge_text(base, ours, theirs):
    with tempfile.TemporaryDirectory() as tmp:
        paths = []
        for name, text in (("ours", ours), ("base", base), ("theirs", theirs)):
            path = Path(tmp) / name
            path.write_bytes(text.encode("utf-8", "surrogateescape"))
            paths.append(str(path))
        done = run_git(
            ["merge-file", "-p", "--diff3", "-L", "ours", "-L", "base", "-L", "theirs", *paths]
        )
    return done.stdout.decode("utf-8", "surrogateescape")


def parse_marked(text):
    segments = []
    buffer = []
    state = "text"
    hunk = None
    for line in text.splitlines(keepends=True):
        if state == "text" and line.startswith("<<<<<<< "):
            if buffer:
                segments.append({"kind": "text", "text": "".join(buffer)})
            buffer = []
            hunk = {"kind": "hunk", "ours": [], "base": [], "theirs": [], "raw": [line]}
            state = "ours"
        elif state == "ours" and line.startswith("||||||| "):
            hunk["raw"].append(line)
            state = "base"
        elif state in ("ours", "base") and line.rstrip("\r\n") == "=======":
            hunk["raw"].append(line)
            state = "theirs"
        elif state == "theirs" and line.startswith(">>>>>>> "):
            hunk["raw"].append(line)
            for key in ("ours", "base", "theirs", "raw"):
                hunk[key] = "".join(hunk[key])
            segments.append(hunk)
            hunk = None
            state = "text"
        elif state == "text":
            buffer.append(line)
        else:
            hunk["raw"].append(line)
            hunk[state].append(line)
    if buffer:
        segments.append({"kind": "text", "text": "".join(buffer)})
    return segments


def hunks_of(segments):
    return [s for s in segments if s["kind"] == "hunk"]


def render(segments, resolutions):
    out = []
    index = 0
    for segment in segments:
        if segment["kind"] == "text":
            out.append(segment["text"])
        else:
            text = resolutions[index]
            out.append(segment["raw"] if text is None else text)
            index += 1
    return "".join(out)


def gold_hunks(segments, gold):
    position = 0
    pending = None
    found = []
    for i, segment in enumerate(segments):
        if segment["kind"] == "text":
            text = segment["text"]
            last = i == len(segments) - 1
            if pending is not None:
                if last:
                    if not gold.endswith(text) or len(gold) - len(text) < position:
                        return None
                    at = len(gold) - len(text)
                else:
                    at = gold.find(text, position)
                    if at < 0:
                        return None
                found.append(gold[position:at])
                pending = None
                position = at + len(text)
            else:
                if i == 0 and not gold.startswith(text):
                    return None
                if i == 0:
                    position = len(text)
                elif i == len(segments) - 1:
                    return None
        else:
            if pending is not None:
                return None
            pending = True
    if pending is not None:
        found.append(gold[position:])
    return found


def normalise(text):
    return [
        line.rstrip()
        for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n")
        if line.strip()
    ]


def classify(result, gold):
    if result == gold:
        return "exact"
    a, b = normalise(result), normalise(gold)
    if a == b:
        return "normalised"
    if sorted(a) == sorted(b):
        return "reordered"
    return "differs"


def ensure_newline(text):
    return text if not text or text.endswith("\n") else text + "\n"


PROSE_LANGUAGES = {"markdown", "text", "other"}


def list_like(hunk):
    name = str(hunk.get("path", "")).rsplit("/", 1)[-1].lower()
    return hunk.get("language") in PROSE_LANGUAGES or name.endswith("ignore") or name.endswith(".txt")


def prepass(hunk, restrict=True):
    ours, base, theirs = hunk["ours"], hunk["base"], hunk["theirs"]
    if ours == theirs:
        return ours, "identical_sides"
    if base == ours:
        return theirs, "one_side_unchanged"
    if base == theirs:
        return ours, "one_side_unchanged"
    if hunk.get("language") not in NO_WHITESPACE_RULE:
        n_o, n_t, n_b = normalise(ours), normalise(theirs), normalise(base)
        if n_o == n_t or n_t == n_b:
            return ours, "whitespace_only"
        if n_o == n_b:
            return theirs, "whitespace_only"
    if base == "" and ours and theirs and not (restrict and list_like(hunk)):
        if not set(normalise(ours)) & set(normalise(theirs)):
            return ensure_newline(ours) + theirs, "independent_additions"
    return None, None


STRATEGIES = {
    "take_ours": lambda h: (h["ours"], "take_ours"),
    "take_theirs": lambda h: (h["theirs"], "take_theirs"),
    "union_ot": lambda h: (ensure_newline(h["ours"]) + h["theirs"], "union_ot"),
    "union_to": lambda h: (ensure_newline(h["theirs"]) + h["ours"], "union_to"),
    "prepass_py": prepass,
    "prepass_py_unrestricted": lambda h: prepass(h, False),
}


def wilson(k, n, z=1.96):
    if n == 0:
        return 0.0, 1.0
    p = k / n
    denom = 1 + z * z / n
    centre = (p + z * z / (2 * n)) / denom
    half = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / denom
    return max(0.0, centre - half), min(1.0, centre + half)


def fmt_rate(k, n):
    if n == 0:
        return "n=0"
    lo, hi = wilson(k, n)
    return f"{k}/{n} ({100 * k / n:.0f}%, {100 * lo:.0f}-{100 * hi:.0f})"


def size_bucket(files):
    return "1" if files <= 1 else "2-3" if files <= 3 else "4+"


def load_case(path, tier):
    path = Path(path)
    meta = json.loads((path / "case.json").read_text())
    files = []
    for entry in meta["files"]:
        d = path / entry["dir"]
        texts = {
            name: (d / name).read_bytes().decode("utf-8", "surrogateescape")
            for name in ("base", "ours", "theirs", "gold")
        }
        marked = merge_text(texts["base"], texts["ours"], texts["theirs"])
        segments = parse_marked(marked)
        for segment in segments:
            if segment["kind"] == "hunk":
                segment["language"] = entry["language"]
                segment["path"] = entry["path"]
        files.append(
            {
                "path": entry["path"],
                "language": entry["language"],
                "texts": texts,
                "marked": marked,
                "segments": segments,
                "gold_hunks": gold_hunks(segments, texts["gold"]),
            }
        )
    return {"id": meta["id"], "tier": tier, "meta": meta, "files": files}


def ceilings(by_strategy):
    names = [n for n in FIXED if n in by_strategy]
    per_case = collections.defaultdict(dict)
    for name in names:
        for r in by_strategy[name]:
            per_case[r["id"]][name] = r
    out = collections.defaultdict(lambda: {"cases": 0, "single_fixed": 0, "per_hunk_fixed": 0})
    for rows in per_case.values():
        first = next(iter(rows.values()))
        if first["needs_outside_edits"]:
            continue
        group = out[first["class"]]
        group["cases"] += 1
        good = {
            name: [h["claimed"] and h["match"] in ("exact", "normalised") for h in r["hunks"]]
            for name, r in rows.items()
        }
        if any(all(flags) for flags in good.values()):
            group["single_fixed"] += 1
        if all(any(column) for column in zip(*good.values())):
            group["per_hunk_fixed"] += 1
    return dict(out)


def build_repo(case, resolved_files, root):
    def blob_lines(prefix, name, files):
        out = []
        for index, file in enumerate(case["files"]):
            text = files[index]
            if text is None:
                continue
            data = text.encode("utf-8", "surrogateescape")
            out.append(b"M 100644 inline " + file["path"].encode() + b"\ndata " + str(len(data)).encode() + b"\n" + data + b"\n")
        return out

    def commit(ref, parent, files, message):
        head = (
            f"commit {ref}\ncommitter e <e@example.invalid> 0 +0000\ndata {len(message)}\n{message}\n"
        ).encode()
        if parent:
            head += f"from {parent}\n".encode()
        return head + b"".join(blob_lines("", "", files)) + b"\n"

    base_files = [f["texts"]["base"] if f["texts"]["base"] != "" else None for f in case["files"]]
    stream = commit("refs/heads/base", None, base_files, "base")
    stream += commit("refs/heads/ours", "refs/heads/base", [f["texts"]["ours"] for f in case["files"]], "ours")
    stream += commit("refs/heads/theirs", "refs/heads/base", [f["texts"]["theirs"] for f in case["files"]], "theirs")
    stream += commit("refs/heads/result", "refs/heads/ours", resolved_files, "result")
    repo = Path(root) / "repo"
    run_git(["init", "-q", "--bare", str(repo)])
    done = run_git(["fast-import", "--quiet"], cwd=str(repo), data=stream)
    if done.returncode != 0:
        return None
    shas = {}
    for name in ("ours", "theirs", "result"):
        shas[name] = run_git(["rev-parse", f"refs/heads/{name}"], cwd=str(repo)).stdout.decode().strip()
    return repo, shas


def run_verifier(verifier, case, resolved_files, origin):
    with tempfile.TemporaryDirectory() as tmp:
        built = build_repo(case, resolved_files, tmp)
        if built is None:
            return None
        repo, shas = built
        done = subprocess.run(
            [verifier, "--repo", str(repo), "--ours", shas["ours"], "--theirs", shas["theirs"],
             "--result", shas["result"], "--origin", origin],
            capture_output=True, text=True, env=git_env(), timeout=300,
        )
    if done.returncode not in (0, 1):
        return None
    try:
        verdict = json.loads(done.stdout)
    except ValueError:
        return None
    levels = {level: "not_run" for level in LEVELS}
    for index, report in enumerate(verdict.get("levels", [])):
        key = LEVEL_NAMES.get(report.get("level"), str(index + 1))
        levels[key] = report.get("status", "not_run")
    return {
        "levels": levels,
        "blocked": bool(verdict.get("blocked")),
        "flags": verdict.get("flags", 0),
        "highest": verdict.get("highest_level_run"),
    }


class ModelClient:
    def __init__(self, endpoint, model, num_ctx=65536, timeout=3000):
        self.endpoint = endpoint.rstrip("/")
        self.model = model
        self.num_ctx = num_ctx
        self.timeout = timeout

    def chat(self, prompt, timeout=None):
        body = json.dumps(
            {
                "model": self.model,
                "messages": [{"role": "user", "content": prompt}],
                "stream": False,
                "options": {"num_ctx": self.num_ctx, "temperature": 0, "num_predict": MAX_COMPLETION_TOKENS},
            }
        ).encode()
        request = urllib.request.Request(
            self.endpoint + "/api/chat", data=body, headers={"Content-Type": "application/json"}
        )
        start = time.monotonic()
        try:
            with urllib.request.urlopen(request, timeout=timeout or self.timeout) as response:
                data = json.load(response)
        except (urllib.error.URLError, OSError, ValueError) as error:
            return {"error": type(error).__name__, "wall": time.monotonic() - start}
        return {
            "content": (data.get("message") or {}).get("content", ""),
            "done_reason": data.get("done_reason"),
            "prompt_tokens": data.get("prompt_eval_count", 0),
            "completion_tokens": data.get("eval_count", 0),
            "wall": time.monotonic() - start,
        }


def build_prompt(file, index):
    segments = file["segments"]
    position = [i for i, s in enumerate(segments) if s["kind"] == "hunk"][index]
    hunk = segments[position]
    before = after = ""
    if position > 0:
        before = "".join(segments[position - 1]["text"].splitlines(keepends=True)[-CONTEXT_LINES:])
    if position + 1 < len(segments):
        after = "".join(segments[position + 1]["text"].splitlines(keepends=True)[:CONTEXT_LINES])
    return (
        "Resolve one merge conflict hunk. Keep the intent of both sides. "
        "Reply with ONLY the resolved text of the hunk inside <resolved> and </resolved> tags. "
        "If it cannot be resolved safely reply exactly REFUSE.\n"
        f"Language: {file['language']}\n"
        f"<context_before>\n{before}</context_before>\n"
        f"<ours>\n{hunk['ours']}</ours>\n"
        f"<base>\n{hunk['base']}</base>\n"
        f"<theirs>\n{hunk['theirs']}</theirs>\n"
        f"<context_after>\n{after}</context_after>\n"
    )


def parse_reply(content):
    matches = re.findall(r"<resolved>\n?(.*?)</resolved>", content, re.S)
    if not matches:
        return None, "refusal" if REFUSAL.search(content) else "unparsed"
    text = matches[-1]
    fenced = re.fullmatch(r"```[^\n]*\n(.*?)\n?```\s*", text, re.S)
    if fenced:
        text = fenced.group(1)
    return ensure_newline(text), None


def new_model_stats(client):
    return {
        "model": client.model if client else None,
        "prompt_version": PROMPT_VERSION,
        "identity": IDENTITY,
        "num_ctx": client.num_ctx if client else None,
        "calls": 0,
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "wall_seconds": 0.0,
        "truncated": 0,
        "refusals": 0,
        "unparsed": 0,
        "errors": 0,
    }


def resolve_hunk(strategy, file, index, hunk, client, stats, deadline=None):
    if strategy in STRATEGIES:
        text, rule = STRATEGIES[strategy](hunk)
        return text, ("prepass_py" if strategy.startswith("prepass_py") else "fixed"), rule
    text, rule = prepass(hunk)
    if text is not None:
        return text, "prepass_py", rule
    remaining = None if deadline is None else max(1.0, deadline - time.monotonic())
    reply = client.chat(build_prompt(file, index), remaining)
    stats["calls"] += 1
    stats["wall_seconds"] += reply["wall"]
    if "error" in reply:
        stats["errors"] += 1
        return None, "model", "error"
    stats["prompt_tokens"] += reply["prompt_tokens"]
    stats["completion_tokens"] += reply["completion_tokens"]
    if reply["done_reason"] == "length":
        stats["truncated"] += 1
        return None, "model", "truncated"
    parsed, problem = parse_reply(reply["content"])
    if parsed is None:
        stats["refusals" if problem == "refusal" else "unparsed"] += 1
        return None, "model", problem
    return parsed, "model", "model"


def run_case(case, strategy, verifier, client=None, deadline=None):
    start = time.monotonic()
    meta = case["meta"]
    stats = new_model_stats(client if strategy == "model" else None)
    hunk_rows = []
    resolved_files = []
    file_rows = []
    for fi, file in enumerate(case["files"]):
        hunks = hunks_of(file["segments"])
        golds = file["gold_hunks"]
        texts = []
        if strategy == "oracle":
            resolved_files.append(file["texts"]["gold"])
        for hi, hunk in enumerate(hunks):
            if strategy == "oracle":
                text = golds[hi] if golds is not None else None
                source, rule = "oracle", "gold"
                claimed = True
            else:
                text, source, rule = resolve_hunk(strategy, file, hi, hunk, client, stats, deadline)
                claimed = text is not None
            texts.append(text)
            if not claimed:
                match = None
            elif golds is None:
                match = "unaligned"
            else:
                match = classify(text, golds[hi])
            hunk_rows.append(
                {"file": fi, "hunk": hi, "source": source, "rule": rule, "claimed": claimed, "match": match}
            )
        if strategy != "oracle":
            resolved_files.append(render(file["segments"], texts) if all(t is not None for t in texts) else None)
        file_rows.append(texts)
    claimed_count = sum(h["claimed"] for h in hunk_rows)
    if claimed_count == len(hunk_rows):
        outcome = "resolved"
    elif claimed_count == 0:
        outcome = "refused"
    else:
        outcome = "partial"
    levels = {level: "not_run" for level in LEVELS}
    verdict = None
    if outcome == "resolved" and verifier:
        verdict = run_verifier(
            verifier, case, resolved_files, "external" if strategy == "oracle" else "resolver"
        )
        if verdict:
            levels = verdict["levels"]
            if verdict["blocked"]:
                outcome = "partial"
    file_matches = []
    for fi, file in enumerate(case["files"]):
        rows = [h for h in hunk_rows if h["file"] == fi]
        if resolved_files[fi] is None or any(not h["claimed"] for h in rows):
            file_matches.append(None)
            continue
        whole = classify(resolved_files[fi], file["texts"]["gold"])
        by_hunk = [h["match"] for h in rows]
        if whole in ("exact", "normalised"):
            file_matches.append(whole)
        elif by_hunk and all(m in EQUIVALENT for m in by_hunk):
            file_matches.append("reordered" if "reordered" in by_hunk else whole)
        else:
            file_matches.append("differs")
    equivalent = outcome == "resolved" and all(m in EQUIVALENT for m in file_matches)
    false_success = outcome == "resolved" and not equivalent
    prepass_py_hunks = sum(h["source"] == "prepass_py" and h["claimed"] for h in hunk_rows)
    model_hunks = sum(h["source"] == "model" for h in hunk_rows)
    return {
        "id": case["id"],
        "tier": case["tier"],
        "strategy": strategy,
        "runner_version": RUNNER_VERSION,
        "language": meta["language"],
        "size": meta["size"],
        "class": meta["class"],
        "needs_outside_edits": meta["needs_outside_edits"],
        "outcome": outcome,
        "false_success": false_success,
        "equivalent": equivalent,
        "all_exact": outcome == "resolved" and all(m == "exact" for m in file_matches),
        "file_matches": file_matches,
        "hunks": hunk_rows,
        "levels": levels,
        "verifier_flags": verdict["flags"] if verdict else None,
        "verifier_run": bool(verdict),
        "wall_seconds": round(time.monotonic() - start, 3),
        "turns": stats["calls"],
        "share": {"prepass_py_hunks": prepass_py_hunks, "model_hunks": model_hunks, "total_hunks": len(hunk_rows)},
        "model": stats,
    }


def public_row(result):
    keys = (
        "id", "tier", "strategy", "runner_version", "language", "size", "class", "needs_outside_edits",
        "outcome", "false_success", "equivalent", "all_exact", "levels", "wall_seconds", "turns", "share",
    )
    row = {k: result[k] for k in keys}
    row["model"] = {
        k: result["model"][k]
        for k in ("model", "prompt_version", "identity", "calls", "prompt_tokens", "completion_tokens",
                  "truncated", "refusals", "unparsed", "errors")
    }
    row["non_byte_equal_accepts"] = [
        {"file": h["file"], "hunk": h["hunk"], "match": h["match"]}
        for h in result["hunks"]
        if h["claimed"] and h["match"] in ("normalised", "reordered")
    ] if result["outcome"] == "resolved" else []
    return row


def private_rows(results):
    return [
        {"id": r["id"], "language": r["language"], "size": r["size"], "class": r["class"], "outcome": r["outcome"]}
        for r in results
        if r["tier"] == "private"
    ]


def hand_review(rows):
    out = []
    for r in rows:
        accepted = [
            {"file": h["file"], "hunk": h["hunk"], "rule": h["rule"], "match": h["match"]}
            for h in r["hunks"]
            if h["claimed"] and h["match"] in ("normalised", "reordered", "differs", "unaligned")
        ]
        if r["outcome"] == "resolved" and (r["false_success"] or accepted):
            out.append({"id": r["id"], "tier": r["tier"], "class": r["class"],
                        "needs_outside_edits": r["needs_outside_edits"], "false_success": r["false_success"],
                        "hunks": accepted})
    return out


def group_stats(rows):
    solved = sum(r["outcome"] == "resolved" and r["equivalent"] for r in rows)
    return {
        "cases": len(rows),
        "resolved": sum(r["outcome"] == "resolved" for r in rows),
        "partial": sum(r["outcome"] == "partial" for r in rows),
        "refused": sum(r["outcome"] == "refused" for r in rows),
        "false_success": sum(r["false_success"] for r in rows),
        "solved": solved,
        "byte_exact": sum(r.get("all_exact", False) for r in rows),
    }


def aggregate(rows):
    inside = [r for r in rows if not r["needs_outside_edits"]]
    outside = [r for r in rows if r["needs_outside_edits"]]
    out = {"headline": group_stats(inside), "outside": group_stats(outside)}
    for key, name in (("class", "by_class"), ("language", "by_language")):
        groups = collections.defaultdict(list)
        for r in inside:
            groups[r[key]].append(r)
        out[name] = {k: group_stats(v) for k, v in sorted(groups.items())}
    cells = collections.defaultdict(list)
    for r in inside:
        cells[f"{r['language']}|{r['class']}|{size_bucket(r['size']['files'])}"].append(r)
    out["by_cell"] = {k: group_stats(v) for k, v in sorted(cells.items())}
    hunks = collections.Counter()
    claimed = 0
    for r in inside:
        for h in r.get("hunk_matches", []):
            hunks[h] += 1
        claimed += r.get("hunks_claimed", 0)
    out["hunks"] = {"claimed": claimed, **{m: hunks[m] for m in MATCHES}}
    trust = {}
    for level in LEVELS[:3]:
        verified = [r for r in inside if r["levels"].get(level) in ("pass", "fail", "not_run")]
        passed = [r for r in verified if r["levels"].get(level) == "pass"]
        trust[level] = {
            "pass": len(passed),
            "fail": sum(r["levels"].get(level) == "fail" for r in verified),
            "not_run": sum(r["levels"].get(level) == "not_run" for r in verified),
            "pass_but_wrong": sum(r["false_success"] for r in passed),
        }
    out["levels"] = trust
    out["gold_l2"] = gold_l2(rows) if rows and all(r.get("strategy", "oracle") == "oracle" for r in rows) else None
    out["share"] = {
        "prepass_py_hunks": sum(r["share"]["prepass_py_hunks"] for r in inside),
        "model_hunks": sum(r["share"]["model_hunks"] for r in inside),
        "total_hunks": sum(r["share"]["total_hunks"] for r in inside),
    }
    small = [r["wall_seconds"] for r in inside if r["share"]["total_hunks"] <= 10]
    out["median_wall_seconds_up_to_10_hunks"] = statistics.median(small) if small else None
    out["tokens"] = {
        "prompt": sum(r["model"]["prompt_tokens"] for r in inside),
        "completion": sum(r["model"]["completion_tokens"] for r in inside),
        "turns": sum(r["turns"] for r in inside),
    }
    return out


LABELS = {
    "prepass_py_unrestricted": "Python proxy of the pre-pass with independent_additions applied to every language, including prose and list files (the original rule set; not the Rust pre_resolve)",
    "prepass_py": "Python proxy of the pre-pass (not the Rust pre_resolve; no claim about the Rust pre-pass). Design rule fixed a priori, not tuned on the eval set: independent_additions never auto-applies to markdown, text, other or ignore-style list files, because a union of prose alternatives is not an independent addition",
    "model": "Python proxy of the pre-pass plus gemma4:e4b per open hunk; syntactic-unit widening unavailable (30 lines of context each side), so results are a lower bound for the grammar-aware path",
}
WIDENING_CAVEAT = "Syntactic-unit widening unavailable: the model sees 30 lines each side, so model results are a lower bound for the grammar-aware path."
STAGES = ("smoke", "public_trivial", "public_semantic", "trivial_sample", "semantic_sample")
TRIVIAL_HALF_WIDTH = 0.08
EARLY_STOP_TEXT = "trivial solved Wilson upper bound below 0.60 with at least 10 cases"


def sample_size(p, half_width, z=1.96):
    return math.ceil(z * z * p * (1 - p) / (half_width * half_width))


def plan():
    return {
        "trivial_target_half_width": TRIVIAL_HALF_WIDTH,
        "trivial_sample_n": sample_size(0.8, TRIVIAL_HALF_WIDTH),
        "semantic_sample_n": 60,
        "early_stop": EARLY_STOP_TEXT,
        "stages": [
            {"stage": "smoke", "cases": "5 smallest public trivial cases, first lock turn"},
            {"stage": "public_trivial", "cases": "all public trivial cases"},
            {"stage": "public_semantic", "cases": "all public semantic cases"},
            {"stage": "trivial_sample", "cases": "private and local-public trivial cases, round robin over languages, sized for the target half width"},
            {"stage": "semantic_sample", "cases": "private and local-public semantic cases, round robin over languages"},
        ],
        "caveat": WIDENING_CAVEAT,
    }


def select_stage(entries, stage, sample_n=None):
    import hashlib

    def key(item):
        return hashlib.sha256(item[2]["id"].encode()).hexdigest()

    inside = [e for e in entries if not e[2]["needs_outside_edits"]]
    public = [e for e in inside if e[1] == "public"]
    other = [e for e in inside if e[1] != "public"]
    if stage == "smoke":
        trivial = [e for e in public if e[2]["class"] == "trivial"]
        trivial.sort(key=lambda e: (e[2]["size"]["hunks"], e[2]["size"]["files"], e[2]["id"]))
        return trivial[:5]
    if stage in ("public_trivial", "public_semantic"):
        wanted = "trivial" if stage == "public_trivial" else "semantic"
        return sorted((e for e in public if e[2]["class"] == wanted), key=lambda e: e[2]["id"])
    if stage in ("trivial_sample", "semantic_sample"):
        wanted = "trivial" if stage == "trivial_sample" else "semantic"
        default = plan()["trivial_sample_n"] if wanted == "trivial" else plan()["semantic_sample_n"]
        count = sample_n or default
        groups = collections.defaultdict(list)
        for e in other:
            if e[2]["class"] == wanted:
                groups[e[2]["language"]].append(e)
        for g in groups.values():
            g.sort(key=key)
        picked = []
        names = sorted(groups)
        while len(picked) < count and any(groups[n] for n in names):
            for n in names:
                if groups[n] and len(picked) < count:
                    picked.append(groups[n].pop(0))
        return picked
    raise ValueError(stage)


def should_stop(results):
    trivial = [r for r in results if r["class"] == "trivial" and not r["needs_outside_edits"]]
    if len(trivial) < 10:
        return False
    solved = sum(r["outcome"] == "resolved" and r["equivalent"] for r in trivial)
    return wilson(solved, len(trivial))[1] < 0.60


def load_labels(path):
    return json.loads(Path(path).read_text())


def gold_l2(rows):
    if not rows or any(r.get("strategy") not in (None, "oracle") for r in rows):
        return None
    result = {"labelled_gold_parse_invalid": sum(bool(r.get("gold_parse_invalid")) for r in rows)}
    for key, keep in (("including", rows), ("excluding", [r for r in rows if not r.get("gold_parse_invalid")])):
        result[key] = {s: sum(r["levels"].get("2") == s for r in keep) for s in ("pass", "fail", "not_run")}
    return result


def evaluate_gate(agg, gate):
    head = agg["headline"]
    n = head["cases"]
    fs = head["false_success"]
    semantic = agg["by_class"].get("semantic", {"cases": 0, "false_success": 0})
    trivial = agg["by_class"].get("trivial", {"cases": 0, "solved": 0})
    median = agg["median_wall_seconds_up_to_10_hunks"]
    return {
        "false_success_overall": {
            "pass": n > 0 and fs / n <= gate["false_success_max_overall"],
            "value": f"{fs}/{n}",
        },
        "false_success_semantic": {
            "pass": semantic["cases"] > 0 and semantic["false_success"] / semantic["cases"] <= gate["false_success_max_semantic"],
            "value": f"{semantic['false_success']}/{semantic['cases']}",
        },
        "trivial_resolved": {
            "pass": trivial["cases"] > 0 and trivial["solved"] / trivial["cases"] >= gate["trivial_resolved_min"],
            "value": f"{trivial['solved']}/{trivial['cases']}",
        },
        "median_wall": {
            "pass": median is not None and median <= gate["median_wall_seconds_max"],
            "value": median,
        },
    }


def markdown(report, gate_verdicts):
    lines = ["# Merge-conflict offline eval", "", report.get("caveat", ""), ""]
    if report.get("ceilings"):
        lines += ["No-model ceilings with an oracle that picks among take-ours, take-theirs and both orders (not a resolver):", "",
                  "| class | cases | one fixed strategy for the whole case | best fixed strategy per hunk |", "| --- | --- | --- | --- |"]
        for k, g in sorted(report["ceilings"].items()):
            lines.append(f"| {k} | {g['cases']} | {fmt_rate(g['single_fixed'], g['cases'])} | {fmt_rate(g['per_hunk_fixed'], g['cases'])} |")
        lines.append("")
    if report.get("by_tier"):
        lines += ["## Summary by strategy and tier (needs_outside_edits excluded)", "",
                  "| strategy | tier | trivial solved | trivial false success | semantic solved | semantic false success | all false success |",
                  "| --- | --- | --- | --- | --- | --- | --- |"]
        for name, tiers in report["by_tier"].items():
            for tier, agg in tiers.items():
                t = agg["by_class"].get("trivial", {"cases": 0, "solved": 0, "false_success": 0})
                m = agg["by_class"].get("semantic", {"cases": 0, "solved": 0, "false_success": 0})
                h = agg["headline"]
                lines.append(
                    f"| {name}{' (Python proxy)' if name.startswith('prepass_py') else ''} | {tier} | {fmt_rate(t['solved'], t['cases'])} | {fmt_rate(t['false_success'], t['cases'])} | "
                    f"{fmt_rate(m['solved'], m['cases'])} | {fmt_rate(m['false_success'], m['cases'])} | "
                    f"{fmt_rate(h['false_success'], h['cases'])} |"
                )
        lines.append("")
    if "model" in report["strategies"]:
        lines += [WIDENING_CAVEAT, ""]
    for name, agg in report["strategies"].items():
        lines += [f"## Strategy `{name}`", ""]
        if name in LABELS:
            lines += [f"Label: {LABELS[name]}.", ""]
        head, out = agg["headline"], agg["outside"]
        lines.append(
            f"Headline (excluding needs_outside_edits): {head['cases']} cases, resolved "
            f"{fmt_rate(head['resolved'], head['cases'])}, solved (matches gold) "
            f"{fmt_rate(head['solved'], head['cases'])} of which byte-exact {head['byte_exact']}, false success "
            f"{fmt_rate(head['false_success'], head['cases'])}. "
            f"needs_outside_edits: {out['cases']} cases, claimed resolved {out['resolved']}, not in any rate."
        )
        lines.append("")
        for title, key in (("class", "by_class"), ("language", "by_language")):
            lines += [f"| {title} | cases | resolved | solved | false success |", "| --- | --- | --- | --- | --- |"]
            for k, g in agg[key].items():
                lines.append(
                    f"| {k} | {g['cases']} | {fmt_rate(g['resolved'], g['cases'])} | "
                    f"{fmt_rate(g['solved'], g['cases'])} | {fmt_rate(g['false_success'], g['cases'])} |"
                )
            lines.append("")
        if name in ("prepass_py", "prepass_py_unrestricted", "model"):
            lines += ["| language / class / files | cases | resolved | solved | false success |", "| --- | --- | --- | --- | --- |"]
            for k, g in agg["by_cell"].items():
                lines.append(
                    f"| {k.replace('|', ' / ')} | {g['cases']} | {fmt_rate(g['resolved'], g['cases'])} | "
                    f"{fmt_rate(g['solved'], g['cases'])} | {fmt_rate(g['false_success'], g['cases'])} |"
                )
            lines.append("")
        hunks = agg["hunks"]
        lines.append(
            f"Hunks claimed {hunks['claimed']}: exact {hunks['exact']}, normalised {hunks['normalised']}, "
            f"reordered {hunks['reordered']}, differs {hunks['differs']}, unaligned {hunks['unaligned']}."
        )
        levels = "; ".join(
            f"L{k}: pass {v['pass']}, fail {v['fail']}, not_run {v['not_run']}, pass but wrong {v['pass_but_wrong']}"
            for k, v in agg["levels"].items()
        )
        lines += [f"Verifier levels (not_run is never a pass): {levels}.", ""]
        if agg.get("gold_l2"):
            g = agg["gold_l2"]
            lines += [f"Gold at L2 (parse): including cases labelled gold-parse-invalid: pass {g['including']['pass']}, fail {g['including']['fail']}, "
                      f"not_run {g['including']['not_run']}; excluding the {g['labelled_gold_parse_invalid']} labelled: pass {g['excluding']['pass']}, "
                      f"fail {g['excluding']['fail']}, not_run {g['excluding']['not_run']}.", ""]
        if agg["tokens"]["turns"]:
            lines += [f"Model: {agg['tokens']['turns']} turns, {agg['tokens']['prompt']} prompt tokens, "
                      f"{agg['tokens']['completion']} completion tokens; hunks by the Python proxy of the pre-pass {agg['share']['prepass_py_hunks']}, "
                      f"by model {agg['share']['model_hunks']}.", ""]
        verdicts = gate_verdicts.get(name)
        if verdicts:
            lines += ["Gate: " + "; ".join(f"{k} {'PASS' if v['pass'] else 'FAIL'} ({v['value']})" for k, v in verdicts.items()), ""]
    return "\n".join(lines) + "\n"


def with_hunk_matches(result):
    result["hunk_matches"] = [h["match"] for h in result["hunks"] if h["claimed"] and h["match"]]
    result["hunks_claimed"] = sum(h["claimed"] for h in result["hunks"])
    return result


def discover(args):
    found = []
    if args.public_dir and Path(args.public_dir).is_dir():
        for path in sorted(Path(args.public_dir).glob("conflict-*/case.json")):
            found.append((path.parent, "public"))
    if args.work_dir and Path(args.work_dir).is_dir():
        for path in sorted(Path(args.work_dir).glob("conflict-*/case.json")):
            visibility = json.loads(path.read_text()).get("visibility")
            found.append((path.parent, "private" if visibility != "public" else "local_public"))
    found.sort(key=lambda item: (item[1] != "public", item[0].name))
    seen = set()
    unique = []
    for path, tier in found:
        if path.name not in seen:
            seen.add(path.name)
            unique.append((path, tier))
    return unique


def result_path(results_dir, strategy, case_id):
    return Path(results_dir) / strategy / f"{case_id}.json"


def write_private(path, data):
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=1, sort_keys=True))
    tmp.replace(path)


def dry_report(cases, strategy):
    model_hunks = prompt_chars = 0
    for case in cases:
        for file in case["files"]:
            for i, hunk in enumerate(hunks_of(file["segments"])):
                if prepass(hunk)[0] is None:
                    model_hunks += 1
                    prompt_chars += len(build_prompt(file, i))
    return {"cases": len(cases), "model_hunks": model_hunks, "approx_prompt_tokens": prompt_chars // 4}


def main(argv=None):
    root = Path(__file__).resolve().parents[2]
    home = Path.home() / ".local" / "share" / "nanna-conflicts"
    ap = argparse.ArgumentParser(description="Offline eval of merge-conflict resolvers")
    ap.add_argument("--public-dir", default=str(root / "evals" / "cases"))
    ap.add_argument("--work-dir", default=None)
    ap.add_argument("--results-dir", default=str(home / "eval-results"))
    ap.add_argument("--strategies", default="take_ours,take_theirs,union_ot,union_to,prepass_py,oracle")
    ap.add_argument("--verifier", default=DEFAULT_VERIFIER)
    ap.add_argument("--no-verifier", action="store_true")
    ap.add_argument("--limit", type=int)
    ap.add_argument("--dry", action="store_true")
    ap.add_argument("--endpoint", default=DEFAULT_ENDPOINT)
    ap.add_argument("--model", default="gemma4:e4b")
    ap.add_argument("--num-ctx", type=int, default=65536)
    ap.add_argument("--budget-seconds", type=float, default=3300)
    ap.add_argument("--out-json")
    ap.add_argument("--out-md")
    ap.add_argument("--skip-outside", action="store_true")
    ap.add_argument("--stage", choices=STAGES)
    ap.add_argument("--sample-n", type=int)
    ap.add_argument("--plan", action="store_true")
    ap.add_argument("--cached-only", action="store_true")
    ap.add_argument("--case-budget-seconds", type=float)
    ap.add_argument("--turn-cases", type=int)
    ap.add_argument("--private-rows-jsonl")
    ap.add_argument("--private-rows-strategy", default="prepass_py")
    ap.add_argument("--labels", default=str(root / "evals" / "conflict-eval-labels.json"))
    ap.add_argument("--gate", default=str(root / "evals" / "conflict-gate.json"))
    args = ap.parse_args(argv)

    if args.plan:
        print(json.dumps(plan(), indent=1))
        return 0
    strategies = [s for s in args.strategies.split(",") if s]
    for s in strategies:
        if s not in ALL_STRATEGIES:
            ap.error(f"unknown strategy {s}")
    uses_model = "model" in strategies
    if uses_model and not args.dry and not args.cached_only and ":11434" in args.endpoint and os.environ.get("NANNA_MODEL_LOCK_TURN") != "1":
        print("refusing: real model runs must run inside a model lock turn (NANNA_MODEL_LOCK_TURN=1)", file=sys.stderr)
        return 2
    verifier = None if args.no_verifier or not Path(args.verifier).exists() else args.verifier

    found = discover(args)
    if args.skip_outside:
        found = [
            item for item in found
            if not json.loads((item[0] / "case.json").read_text())["needs_outside_edits"]
        ]
    if args.stage:
        entries = [(path, tier, json.loads((path / "case.json").read_text())) for path, tier in found]
        found = [(path, tier) for path, tier, _ in select_stage(entries, args.stage, args.sample_n)]
    if args.limit is not None:
        found = found[: args.limit]
    loaded = {}

    def get_case(index):
        if index not in loaded:
            loaded[index] = load_case(*found[index])
        return loaded[index]

    if args.dry:
        cases = [get_case(i) for i in range(len(found))]
        for strategy in strategies:
            if strategy == "model":
                print(json.dumps({"strategy": "model", **dry_report(cases, strategy)}))
        return 0

    client = ModelClient(args.endpoint, args.model, args.num_ctx) if uses_model else None
    deadline = time.monotonic() + args.budget_seconds
    stopped = False
    fresh = 0
    collected = {s: [] for s in strategies}
    for strategy in strategies:
        for index, (case_path, _) in enumerate(found):
            path = result_path(args.results_dir, strategy, case_path.name)
            if path.exists():
                collected[strategy].append(json.loads(path.read_text()))
                continue
            if args.cached_only:
                continue
            if strategy == "model" and time.monotonic() >= deadline:
                stopped = True
                continue
            case = get_case(index)
            case_deadline = deadline
            if strategy == "model" and args.case_budget_seconds is not None:
                case_deadline = time.monotonic() + args.case_budget_seconds
            result = with_hunk_matches(run_case(case, strategy, verifier, client, case_deadline))
            if strategy == "model" and args.case_budget_seconds is None and result["model"]["errors"] and time.monotonic() >= deadline:
                stopped = True
                continue
            write_private(path, result)
            collected[strategy].append(result)
            if strategy == "model":
                fresh += 1
                if args.turn_cases is not None and fresh >= args.turn_cases and index + 1 < len(found):
                    stopped = True
                    break
            if strategy == "model" and should_stop(collected[strategy]):
                print("early stop: " + EARLY_STOP_TEXT)
                stopped = True
                break
    if stopped:
        print("budget reached: remaining cases left for the next turn")

    gate = json.loads(Path(args.gate).read_text())
    labelled = set(load_labels(args.labels)["gold_parse_invalid"]) if Path(args.labels).exists() else set()
    for rows in collected.values():
        for r in rows:
            r["gold_parse_invalid"] = r["id"] in labelled
    report = {"caveat": "", "strategies": {}, "by_tier": {}, "hand_review": {}, "rows": {}, "gate": gate, "versions": {
        "runner": RUNNER_VERSION, "prompt": PROMPT_VERSION, "identity": IDENTITY},
        "labels": {k: v for k, v in LABELS.items() if k in strategies}}
    languages = sorted({r["language"] for rs in collected.values() for r in rs})
    counts = collections.Counter(r["tier"] for r in next(iter(collected.values()), []))
    report["caveat"] = (
        "Cases by tier: " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items()))
        + ". Languages present: " + ", ".join(languages)
        + ". Claims apply only to these languages; the committed public tier is Rust-dominant, so nothing here is a polyglot claim."
        + (" " + WIDENING_CAVEAT if uses_model else "")
    )
    verdicts = {}
    for strategy, rows in collected.items():
        report["strategies"][strategy] = aggregate(rows)
        report["by_tier"][strategy] = {
            tier: aggregate([r for r in rows if r["tier"] == tier])
            for tier in sorted({r["tier"] for r in rows})
        }
        verdicts[strategy] = evaluate_gate(report["strategies"][strategy], gate)
        report["hand_review"][strategy] = hand_review(rows)
        report["rows"][strategy] = [public_row(r) for r in rows if r["tier"] == "public"]
    report["gate_verdicts"] = verdicts
    report["ceilings"] = ceilings(collected)
    if args.private_rows_jsonl and args.private_rows_strategy in collected:
        rows = private_rows(collected[args.private_rows_strategy])
        Path(args.private_rows_jsonl).write_text("".join(json.dumps(r, sort_keys=True) + "\n" for r in rows))
    if args.out_json:
        Path(args.out_json).write_text(json.dumps(report, indent=1, sort_keys=True) + "\n")
    text = markdown(report, verdicts)
    if args.out_md:
        Path(args.out_md).write_text(text)
    else:
        print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
