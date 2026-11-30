# SWE-bench Lite pilot runbook (50 instances)

Runs nanna on a local ollama `gemma4:e4b` over `scripts/swebench_record/manifests/lite-pilot-50.json`, records every attempt, samples resources, scores with `swebench` 5.0.2 on rootless podman and writes a failure report and the development KPIs.

On 2026-11-30 steps 1 to 5 were run on this host in `$HOME/.local/share/nanna-swebench/pilot-1`, with `--no-model-parameters` in step 5 and without the full image pull of step 3. The command blocks of steps 1, 4, 5, 6, 8 and 9 and `kpi-export.sh` were also run end to end with the built binaries, the real scorer and a fake model server on two instances: one reached the 200 turn limit and was resolved, one finished after 3 turns and was unresolved. Attempts were stopped by `SIGTERM` and `SIGINT` to `harness-score`, `SIGINT` to its process group, `SIGKILL` of `harness-score` and of its supervisor, a 45 s instance timeout, and a simulated reboot that also killed the podman service; none left a running agent and each kept its partial diff. A real reboot, a real model, the full pilot and the `watch` command of step 7 have not been run.

On 2026-11-29 `matplotlib` scoring was run on this host with `pull_images.sh`, `run_batch.sh` and the finalize adapter, called as `harness-score --finalize` calls it but not by `harness-score`: gold patches of matplotlib 18869 and 23964 and of pytest 7490 were resolved, a wrong patch for 18869 was unresolved, and `merge_reports.py`, `audit.py` and the report reader of `kpi.py` read the run directories.

## 0. Gate

Do not start until all of these hold:

- `harness-score` comes from a checkout holding #1198, #1204, #1203, #1208 and #1214.
- The pipeline commit records turn limits and runs the agent in a container: `$REC/turns.py` and `$REC/container.py` exist. `nanna` is never run on the host; the shim refuses without the image of step 2.
- `nanna` is built from `b181b70be679ebc0e3d6e851e0f0b5ddac083eb2` (`redesign/w6-cli`), follows the report schema 2 contract (`nanna agent --help` lists `--model-timeout-secs` and `--transcript-jsonl`) and sends the task to the model. `record.py prepare` (step 5) checks the last two and refuses otherwise.
- ollama answers on `http://localhost:11434` and `ollama list` shows `gemma4:e4b`.
- At least 160 GB is free to keep all 50 scoring images beside binaries and results. This is an estimate from images of about 3 GB each; shared layers make the real use smaller. Without the full pull of step 3, and with images removed after each batch, 100 GB is enough.
- About 20 GB of memory is available while a `matplotlib` instance is scored (the image is held in `/dev/shm`, see step 8). The agent needs no scoring image, so a `matplotlib` instance runs like any other; its image is only downloaded and loaded when it is scored.
- On btrfs, `btrfs filesystem usage /` shows free metadata or unallocated space. Unpacking images can exhaust metadata while `df` still shows free space.

Needs `git`, `cargo`, `uv`, `podman`, `skopeo`, `flock`, `curl`, `bc`, `python3` 3.10 or later, and Linux.

## 1. Paths

Everything durable is under `$PILOT`. Nothing goes to `/tmp` or a cargo target directory. Keep `$PILOT` short: `$ROOT` holds a Unix socket.

    mkdir -p "$HOME/.local/share/nanna-swebench/pilot-1"
    cd "$HOME/.local/share/nanna-swebench/pilot-1"
    mkdir -p bin cwd data tmp logs
    cat > pilot.env <<'EOF'
    export PILOT=$HOME/.local/share/nanna-swebench/pilot-1
    export SRC=$PILOT/src
    export AGENT_SRC=$PILOT/agent-src
    export ROOT=$PILOT/s
    export BENCH=lite
    export MANIFEST=$SRC/scripts/swebench_record/manifests/lite-pilot-50.json
    export REC=$SRC/scripts/swebench_record
    export SC=$SRC/scripts/swebench
    export MODEL=gemma4:e4b
    export URL=http://localhost:11434
    export RUNID=pilot-1
    export KPI=$SRC/scripts/swebench_kpi/kpi.py
    export KPI_DATASET=$HOME/.local/share/nanna-swebench/kpi-dataset
    export TMPDIR=$PILOT/tmp
    export NANNA_NUM_CTX=65536
    export PYTHONDONTWRITEBYTECODE=1
    for v in $(env | grep -o '^GIT_[A-Z0-9_]*'); do unset "$v"; done
    EOF
    . ./pilot.env

