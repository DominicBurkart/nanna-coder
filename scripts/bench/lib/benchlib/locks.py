import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from . import settings

REGISTRY = "docker.io"


class LockMismatch(Exception):
    pass


def skopeo_digest(reference):
    result = subprocess.run(
        ["skopeo", "inspect", "--no-tags", "--format", "{{.Digest}}", f"docker://{reference}"],
        capture_output=True, text=True, timeout=300,
    )
    if result.returncode != 0 or not result.stdout.strip().startswith("sha256:"):
        raise LockMismatch(f"cannot resolve {reference}: {result.stderr.strip()}")
    return result.stdout.strip()


def resolve_scoring(keys, resolver=skopeo_digest, workers=8):
    keys = sorted(keys)
    with ThreadPoolExecutor(workers) as pool:
        digests = list(pool.map(lambda key: resolver(f"{REGISTRY}/{key}"), keys))
    return dict(zip(keys, digests))


def build(pins, instance_ids, scoring, requirements_sha256, dataset_sha256=None):
    return {
        "builder_image": pins["builder"]["image"],
        "agent_base": pins["agent_base"],
        "ollama_images": {k: v["image"] for k, v in pins["ollama"].items()},
        "model": pins["model"],
        "dataset": {**pins["dataset"], "instances": len(instance_ids), "sha256": dataset_sha256},
        "scorer": pins["scorer"],
        "python": pins["python"],
        "requirements_lock_sha256": requirements_sha256,
        "scoring_images": scoring,
    }


def write_or_compare(path, fresh):
    path = Path(path)
    if not path.exists():
        settings.write_json(path, fresh)
        return "new"
    old = settings.read_json(path)
    changed = settings.differences(old, fresh)
    if changed:
        shown = changed[:20]
        extra = len(changed) - len(shown)
        raise LockMismatch(
            "refusing to resume: pinned artifacts differ from locks.json:\n  "
            + "\n  ".join(shown)
            + (f"\n  and {extra} more" if extra > 0 else "")
        )
    return "same"


def scoring_ref(key, locks):
    return f"{REGISTRY}/{key}@{locks['scoring_images'][key]}"
