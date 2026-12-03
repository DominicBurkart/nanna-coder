import hashlib
import shutil
import subprocess
from pathlib import Path

from .engine import EngineError

BINARIES = ("nanna", "harness-score")
SCRIPT = (
    "set -eu; cd /src; "
    "cargo build --release --locked -p harness --bin nanna; "
    "cargo build --release --locked -p harness --features eval-runner --bin harness-score; "
    "cp /target/release/nanna /target/release/harness-score /out/; "
    "sha256sum /out/nanna /out/harness-score"
)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def hashes(directory):
    return {name: sha256(Path(directory) / name) for name in BINARIES}


def export_source(repo, commit, destination):
    destination = Path(destination)
    archive = subprocess.run(
        ["git", "-C", str(repo), "archive", "--format=tar", commit], capture_output=True, check=True
    ).stdout
    destination.write_bytes(archive)
    return hashlib.sha256(archive).hexdigest()


def cargo_jobs(plan):
    return max(1, int(plan.cpus))


def build_command(engine, names, builder, slice_name, jobs):
    return [
        "run", "--rm", "--name", names["builder"], f"--cgroup-parent={slice_name}", "--pull=never",
        "-v", f"{names['src']}:/src", "-v", f"{names['target']}:/target", "-v", f"{names['out']}:/out",
        "-e", "CARGO_TARGET_DIR=/target", "-e", f"CARGO_BUILD_JOBS={jobs}", "-e", "CARGO_INCREMENTAL=0",
        "-e", "CARGO_PROFILE_RELEASE_DEBUG=0", "-e", "CARGO_HOME=/target/cargo-home",
        builder, "sh", "-c", SCRIPT,
    ]


def build(engine, repo, commit, plan, pins, run_dir, slice_name, logs, names):
    run_dir = Path(run_dir)
    bin_dir = run_dir / "bin"
    bin_dir.mkdir(exist_ok=True)
    builder = pins["builder"]["image"]
    if not engine.image_exists(builder):
        engine.run("pull", "-q", builder, timeout=3600)
    tar = run_dir / "tmp" / "source.tar"
    source_sha = export_source(repo, commit, tar)
    for kind in ("src", "target", "out"):
        engine.run("volume", "rm", "-f", names[kind], check=False)
        engine.run("volume", "create", names[kind])
    engine.run("volume", "import", names["src"], str(tar))
    command = build_command(engine, names, builder, slice_name, cargo_jobs(plan))
    with open(Path(logs) / "build.log", "wb") as log:
        result = subprocess.run(
            ["podman", *command], env=engine.environment(), stdout=log, stderr=subprocess.STDOUT, timeout=6 * 3600
        )
    if result.returncode != 0:
        raise EngineError(f"the build failed, see {Path(logs) / 'build.log'}")
    mount = Path(engine.run("volume", "inspect", "--format", "{{.Mountpoint}}", names["out"]).stdout.strip())
    for name in BINARIES:
        shutil.copyfile(mount / name, bin_dir / name)
        (bin_dir / name).chmod(0o755)
    found = hashes(bin_dir)
    (Path(logs) / "binaries.sha256").write_text("".join(f"{h}  bin/{n}\n" for n, h in sorted(found.items())))
    for kind in ("src", "target", "out"):
        engine.run("volume", "rm", "-f", names[kind], check=False)
    tar.unlink(missing_ok=True)
    return {"binaries_sha256": found, "source_tar_sha256": source_sha, "builder": builder}


def adopt_prebuilt(source, run_dir, logs):
    bin_dir = Path(run_dir) / "bin"
    bin_dir.mkdir(exist_ok=True)
    for name in BINARIES:
        shutil.copyfile(Path(source) / name, bin_dir / name)
        (bin_dir / name).chmod(0o755)
    found = hashes(bin_dir)
    (Path(logs) / "binaries.sha256").write_text("".join(f"{h}  bin/{n}\n" for n, h in sorted(found.items())))
    return {"binaries_sha256": found, "prebuilt": True}


def check_unchanged(recorded, run_dir):
    found = hashes(Path(run_dir) / "bin")
    if found != recorded:
        raise EngineError(f"the binaries changed since they were built: {found} != {recorded}")
