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
VERSIONS = ("base", "ours", "theirs", "gold")
CLASSES = ("trivial", "semantic", "outside")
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
MARKER = re.compile(r"^(<{7,}|\|{7,}|={7,}|>{7,})(\s|$)", re.MULTILINE)
GOLD_MARKER = re.compile(r"^(<{7,}|\|{7,}|>{7,})(\s|$)", re.MULTILINE)
GITHUB = re.compile(
    r"^(?:https://github\.com/|ssh://git@github\.com/|git@github\.com:)"
    r"([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?/?$"
)
PRIVATE_ID = re.compile(r"^conflict-p-[0-9a-f]{24}$")
PUBLIC_ID = re.compile(r"^conflict-(?!p-[0-9a-f]{24}$)[a-z0-9_.-]+-[0-9a-f]{12}$")
SHA = re.compile(r"^[0-9a-f]{40}$")
HEX_RUN = re.compile(r"[0-9a-f]{8,}")
LICENCE_NAMED = re.compile(r"licen[sc]e|copying", re.IGNORECASE)
NOTICE_FILE = re.compile(r"^notice([-._].*)?$", re.IGNORECASE)
TOML_MENTION = re.compile(
    r"""(?:^|[\[{,.])[ \t]*["']?[\w-]*licen[sc]e[\w-]*["']?[ \t]*(?=[.=\]])|license ::""",
    re.IGNORECASE,
)
TOML_CONSUMED = re.compile(
    r"""^[ \t]*license(?:[ \t]*=[ \t]*(?:"([^"]*)"|'([^']*)'"""
    r"""|\{[ \t]*workspace[ \t]*=[ \t]*true[ \t]*\})|\.workspace[ \t]*=[ \t]*true)"""
    r"""[ \t]*(?:#.*)?$"""
)
SPDX = re.compile(r"SPDX-License-Identifier[ \t]*:?([^\r\n]*)", re.IGNORECASE)
COMMENT_END = re.compile(r"[ \t]*(\*/|-->|\*\)|#\}|-\})[ \t]*$")
RESTRICTED_USE = re.compile(
    r"no[ -]commercial|commercial (use|purposes?) (is |are )?(not|prohibited|forbidden)"
    r"|(not|never) (be )?(used|sold)\b|(except|excluding) (for )?commercial"
    r"|personal use only|evaluation (use |purposes )?only"
    r"|for (educational|academic|research) (use|purposes) only"
)
RESTRICTIONS = (
    "general public license",
    "mozilla public license",
    "eclipse public license",
    "server side public license",
    "business source license",
    "commons clause",
    "noncommercial",
    "non-commercial",
    "all advertising materials",
)
SECRETS = (
    re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    re.compile(r"\bgh[oprsu]_[A-Za-z0-9]{36}"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{50,}"),
    re.compile(r"\bsk-ant-[A-Za-z0-9_-]{24,}"),
    re.compile(r"\bsk-[A-Za-z0-9]{40,}"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bxox[abp]-[0-9A-Za-z-]{20,}"),
    re.compile(r"\bAIza[0-9A-Za-z_-]{35}"),
    re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"),
    re.compile(r"\bBearer\s+[A-Za-z0-9._~+/=-]{30,}"),
    re.compile(
        r"[A-Za-z0-9._%+-]+@"
        r"(?!(?:[A-Za-z0-9-]+\.)*(?:example\.(?:com|org|net|invalid)|github\.com|"
        r"anthropic\.com|test\.com|localhost)(?![A-Za-z0-9-]))"
        r"[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+"
    ),
    re.compile(
        r"(?<![\d.])"
        r"(?!(?:127|10|0)\.|192\.168\.|172\.(?:1[6-9]|2\d|3[01])\.|169\.254\.|"
        r"192\.0\.2\.|198\.51\.100\.|203\.0\.113\.)"
        r"(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)"
        r"(?!\d|\.\d)"
    ),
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
    "needs_outside_edits",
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
LEGACY_LINE_CAP = 1000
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


def git_raw(location, *args, stdin=None):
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
    return done.returncode, done.stdout, done.stderr


def git(location, *args, stdin=None, allowed=(0,)):
    code, out, _ = git_raw(location, *args, stdin=stdin)
    if code not in allowed:
        raise Skip("object-read-failed")
    return code, out


def merged_conflict(base, ours, theirs):
    with tempfile.TemporaryDirectory() as directory:
        paths = []
        for name, data in (("ours", ours), ("base", base), ("theirs", theirs)):
            path = Path(directory) / name
            path.write_bytes(data)
            paths.append(str(path))
        _, out = git(
            [],
            "merge-file",
            "-p",
            "--diff3",
            "-L",
            "ours",
            "-L",
            "base",
            "-L",
            "theirs",
            *paths,
            allowed=tuple(range(128)),
        )
    return out


def conflict_text(directory):
    directory = Path(directory)
    return merged_conflict(
        (directory / "base").read_bytes(),
        (directory / "ours").read_bytes(),
        (directory / "theirs").read_bytes(),
    )


def licence_ok(expression):
    terms = expression.split(" OR ")
    return bool(expression) and all(term in LICENSES for term in terms)


def identify_licence(text):
    words = " ".join(text.lower().split())
    if any(term in words for term in RESTRICTIONS) or RESTRICTED_USE.search(words):
        return None
    found = []
    if (
        "permission is hereby granted, free of charge, to any person obtaining a copy" in words
        and "the above copyright notice and this permission notice shall be included" in words
    ):
        found.append("MIT")
    if (
        "apache license" in words
        and "version 2.0, january 2004" in words
        and "terms and conditions for use, reproduction, and distribution" in words
    ):
        found.append("Apache-2.0")
    if "redistribution and use in source and binary forms" in words:
        found.append("BSD-3-Clause" if "neither the name" in words else "BSD-2-Clause")
    if (
        "permission to use, copy, modify, and/or distribute this software for any "
        "purpose with or without fee is hereby granted" in words
    ):
        found.append("ISC" if "provided that the above" in words else "0BSD")
    if "this is free and unencumbered software released into the public domain" in words:
        found.append("Unlicense")
    if "cc0 1.0 universal" in words:
        found.append("CC0-1.0")
    return found[0] if len(found) == 1 else None


class Pairs(list):
    pass


def declared_licences(name, text):
    declared = []
    if name == "package.json":
        try:
            package = json.loads(text, object_pairs_hook=Pairs)
        except ValueError:
            return [None]
        if not isinstance(package, Pairs):
            return [None]
        for key, value in package:
            if LICENCE_NAMED.search(key):
                understood = key == "license" and isinstance(value, str)
                declared.append(value if understood else None)
        return declared
    for line in text.split("\n"):
        line = line.rstrip("\r")
        if line.lstrip().startswith("#") or not TOML_MENTION.search(line):
            continue
        consumed = TOML_CONSUMED.match(line)
        if consumed is None:
            declared.append(None)
            continue
        strings = [value for value in consumed.groups() if value is not None]
        declared.extend(strings)
    return declared


def spdx_ok(text):
    return all(
        licence_ok(COMMENT_END.sub("", found).strip()) for found in SPDX.findall(text)
    )


def licence_entries(repo, merge, directories):
    for directory in sorted(directories):
        revision = merge + ":" + directory if directory else merge
        _, out = git(repo, "ls-tree", "-z", revision)
        for record in out.split(b"\0"):
            meta, _, raw = record.partition(b"\t")
            fields = meta.split()
            if len(fields) != 3:
                continue
            name = raw.decode(errors="replace")
            mode, kind, oid = (field.decode() for field in fields)
            if kind == "tree" and LICENCE_NAMED.search(name):
                _, nested = git(repo, "ls-tree", "-r", "-z", oid)
                for item in nested.split(b"\0"):
                    meta, _, inner = item.partition(b"\t")
                    if meta:
                        mode, kind, inner_oid = meta.decode().split()
                        path = name + "/" + inner.decode(errors="replace")
                        yield directory, path, mode, kind, inner_oid
            elif kind != "tree":
                yield directory, name, mode, kind, oid


def tree_licence(repo, merge, paths):
    directories = {""}
    for path in paths:
        parts = path.split("/")[:-1]
        directories.update("/".join(parts[:end]) for end in range(1, len(parts) + 1))
    declared, identified, notices = [], {}, {}
    acceptable = True
    for directory, name, mode, kind, oid in licence_entries(repo, merge, directories):
        manifest = name in ("Cargo.toml", "package.json", "pyproject.toml")
        licence = bool(LICENCE_NAMED.search(name))
        notice = not licence and bool(NOTICE_FILE.match(name))
        if not (manifest or licence or notice):
            continue
        if kind != "blob" or mode not in REGULAR:
            acceptable = acceptable and notice
            continue
        data = git(repo, "cat-file", "blob", oid)[1]
        if notice and not directory:
            notices[name] = data
        if manifest:
            found = declared_licences(name, data.decode(errors="replace"))
            acceptable = acceptable and all(
                value is not None and licence_ok(value) for value in found
            )
            if not directory and name == "Cargo.toml":
                declared = found
        if licence:
            identity = identify_licence(data.decode(errors="replace"))
            acceptable = acceptable and identity is not None
            if not directory:
                identified[name] = (identity, data)
    if not identified:
        status = "no_licence_at_merge" if acceptable else "licence_not_permissive"
        return status, None, {}
    kinds = {identity for identity, _ in identified.values()}
    expression = None
    if declared:
        expression = declared[0]
    elif len(kinds) == 1:
        expression = next(iter(kinds))
    elif kinds == {"MIT", "Apache-2.0"} and {"license-mit", "license-apache"} <= {
        name.lower().split(".")[0] for name in identified
    }:
        expression = "MIT OR Apache-2.0"
    if not acceptable or not expression or not licence_ok(expression):
        return "licence_not_permissive", None, {}
    notices.update({name: data for name, (_, data) in identified.items()})
    return None, expression, notices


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


def config_entries(path):
    _, out = git(["-C", str(path)], "config", "--includes", "--list", "-z")
    entries = []
    for record in out.split(b"\0"):
        if record:
            key, _, value = record.decode(errors="replace").partition("\n")
            entries.append((key, value))
    return entries


def source_info(path, gh):
    path = Path(path).resolve()
    _, out = git(["-C", str(path)], "rev-parse", "--git-common-dir")
    common = Path(out.decode().strip())
    if not common.is_absolute():
        common = path / common
    common = common.resolve()
    unsafe = any((common / legacy).exists() for legacy in ("remotes", "branches"))
    try:
        entries = config_entries(path)
    except Skip:
        entries = []
        unsafe = True
    names, with_url, urls = set(), set(), []
    for key, value in entries:
        if key.startswith("url."):
            unsafe = True
        match = re.match(r"^remote\.(.+)\.([^.]+)$", key)
        if not match:
            continue
        names.add(match.group(1))
        if match.group(2) == "url":
            with_url.add(match.group(1))
        if match.group(2) in ("url", "pushurl"):
            urls.append((match.group(1), value))
    if names - with_url:
        unsafe = True
    remotes = {}
    verdicts = []
    for name, url in urls:
        slug = github_slug(url)
        if slug is None:
            verdicts.append(False)
            continue
        remotes.setdefault(name, slug)
        verdicts.append(gh(["api", "repos/" + slug, "--jq", ".private"]) == (True, "false"))
    slugs = sorted(set(remotes.values()))
    primary = remotes.get("origin") or (slugs[0] if slugs else None)
    return {
        "path": path,
        "common": common,
        "public": not unsafe and bool(verdicts) and all(verdicts),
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


def context_preserved(segments, gold):
    target = normalise(gold.split("\n"))
    count = len(target)
    positions = {0}
    for kind, body in segments:
        if kind == "context":
            option = normalise(body)
            positions = {
                start + len(option)
                for start in positions
                if target[start : start + len(option)] == option
            }
        else:
            positions = set(range(min(positions), count + 1))
        if not positions:
            return False
    return count in positions


def dominant_language(weights):
    return min(weights, key=lambda name: (name == "other", -weights[name], name))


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
    code, out, err = git_raw(
        repo,
        "merge-tree",
        "--write-tree",
        "-z",
        "--no-messages",
        *parents,
    )
    if code not in (0, 1):
        text = err.decode(errors="replace").lower()
        if "unrelated histories" in text:
            raise Skip("unrelated-histories")
        if any(word in text for word in ("unable to read", "could not read", "bad object", "not a valid object", "missing")):
            raise Skip("missing-objects")
        raise Skip("merge-failed")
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
    contexts = []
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
        contexts.append(context_preserved(segments, blobs["gold"].decode()))
        files.append(
            {
                "path": path,
                "dir": "files/%d" % index,
                "language": language_of(path),
                "hunks": len(hunks),
                "add_add": 1 not in entry,
                "blobs": blobs,
                "hunk_keys": [
                    json.dumps(
                        [
                            body["base"],
                            sorted([body["ours"], body["theirs"]]),
                        ]
                    )
                    for body in hunks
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
    needs_outside = outside or not all(contexts)
    if needs_outside:
        label = "outside"
    else:
        label = "semantic" if "semantic" in labels else "trivial"
    return {
        "language": dominant_language(weights),
        "languages": sorted(weights),
        "size": {"files": len(files), "hunks": total},
        "class": label,
        "needs_outside_edits": needs_outside,
        "files": files,
    }


def manifest_of(result):
    manifest = {k: v for k, v in result.items() if k != "files"}
    manifest["schema"] = SCHEMA
    manifest["files"] = [{k: item[k] for k in sorted(FILE_KEYS)} for item in result["files"]]
    return manifest


def case_bytes(result):
    return sum(len(item["blobs"][v]) for item in result["files"] for v in VERSIONS)


def fingerprint(result):
    return tuple(
        sorted(
            (
                hashlib.sha256("".join(sorted(item["hunk_keys"])).encode()).hexdigest(),
                hashlib.sha256(item["blobs"]["gold"]).hexdigest(),
            )
            for item in result["files"]
        )
    )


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
                "names": sorted(names),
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
                case["bytes"] = case_bytes(result)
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
                    case["bytes"] = case_bytes(result)
                    store(local_dir, case)
                else:
                    lines = set()
                    for item in result["files"]:
                        for version in VERSIONS:
                            lines |= significant(item["blobs"][version].decode().split("\n"))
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
            "lines": sorted(lines - public_lines) if secret_source else [],
            "complete": True,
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
        licence = tree_licence(
            repo, case["source"]["merge"], [item["path"] for item in result["files"]]
        )
        if licence[0] is None and not all(
            spdx_ok(item["blobs"][version].decode())
            for item in result["files"]
            for version in VERSIONS
        ):
            licence = ("licence_not_permissive", None, {})
    expected = {k: case[k] for k in manifest_of(result)}
    if manifest_of(result) != expected:
        raise Refused("the replay does not match the manifest")
    return result, licence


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
    write(
        target / "case.json",
        dump({k: v for k, v in case.items() if k not in ("terms", "bytes")}),
    )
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
                key=lambda c: (
                    c["size"]["hunks"],
                    c["size"]["files"],
                    c.get("bytes", 0),
                    c["id"],
                ),
            )
            for repo in sorted(queues[language])
        ]
        queue = []
        while any(repos):
            queue.extend(items.pop(0) for items in repos if items)
        ordered.append(collections.deque(queue))
    return ordered


def clone_remote(slug, dest):
    git(
        [],
        "clone",
        "--quiet",
        "--bare",
        "--filter=tree:0",
        "https://github.com/%s.git" % slug,
        str(dest),
    )


class Publisher:
    def __init__(self, local_dir, scratch, gh, options, clone):
        self.local_dir = local_dir
        self.scratch = scratch
        self.gh = gh
        self.owners = {o.lower() for o in options["owners"]} if options["owners"] else None
        self.allow_forks = options["allow_forks"]
        self.max_file_bytes = options["max_file_bytes"]
        self.max_total_bytes = options["max_total_bytes"]
        self.clone = clone
        self.sources = {}
        self.clones = {}
        self.counts = collections.Counter()
        self.total = 0
        self.staged = scratch / "staged"

    def eligible(self, path, slug):
        if (path, slug) not in self.sources:
            eligible = False
            if Path(path).is_dir():
                source = source_info(path, self.gh)
                owned = self.owners is None or all(
                    s.split("/")[0].lower() in self.owners for s in source["slugs"]
                )
                eligible = source["public"] and source["slug"] == slug and owned
                if eligible and not self.allow_forks:
                    query = ["api", "repos/" + slug, "--jq", ".fork"]
                    eligible = self.gh(query) == (True, "false")
            self.sources[(path, slug)] = eligible
        return self.sources[(path, slug)]

    def in_remote(self, slug, merge):
        key = slug.lower()
        if key not in self.clones:
            destination = self.scratch / ("clone-%d" % len(self.clones))
            try:
                self.clone(slug, destination)
                self.clones[key] = destination
            except (Refused, Skip, OSError):
                self.clones[key] = None
        location = self.clones[key]
        if location is None:
            return False
        try:
            _, out = git(
                ["--git-dir", str(location)],
                "for-each-ref",
                "--count=1",
                "--contains",
                merge,
                "refs/heads",
                "refs/tags",
            )
        except Skip:
            return False
        return bool(out.strip())

    def publish(self, case):
        source = case["source"]
        slug, merge = source["repo"], source["merge"]
        if not self.eligible(source["path"], slug):
            self.counts["ineligible_source"] += 1
            return False
        try:
            result, (rejected, licence, notices_kept) = replay_case(self.local_dir, case)
        except Refused:
            self.counts["replay_failed"] += 1
            return False
        if rejected:
            self.counts[rejected] += 1
            return False
        if any(
            len(item["blobs"][v]) > self.max_file_bytes
            for item in result["files"]
            for v in VERSIONS
        ):
            self.counts["over_size_limit"] += 1
            return False
        size = case_bytes(result)
        if self.total + size > self.max_total_bytes:
            self.counts["over_total_limit"] += 1
            return False
        if not self.in_remote(slug, merge):
            self.counts["not_published"] += 1
            return False
        for item in result["files"]:
            blobs = item["blobs"]
            rebuilt = merged_conflict(blobs["base"], blobs["ours"], blobs["theirs"])
            if rebuilt != blobs["conflicted"]:
                self.counts["not_reproducible"] += 1
                return False
        public = dict(manifest_of(result), id=case["id"], visibility="public")
        public["source"] = {
            "repo": slug,
            "merge": merge,
            "parents": source["parents"],
            "license": licence,
        }
        with tempfile.TemporaryDirectory(dir=self.scratch) as raw:
            candidate = Path(raw)
            directory = candidate / "evals" / "cases" / case["id"]
            directory.mkdir(parents=True)
            write_files(
                directory,
                result,
                lambda path: path.mkdir(parents=True, exist_ok=True),
                lambda path, data: path.write_bytes(data),
            )
            (directory / "case.json").write_bytes(dump(public))
            notices = candidate / "evals" / "conflict-licenses" / slug.replace("/", "__")
            notices.mkdir(parents=True)
            for name, data in notices_kept.items():
                (notices / name).parent.mkdir(parents=True, exist_ok=True)
                (notices / name).write_bytes(data)
            if leak_scan(candidate, self.local_dir):
                self.counts["withheld_for_leaks"] += 1
                return False
            shutil.copytree(candidate / "evals", self.staged / "evals", dirs_exist_ok=True)
        self.total += size
        return True


def conflict_directories(repo_root):
    cases = Path(repo_root) / "evals" / "cases"
    if not cases.is_dir():
        return []
    return sorted(
        d for d in cases.iterdir() if d.is_dir() and d.name.lower().startswith("conflict-")
    )


def publish(
    local_dir,
    repo_root,
    gh=run_gh,
    owners=None,
    allow_forks=False,
    max_trivial=30,
    max_semantic=10,
    max_outside=0,
    max_file_bytes=40_000,
    max_total_bytes=2_000_000,
    clone=clone_remote,
):
    local_dir = ensure_local(local_dir)
    repo_root = Path(repo_root).resolve()
    cases = [case for _, case in stored_cases(local_dir, "public")]
    options = {
        "owners": owners,
        "allow_forks": allow_forks,
        "max_file_bytes": max_file_bytes,
        "max_total_bytes": max_total_bytes,
    }
    published = collections.Counter()
    with tempfile.TemporaryDirectory(dir=private_dir(local_dir / "tmp")) as raw:
        publisher = Publisher(local_dir, Path(raw), gh, options, clone)
        publisher.staged.mkdir()
        for label, limit in (
            ("trivial", max_trivial),
            ("semantic", max_semantic),
            ("outside", max_outside),
        ):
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
        existing = conflict_directories(repo_root)
        if sum(published.values()):
            for old in existing:
                shutil.rmtree(old)
            shutil.rmtree(repo_root / "evals" / "conflict-licenses", ignore_errors=True)
            shutil.copytree(publisher.staged / "evals", repo_root / "evals", dirs_exist_ok=True)
            kept = 0
        else:
            kept = len(existing)
    report = {
        "published": sum(published.values()),
        "by_class": dict(published),
        "kept_existing": kept,
    }
    for name in (
        "ineligible_source",
        "replay_failed",
        "no_licence_at_merge",
        "licence_not_permissive",
        "over_size_limit",
        "over_total_limit",
        "not_published",
        "not_reproducible",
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
        self.qualified = None
        self.truncated = False
        self.shas = set()
        self.lines = set()
        self.paths = set()
        if local_dir is None or not Path(local_dir).is_dir():
            return
        local_dir = Path(local_dir)
        names = set(read_list(local_dir / "denylist.txt"))
        names.update(read_list(local_dir / "captures" / "denylist.txt"))
        sources = local_dir / "private_sources.json"
        if sources.exists():
            for entry in json.loads(sources.read_bytes())["sources"]:
                names.update(entry["names"])
        generic = set()
        for name in read_list(local_dir / "generic_names.txt"):
            generic |= name_variants(name)
        bare = set()
        qualified = set()
        for name in names:
            for variant in name_variants(name):
                if not variant:
                    continue
                if variant in generic:
                    qualified.add(variant)
                else:
                    bare.add(variant)
        if bare:
            alternatives = "|".join(map(re.escape, sorted(bare, key=len, reverse=True)))
            self.names = re.compile(
                r"(?<![a-z0-9])(?:%s)(?![a-z0-9])" % alternatives
            )
        self.qualified = None
        if qualified:
            alternatives = "|".join(map(re.escape, sorted(qualified, key=len, reverse=True)))
            self.qualified = re.compile(
                r"[a-z0-9_.-]+/(?:%s)(?![a-z0-9])" % alternatives
            )
        for _, case in stored_cases(local_dir, "private"):
            terms = case["terms"]
            self.shas.update(sha[:MIN_SHA] for sha in terms["shas"])
            self.paths.update(terms["paths"])
            self.lines.update(terms["lines"])
            if not terms.get("complete") and len(terms["lines"]) >= LEGACY_LINE_CAP:
                self.truncated = True

    def loaded(self):
        return bool(self.names or self.qualified or self.shas or self.lines or self.paths)

    def kinds(self, text):
        lowered = text.lower()
        if (self.names and self.names.search(lowered)) or (
            self.qualified and self.qualified.search(lowered)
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


SKIPPED_PARTS = ("__pycache__", ".git", "node_modules")


def scan_targets(repo_root):
    roots = [
        repo_root / "evals",
        repo_root / "scripts" / "conflicts",
        repo_root / "docs" / "conflict-cases.md",
        *sorted((repo_root / "harness" / "tests").glob("conflict_*.rs")),
    ]
    for root in roots:
        if root.is_symlink() or root.is_file():
            yield root
            continue
        for base, directories, names in os.walk(root, followlinks=False):
            directories[:] = sorted(
                d for d in directories if d not in SKIPPED_PARTS and not materialised(base, d)
            )
            for name in sorted(names + [d for d in directories if os.path.islink(os.path.join(base, d))]):
                if name not in SKIPPED_PARTS:
                    yield Path(base) / name


def materialised(base, name):
    parts = Path(base).parts
    return name == "repo" and any(part.startswith("swebench-") for part in parts)


def is_size(value):
    return (
        isinstance(value, dict)
        and set(value) == {"files", "hunks"}
        and all(type(v) is int and v >= 0 for v in value.values())
    )


def safe_relative(path):
    return (
        isinstance(path, str)
        and path != ""
        and not path.startswith("/")
        and "\\" not in path
        and all(part not in ("", ".", "..") for part in path.split("/"))
    )


def integrity(directory, case):
    findings = []
    weights = collections.Counter()
    labels = []
    contexts = []
    total = 0
    for item in case["files"]:
        if not safe_relative(item["path"]) or language_of(item["path"]) != item["language"]:
            return ["file path or language does not match in " + directory.name]
        folder = directory / item["dir"]
        blobs = {v: (folder / v).read_bytes() for v in VERSIONS}
        if any(
            MARKER.search(blobs[v].decode()) for v in ("base", "ours", "theirs")
        ) or GOLD_MARKER.search(blobs["gold"].decode()):
            return ["conflict marker lines inside the files of " + directory.name]
        text = merged_conflict(blobs["base"], blobs["ours"], blobs["theirs"]).decode()
        try:
            segments = parse_conflicted(text, "ours", "theirs")
        except Skip:
            return ["conflict markers do not parse in " + directory.name]
        hunks = sum(1 for kind, _ in segments if kind == "hunk")
        if hunks == 0 or hunks != item["hunks"]:
            return ["hunk count does not match in " + directory.name]
        total += hunks
        weights[item["language"]] += hunks
        gold = blobs["gold"].decode()
        labels.append(classify(segments, gold))
        contexts.append(context_preserved(segments, gold))
    if case["size"] != {"files": len(case["files"]), "hunks": total}:
        findings.append("size does not match the files in " + directory.name)
    if case["languages"] != sorted(weights) or case["language"] != dominant_language(weights):
        findings.append("language does not match the files in " + directory.name)
    flagged = case["needs_outside_edits"]
    if (case["class"] == "outside") != (flagged is True):
        findings.append("outside class and flag disagree in " + directory.name)
    elif not all(contexts) and not flagged:
        findings.append("edits outside the hunks are not flagged in " + directory.name)
    elif not flagged:
        derived = "semantic" if "semantic" in labels else "trivial"
        if case["class"] != derived:
            findings.append("class does not match the content in " + directory.name)
    return findings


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
            and type(case["needs_outside_edits"]) is bool
            and case["language"] in LANGUAGES
            and set(case["languages"]) <= set(LANGUAGES)
            and is_size(case["size"])
            and set(source) == SOURCE_KEYS
            and licence_ok(source["license"])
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
    if findings:
        return findings
    try:
        return integrity(directory, case)
    except (OSError, ValueError, KeyError, TypeError, Skip):
        return ["case content cannot be checked in " + directory.name]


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
    return scan_repository(repo_root, local_dir)[0]


def scan_repository(repo_root, local_dir):
    repo_root = Path(repo_root)
    findings = []
    try:
        denylist = Denylist(local_dir)
    except (OSError, ValueError, KeyError, TypeError):
        denylist = Denylist(None)
        findings.append("unreadable local denylist")
    if denylist.truncated:
        findings.append("private line terms were truncated: rebuild the local corpus")
    for directory in conflict_directories(repo_root):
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
        if path.stat().st_size > 8_000_000:
            findings.append("file too large to scan: " + shown)
            continue
        text = path.read_bytes().decode(errors="replace")
        findings.extend(
            "denylist %s in %s" % (kind, shown) for kind in denylist.kinds(text)
        )
        artifact = relative.lower().startswith(
            ("evals/cases/conflict-", "evals/conflict-licenses/", "evals/scorecards/conflict")
        )
        if artifact and any(pattern.search(text) for pattern in SECRETS):
            findings.append("secret or local path pattern in " + shown)
        if relative.startswith("evals/scorecards/") and relative.endswith(".jsonl"):
            findings.extend(check_rows(shown, text))
    return findings, denylist.loaded()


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
    sub.add_argument("--max-outside", type=int, default=0)
    sub.add_argument("--max-file-bytes", type=int, default=40_000)
    sub.add_argument("--max-total-bytes", type=int, default=2_000_000)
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
                max_outside=args.max_outside,
                max_file_bytes=args.max_file_bytes,
                max_total_bytes=args.max_total_bytes,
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
            findings, denied = scan_repository(args.repo_root, local_dir)
            for finding in findings:
                print(finding, file=sys.stderr)
            used = "with" if denied else "without"
            print("leak scan: %d finding(s), %s a local denylist" % (len(findings), used))
            return 1 if findings else 0
    except Refused as reason:
        print("refused: %s" % reason, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    raise SystemExit(main())
