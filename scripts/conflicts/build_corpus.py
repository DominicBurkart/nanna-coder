import argparse
import collections
import contextlib
import hashlib
import hmac
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

SCHEMA = 1
VERSIONS = ("base", "ours", "theirs", "conflicted", "gold")
CLASSES = ("trivial", "semantic")
OUTCOMES = (None, "resolved", "partial", "refused")
LICENSES = (
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "CC0-1.0",
    "ISC",
    "MIT",
    "Unlicense",
)
EXTENSIONS = {
    ".c": "c",
    ".h": "c",
    ".cc": "cpp",
    ".cpp": "cpp",
    ".hpp": "cpp",
    ".css": "css",
    ".go": "go",
    ".html": "html",
    ".java": "java",
    ".js": "javascript",
    ".cjs": "javascript",
    ".mjs": "javascript",
    ".jsx": "javascript",
    ".json": "json",
    ".md": "markdown",
    ".nix": "nix",
    ".py": "python",
    ".rs": "rust",
    ".sh": "shell",
    ".toml": "toml",
    ".ts": "typescript",
    ".tsx": "typescript",
    ".yaml": "yaml",
    ".yml": "yaml",
}
LANGUAGES = tuple(sorted(set(EXTENSIONS.values()) | {"dockerfile", "other"}))
GENERATED = (
    "Cargo.lock",
    "Gemfile.lock",
    "composer.lock",
    "flake.lock",
    "go.sum",
    "package-lock.json",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "yarn.lock",
)
GENERATED_SUFFIXES = (".min.css", ".min.js", ".snap", ".svg")
REGULAR = ("100644", "100755")
MARKER = re.compile(r"^(<{7}|\|{7}|={7}|>{7})(\s|$)", re.MULTILINE)
GOLD_MARKER = re.compile(r"^(<{7}|\|{7}|>{7})(\s|$)", re.MULTILINE)
GITHUB = re.compile(
    r"^(?:https://github\.com/|ssh://git@github\.com/|git@github\.com:)"
    r"([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?/?$"
)
PRIVATE_ID = re.compile(r"^conflict-p-[0-9a-f]{24}$")
PUBLIC_ID = re.compile(r"^conflict-(?!p-[0-9a-f]{24}$)[a-z0-9_.-]+-[0-9a-f]{12}$")
SHA = re.compile(r"^[0-9a-f]{40}$")
HEX_RUN = re.compile(r"[0-9a-f]{8,}")
LICENSE_FILE = re.compile(r"^(licen[sc]e|copying|notice)([-._].*)?$", re.IGNORECASE)
SECRETS = (
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"\bgh[oprsu]_[A-Za-z0-9]{36}"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{50,}"),
    re.compile(r"\bsk-ant-[A-Za-z0-9_-]{24,}"),
    re.compile(r"\bsk-[A-Za-z0-9]{40,}"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bxox[abp]-[0-9A-Za-z-]{20,}"),
    re.compile(
        r"/(?:home|Users)/"
        r"(?!(?:alice|bob|dev|me|nanna|runner|user|username|work|you)/)"
        r"[A-Za-z0-9._-]+/"
    ),
)
CASE_KEYS = {
    "schema",
    "id",
    "visibility",
    "language",
    "languages",
    "size",
    "class",
    "edits_outside_conflicts",
    "source",
    "files",
}
SOURCE_KEYS = {"repo", "merge", "parents", "license"}
FILE_KEYS = {"path", "dir", "language", "hunks", "add_add"}
ROW_KEYS = {"id", "language", "size", "class", "outcome"}
MIN_SHA = 8
MIN_LINE = 40
MIN_LETTERS = 12
MIN_PATH = 16
MAX_LINES_PER_CASE = 200
DEFAULT_LIMITS = {"files": 10, "hunks": 40, "bytes": 200_000}


class Skip(Exception):
    pass


class Refused(Exception):
    pass


def run_gh(args):
    try:
        done = subprocess.run(
            ["gh", *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60
        )
    except (OSError, subprocess.TimeoutExpired):
        return False, ""
    return done.returncode == 0, done.stdout.decode(errors="replace").strip()


def git_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        GIT_ATTR_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM="1",
        GIT_NO_LAZY_FETCH="1",
        GIT_NO_REPLACE_OBJECTS="1",
        GIT_OPTIONAL_LOCKS="0",
        GIT_TERMINAL_PROMPT="0",
        LC_ALL="C",
    )
    return env


def git(location, *args, stdin=None, allowed=(0,)):
    command = [
        "git",
        "-c",
        "core.hooksPath=" + os.devnull,
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.attributesFile=" + os.devnull,
        "-c",
        "merge.conflictStyle=diff3",
        *location,
        *args,
    ]
    done = subprocess.run(
        command,
        env=git_env(),
        input=stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if done.returncode not in allowed:
        raise Skip("git-failed")
    return done.returncode, done.stdout


def private_dir(path):
    missing = []
    current = path
    while not current.exists():
        missing.append(current)
        current = current.parent
    for directory in reversed(missing):
        directory.mkdir(mode=0o700, exist_ok=True)
    os.chmod(path, 0o700)
    return path


def private_write(path, data):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "wb") as handle:
        os.fchmod(handle.fileno(), 0o600)
        handle.write(data)


def dump(value):
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def ensure_local(local_dir):
    local_dir = Path(local_dir).absolute()
    if local_dir.is_symlink():
        raise Refused("the local directory must not be a symlink")
    resolved = local_dir.resolve()
    if any((parent / ".git").exists() for parent in [resolved, *resolved.parents]):
        raise Refused("the local directory must not be inside a git work tree")
    private_dir(resolved)
    return resolved


def load_key(local_dir):
    path = local_dir / "hmac.key"
    if not path.exists():
        private_write(path, secrets.token_bytes(32))
    os.chmod(path, 0o600)
    key = path.read_bytes()
    if len(key) < 32:
        raise Refused("the local key is too short")
    return key


@contextlib.contextmanager
def throwaway(local_dir, common):
    scratch = private_dir(local_dir / "tmp")
    previous = os.umask(0o077)
    try:
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            repo = Path(directory) / "replay.git"
            git([], "init", "-q", "--bare", "--template=", str(repo))
            info = repo / "objects" / "info"
            info.mkdir(parents=True, exist_ok=True)
            (info / "alternates").write_text(str(common / "objects") + "\n")
            yield ["--git-dir", str(repo)]
    finally:
        os.umask(previous)


def language_of(path):
    name = path.rsplit("/", 1)[-1]
    if name == "Dockerfile" or name.endswith(".dockerfile"):
        return "dockerfile"
    return EXTENSIONS.get(os.path.splitext(name)[1].lower(), "other")


def github_slug(url):
    match = GITHUB.match(url)
    return "%s/%s" % match.groups() if match else None


def source_info(path, gh):
    path = Path(path).resolve()
    _, out = git(["-C", str(path)], "rev-parse", "--git-common-dir")
    common = Path(out.decode().strip())
    if not common.is_absolute():
        common = path / common
    common = common.resolve()
    _, out = git(
        ["--git-dir", str(common)],
        "config",
        "--local",
        "--includes",
        "--get-regexp",
        r"^remote\..*\.(url|pushurl)$",
        allowed=(0, 1),
    )
    remotes = {}
    verdicts = []
    for line in out.decode(errors="replace").splitlines():
        key, _, url = line.partition(" ")
        slug = github_slug(url)
        if slug is None:
            verdicts.append(False)
            continue
        remotes[key] = slug
        verdicts.append(gh(["api", "repos/" + slug, "--jq", ".private"]) == (True, "false"))
    slugs = sorted(set(remotes.values()))
    primary = remotes.get("remote.origin.url") or (slugs[0] if slugs else None)
    return {
        "path": path,
        "common": common,
        "public": bool(verdicts) and all(verdicts),
        "slugs": slugs,
        "slug": primary,
    }


def parse_conflicted(text, ours_label, theirs_label):
    segments = []
    context = []
    hunk = None
    side = None
    for line in text.split("\n"):
        bare = line.rstrip("\r")
        if hunk is None:
            if bare.startswith("<<<<<<< " + ours_label):
                segments.append(("context", context))
                context = []
                hunk = {"ours": [], "base": [], "theirs": []}
                side = "ours"
            else:
                context.append(line)
        elif side == "ours" and (bare == "|||||||" or bare.startswith("||||||| ")):
            side = "base"
        elif side == "base" and bare == "=======":
            side = "theirs"
        elif side == "theirs" and bare.startswith(">>>>>>> " + theirs_label):
            segments.append(("hunk", hunk))
            hunk = None
        else:
            hunk[side].append(line)
    if hunk is not None:
        raise Skip("bad-markers")
    segments.append(("context", context))
    return segments


def render_conflicted(segments, text):
    ending = "\r" if "<<<<<<<" in text and "\r\n=======\r\n" in text else ""
    lines = []
    for kind, body in segments:
        if kind == "context":
            lines.extend(body)
            continue
        lines.append("<<<<<<< ours" + ending)
        lines.extend(body["ours"])
        lines.append("||||||| base" + ending)
        lines.extend(body["base"])
        lines.append("=======" + ending)
        lines.extend(body["theirs"])
        lines.append(">>>>>>> theirs" + ending)
    if segments[-1] == ("context", []):
        lines.append("")
    return "\n".join(lines)


def normalise(lines):
    return [line.rstrip() for line in lines if line.strip()]


def classify(segments, gold):
    target = normalise(gold.split("\n"))
    positions = {0}
    for kind, body in segments:
        if kind == "context":
            options = [normalise(body)]
        else:
            ours = normalise(body["ours"])
            theirs = normalise(body["theirs"])
            options = [ours, theirs, ours + theirs, theirs + ours]
        positions = {
            start + len(option)
            for start in positions
            for option in options
            if target[start : start + len(option)] == option
        }
        if not positions:
            return "semantic"
    return "trivial" if len(target) in positions else "semantic"


def read_blob(repo, spec, limit):
    _, size = git(repo, "cat-file", "-s", spec)
    if int(size) > limit:
        raise Skip("too-large")
    _, data = git(repo, "cat-file", "blob", spec)
    if b"\0" in data:
        raise Skip("binary")
    try:
        data.decode()
    except UnicodeDecodeError:
        raise Skip("binary") from None
    return data


def tree_entry(repo, commit, path):
    _, out = git(repo, "--literal-pathspecs", "ls-tree", "-z", commit, "--", path)
    for record in out.split(b"\0"):
        meta, _, name = record.partition(b"\t")
        if name == path.encode():
            mode, kind, oid = meta.decode().split()
            return mode, oid
    return None


def replay(repo, merge, parents, limits=DEFAULT_LIMITS):
    code, out = git(
        repo,
        "merge-tree",
        "--write-tree",
        "-z",
        "--no-messages",
        *parents,
        allowed=(0, 1),
    )
    if code == 0:
        return None
    records = out.split(b"\0")
    tree = records[0].decode()
    stages = collections.OrderedDict()
    for record in records[1:]:
        if not record:
            break
        meta, _, raw = record.partition(b"\t")
        mode, oid, stage = meta.decode().split()
        try:
            path = raw.decode()
        except UnicodeDecodeError:
            raise Skip("binary") from None
        stages.setdefault(path, {})[int(stage)] = (mode, oid)
    if not stages:
        raise Skip("not-content-conflict")
    for path, entry in stages.items():
        if 2 not in entry or 3 not in entry:
            raise Skip("not-content-conflict")
        if any(mode not in REGULAR for mode, _ in entry.values()):
            raise Skip("not-content-conflict")
        name = path.rsplit("/", 1)[-1]
        if name in GENERATED or name.endswith(GENERATED_SUFFIXES):
            raise Skip("generated")
    if len(stages) > limits["files"]:
        raise Skip("too-large")
    files = []
    labels = []
    total = 0
    for index, (path, entry) in enumerate(stages.items()):
        resolved = tree_entry(repo, merge, path)
        if resolved is None or resolved[0] not in REGULAR:
            raise Skip("resolution-missing")
        blobs = {
            "base": read_blob(repo, entry[1][1], limits["bytes"]) if 1 in entry else b"",
            "ours": read_blob(repo, entry[2][1], limits["bytes"]),
            "theirs": read_blob(repo, entry[3][1], limits["bytes"]),
            "gold": read_blob(repo, resolved[1], limits["bytes"]),
        }
        if any(MARKER.search(blobs[v].decode()) for v in ("base", "ours", "theirs")):
            raise Skip("markers-in-source")
        if GOLD_MARKER.search(blobs["gold"].decode()):
            raise Skip("gold-has-markers")
        text = read_blob(repo, tree + ":" + path, 3 * limits["bytes"]).decode()
        segments = parse_conflicted(text, parents[0], parents[1])
        hunks = [body for kind, body in segments if kind == "hunk"]
        if not hunks:
            raise Skip("no-markers")
        blobs["conflicted"] = render_conflicted(segments, text).encode()
        total += len(hunks)
        labels.append(classify(segments, blobs["gold"].decode()))
        files.append(
            {
                "path": path,
                "dir": "files/%d" % index,
                "language": language_of(path),
                "hunks": len(hunks),
                "add_add": 1 not in entry,
                "blobs": blobs,
                "hunk_lines": [
                    line for body in hunks for side in body.values() for line in side
                ],
            }
        )
    if total > limits["hunks"]:
        raise Skip("too-large")
    _, out = git(
        repo,
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        tree,
        merge + "^{tree}",
    )
    outside = any(
        name and name.decode(errors="replace") not in stages for name in out.split(b"\0")
    )
    weights = collections.Counter()
    for item in files:
        weights[item["language"]] += item["hunks"]
    dominant = min(weights, key=lambda name: (name == "other", -weights[name], name))
    return {
        "language": dominant,
        "languages": sorted(weights),
        "size": {"files": len(files), "hunks": total},
        "class": "semantic" if outside or "semantic" in labels else "trivial",
        "edits_outside_conflicts": outside,
        "files": files,
    }


def manifest_of(result):
    manifest = {k: v for k, v in result.items() if k != "files"}
    manifest["schema"] = SCHEMA
    manifest["files"] = [{k: item[k] for k in sorted(FILE_KEYS)} for item in result["files"]]
    return manifest


def fingerprint(result):
    digests = sorted(
        hashlib.sha256(item["blobs"]["conflicted"]).hexdigest()
        + hashlib.sha256(item["blobs"]["gold"]).hexdigest()
        for item in result["files"]
    )
    return tuple(digests)


def ref_tips(source):
    _, out = git(
        ["--git-dir", str(source["common"])],
        "for-each-ref",
        "--format=%(objecttype) %(objectname) %(*objecttype) %(*objectname) %(refname)",
    )
    every, remote, mainline = [], [], []
    for line in out.decode(errors="replace").splitlines():
        kind, oid, peeled_kind, peeled, name = line.split(" ", 4)
        if name == "refs/stash" or name.startswith("refs/notes/"):
            continue
        if kind == "tag" and peeled_kind == "commit":
            oid = peeled
        elif kind != "commit":
            continue
        every.append(oid)
        if name.startswith("refs/remotes/"):
            remote.append(oid)
            if name.rsplit("/", 1)[-1] in ("HEAD", "main", "master"):
                mainline.append(oid)
    return every, remote, mainline


def list_merges(repo, tips):
    if not tips:
        return []
    _, out = git(
        repo,
        "rev-list",
        "--date-order",
        "--merges",
        "--parents",
        "--stdin",
        stdin="".join(tip + "\n" for tip in tips).encode(),
    )
    return [line.split() for line in out.decode().splitlines()]


def significant(lines):
    return {
        line.strip()
        for line in lines
        if len(line.strip()) >= MIN_LINE
        and sum(c.isalpha() for c in line) >= MIN_LETTERS
    }


def public_id(slug, merge):
    return "conflict-%s-%s" % (slug.replace("/", "-").lower(), merge[:12])


def private_id(key, identity, merge):
    message = (identity + "\0" + merge).encode()
    return "conflict-p-" + hmac.new(key, message, hashlib.sha256).hexdigest()[:24]


def stored_cases(local_dir, tier=None):
    for name in [tier] if tier else ["public", "private"]:
        for path in sorted((local_dir / name).glob("*/case.json")):
            yield path, json.loads(path.read_bytes())


def private_names(sources):
    public = [s for s in sources if s["public"]]
    shared = {s["path"].name.lower() for s in public}
    for source in public:
        for slug in source["slugs"]:
            shared.update([slug.lower(), *slug.lower().split("/")])
    entries = []
    for source in sources:
        if source["public"]:
            continue
        names = {source["path"].name}
        for slug in source["slugs"]:
            names.update([slug, *slug.split("/")])
        entries.append(
            {
                "path": str(source["path"]),
                "slugs": source["slugs"],
                "names": sorted(n for n in names if n.lower() not in shared),
            }
        )
    return entries, shared


def save_private_sources(local_dir, sources):
    entries, shared = private_names(sources)
    path = local_dir / "private_sources.json"
    merged = {}
    if path.exists():
        for entry in json.loads(path.read_bytes())["sources"]:
            merged[entry["path"]] = entry
    for entry in entries:
        old = merged.get(entry["path"], {"names": [], "slugs": []})
        entry["names"] = sorted(set(entry["names"]) | set(old["names"]))
        entry["slugs"] = sorted(set(entry["slugs"]) | set(old["slugs"]))
        merged[entry["path"]] = entry
    for entry in merged.values():
        entry["names"] = [n for n in entry["names"] if n.lower() not in shared]
    private_write(path, dump({"sources": [merged[k] for k in sorted(merged)]}))


def build(paths, local_dir, gh=run_gh, max_merges=None, progress=None):
    local_dir = ensure_local(local_dir)
    key = load_key(local_dir)
    sources = {}
    for path in paths:
        source = source_info(path, gh)
        sources.setdefault(source["common"], source)
    sources = sorted(sources.values(), key=lambda s: (not s["public"], str(s["path"])))
    save_private_sources(local_dir, sources)
    current = {str(s["path"]) for s in sources}
    for path, case in list(stored_cases(local_dir)):
        if case["source"]["path"] in current:
            shutil.rmtree(path.parent)
    public_lines, public_paths, pending, seen = set(), set(), [], set()
    contents = set()
    skipped = collections.Counter()
    totals = collections.Counter()
    for number, source in enumerate(sources, 1):
        if (source["common"] / "shallow").exists():
            skipped["shallow-source"] += 1
            continue
        every, remote, mainline = ref_tips(source)
        with throwaway(local_dir, source["common"]) as repo:
            published = set()
            if source["public"]:
                published = {line[0] for line in list_merges(repo, remote)}
                for tip in set(mainline):
                    _, out = git(repo, "ls-tree", "-r", "-z", "--name-only", tip)
                    public_paths.update(out.decode(errors="replace").split("\0"))
            merges = list_merges(repo, every)[:max_merges]
            for line in merges:
                totals["merges"] += 1
                merge, parents = line[0], line[1:]
                if len(parents) != 2:
                    skipped["octopus"] += 1
                    continue
                public = merge in published
                identity = (source["slug"] or str(source["common"])).lower()
                case_id = (
                    public_id(source["slug"], merge)
                    if public
                    else private_id(key, identity, merge)
                )
                if merge in seen:
                    continue
                try:
                    result = replay(repo, merge, parents)
                except Skip as reason:
                    skipped[str(reason)] += 1
                    continue
                if result is None:
                    totals["clean"] += 1
                    continue
                seen.add(merge)
                if fingerprint(result) in contents:
                    skipped["duplicate"] += 1
                    continue
                contents.add(fingerprint(result))
                case = manifest_of(result)
                case["id"] = case_id
                case["visibility"] = "public" if public else "private"
                case["source"] = {
                    "path": str(source["path"]),
                    "repo": source["slug"],
                    "merge": merge,
                    "parents": parents,
                }
                if public:
                    for item in result["files"]:
                        public_paths.add(item["path"])
                        for blob in item["blobs"].values():
                            public_lines.update(significant(blob.decode().split("\n")))
                    store(local_dir, case)
                else:
                    lines = set()
                    for item in result["files"]:
                        lines |= significant(item["hunk_lines"])
                    pending.append(
                        (
                            case,
                            lines,
                            [item["path"] for item in result["files"]],
                            [merge] if source["public"] else [merge, *parents],
                            not source["public"],
                        )
                    )
        if progress:
            progress(number, len(sources), len(contents))
    for case, lines, case_paths, shas, secret_source in pending:
        case["terms"] = {
            "shas": shas,
            "paths": sorted(
                p
                for p in case_paths
                if secret_source
                and "/" in p
                and len(p) >= MIN_PATH
                and p not in public_paths
            ),
            "lines": sorted(lines - public_lines)[:MAX_LINES_PER_CASE]
            if secret_source
            else [],
        }
        store(local_dir, case)
    tiers = collections.Counter(c["visibility"] for _, c in stored_cases(local_dir))
    return {
        "cases": len(contents),
        "stored": dict(tiers),
        "merges": totals["merges"],
        "clean": totals["clean"],
        "skipped": dict(skipped),
        "sources": {
            "public": sum(s["public"] for s in sources),
            "private": sum(not s["public"] for s in sources),
        },
    }


def store(local_dir, case):
    directory = private_dir(local_dir / case["visibility"] / case["id"])
    private_write(directory / "case.json", dump(case))


def find_case(local_dir, case_id):
    if not (PRIVATE_ID.match(case_id) or PUBLIC_ID.match(case_id)):
        raise Refused("not a case id")
    for tier in ("private", "public"):
        path = local_dir / tier / case_id / "case.json"
        if path.is_file():
            return json.loads(path.read_bytes())
    raise Refused("unknown case id")


def replay_case(local_dir, case):
    path = Path(case["source"]["path"])
    source = source_info(path, lambda args: (False, ""))
    with throwaway(local_dir, source["common"]) as repo:
        try:
            result = replay(repo, case["source"]["merge"], case["source"]["parents"])
        except Skip as reason:
            raise Refused("replay failed: %s" % reason) from None
        if result is None:
            raise Refused("the merge no longer conflicts")
        licences = {}
        _, out = git(repo, "ls-tree", "-z", case["source"]["merge"])
        for record in out.split(b"\0"):
            meta, _, name = record.partition(b"\t")
            name = name.decode(errors="replace")
            if LICENSE_FILE.match(name) and meta.split()[0].decode() in REGULAR:
                licences[name] = git(repo, "cat-file", "blob", meta.split()[2].decode())[1]
    expected = {k: case[k] for k in manifest_of(result)}
    if manifest_of(result) != expected:
        raise Refused("the replay does not match the manifest")
    return result, licences


def write_files(directory, result, mkdir, write):
    for item in result["files"]:
        target = directory / item["dir"]
        mkdir(target)
        for version in VERSIONS:
            write(target / version, item["blobs"][version])


def materialize(local_dir, case_id, out=None):
    local_dir = ensure_local(local_dir)
    case = find_case(local_dir, case_id)
    target = Path(out) if out else local_dir / "work" / case_id
    target = target.resolve()
    inside = local_dir in target.parents
    if case["visibility"] != "public" and not inside:
        raise Refused("private material stays in the local directory")
    result, _ = replay_case(local_dir, case)
    if inside:
        mkdir, write = private_dir, private_write
    else:
        mkdir = lambda path: path.mkdir(parents=True, exist_ok=True)
        write = lambda path, data: path.write_bytes(data)
    mkdir(target)
    write_files(target, result, mkdir, write)
    write(target / "case.json", dump({k: v for k, v in case.items() if k != "terms"}))
    return target


def selection_queues(cases):
    queues = collections.defaultdict(lambda: collections.defaultdict(list))
    for case in cases:
        queues[case["language"]][case["source"]["repo"]].append(case)
    ordered = []
    for language in sorted(queues):
        repos = [
            sorted(
                queues[language][repo],
                key=lambda c: (c["size"]["hunks"], c["size"]["files"], c["id"]),
            )
            for repo in sorted(queues[language])
        ]
        queue = []
        while any(repos):
            queue.extend(items.pop(0) for items in repos if items)
        ordered.append(collections.deque(queue))
    return ordered


class Publisher:
    def __init__(self, local_dir, repo_root, gh, owners, allow_forks, max_file_bytes):
        self.local_dir = local_dir
        self.repo_root = repo_root
        self.gh = gh
        self.owners = {o.lower() for o in owners} if owners else None
        self.allow_forks = allow_forks
        self.max_file_bytes = max_file_bytes
        self.sources = {}
        self.counts = collections.Counter()

    def licence_for(self, path, slug):
        if (path, slug) not in self.sources:
            licence = None
            if Path(path).is_dir():
                source = source_info(path, self.gh)
                owned = self.owners is None or all(
                    s.split("/")[0].lower() in self.owners for s in source["slugs"]
                )
                eligible = source["public"] and source["slug"] == slug and owned
                if eligible and not self.allow_forks:
                    query = ["api", "repos/" + slug, "--jq", ".fork"]
                    eligible = self.gh(query) == (True, "false")
                if eligible:
                    ok, answer = self.gh(
                        ["api", "repos/" + slug, "--jq", ".license.spdx_id"]
                    )
                    if ok and answer in LICENSES:
                        licence = answer
            self.sources[(path, slug)] = licence
        return self.sources[(path, slug)]

    def publish(self, case):
        source = case["source"]
        slug, merge = source["repo"], source["merge"]
        licence = self.licence_for(source["path"], slug)
        if licence is None:
            self.counts["ineligible_source"] += 1
            return False
        try:
            result, licences = replay_case(self.local_dir, case)
        except Refused:
            self.counts["replay_failed"] += 1
            return False
        if any(
            len(blob) > self.max_file_bytes
            for item in result["files"]
            for blob in item["blobs"].values()
        ):
            self.counts["over_size_limit"] += 1
            return False
        query = ["api", "repos/%s/commits/%s" % (slug, merge), "--jq", ".sha"]
        if self.gh(query) != (True, merge):
            self.counts["not_on_remote"] += 1
            return False
        public = dict(manifest_of(result), id=case["id"], visibility="public")
        public["source"] = {
            "repo": slug,
            "merge": merge,
            "parents": source["parents"],
            "license": licence,
        }
        with tempfile.TemporaryDirectory(dir=private_dir(self.local_dir / "tmp")) as raw:
            staging = Path(raw)
            directory = staging / "evals" / "cases" / case["id"]
            directory.mkdir(parents=True)
            write_files(
                directory,
                result,
                lambda path: path.mkdir(parents=True, exist_ok=True),
                lambda path, data: path.write_bytes(data),
            )
            (directory / "case.json").write_bytes(dump(public))
            notices = staging / "evals" / "conflict-licenses" / slug.replace("/", "__")
            notices.mkdir(parents=True)
            for name, data in licences.items():
                (notices / name).write_bytes(data)
            if leak_scan(staging, self.local_dir):
                self.counts["withheld_for_leaks"] += 1
                return False
            for relative in [directory, notices]:
                target = self.repo_root / relative.relative_to(staging)
                for path in sorted(relative.rglob("*")):
                    if path.is_file():
                        destination = target / path.relative_to(relative)
                        destination.parent.mkdir(parents=True, exist_ok=True)
                        destination.write_bytes(path.read_bytes())
        return True


def publish(
    local_dir,
    repo_root,
    gh=run_gh,
    owners=None,
    allow_forks=False,
    max_trivial=30,
    max_semantic=10,
    max_file_bytes=40_000,
):
    local_dir = ensure_local(local_dir)
    repo_root = Path(repo_root).resolve()
    cases = [case for _, case in stored_cases(local_dir, "public")]
    for old in (repo_root / "evals" / "cases").glob("conflict-*"):
        shutil.rmtree(old)
    shutil.rmtree(repo_root / "evals" / "conflict-licenses", ignore_errors=True)
    publisher = Publisher(
        local_dir, repo_root, gh, owners, allow_forks, max_file_bytes
    )
    published = collections.Counter()
    for label, limit in (("trivial", max_trivial), ("semantic", max_semantic)):
        chosen = [c for c in cases if c["class"] == label]
        for unrecognised in (False, True):
            queues = selection_queues(
                [c for c in chosen if (c["language"] == "other") == unrecognised]
            )
            while published[label] < limit and any(queues):
                for queue in queues:
                    while queue and published[label] < limit:
                        if publisher.publish(queue.popleft()):
                            published[label] += 1
                            break
    report = {"published": sum(published.values()), "by_class": dict(published)}
    for name in (
        "ineligible_source",
        "replay_failed",
        "over_size_limit",
        "not_on_remote",
        "withheld_for_leaks",
    ):
        report[name] = publisher.counts[name]
    return report


def export_rows(local_dir, outcomes=None):
    outcomes = outcomes or {}
    if any(value not in OUTCOMES for value in outcomes.values()):
        raise Refused("outcomes must be resolved, partial, refused or null")
    local_dir = ensure_local(local_dir)
    rows = [
        {
            "id": case["id"],
            "language": case["language"],
            "size": {k: case["size"][k] for k in ("files", "hunks")},
            "class": case["class"],
            "outcome": outcomes.get(case["id"]),
        }
        for _, case in stored_cases(local_dir)
    ]
    return sorted(rows, key=lambda row: row["id"])


def bucket(count):
    if count <= 1:
        return "1"
    if count <= 3:
        return "2-3"
    if count <= 9:
        return "4-9"
    return "10+"


def tally(cases):
    counters = collections.defaultdict(collections.Counter)
    for case in cases:
        tier = case["visibility"]
        counters["tier_class"][tier + " " + case["class"]] += 1
        counters["language"]["%s %s %s" % (case["language"], tier, case["class"])] += 1
        counters["files"][bucket(case["size"]["files"])] += 1
        counters["hunks"][bucket(case["size"]["hunks"])] += 1
    return {
        "total": len(cases),
        **{name: dict(sorted(c.items())) for name, c in counters.items()},
    }


def name_variants(name):
    name = name.lower()
    return {
        name,
        name.replace("-", "_"),
        name.replace("_", "-"),
        name.replace("-", "").replace("_", ""),
    }


def read_list(path):
    if not path.exists():
        return []
    lines = [line.strip() for line in path.read_text().splitlines()]
    return [line for line in lines if line and not line.startswith("#")]


class Denylist:
    def __init__(self, local_dir):
        self.names = None
        self.substrings = set()
        self.shas = set()
        self.lines = set()
        self.paths = set()
        if local_dir is None or not Path(local_dir).is_dir():
            return
        local_dir = Path(local_dir)
        names = set(read_list(local_dir / "denylist.txt"))
        sources = local_dir / "private_sources.json"
        if sources.exists():
            for entry in json.loads(sources.read_bytes())["sources"]:
                names.update(entry["names"])
        generic = set()
        for name in read_list(local_dir / "generic_names.txt"):
            generic |= name_variants(name)
        bare = set()
        for name in names:
            for variant in name_variants(name):
                if not variant:
                    continue
                if variant in generic:
                    self.substrings.update(
                        ["code/" + variant, "/" + variant + ".git"]
                    )
                else:
                    bare.add(variant)
        if bare:
            alternatives = "|".join(map(re.escape, sorted(bare, key=len, reverse=True)))
            self.names = re.compile(
                r"(?<![a-z0-9])(?:%s)(?![a-z0-9])" % alternatives
            )
        for _, case in stored_cases(local_dir, "private"):
            terms = case["terms"]
            self.shas.update(sha[:MIN_SHA] for sha in terms["shas"])
            self.paths.update(terms["paths"])
            self.lines.update(terms["lines"])

    def kinds(self, text):
        lowered = text.lower()
        if (self.names and self.names.search(lowered)) or any(
            s in lowered for s in self.substrings
        ):
            yield "name"
        if self.shas and any(
            run[:MIN_SHA] in self.shas for run in HEX_RUN.findall(lowered)
        ):
            yield "commit"
        if any(path in text for path in self.paths):
            yield "path"
        if self.lines and any(line.strip() in self.lines for line in text.split("\n")):
            yield "content"


def scan_targets(repo_root):
    roots = [
        *sorted((repo_root / "evals" / "cases").glob("conflict-*")),
        repo_root / "evals" / "conflict-licenses",
        repo_root / "evals" / "scorecards",
        repo_root / "scripts" / "conflicts",
        *sorted((repo_root / "harness" / "tests").glob("conflict_*.rs")),
        repo_root / "docs" / "conflict-cases.md",
    ]
    for root in roots:
        candidates = [root] if not root.is_dir() else sorted(root.rglob("*"))
        for path in candidates:
            if path.is_symlink() or path.is_file():
                if "__pycache__" not in path.parts:
                    yield path


def is_size(value):
    return (
        isinstance(value, dict)
        and set(value) == {"files", "hunks"}
        and all(type(v) is int and v >= 0 for v in value.values())
    )


def check_case(directory):
    try:
        case = json.loads((directory / "case.json").read_bytes())
        source = case["source"]
        valid = (
            set(case) == CASE_KEYS
            and case["schema"] == SCHEMA
            and case["visibility"] == "public"
            and case["id"] == directory.name
            and PUBLIC_ID.match(case["id"])
            and case["class"] in CLASSES
            and case["language"] in LANGUAGES
            and set(case["languages"]) <= set(LANGUAGES)
            and is_size(case["size"])
            and set(source) == SOURCE_KEYS
            and source["license"] in LICENSES
            and re.match(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$", source["repo"])
            and all(SHA.match(s) for s in [source["merge"], *source["parents"]])
            and all(
                set(item) == FILE_KEYS and item["dir"] == "files/%d" % index
                for index, item in enumerate(case["files"])
            )
        )
        expected = {"case.json"} | {
            "%s/%s" % (item["dir"], version)
            for item in case["files"]
            for version in VERSIONS
        }
    except (OSError, ValueError, KeyError, TypeError):
        return ["unreadable case manifest in " + directory.name]
    present = {
        p.relative_to(directory).as_posix()
        for p in directory.rglob("*")
        if p.is_file() or p.is_symlink()
    }
    findings = []
    if not valid:
        findings.append("invalid public case manifest in " + directory.name)
    if present != expected:
        findings.append("unexpected or missing files in " + directory.name)
    return findings


def check_rows(relative, text):
    findings = []
    strict = "conflict" in relative.rsplit("/", 1)[-1]
    for number, line in enumerate(text.split("\n"), 1):
        if not line.strip() or not (strict or "conflict-p-" in line):
            continue
        try:
            row = json.loads(line)
            case_id = row["id"] if "id" in row else None
            if "conflict-p-" in line:
                valid = (
                    set(row) == ROW_KEYS
                    and PRIVATE_ID.match(case_id)
                    and row["language"] in LANGUAGES
                    and is_size(row["size"])
                    and row["class"] in CLASSES
                    and row["outcome"] in OUTCOMES
                )
            else:
                valid = PUBLIC_ID.match(case_id)
        except (ValueError, KeyError, TypeError):
            valid = False
        if not valid:
            findings.append("invalid conflict row at %s:%d" % (relative, number))
    return findings


def leak_scan(repo_root, local_dir):
    repo_root = Path(repo_root)
    findings = []
    try:
        denylist = Denylist(local_dir)
    except (OSError, ValueError, KeyError, TypeError):
        denylist = Denylist(None)
        findings.append("unreadable local denylist")
    for directory in sorted((repo_root / "evals" / "cases").glob("conflict-*")):
        findings.extend(check_case(directory))
    for path in scan_targets(repo_root):
        relative = path.relative_to(repo_root).as_posix()
        shown = relative
        for kind in denylist.kinds(relative):
            shown = relative.split("/")[0] + "/<redacted>"
            findings.append("denylist %s in a file name: %s" % (kind, shown))
        if path.is_symlink():
            findings.append("symlink: " + shown)
            continue
        text = path.read_bytes().decode(errors="replace")
        findings.extend(
            "denylist %s in %s" % (kind, shown) for kind in denylist.kinds(text)
        )
        artifact = relative.startswith(
            ("evals/cases/", "evals/conflict-licenses/", "evals/scorecards/conflict")
        )
        if artifact and any(pattern.search(text) for pattern in SECRETS):
            findings.append("secret or local path pattern in " + shown)
        if relative.startswith("evals/scorecards/") and relative.endswith(".jsonl"):
            findings.extend(check_rows(shown, text))
    return findings


def default_local_dir():
    override = os.environ.get("NANNA_CONFLICTS_DIR")
    if override:
        return Path(override)
    return Path.home() / ".local" / "share" / "nanna-conflicts"


def terminate(number, frame):
    raise SystemExit(128 + number)


def main(argv=None):
    signal.signal(signal.SIGTERM, terminate)
    parser = argparse.ArgumentParser(prog="build_corpus.py")
    parser.add_argument("--local-dir", type=Path)
    commands = parser.add_subparsers(dest="command", required=True)
    sub = commands.add_parser("build")
    sub.add_argument("sources", nargs="+", type=Path)
    sub.add_argument("--max-merges", type=int)
    sub = commands.add_parser("materialize")
    sub.add_argument("ids", nargs="+")
    sub.add_argument("--out", type=Path)
    sub = commands.add_parser("publish")
    sub.add_argument("--repo-root", type=Path, required=True)
    sub.add_argument("--owner", action="append")
    sub.add_argument("--allow-forks", action="store_true")
    sub.add_argument("--max-trivial", type=int, default=30)
    sub.add_argument("--max-semantic", type=int, default=10)
    sub.add_argument("--max-file-bytes", type=int, default=40_000)
    sub = commands.add_parser("export")
    sub.add_argument("--outcomes", type=Path)
    commands.add_parser("summary")
    sub = commands.add_parser("leak-scan")
    sub.add_argument("--repo-root", type=Path, required=True)
    args = parser.parse_args(argv)
    local_dir = args.local_dir or default_local_dir()
    try:
        if args.command == "build":

            def progress(done, total, cases):
                print(
                    "source %d/%d done, %d cases" % (done, total, cases),
                    file=sys.stderr,
                )

            report = build(
                args.sources,
                local_dir,
                max_merges=args.max_merges,
                progress=progress,
            )
            print(json.dumps(report, indent=2, sort_keys=True))
        elif args.command == "materialize":
            if args.out and len(args.ids) > 1:
                raise Refused("--out takes a single id")
            for case_id in args.ids:
                print(materialize(local_dir, case_id, args.out))
        elif args.command == "publish":
            report = publish(
                local_dir,
                args.repo_root,
                owners=args.owner,
                allow_forks=args.allow_forks,
                max_trivial=args.max_trivial,
                max_semantic=args.max_semantic,
                max_file_bytes=args.max_file_bytes,
            )
            print(json.dumps(report, indent=2, sort_keys=True))
        elif args.command == "export":
            outcomes = json.loads(args.outcomes.read_bytes()) if args.outcomes else None
            for row in export_rows(local_dir, outcomes):
                print(json.dumps(row, sort_keys=True))
        elif args.command == "summary":
            local_dir = ensure_local(local_dir)
            cases = [case for _, case in stored_cases(local_dir)]
            print(json.dumps(tally(cases), indent=2, sort_keys=True))
        else:
            findings = leak_scan(args.repo_root, local_dir)
            for finding in findings:
                print(finding, file=sys.stderr)
            print("leak scan: %d finding(s)" % len(findings))
            return 1 if findings else 0
    except Refused as reason:
        print("refused: %s" % reason, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    raise SystemExit(main())
