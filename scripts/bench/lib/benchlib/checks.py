import os
import re
import shutil
import subprocess
from pathlib import Path

SHA = re.compile(r"^[0-9a-f]{40}$")
MIN_FREE_BYTES = 60 * 10**9
METADATA_LIMIT = 92.0
MIN_UNALLOCATED = 2 * 2**30
UNITS = {"B": 1, "KiB": 2**10, "MiB": 2**20, "GiB": 2**30, "TiB": 2**40}


class CheckError(Exception):
    pass


def scrubbed_env():
    return {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}


def git(repo, *args, check=True):
    result = subprocess.run(
        ["git", "-C", str(repo), *args], capture_output=True, text=True, env=scrubbed_env(), timeout=300
    )
    if check and result.returncode != 0:
        raise CheckError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result


def check_commit(repo, commit, remote_ref="origin/main", fetch=True):
    if not SHA.match(commit or ""):
        raise CheckError(
            f"the commit must be a full 40-digit lowercase hex SHA, got {commit!r}: tags and branch names are refused"
        )
    top = git(repo, "rev-parse", "--show-toplevel").stdout.strip()
    head = git(repo, "rev-parse", "HEAD").stdout.strip()
    if head != commit:
        raise CheckError(
            f"the script runs from a checkout at {head}, not at {commit}: check out exactly the commit to benchmark"
        )
    dirty = git(repo, "status", "--porcelain", "--untracked-files=all").stdout.strip()
    if dirty:
        raise CheckError("the checkout is not clean:\n" + dirty[:2000])
    if git(repo, "diff", "--quiet", commit, "--", "scripts/bench", check=False).returncode != 0:
        raise CheckError("scripts/bench differs from the commit being benchmarked")
    if fetch:
        remote, _, branch = remote_ref.partition("/")
        git(repo, "fetch", "--quiet", remote, branch)
    tip = git(repo, "rev-parse", "--verify", "--quiet", remote_ref, check=False).stdout.strip()
    if not tip:
        raise CheckError(f"{remote_ref} does not exist in this checkout")
    if git(repo, "merge-base", "--is-ancestor", commit, tip, check=False).returncode != 0:
        raise CheckError(f"{commit} is not an ancestor of {remote_ref} ({tip})")
    return {"toplevel": top, "origin_main": tip, "commit": commit}


def parse_size(text):
    number, unit = re.match(r"([\d.]+)\s*([A-Za-z]+)", text).groups()
    return float(number) * UNITS[unit]


def parse_btrfs(text):
    found = {}
    match = re.search(r"Device unallocated:\s*([\d.]+\s*\w+)", text)
    if match:
        found["unallocated"] = parse_size(match.group(1))
    match = re.search(r"Metadata,\w+: Size:([\d.]+\w+), Used:([\d.]+\w+) \(([\d.]+)%\)", text)
    if match:
        found["metadata_percent"] = float(match.group(3))
    return found


def check_disk(path, btrfs_text=None, free_bytes=None):
    path = Path(path)
    probe = path
    while not probe.exists():
        probe = probe.parent
    free = shutil.disk_usage(probe).free if free_bytes is None else free_bytes
    if free < MIN_FREE_BYTES:
        raise CheckError(f"only {free / 1e9:.0f} GB are free under {probe}, at least {MIN_FREE_BYTES / 1e9:.0f} GB are needed")
    if btrfs_text is None:
        if shutil.which("btrfs") is None:
            return free
        stat = subprocess.run(["stat", "-f", "-c", "%T", str(probe)], capture_output=True, text=True)
        if stat.stdout.strip() != "btrfs":
            return free
        result = subprocess.run(["btrfs", "filesystem", "usage", str(probe)], capture_output=True, text=True)
        btrfs_text = result.stdout
    facts = parse_btrfs(btrfs_text)
    if (
        facts.get("metadata_percent", 0) > METADATA_LIMIT
        and facts.get("unallocated", MIN_UNALLOCATED) < MIN_UNALLOCATED
    ):
        raise CheckError("btrfs metadata is above 92% with less than 2 GiB unallocated: unpacking images could exhaust it")
    return free


def check_tools(names=("git", "podman", "skopeo", "uv", "flock", "systemd-run", "systemctl", "python3", "bc")):
    missing = [n for n in names if shutil.which(n) is None]
    if missing:
        raise CheckError(f"missing tools: {', '.join(missing)}")