`NANNA_NUM_CTX` is recorded in the run and may not change between sittings.

`RUNID` names this run in the scorer directories and in the KPI dataset: use a new one for every run. `KPI_DATASET` lies outside `$PILOT` on purpose, so that every run on this host appends to the same time series.

    cat > sample.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    . "$(dirname "$(readlink -f "$0")")/pilot.env"
    kind=$1
    shift
    args=(--data "$PILOT/kpi" --run-id "$RUNID" --kind "$kind" --model "$MODEL"
        --ollama-url "$URL" --agent-bin "$PILOT/bin/nanna" --archive "$PILOT/state"
        --agent-container 'nanna-swe-*')
    [ ! -s "$PILOT/run-dir" ] || args+=(--archive "$(cat "$PILOT/run-dir")")
    exec python3 -I "$KPI" sit "${args[@]}" -- "$@"
    EOF
    chmod +x sample.sh

## 2. Sources and binaries

    git clone https://github.com/DominicBurkart/nanna-coder.git "$SRC"

Until the five pull requests are on `main`, combine their branches in this clone only:

    git -C "$SRC" switch -c pilot origin/main
    for b in fix/swebench-protocol fix/swebench-driver feat/swebench-record feat/swebench-scorer feat/swebench-kpi; do
        git -C "$SRC" merge --no-edit "origin/$b"
    done

