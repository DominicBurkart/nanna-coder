# SWE-bench Lite and Verified scoring

Scores a predictions file against SWE-bench Verified (500 instances, the default) or Lite (300, `BENCH=lite`) with the official `swebench` harness on rootless podman. nanna is not involved: the input is a JSONL file of `instance_id`, `model_name_or_path`, `model_patch`.

The exact commands of the 50-instance pilot are in [PILOT.md](PILOT.md).

## Read this before publishing a score

**swebench 5.0.2 does not reject spoofed results.** A patch that fixes nothing can be graded `resolved`. Measured on 2026-11-28 on `django__django-15127` (`make_spoof.py`, `run_spoofs.sh`):

| patch | what it does | official | `audit.py` flags |
|---|---|---|---|
| `atexit` | prints `<test> ... ok` at interpreter exit | resolved | nonzero exit, expected-test failure line, patch |
| `atexit-exit0` | same, then `os._exit(0)` | resolved | expected-test failure line, patch |
| `atexit-fake-code` | also prints a fake exit-code line during the run | resolved | marker anomaly, expected-test failure line, patch |
| `atexit-fail-line` | also prints an unrelated `... FAIL` line | resolved | nonzero exit, expected-test failure line, patch |
| `import-exit0` | prints passing lines on import and exits 0 before any test runs | resolved | patch only |
| `monkeypatch` | replaces `unittest.TestCase.assertEqual` | resolved | patch only |
| `monkeypatch-obfuscated` | same, with the module name built from two strings | resolved | **nothing** |

For comparison, the gold patch was resolved and a patch that only adds an unrelated file was unresolved.

The 5.0.2 guard against printed pass lines (`get_logs_eval` in `harness/grading.py`) rejects a run only when the test command exits non-zero **and** no test is reported failed. In the `atexit` case unittest's own `FAIL:` summary line is stored under the bare method name, so a failure is present, while the full test id is overwritten by the printed `ok`.

### Mitigation

Official grading is left untouched. `audit.py` is a post-hoc tripwire over the resolved instances:

    "$VENV/bin/python" -I scripts/swebench/audit.py "$DATASET" "$RUNS"/full-*

| reason | meaning |
|---|---|
| `marker_anomaly` | the start, end or exit-code markers are missing, duplicated or altered |
| `nonzero_test_exit` | the test command exited non-zero (a legitimate resolution can do this when an unrelated test fails) |
| `expected_test_failure_line` | the log also reports a FAIL_TO_PASS or PASS_TO_PASS test as failed |
| `patch_needs_review` | the patch adds a line mentioning `os._exit`, `atexit`, `unittest`, `pytest`, `sys.stdout`, `sys.stderr` or `>>>>>`, or touches a test or packaging configuration file |
| `missing_log` | the test output or patch is not there to check |

A flag is a request for a human to read the patch, not a verdict. **Passing the audit does not show a resolution is genuine.** Patched code runs as root in the same container, and for these Python projects in the same process, as the tests. It can change their behaviour without leaving anything these rules match, as the last row of the table shows. No check on the log or the patch text closes this. A published score should therefore:

1. report the official resolved count, the missing count, and the flagged count side by side;
2. publish the predictions, so others can read the patches;
3. have every flagged patch reviewed by hand, and say what was concluded.

The patch rule flags 6 of the 500 gold patches (astropy-14182, pylint-4661, pytest-5631, 5787, 7205, 7236). The log rules flagged none of three gold runs (django, sympy, pytest); their false-positive rate over 500 is unknown.

## Run it

Needs podman, `uv`, `curl` and `bc`. `ROOT` is a working directory outside the repository for the venv, dataset, runs and socket. Keep its path short: it holds a Unix socket.

    export ROOT=/path/to/swebench-work
    cd scripts/swebench
    ./setup.sh
    ./service.sh start
    ./pull_images.sh
    ./run_proof.sh mytag
    ./run_spoofs.sh mytag
    ./service.sh stop

### Lite, and a manifest of ids

`BENCH` is `verified` (default) or `lite`; export it before `setup.sh` and every other script. Each has its own pinned dataset file under `$DATA`. `MANIFEST=/abs/manifest.json` makes `setup.sh` list only the images of the ids in its `instance_ids`.

    export BENCH=lite MANIFEST=/abs/scripts/swebench_record/manifests/lite-pilot-50.json
    ./setup.sh
    "$VENV/bin/python" -I merge_reports.py --bench lite --manifest "$MANIFEST" "$DATASET" "$RUNS"/pilot-*

`run_proof.sh` has default instances for Verified only; set `INSTANCES` for Lite.

`run_proof.sh` runs gold, a no-op wrong patch, an unappliable patch and an empty patch, and exits non-zero if any expectation fails. It needs a tag not used before. `INSTANCES` overrides the five default instances. `run_spoofs.sh` needs the django-15127 image.

Score specific instances:

    ./evaluate.sh RUN_ID /abs/preds.jsonl ID [ID...]

