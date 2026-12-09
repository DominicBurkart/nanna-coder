import ctypes
import hashlib
import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path

import archive
import container
import proxy
import transcript

CLIENT_TIMEOUT_SECONDS = 300
METADATA_TIMEOUT_SECONDS = 10
CONNECT_WAIT_SECONDS = 600
STDERR_TAIL_BYTES = 1 << 16
PR_SET_PDEATHSIG = 1
NO_RECORD_EXIT = 70


def option(argv, name):
    for index, item in enumerate(argv):
        if item == name and index + 1 < len(argv):
            return argv[index + 1]
        if item.startswith(name + "="):
            return item.split("=", 1)[1]
    return None


def with_ollama_url(argv, url):
    out, replaced, index = [], False, 0
    while index < len(argv):
        item = argv[index]
        if item in (
            "--prompt",
            "-p",
            "--model",
            "-m",
            "--work-dir",
            "--output-json",
            "--transcript-jsonl",
        ):
            out += argv[index : index + 2]
            index += 2
            continue
        if item == "--ollama-url" and index + 1 < len(argv):
            out += [item, url]
            replaced = True
            index += 2
            continue
        if item.startswith("--ollama-url="):
            out.append(f"--ollama-url={url}")
            replaced = True
        else:
            out.append(item)
        index += 1
    return out if replaced else out + ["--ollama-url", url]


def with_option(argv, name, value):
    out, index = [], 0
    while index < len(argv):
        item = argv[index]
        if item == name and index + 1 < len(argv):
            out += [item, value]
            index += 2
            continue
        out.append(f"{name}={value}" if item.startswith(name + "=") else item)
        index += 1
    return out


def connect_wait(argv):
    off = option(argv, "--model-connection-retries") == "0"
    return 0 if off else CONNECT_WAIT_SECONDS


def head_of(work_dir):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    try:
        result = subprocess.run(
            ["git", "-C", work_dir, "rev-parse", "--verify", "HEAD"],
            capture_output=True,
            text=True,
            env=env,
            timeout=30,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return result.stdout.strip() if result.returncode == 0 else None


def prompt_forms(row):
    statement = row["problem_statement"]
    hints = row.get("hints_text")
    return (statement, f"{statement}\n\nHints:\n{hints}") if hints else (statement,)


def identify(dataset, prompt, work_dir):
    matches = []
    with open(dataset, encoding="utf-8") as handle:
        for line in handle:
            if line.strip():
                row = json.loads(line)
                if prompt in prompt_forms(row):
                    matches.append((row["instance_id"], row.get("base_commit")))
    head = head_of(work_dir) if work_dir else None
    if len(matches) > 1:
        matches = [m for m in matches if m[1] == head]
    if len(matches) == 1:
        return matches[0][0], head
    digest = hashlib.sha256(prompt.encode("utf-8", "surrogateescape")).hexdigest()
    return f"{archive.UNIDENTIFIED}{digest[:12]}", head


def query(upstream, path, body=None):
    parsed = urllib.parse.urlsplit(upstream)
    base = parsed.path.rstrip("/").removesuffix("/v1")
    url = urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, base + path, "", ""))
    data = None if body is None else json.dumps(body).encode()
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, data=data, timeout=METADATA_TIMEOUT_SECONDS) as reply:
            return json.load(reply)
    except (OSError, ValueError) as error:
        return {"unavailable": str(error)}


def named(listing, model):
    wanted = {model, f"{model}:latest"}
    for entry in listing.get("models") or []:
        if entry.get("name") in wanted or entry.get("model") in wanted:
            return entry
    return {}


def model_facts(upstream, model, parameters=True):
    shown = query(upstream, "/api/show", {"model": model}) if parameters else {}
    return {
        "model_digest": named(query(upstream, "/api/tags"), model).get("digest"),
        "ollama_version": query(upstream, "/api/version").get("version"),
        "model_parameters": shown.get("parameters"),
    }


def die_with_parent(parent):
    libc = ctypes.CDLL(None, use_errno=True)

    def apply():
        if libc.prctl(PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0) != 0:
            os._exit(127)
        if os.getppid() != parent:
            os._exit(127)

    return apply


