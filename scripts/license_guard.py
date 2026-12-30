#!/usr/bin/env python3
import argparse
import fnmatch
import os
import re
import subprocess
import sys
import tomllib

LICENSE_FILE_RE = re.compile(r"^(LICENSE|LICENCE|COPYING)(-[A-Za-z0-9.+_-]+|\.(md|txt|rst))?$")
JUSTIFICATION_GLOB = "releases/*/license-change.md"
CORPUS_NOTICES = "evals/conflict-licenses/"


def git(repo, *args, check=True):
    env = {k: v for k, v in os.environ.items() if k not in ("GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE")}
    result = subprocess.run(
        ["git", "-C", repo, *args], capture_output=True, text=True, check=False, env=env
    )
    if check and result.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result


def tree_files(repo, ref):
    out = git(repo, "ls-tree", "-r", "--full-tree", ref).stdout
    files = {}
    for line in out.splitlines():
        meta, path = line.split("\t", 1)
        files[path] = meta.split()[2]
    return files


def read_blob(repo, ref, path):
    return git(repo, "show", f"{ref}:{path}").stdout


def snapshot(repo, ref):
    files = tree_files(repo, ref)
    workspace_license = None
    workspace_license_file = None
    if "Cargo.toml" in files:
        root = tomllib.loads(read_blob(repo, ref, "Cargo.toml"))
        wp = root.get("workspace", {}).get("package", {})
        workspace_license = wp.get("license")
        workspace_license_file = wp.get("license-file")
    crates = {}
    names = {}
    referenced = {}
    for path in sorted(files):
        if os.path.basename(path) != "Cargo.toml" or "/target/" in f"/{path}":
            continue
        manifest = tomllib.loads(read_blob(repo, ref, path))
        package = manifest.get("package")
        if package is None:
            continue
        license_value = package.get("license")
        if isinstance(license_value, dict) and license_value.get("workspace"):
            license_value = workspace_license
        license_file = package.get("license-file")
        if isinstance(license_file, dict) and license_file.get("workspace"):
            license_file = workspace_license_file
        crates[path] = {"license": license_value, "license-file": license_file}
        names[path] = package.get("name")
        if isinstance(license_file, str):
            base_dir = "" if package["license-file"] != license_file else os.path.dirname(path)
            target = os.path.normpath(os.path.join(base_dir, license_file))
            referenced[path] = (target, files.get(target))
    license_files = {
        path: blob
        for path, blob in files.items()
        if LICENSE_FILE_RE.match(os.path.basename(path))
        and (not path.startswith(CORPUS_NOTICES) or path in {t for t, _ in referenced.values()})
    }
    return {
        "crates": crates,
        "names": names,
        "referenced": referenced,
        "license_files": license_files,
    }


def moved_crates(base, head):
    removed = [p for p in base["crates"] if p not in head["crates"]]
    added = [p for p in head["crates"] if p not in base["crates"]]
    moves = []
    for old in removed:
        name = base["names"][old]
        sources = [p for p in removed if base["names"][p] == name]
        targets = [p for p in added if head["names"][p] == name]
        if len(sources) != 1 or len(targets) != 1:
            continue
        new = targets[0]
        if (
            os.path.dirname(old)
            and os.path.dirname(new)
            and base["crates"][old] == head["crates"][new]
            and base["referenced"].get(old, (None, None))[1]
            == head["referenced"].get(new, (None, None))[1]
        ):
            moves.append((old, new))
    return moves


def moved_paths(base, head):
    moved = set()
    for old, new in moved_crates(base, head):
        moved.update((old, new))
        prefix = os.path.dirname(old) + "/"
        for path, blob in base["license_files"].items():
            if not path.startswith(prefix) or path in head["license_files"]:
                continue
            target = f"{os.path.dirname(new)}/{path[len(prefix):]}"
            if target not in base["license_files"] and head["license_files"].get(target) == blob:
                moved.update((path, target))
    return moved


def copies_root_license_into_new_crate(base, head, path):
    manifest = os.path.join(os.path.dirname(path), "Cargo.toml")
    return (
        manifest in head["crates"]
        and manifest not in base["crates"]
        and base["license_files"].get(os.path.basename(path)) == head["license_files"][path]
    )


def diff_snapshots(base, head):
    problems = []
    moved = moved_paths(base, head)
    for path in sorted((set(base["crates"]) | set(head["crates"])) - moved):
        before = base["crates"].get(path)
        after = head["crates"].get(path)
        if before == after:
            continue
        if before is None:
            known = {c["license"] for c in base["crates"].values()}
            if after["license"] not in known or after["license-file"] is not None:
                problems.append(f"{path}: new crate with license {after['license']!r}")
        elif after is None:
            problems.append(f"{path}: crate removed (was {before['license']!r})")
        else:
            for key in ("license", "license-file"):
                if before[key] != after[key]:
                    problems.append(
                        f"{path}: {key} changed from {before[key]!r} to {after[key]!r}"
                    )
    for path in sorted((set(base["license_files"]) | set(head["license_files"])) - moved):
        before = base["license_files"].get(path)
        after = head["license_files"].get(path)
        if before == after:
            continue
        if before is None:
            if not copies_root_license_into_new_crate(base, head, path):
                problems.append(f"{path}: license file added")
        elif after is None:
            problems.append(f"{path}: license file removed")
        else:
            problems.append(f"{path}: license file content changed")
    return problems


def justification_files(repo, base, head):
    changed = git(
        repo, "diff", "--name-only", "--diff-filter=AM", f"{base}", head
    ).stdout.splitlines()
    return [
        path
        for path in changed
        if fnmatch.fnmatch(path, JUSTIFICATION_GLOB)
        and read_blob(repo, head, path).strip()
    ]


def default_base(repo, head):
    for start in (f"{head}^", head):
        tag = git(
            repo, "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", start, check=False
        )
        if tag.returncode == 0 and tag.stdout.strip():
            return tag.stdout.strip()
    for candidate in ("origin/main", "main"):
        if git(repo, "rev-parse", "--verify", "--quiet", candidate, check=False).returncode == 0:
            base = git(repo, "merge-base", candidate, head, check=False)
            if base.returncode == 0 and base.stdout.strip():
                return base.stdout.strip()
    raise RuntimeError("no release tag and no main branch to compare against")


def check(repo, base, head):
    problems = diff_snapshots(snapshot(repo, base), snapshot(repo, head))
    if not problems:
        return True, [f"license metadata identical to {base}"]
    justified = justification_files(repo, base, head)
    if justified:
        return True, [f"license changes justified by {', '.join(justified)}"] + problems
    return False, problems + [
        f"add a non-empty {JUSTIFICATION_GLOB} explaining the change to pass this check"
    ]


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default=".")
    parser.add_argument("--base")
    parser.add_argument("--head", default="HEAD")
    args = parser.parse_args(argv)
    if args.base == "":
        parser.error("--base must not be empty")
    base = args.base or default_base(args.repo, args.head)
    ok, lines = check(args.repo, base, args.head)
    for line in lines:
        print(line)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