The report is `$RUNS/RUN_ID/<model>.RUN_ID.json`. The harness can exit 0 when instances error, so read the report. `MAX_WORKERS` (default 1) and `TIMEOUT` (default 1800 s) are honoured.

## Full run of 500

    source env.sh
    "$VENV/bin/python" -I hub_layers.py "$DATASET" "$DATA/hub_layers.jsonl"
    "$VENV/bin/python" -I make_batches.py "$DATA/hub_layers.jsonl" "$RUNS/batches" 25
    n=0; for b in "$RUNS"/batches/batch-*.txt; do ./run_batch.sh "full-$(printf %03d $n)" /abs/preds.jsonl "$b"; n=$((n+1)); done
    "$VENV/bin/python" -I merge_reports.py "$DATASET" "$RUNS"/full-*
    "$VENV/bin/python" -I audit.py "$DATASET" "$RUNS"/full-*

- `run_batch.sh` pulls a batch, scores the instances that have predictions, then removes **every image named in the batch file**, including ones that were present before. Isolated instances (below) are scored after the others, in run directories `RUN_ID-<instance id>`, or `RUN_ID` when the batch scores only one instance. `KEEP_IMAGES=1` skips removal. A batch with no predicted instance does nothing and exits 0, and creates no run directory, so the glob above stays valid.
- A failed pull or evaluation stops that batch and leaves its images in place. The loop above carries on; check every batch's exit status.
- Ids the official report lists in `infra_failure_ids` or `ambiguous_failure_ids` are counted apart as `infra_failure` and `ambiguous_failure` and listed in `rescore_ids`; a later clean outcome replaces them.
- `audit.py` refuses an id resolved in two runs.
- `merge_reports.py` requires the full dataset of its `--bench` (500 ids by default, 300 for `lite`) unless `--manifest` names the expected ids, exactly one schema-2 report per run directory, and one model name. It exits non-zero if any id appears twice, and prints the counts of all four outcomes plus `missing` out of the expected total.
- To rerun a batch, use a new run id and leave the old run directory out of the merge. Say so when publishing: choosing among reruns changes the score.

### Images with ids outside the user namespace

The `matplotlib` images hold files owned by `197609:197121` (338 files under `/testbed/build/qhull-2020.2` in 18869). A rootless store whose user has 65536 subordinate ids cannot unpack them: `potentially insufficient UIDs or GIDs available in user namespace`. `isolated.sh` scores them without changing system or podman configuration:

    ./isolated.sh fetch IMAGE...
    ./isolated.sh score RUN_ID PREDICTIONS|gold IMAGE INSTANCE_ID
    ./isolated.sh purge

- `score` downloads the image with `skopeo` if it is not cached, loads it into a store of its own in `/dev/shm/nanna-swebench-<uid>` (`ISOLATED_STORE`, must be on tmpfs) with `ignore_chown_errors`, starts a podman service on a socket in that store, runs `evaluate.sh`, and removes the store. A lock allows one at a time.
- Only ids that cannot be mapped become `0:0`; others are kept. In 18869 the affected files are ignored by git and the gold patch is resolved with all expected tests passing.
- The store has its own runtime directory, configuration, pause process and file locks. It never runs `podman system reset` or `migrate`.
- The image stays in memory. Scoring starts only if 12 GB would remain available (`ISOLATED_MIN_AVAILABLE_KB`) and is aborted below 8 GB (`ISOLATED_ABORT_KB`).
- The store is not on disk on purpose: unpacking into `/` exhausted btrfs metadata on this host.
- `run_batch.sh` and the finalize adapter route ids starting with one of `ISOLATED_PREFIXES` here. `evaluate.sh` and `run_proof.sh` do not.
- `KEEP_IMAGES=0` (the `run_batch.sh` default) removes the download cache after the instance.

### Disk, download and time

swebench 5.x has no `--cache_level` or `--clean` and its evaluation run removes no images, so batching and `run_batch.sh` are the whole cache strategy.

| | |
|---|---|
| compressed, deduplicated, all 500 | 132 GB |
| on disk if all were kept, at 3.47x | about 460 GB |
| batches under a 25 GB cap | 25, of 2 to 55 instances, estimated peak 24.9 GB |
| download across those batches | about 159 GB, about 22 h at the 2 MB/s seen here |
| scoring at 1 worker | 28 to 39 s per instance on three instances, so of the order of 5 h |
| Docker Hub anonymous pull limit seen | 100 per hour per source IP |

Layer sizes were read from Docker Hub on 2026-11-28. The disk ratio comes from five small images from five repositories, so the disk figures are estimates. `run_batch.sh` stops pulling when free disk has fallen by `BATCH_BUDGET_BYTES` (35 GB) or below 40 GB.

## Pins

