import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

from . import build, locks, modelserver, runenv, settings
from .engine import Engine, EngineError

LIB = runenv.LIB


def bash(run_dir, script, check=True, timeout=None, extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["BENCH_RUN_DIR"] = str(run_dir)
    exports = "".join(f"export {k}={shlex.quote(str(v))}; " for k, v in (extra or {}).items())
    result = subprocess.run(
        ["bash", "-c", f'set -euo pipefail; . "$BENCH_RUN_DIR/run.env"; {exports}{script}'],
        env=env, cwd=run_dir, timeout=timeout, capture_output=True, text=True,
    )
    if check and result.returncode != 0:
        raise EngineError(
            f"{script[:80]} failed ({result.returncode}): {result.stderr.strip()[-2000:]} {result.stdout.strip()[-2000:]}"
        )
    return result


def stream(run_dir, command, log, extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["BENCH_RUN_DIR"] = str(run_dir)
    env.update(extra or {})
    with open(log, "ab") as handle:
        process = subprocess.Popen(command, env=env, cwd=run_dir, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        for line in process.stdout:
            handle.write(line)
            handle.flush()
            sys.stdout.write(line.decode("utf-8", "replace"))
            sys.stdout.flush()
        return process.wait()


def stage_done(run_dir, name):
    return name in settings.read_json(Path(run_dir) / "run.json").get("stages", {})


def mark(run_dir, name, info=None):
    record = settings.read_json(Path(run_dir) / "run.json")
    record.setdefault("stages", {})[name] = info or {}
    settings.write_json(Path(run_dir) / "run.json", record)


def note(message):
    print(f"bench: {message}", flush=True)


def prepare_engine(config, engine):
    engine.write_config()
    runenv.write(config, engine, config.get("model_url") or "http://127.0.0.1:1", config["constants"])
    if engine.info_graphroot() != f"{engine.store}/root":
        raise EngineError(f"podman did not select the bench store {engine.store}/root")
    bash(config["run_dir"], 'setsid -w "$SC/service.sh" start >&2')


def lock_scoring(config, engine, pins):
    run = Path(config["run_dir"])
    keys = [k.strip() for k in (run / "s" / "image_manifest.txt").read_text().splitlines() if k.strip()]
    if config.get("selftest_images"):
        keys = sorted(set(keys) | set(config["selftest_images"]))
    existing = run / "locks.json"
    resolver = locks.skopeo_digest
    reuse = {}
    if existing.exists():
        reuse = settings.read_json(existing).get("scoring_images", {})
    fresh = {k: reuse[k] for k in keys if k in reuse}
    missing = [k for k in keys if k not in fresh]
    fresh.update(locks.resolve_scoring(missing, resolver) if missing else {})
    if existing.exists():
        again = locks.resolve_scoring(list(fresh), resolver)
        scoring = again
    else:
        scoring = fresh
    requirements = build.sha256(LIB / "scorer" / "requirements.lock")
    dataset = build.sha256(run / "s" / "data" / "swebench_lite_test.jsonl") if config["bench"] == "lite" else None
    document = locks.build(pins, keys, scoring, requirements, dataset)
    return locks.write_or_compare(existing, document)


def provision_scorer(config):
    run = config["run_dir"]
    bash(run, 'mkdir -p "$ROOT"; MANIFEST="$MANIFEST" "$SC/setup.sh" > logs/setup.log 2>&1', timeout=7200)
    dataset = Path(run) / "data" / "lite.jsonl"
    dataset.parent.mkdir(exist_ok=True)
    if not dataset.exists():
        bash(
            run,
            'python3 -I "$REC/manifests.py" subset --manifest "$MANIFEST" '
            '--dataset "$ROOT/data/swebench_lite_test.jsonl" --out data/lite.jsonl',
        )


def build_agent_image(config, engine, pins):
    run = Path(config["run_dir"])
    containerfile = (LIB / "record" / "image" / "Containerfile").read_text()
    if pins["agent_base"] not in containerfile:
        raise EngineError("the agent Containerfile is not built on the pinned base image")
    iid = run / "logs" / "agent-image"
    if iid.exists() and engine.image_exists(iid.read_text().strip()):
        return iid.read_text().strip()
    engine.run("build", "-q", "-t", f"localhost/nannabench-agent:{config['commit'][:12]}", "--iidfile", str(iid),
               str(LIB / "record" / "image"), timeout=3600)
    return iid.read_text().strip()


def prepare_shim(config, engine, image_id, params):
    run = Path(config["run_dir"])
    if (run / "shim" / "config.json").exists():
        return
    options = " ".join(f"--chat-option {shlex.quote(json.dumps(k) + ': ' + json.dumps(v))}" for k, v in params.chat_options().items())
    script = (
        'setsid -w "$SC/service.sh" start >&2; '
        'python3 -I "$REC/record.py" prepare --out "$RUN/shim" --real-bin "$RUN/bin/nanna" '
        f'--image "{image_id}" --no-model-parameters '
        '--podman "podman --remote --url unix://$SOCK" '
        f'--commit {config["commit"]} --bench swe-bench-lite --scenario nanna__bench '
        '--model "$MODEL" --upstream "$URL" --dataset "$RUN/data/lite.jsonl" '
        '--dataset-id SWE-bench/SWE-bench_Lite '
        f'--dataset-revision {config["dataset_revision"]} '
        '--runner-timeout-secs "$BENCH_TIMEOUT_SECS" --root "$RUN/archive" '
        '--cgroup-parent "$BENCH_CGROUP_PARENT" '
        f'{options} | tee logs/prepare.log; '
        "sed -n 's/^run directory: //p' logs/prepare.log > run-dir"
    )
    bash(config["run_dir"], script, timeout=3600)


def inside(config_path):
    config = settings.read_json(config_path)
    run = Path(config["run_dir"])
    pins = config["pins"]
    params_env = config["params"]
    from . import limits

    params = limits.parse_params(
        {"BENCH_CPU_PERCENT": str(params_env["cpu_percent"]), "BENCH_MEM_PERCENT": str(params_env["mem_percent"]),
         "BENCH_SEED": "" if params_env["seed"] is None else str(params_env["seed"]),
         "BENCH_THREADS": "" if params_env["threads"] is None else str(params_env["threads"])}
    )
    engine = Engine(run, config["commit"])
    names = runenv.names_for(config["commit"])
    (run / "logs").mkdir(exist_ok=True)
    prepare_engine(config, engine)
    note("scorer environment and dataset")
    provision_scorer(config)
    note("locking image digests")
    lock_state = lock_scoring(config, engine, pins)
    note(f"locks.json {lock_state}")
    record = settings.read_json(run / "run.json")
    if config.get("prebuilt"):
        info = build.adopt_prebuilt(config["prebuilt"], run, run / "logs")
    elif "binaries" in record:
        build.check_unchanged(record["binaries"]["binaries_sha256"], run)
        info = record["binaries"]
    else:
        note("building nanna and harness-score in the pinned builder")
        info = build.build(engine, config["repo"], config["commit"], plan_of(config), pins, run,
                           config["slice"], run / "logs", names)
    settings.update(run, binaries=info)
    image_id = build_agent_image(config, engine, pins)
    settings.update(run, agent_image=image_id)
    if config.get("fake_model_url"):
        url = config["fake_model_url"]
        from .engine import check_url

        check_url(url)
        settings.update(run, model_server={"external_test_server": url})
    else:
        port = record.get("model_port") or modelserver.free_port()
        settings.update(run, model_port=port)
        gpu = config["gpu"]
        found = modelserver.start(engine, pins, names, config["slice"], gpu, config["constants"]["num_ctx"], run / "logs", port)
        url = found["url"]
        settings.update(run, model_server=found)

        modelserver.write_cgroup_file(run / "ollama.cgroup", Path(config["slice_directory"]), found["scope"])
    config["model_url"] = url
    runenv.write(config, engine, url, config["constants"])
    prepare_shim(config, engine, image_id, params)
    mark(run, "provisioned")
    note("running the instances")
    code = stream(run, [sys.executable, "-I", "-B", str(LIB / "scorer" / "sittings.py"), "--run-dir", str(run), "--lib", str(LIB)],
                  run / "logs" / "sittings.out")
    mark(run, "sittings", {"exit": code})
    if code != 0:
        return code
    note("scoring")
    for attempt in range(2):
        code = stream(run, [str(LIB / "sample.sh"), "score", str(LIB / "finalize.sh")], run / "logs" / "finalize.log")
        if code == 0:
            break
    mark(run, "finalized", {"exit": code})
    stream(run, [str(LIB / "ingest.sh")], run / "logs" / "ingest.log")
    code = stream(run, [str(LIB / "reports.sh")], run / "logs" / "reports.log")
    mark(run, "reports", {"exit": code})
    bash(run, '"$SC/service.sh" stop', check=False)
    return code


def plan_of(config):
    from . import limits

    p = config["params"]
    params = limits.Params(
        cpu_percent=limits.percent(p["cpu_percent"], "cpu"), mem_percent=limits.percent(p["mem_percent"], "mem")
    )
    return limits.make_plan(params, config["logical_cpus"], config["mem_total_bytes"])


def inside_selftest(config_path):
    from . import selftest

    config = settings.read_json(config_path)
    run = Path(config["run_dir"])
    engine = Engine(run, config["commit"])
    (run / "logs").mkdir(exist_ok=True)
    prepare_engine(config, engine)
    ids = " ".join(selftest.CONTROL_INSTANCES)
    note("controls: gold, wrong, unappliable and empty patches on " + ids)
    bash(run, f'INSTANCES="{ids}" "$SC/setup.sh" > logs/setup.log 2>&1', timeout=7200)
    config["selftest_images"] = []
    lock_scoring(config, engine, config["pins"])
    bash(run, '"$SC/pull_images.sh" 2>&1 | tee logs/pull.log', timeout=6 * 3600)
    result = bash(run, f'INSTANCES="{ids}" "$SC/run_proof.sh" selftest 2>&1 | tee logs/controls.log', check=False, timeout=6 * 3600)
    controls = selftest.judge_controls(result.returncode, result.stdout)
    note("spoof tripwire on " + selftest.SPOOF_INSTANCE)
    verified = {"BENCH": "verified", "INSTANCES": selftest.SPOOF_INSTANCE}
    bash(run, '"$SC/setup.sh" > logs/setup-spoof.log 2>&1', timeout=7200, extra=verified)
    extra_keys = [k.strip() for k in (run / "s" / "image_manifest.txt").read_text().splitlines() if k.strip()]
    config["selftest_images"] = extra_keys
    lock_scoring_extra(run, extra_keys)
    bash(run, '"$SC/pull_images.sh" 2>&1 | tee -a logs/pull.log', timeout=6 * 3600, extra=verified)
    spoof = bash(run, '"$SC/run_spoofs.sh" selftest 2>&1 | tee logs/spoofs.log', check=False, timeout=6 * 3600, extra=verified)
    rows, problems = selftest.judge_spoofs(selftest.parse_spoofs(spoof.stdout))
    if spoof.returncode != 0:
        problems.append(f"the spoof runs exited {spoof.returncode}")
    final = selftest.report(controls, rows, problems, selftest.CONTROL_INSTANCES, selftest.SPOOF_INSTANCE)
    settings.write_json(run / "selftest.json", final)
    bash(run, '"$SC/service.sh" stop', check=False)
    return 0 if final["passed"] else 1


def lock_scoring_extra(run, keys):
    path = Path(run) / "locks.json"
    document = settings.read_json(path)
    have = document["scoring_images"]
    missing = [k for k in keys if k not in have]
    if missing:
        have.update(locks.resolve_scoring(missing))
        settings.write_json(path, document)