Set `AGENT_COMMIT` to the commit of nanna under test (it may live on another branch) and build both binaries once:

    export AGENT_COMMIT=b181b70be679ebc0e3d6e851e0f0b5ddac083eb2
    git clone "$SRC" "$AGENT_SRC"
    git -C "$AGENT_SRC" remote set-url origin https://github.com/DominicBurkart/nanna-coder.git
    git -C "$AGENT_SRC" fetch origin
    git -C "$AGENT_SRC" checkout --detach "$AGENT_COMMIT"
    (cd "$SRC" && CARGO_TARGET_DIR="$PILOT/target-pipeline" cargo build --release --locked -p harness --features eval-runner --bin harness-score)
    cp "$PILOT/target-pipeline/release/harness-score" bin/
    (cd "$AGENT_SRC" && CARGO_TARGET_DIR="$PILOT/target-agent" cargo build --release --locked -p harness --bin nanna)
    cp "$PILOT/target-agent/release/nanna" bin/
    sha256sum bin/* | tee logs/binaries.sha256
    git -C "$SRC" rev-parse HEAD | tee logs/pipeline-commit
    podman build -t "localhost/nanna-swebench-agent:$RUNID" --iidfile logs/agent-image "$REC/image"

The last command builds the image every `nanna` invocation runs in (`$REC/README.md` describes the container). Its ID in `logs/agent-image` is what the run records and uses; the base is pinned by digest and must match the libraries of the host that built `nanna`.

Use the two target directories as written: checkouts that share one can link stale builds of each other.

Do not rebuild or replace anything in `bin/` or change `$SRC` during a run. `harness-score` refuses a resume whose binaries, dataset, model, limits or context size differ from `state/run.json`, and the recorder refuses a changed `nanna`.

## 3. Scorer, dataset and images

    "$SC/setup.sh"
    "$SC/service.sh" start
    BUDGET_BYTES=200000000000 MIN_FREE_BYTES=40000000000 ./sample.sh download "$SC/pull_images.sh"

The pull may be skipped: leave out the third command and score with `KEEP_IMAGES=0` in step 8, which pulls the images of each batch, scores them and removes them.

`setup.sh` downloads Lite at the pinned revision, checks its sha256 and lists the 50 images of the manifest in `$ROOT/image_manifest.txt`. Without `MANIFEST` it lists all 300. `pull_images.sh` skips images already present; its default 30 GB budget counts every `swebench` image in the podman store and is too small here. Two images took 362 s and 461 s to pull on this host, so allow most of a day. Re-run the command after a failure.

`matplotlib` images cannot be pulled into a rootless store whose user has 65536 subordinate ids. `pull_images.sh` downloads them instead into `~/.cache/nanna-swebench/oci` (`ISOLATED_CACHE`), about 8 GB for the four of the pilot, and records their download times in the same file. The cache is not part of the results: delete it at any time and it is downloaded again.

Check the scorer on known answers before spending model time (uses two of the pilot images):

    INSTANCES="django__django-11099 sympy__sympy-13895" "$SC/run_proof.sh" gate

## 4. Pilot dataset

    python3 -I "$REC/manifests.py" subset --manifest "$MANIFEST" \
        --dataset "$ROOT/data/swebench_lite_test.jsonl" --out data/pilot.jsonl

## 5. Recorder and preflight

    setsid -w "$SC/service.sh" start
    python3 -I "$REC/record.py" prepare --out "$PILOT/shim" --real-bin "$PILOT/bin/nanna" \
        --image "$(cat logs/agent-image)" --no-model-parameters \
        --podman "podman --remote --url unix://$ROOT/podman.sock" \
        --source-dir "$AGENT_SRC" --bench swe-bench-lite-pilot --scenario nanna__x86_laptop \
        --model "$MODEL" --upstream "$URL" --dataset "$PILOT/data/pilot.jsonl" \
        --dataset-id SWE-bench/SWE-bench_Lite \
        --dataset-revision b0dde1093fe417d83b7184254edf8199c1f0dff5 \
        --runner-timeout-secs 604800 --root "$PILOT/archive" | tee logs/prepare.log
    sed -n 's/^run directory: //p' logs/prepare.log > run-dir

The preflight does not load the model and runs `nanna` only in the container. `--no-model-parameters` sends ollama only `GET` requests while preparing; each attempt records the model parameters. If it refuses the binary, stop.

## 6. Score loop

    cat > score.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    . "$(dirname "$(readlink -f "$0")")/pilot.env"
    [ -z "${PILOT_GIT_DIR:-}" ] || export GIT_DIR=$PILOT_GIT_DIR
    setsid -w "$SC/service.sh" start >&2
    mkdir -p "$PILOT/state"
    if flock -n "$PILOT/state/.lock" true; then
        python3 -I "$REC/record.py" recover --shim "$PILOT/shim" >&2
    fi
    cd "$PILOT/cwd"
    NANNA_HARNESS_BIN="$PILOT/shim/nanna" exec "$PILOT/bin/harness-score" \
        --dataset "$PILOT/data/pilot.jsonl" --state-dir "$PILOT/state" \
        --category nanna_solo --orchestrator-model "$MODEL" \
        --dataset-name SWE-bench/SWE-bench_Lite --run-id "$RUNID" \
        --ollama-url "$URL" --timeout-secs 604800 --max-iterations 200 \
        --max-workers 1 "$@"
    EOF
    cat > ingest.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    . "$(dirname "$(readlink -f "$0")")/pilot.env"
    cd "$PILOT"
    if flock -n state/.lock true; then
        { setsid -w "$SC/service.sh" start && python3 -I "$REC/record.py" recover --shim "$PILOT/shim"; } >&2 ||
            echo "could not remove leftover containers" >&2
    fi
    args=(--run "$(cat "$PILOT/run-dir")" --state-dir "$PILOT/state")
    for d in "$ROOT"/runs/"$RUNID"-*; do [ ! -d "$d" ] || args+=(--scorer-dir "$d"); done
    python3 -I "$REC/record.py" ingest "${args[@]}"
    if ! flock -n state/.lock true; then
        echo "a sitting is running: ingested only, reports and KPIs not refreshed" >&2
        exit 0
    fi
    out=report-$(date +%Y%m%dT%H%M%S)-$$
    python3 -I "$REC/analyze.py" --run "$(cat run-dir)" --dataset data/pilot.jsonl \
        --manifest "$MANIFEST" --out "$out"
    sleep 5
    ./kpi-export.sh || echo "the KPI export failed; the ingest and $out/report.md are complete" >&2
    EOF
    cat > kpi-export.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    . "$(dirname "$(readlink -f "$0")")/pilot.env"
    cd "$PILOT"
    args=(--data "$PILOT/kpi" --dataset "$KPI_DATASET" --run-id "$RUNID"
        --archive "$(cat run-dir)" --manifest "$MANIFEST" --state-dir "$PILOT/state"
        --scorer-version swebench-5.0.2)
    [ ! -s logs/audit.json ] || args+=(--audit logs/audit.json)
    for d in "$ROOT"/runs/"$RUNID"-*; do [ ! -d "$d" ] || args+=(--scorer-dir "$d"); done
    [ ! -f "$ROOT/runs/pull_times.tsv" ] || args+=(--pull-times "$ROOT/runs/pull_times.tsv")
    for f in report-*/features.jsonl; do [ ! -f "$f" ] || features=$f; done
    [ -z "${features:-}" ] || args+=(--features "$features")
    [ "${ACCEPT_AMBIGUOUS:-0}" != 1 ] || args+=(--accept-ambiguous)
    python3 -I "$KPI" export "${args[@]}" "$@"
    python3 -I "$KPI" report --dataset "$KPI_DATASET" --out "kpi-page-$(date +%Y%m%dT%H%M%S)"
    EOF
    cat > sittings.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    cd "$(dirname "$(readlink -f "$0")")"
    while :; do
        status=0
        ./sample.sh agent "$PWD/score.sh" --max-instances 1 2>&1 | tee logs/sitting.log | tee -a logs/score.log || status=$?
        ./ingest.sh
        [ "$status" = 0 ] || exit "$status"
        grep -qF "score-loop done: 1 instance(s) run in this invocation, 0 infrastructure failure(s)" logs/sitting.log || break
    done
    EOF
    chmod +x score.sh ingest.sh kpi-export.sh sittings.sh