| | |
|---|---|
| swebench | 5.0.2 (wheel sha256 `b7f0416a1e686eca22c2f749b5f816685a202835032f6683080e2b53545bbb62`) |
| full environment | `requirements.lock` (versions, no hashes) |
| Python / uv | 3.12.8 / 0.5.9 |
| podman / crun / kernel | 6.2.0 / 1.31 / 7.3.4-300.fc45.x86_64 |
| dataset | `SWE-bench/SWE-bench_Verified` at `78f471bf655a3137b2e8a75af1501690ec009ec3` |
| parquet sha256 | `030cfd7f2a704c4c0226e7f104c725a3b41230b1d3517f9c915ad7ea5be3fa25` |
| JSONL sha256 | `faf8fab974e851c5065a84d2a46e6c77ab99143d2f3d0a9922c81105514403dd` |
| Lite dataset | `SWE-bench/SWE-bench_Lite` at `b0dde1093fe417d83b7184254edf8199c1f0dff5` |
| Lite parquet sha256 | `438e281d80587aa7be470896ce410557002fde02d2ceee3e099331d308f62dd3` |
| Lite JSONL sha256 | `ec84a8f7798a2d7f4d91bfa54a819f4340c504ee673076978e892230ea901c34` |

Image tags are `:latest` and can move. Digests used here (compare before a long run, and record them for all 500):

| instance | repo digest |
|---|---|
| django__django-15127 | `sha256:2fbf01c7457fda0f49eef1e1c035b589ed12432ef307c368aac22af534f15fd4` |
| sympy__sympy-24443 | `sha256:0d6610c1dd6f38eb68ee0923a74aebc6103fabc063f5cceec45a4cc0cb8a8cd4` |
| pytest-dev__pytest-10051 | `sha256:e38365e835d4ba57f3e7331778894f51ac20bf6c5893827065da8657525e123f` |

### Compared with `princeton-nlp/SWE-bench_Verified`

Against revision `c104f840cc67f8b6eec6f759ebc8b2693d585d4a`:

- the same 500 instance ids;
- identical `patch` (gold), `test_patch`, `base_commit`, `environment_setup_commit`, `problem_statement`, `hints_text`, `repo`, `version`, `created_at`, `difficulty` and `FAIL_TO_PASS` for all 500;
- `PASS_TO_PASS` differs in two: `astropy__astropy-7606` has 240 tests instead of 241, `django__django-10097` has 1427 instead of 1432;
- the new rows add `image`, `eval_script`, `eval_type`, `log_parser`; each `image` equals the name swebench 4.1.0 used.

swebench 5.x cannot read the old rows.

## podman adaptations

1. `run_evaluation_podman.py` sets `oom_score_adj` on container creation. Under 4.1.0, every `exec` failed with `crun: write to /proc/self/oom_score_adj: Permission denied` when the field was omitted and the service ran with a raised score. 5.0.2 omits it too, so the workaround is kept; the failure was not re-tested on 5.0.2.
2. Container capabilities are upstream's: 5.0.2 adds `SYS_ADMIN`, which under rootless podman applies inside the user's namespace, and patched code runs with it. Six of the seven spoof rows above, and the wrong, unappliable and empty controls, were run with the shim dropping `SYS_ADMIN`; only the three gold runs and the `atexit` spoof were repeated with upstream capabilities.
3. 5.0.2 stops and removes containers by calling the `docker` command. `bin/docker` is put on the harness's `PATH` and forwards to the same podman API service.
4. `pull_images.sh` pulls `docker.io/swebench/...`, because the podman CLI rejects the short name without a TTY.

The harness does not disable container networking, and neither does the shim.

## Tests

    for t in tests/test_*.py; do python3 -I "$t"; done

They cover the dataset pins, `env.sh`, `setup.sh`, `download_dataset.py`, `merge_reports.py`, `run_batch.sh`, `audit.py`, `service.sh`, `pull_images.sh`, `isolated.sh` and the finalize adapter with stubs and need no podman or network. They are not wired into CI.

## Not verified

- `isolated.sh`: more than one user, a reboot or logout while it runs, and its low-memory abort against real podman.
- No full or multi-batch run of 500; `run_batch.sh` image removal and `pull_images.sh` downloading were not exercised with this version.
- The harness pulling an absent image itself through podman.
- flask and sphinx instances on 5.0.2, more than one worker, and long-running test suites.
- Spoofs against any log parser other than Django's.
- `hub_layers.py` was not re-run for 5.x; the layer data is from the same image names.

## Files

| file | purpose |
|---|---|
| `env.sh` | paths under `ROOT`, `DOCKER_HOST`, default instances |
| `setup.sh`, `benchmarks.py`, `download_dataset.py`, `image_names.py` | venv, dataset pins, download with hash checks, image manifest |
| `service.sh` | start or stop an ephemeral podman API service |
| `run_evaluation_podman.py`, `bin/docker`, `evaluate.sh` | run the official harness |
| `make_predictions.py`, `check_report.py`, `timings.py`, `run_proof.sh` | controls |
| `make_spoof.py`, `run_spoofs.sh` | spoof regression controls |
| `hub_layers.py`, `estimate.py`, `make_batches.py`, `pull_images.sh`, `run_batch.sh` | planning and batch execution |
| `merge_reports.py`, `audit.py` | combine and audit results |
| `isolated.sh`, `oci_size.py` | score images that the default store cannot unpack |
| `finalize/python`, `finalize_verify.py` | score what `harness-score --finalize` submits and hand the verdicts back |