def tee(source, copy, sink):
    while data := source.read1(65536):
        if copy:
            try:
                copy.write(data)
                copy.flush()
            except OSError as error:
                proxy.warn(f"could not record agent output: {error}")
                copy = None
        if sink:
            try:
                sink.write(data)
                sink.flush()
            except (OSError, ValueError):
                sink = None


def tail(path):
    with open(path, "rb") as handle:
        handle.seek(max(0, path.stat().st_size - STDERR_TAIL_BYTES))
        return handle.read().decode("utf-8", "replace")


def keep_mirroring(mirror, done):
    while not done.wait(0.5):
        copy_transcript(mirror)


def copy_transcript(mirror):
    try:
        mirror.update()
    except OSError as error:
        proxy.warn(f"could not record the agent transcript: {error}")


def container_failed(attempt, error, began):
    proxy.warn(f"the container could not run the agent: {error}")
    finish = {
        "exit_code": None,
        "terminal_reason": "container_failed",
        "infrastructure_failure": True,
        "signals_received": [],
        "wall_s": round(time.monotonic() - began, 3),
        "finished_at": time.time(),
        "context_length": None,
        "error": str(error),
    }
    archive.write_new(attempt, "finish.json", archive.json_bytes(finish))
    return NO_RECORD_EXIT


def close(sandbox):
    try:
        sandbox.close()
    except OSError as error:
        proxy.warn(f"could not remove the container; run `record.py recover`: {error}")


def record_run(config, argv):
    real = config["real_bin"]
    prompt = option(argv, "--prompt") or option(argv, "-p") or ""
    model = option(argv, "--model") or option(argv, "-m") or ""
    work_dir = option(argv, "--work-dir")
    output = option(argv, "--output-json")
    upstream = option(argv, "--ollama-url") or config["upstream"]
    binary = archive.file_sha256(real)
    if binary != config.get("binary_sha256", binary):
        raise ValueError(f"{real} changed since prepare; prepare a new shim")
    settings = config["container"]
    try:
        for name in container.recover(settings, config["scenario_dir"]):
            proxy.warn(f"removed a leftover of an earlier attempt: {name}")
    except OSError as error:
        proxy.warn(f"could not look for leftovers of earlier attempts: {error}")
    instance, head = identify(config["dataset"], prompt, work_dir)
    attempt = archive.new_attempt(Path(config["scenario_dir"]) / instance)
    log = transcript.EventLog(attempt / "transcript.jsonl")
    max_iterations = option(argv, "--max-iterations")
    model_timeout = option(argv, "--model-timeout-secs")
    retries = config.get("chat_retry") or {}
    server = proxy.RecordingProxy(
        upstream,
        log,
        connect_wait=connect_wait(argv),
        retry_pauses=retries.get("pauses_s", ()),
        retry_window=retries.get("window_s", proxy.CHAT_RETRY_WINDOW_SECONDS),
        request_limit=int(model_timeout or CLIENT_TIMEOUT_SECONDS),
        chat_options=config.get("chat_options"),
    )
    requested = option(argv, "--transcript-jsonl")
    contract = model_timeout is not None or requested is not None
    passed = argv
    if output is not None:
        report_path = f"{container.IO}/{container.REPORT_NAME}"
        passed = with_option(passed, "--output-json", report_path)
    if requested is not None:
        agent_log = attempt / "agent_transcript.jsonl"
        inside = f"{container.IO}/{container.TRANSCRIPT_NAME}"
        passed = with_option(passed, "--transcript-jsonl", inside)
    sandbox = container.Sandbox(settings, attempt, work_dir)
    started = time.time()
    start = {
        "instance_id": instance,
        "run_manifest": config.get("run_manifest"),
        "started_at": started,
        "argv": argv,
        "model": model,
        "upstream": upstream,
        "work_dir_head": head,
        "real_bin": real,
        "binary_sha256": binary,
        "container": {"image_id": sandbox.image_id, "name": sandbox.name},
        "limits": {
            "max_iterations": int(max_iterations) if max_iterations else None,
            "runner_timeout_secs": config.get("runner_timeout_secs"),
            "client_request_timeout_secs": int(
                model_timeout or CLIENT_TIMEOUT_SECONDS
            ),
        },
        **model_facts(upstream, model),
    }
    archive.write_new(attempt, "attempt.json", archive.json_bytes(start))
    began = time.monotonic()
    try:
        sandbox.open(real, binary)
    except OSError as error:
        close(sandbox)
        return container_failed(attempt, error, began)
    command = sandbox.command(
        with_ollama_url(passed, container.PLACEHOLDER), os.environ
    )
    with open(attempt / "stdout.log", "xb") as out, open(
        attempt / "stderr.log", "xb"
    ) as err:
        child = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            preexec_fn=die_with_parent(os.getpid()),
        )
        received = []

        def relay(number, _frame):
            received.append(signal.Signals(number).name)
            child.send_signal(number)

        for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(number, relay)
        server.start()
        bridge = sandbox.bridge(server.address)
        mirror, done = sandbox.mirror(), threading.Event()
        follower = None
        if requested is not None:
            follower = threading.Thread(
                target=keep_mirroring, args=(mirror, done), daemon=True
            )
            follower.start()
        pumps = [
            threading.Thread(target=tee, args=(child.stdout, out, sys.stdout.buffer)),
            threading.Thread(target=tee, args=(child.stderr, err, sys.stderr.buffer)),
        ]
        for pump in pumps:
            pump.daemon = True
            pump.start()
        engine_code = child.wait()
        for pump in pumps:
            pump.join(10)
        bridge.stop()
        done.set()
        if follower:
            follower.join()
            copy_transcript(mirror)
        code = sandbox.exit_code()
        report = sandbox.report()
        server.stop()
    close(sandbox)
    if code is None:
        return container_failed(
            attempt, f"engine exit {engine_code}, no exit status", began
        )
    if report is not None and output:
        try:
            Path(output).write_bytes(report)
        except OSError as error:
            proxy.warn(f"could not deliver the agent report: {error}")
    if requested is not None and agent_log.is_file():
        try:
            Path(requested).write_bytes(agent_log.read_bytes())
        except OSError as error:
            proxy.warn(f"could not deliver the agent transcript: {error}")
    try:
        record_finish(
            attempt, upstream, model, output, code, received, began, contract
        )
    except OSError as error:
        proxy.warn(f"could not record the end of this run: {error}")
    return code