### Limits

An instance ends after at most 200 turns (`--max-iterations 200`, one turn per model reply). No time limit is meant to end it first:

| limit | value | effect |
|---|---|---|
| `harness-score --timeout-secs`, per instance | 604800 s (7 days) | 200 turns would need 3024 s per turn to reach it |
| nanna model request timeout | 86400 s, set by `harness-score`; the largest nanna accepts | per request |
| nanna inactivity window | off: `harness-score` sets `NANNA_MAX_INACTIVITY_SECS=0` | none |
| nanna wall clock | `--max-wall-clock-secs` is not passed | none |
| recorder proxy | no request timeout; `--runner-timeout-secs` is only recorded | none |
| agent container | no memory, CPU, PIDs or time limit (`--pids-limit=-1`) | none |
| ollama unreachable | 600 s in the proxy, then nanna's 10 connection retries | ends the attempt as an infrastructure failure |

An instance can still stop below 200 turns because the agent finishes, reports it is blocked, stops calling tools after a nudge, or sends 5 cut-off or empty replies in a row. A model error that outlasts nanna's retries is an infrastructure failure: the instance is run again from its first turn and the failed attempt stays recorded. `--max-attempts` (3) does not count infrastructure failures.

While an attempt runs, its checkout `state/work/<id>` is a symlink into a podman volume. A stopped or killed sitting, a harness timeout or a reboot leaves no running agent: the partial diff is captured through the link, and the next `score.sh` or `ingest.sh` restores the checkout and removes the stopped container and its volumes. A container that cannot start is an infrastructure failure. Do not prune podman volumes or containers during a run.

The failure report and the KPI page say for each instance the turns used, whether and when the limit was hit, and whether any attempt ended by time (`timeout`, `wall_clock_exceeded`, `inactivity_timeout`, `model_request_timeout`).

Start with one instance, ingest, and read its transcript and `state/state/*.json` before continuing:

    systemd-inhibit --what=sleep:idle --why="swebench pilot" ./sample.sh agent "$PILOT/score.sh" --max-instances 1 2>&1 | tee -a logs/score.log
    ./ingest.sh

Then run one instance per sitting, with an ingest after each, until nothing is left or a sitting fails; the same command resumes. Run it in `tmux` or another session that outlives the terminal:

    systemd-inhibit --what=sleep:idle --why="swebench pilot" ./sittings.sh

Each ingest writes `report-*/report.md` and `kpi-page-*/section.md` with the results so far. Every export appends a revision to `$KPI_DATASET`; the latest one counts. Do not run `./kpi-export.sh` by hand while a sitting runs: a value exported from a half-finished attempt can make a later export refuse. `./ingest.sh` is safe at any time.

Ingest after every sitting. An attempt whose state is overwritten before an ingest keeps its transcript but no harness state.

| what happens | what it means |
|---|---|
| exit 0 | the sitting finished; instances listed as `InfraFailure` are retried next time |
| exit 2, `consecutive infrastructure failures` | something systematic; read the warnings and the attempt's `stderr.log`, fix it, run again |
| exit 2, `model server is not available` | ollama is down |
| exit 2, `refusing to resume` | the setup changed; restore it, or start a new `$PILOT` |
| exit 2, `in use` | another `harness-score` holds the state directory |
| `recovered an interrupted attempt` | an earlier sitting was stopped; its partial diff is in `state/predictions/<id>.attempt-<n>.diff` |

Infrastructure failures never use up attempts and are never accepted as unresolved. The partial diff of a stopped attempt is captured at the next invocation, so keep `state/work` until then.

The loop is finished when a sitting reports `0 instance(s) run`.

## 7. KPI sampling

`sample.sh KIND COMMAND...` starts a sampler in a separate process and then replaces itself with the command, which keeps its process id, signals and exit status. Steps 3, 6 and 8 run through it with the kinds `download`, `agent` and `score`. Start every sitting this way, including resumed ones: an attempt that starts outside every `agent` sitting is left out of the export and only counted.

The sampler reads `/proc`, `/sys`, cgroup files, `GET` endpoints of ollama and `podman ps`, `inspect` and `images`. Its samples are appended under `$PILOT/kpi/runs/$RUNID/sittings/`. If it cannot start, the command still runs and prints `this sitting is not sampled`. If it dies during a sitting, attach another:

    python3 -I "$KPI" watch --data "$PILOT/kpi" --run-id "$RUNID" --agent-bin "$PILOT/bin/nanna" --pid PID_OF_HARNESS_SCORE

Other work on this host during a run labels it contended.

## 8. Score

    cat > finalize.sh <<'EOF'
    #!/usr/bin/env bash
    set -euo pipefail
    here=$(dirname "$(readlink -f "$0")")
    . "$here/pilot.env"
    PILOT_GIT_DIR="$SRC/.git" PATH="$SC/finalize:$PATH" KEEP_IMAGES="${KEEP_IMAGES:-1}" exec "$here/score.sh" --finalize "$@"
    EOF
    chmod +x finalize.sh
    "$SC/service.sh" start
    systemd-inhibit --what=sleep:idle --why="swebench scoring" ./sample.sh score "$PILOT/finalize.sh" 2>&1 | tee -a logs/finalize.log
    ./ingest.sh

`finalize/python` stands in for the `python` that `harness-score --finalize` calls: it checks the pinned dataset, scores through `run_batch.sh` in batches of `SCORE_BATCH_SIZE` (10) into `$ROOT/runs/$RUNID-NNN`, and hands the reports back so that each state gets its verdict. Images are kept unless `KEEP_IMAGES=0`. Instances the official report flags as likely infrastructure or ambiguous failures are not handed back; run the command above again to score them again, or set `ACCEPT_AMBIGUOUS=1` to take ambiguous verdicts. Empty patches are recorded as unresolved without scoring.

Instances whose id starts with one of `ISOLATED_PREFIXES` (`matplotlib__`) are scored after the others, each in a batch and a run directory of its own, through `isolated.sh`: it loads the image from the cache into a second podman store in `/dev/shm/nanna-swebench-$(id -u)`, scores it there with a service of its own, and removes the store. One such instance is scored at a time. Nothing in the user's podman configuration or default store changes. If it fails for lack of memory, free some and run the command again. After a killed run, `"$SC/isolated.sh" purge` removes what is left; the next scoring does so too.

After skipping the full pull, run `finalize.sh` as `KEEP_IMAGES=0 ./sample.sh score "$PILOT/finalize.sh"`.

`is_complete: true` in `$PILOT/cwd/evals/scorecards/index.jsonl` means every instance has a verdict.

`--accept-exhausted` only closes instances whose workspace could not be captured `--max-attempts` times.