def record_finish(
    attempt, upstream, model, output, code, received, began, contract
):
    report = None
    if output and Path(output).is_file():
        data = Path(output).read_bytes()
        archive.write_new(attempt, "agent_report.json", data)
        try:
            report = json.loads(data)
        except ValueError:
            report = None
    loaded = named(query(upstream, "/api/ps"), model)
    finish = {
        "exit_code": code,
        "terminal_reason": archive.classify_exit(
            code, tail(attempt / "stderr.log"), report, contract
        ),
        "infrastructure_failure": archive.infrastructure_failure(report, contract),
        "signals_received": received,
        "wall_s": round(time.monotonic() - began, 3),
        "finished_at": time.time(),
        "context_length": loaded.get("context_length"),
    }
    archive.write_new(attempt, "finish.json", archive.json_bytes(finish))


def run(config_path, argv):
    config = json.loads(Path(config_path).read_bytes())
    if not (config.get("container") or {}).get("image_id"):
        proxy.warn("containerisation is off; the agent is not run on the host")
        return NO_RECORD_EXIT
    try:
        if argv[:1] != ["agent"] or (
            option(argv, "--prompt") is None and option(argv, "-p") is None
        ):
            code = container.invoke(
                config["container"],
                config["real_bin"],
                argv,
                os.environ,
            )[0]
        else:
            code = record_run(config, argv)
    except (OSError, ValueError, KeyError) as error:
        print(f"swebench-record: cannot record this run: {error}", file=sys.stderr)
        return NO_RECORD_EXIT
    if code < 0:
        if -code not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(-code, signal.SIG_DFL)
        os.kill(os.getpid(), -code)
    return code