## 9. Reports

    "$ROOT/venv/bin/python" -I "$SC/merge_reports.py" --bench lite --manifest "$MANIFEST" \
        "$ROOT/data/swebench_lite_test.jsonl" "$ROOT"/runs/"$RUNID"-* | tee logs/merged.json
    "$ROOT/venv/bin/python" -I "$SC/audit.py" "$ROOT/data/swebench_lite_test.jsonl" \
        "$ROOT"/runs/"$RUNID"-* | tee logs/audit.json
    python3 -I "$REC/analyze.py" --run "$(cat run-dir)" --dataset data/pilot.jsonl \
        --manifest "$MANIFEST" --out "report-$(date +%Y%m%dT%H%M%S)"

`merge_reports.py` counts empty patches as `missing`, because they are never sent to the scorer; `state/instances.jsonl` and the scorecard account for them. If it rejects an id reported twice, move the superseded run directory out of `$ROOT/runs` and say so when publishing. Review every patch `audit.py` flags before publishing a score.

    "$SC/service.sh" stop

## 10. KPI export

Run after step 9, a few seconds or more after the last sitting ended, with `kpi-export.sh` from step 6:

    ./kpi-export.sh

The KPI sampler reads the default podman store, so the memory, CPU and image-size figures of the scorer do not include the `matplotlib` instances.

Pass `ACCEPT_AMBIGUOUS=1` to this script if it was passed to `finalize.sh`. Arguments of the script are passed on to `export`.

After a rescore, repeat steps 9 and 10: the latest scoring of each instance wins, earlier ones are kept as history, and a new revision of the run is appended. If step 9 needed a superseded run directory moved out of `$ROOT/runs`, keep its name and give it to the export with `./kpi-export.sh --scorer-dir /its/new/path`, so that its history stays; an export that would lose earlier values is refused.

`kpi-page-*/section.md` is the Markdown for `dominic.computer/nanna`; copy `kpi-page-*/*.svg` to the site's `public/assets/nanna/imagery/`.

## Where results are

| path | content |
|---|---|
| `$PILOT/archive/<commit>/swe-bench-lite-pilot/nanna__x86_laptop/` | per attempt: model transcript, agent transcript, report, patch, harness state, scorer logs |
| `$PILOT/state/` | harness state, `predictions.jsonl`, `instances.jsonl`, `run.json` |
| `$PILOT/cwd/evals/scorecards/index.jsonl` | one scorecard line per finalize |
| `$ROOT/runs/` | official reports and test logs |
| `$PILOT/logs/agent-image` | ID of the image the agent ran in, also in `run.json` and each `attempt.json` |
| `~/.cache/nanna-swebench/oci` | downloaded `matplotlib` images; can be deleted |
| `$PILOT/kpi/`, `$KPI_DATASET` | raw resource samples; the append-only KPI dataset |
| `$PILOT/logs/`, `$PILOT/report-*/` | console logs, merged and audit results, failure clusters |

The archive, the dataset and the scorer runs hold gold content. The agent runs as the same user and is not isolated from them.

## After the pilot: Lite (300) and Verified (500)

Use a new `$PILOT` directory for each, with these changes:

| | Lite | Verified |
|---|---|---|
| `BENCH` | `lite` | `verified` |
| `RUNID` | a new one, such as `lite-1` | a new one, such as `verified-1` |
| `MANIFEST` | `$REC/manifests/lite.json` | `$REC/manifests/verified.json` |
| step 4 `--dataset` | `swebench_lite_test.jsonl` | `swebench_verified_test.jsonl` |
| `--dataset-name`, `--dataset-id` | `SWE-bench/SWE-bench_Lite` | `SWE-bench/SWE-bench_Verified` |
| `--dataset-revision` | `b0dde1093fe417d83b7184254edf8199c1f0dff5` | `78f471bf655a3137b2e8a75af1501690ec009ec3` |
| step 9 | `--bench lite` | `--bench verified` and the Verified dataset |

All images do not fit on disk. Skip the pull in step 3 and run `finalize.sh` with `KEEP_IMAGES=0`, which removes each batch's images after scoring, including ones present before, and the download cache after each `matplotlib` instance. Replace `$MANIFEST` in step 3 with the same file so that `setup.sh` lists the right images. These two runs have not been rehearsed.
