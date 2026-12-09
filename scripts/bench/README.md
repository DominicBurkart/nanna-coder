# SWE-bench Lite at one commit

`scripts/bench/lite.sh <commit>` runs the whole of SWE-bench Lite (300 instances) against `nanna` built from one commit of `main`, in containers, and writes the metrics and telemetry of the run. It is a developer tool: it is not part of the product install.

    git switch --detach <sha>      # a full 40-digit SHA that is an ancestor of origin/main
    BENCH_CPU_PERCENT=50 BENCH_MEM_PERCENT=50 scripts/bench/lite.sh <sha>
    scripts/bench/lite.sh --self-test <sha>

The script refuses unless the SHA is spelled out in full, is an ancestor of `origin/main`, is the `HEAD` of the checkout holding the script, and the checkout is clean. Re-running the same command resumes the run in `$BENCH_ROOT/lite-<sha12>`.

## What is pinned

| thing | how |
|---|---|
| nanna and the driver | built from `git archive <sha>` in a builder image pinned by digest, `cargo build --release --locked`; binary hashes in `run.json` and `logs/binaries.sha256` |
| dataset | `SWE-bench/SWE-bench_Lite` at the revision in `lib/pins.json` and the manifest; the instance order is the manifest's |
| scoring images | tag resolved to a digest when the run is provisioned, written to `locks.json`, pulled and checked by digest; a resume refuses if the registry now says otherwise |
| scorer | `swebench` from `lib/scorer/requirements.lock` |
| model server | its own container, ollama image pinned by digest, model `gemma4:e4b` verified against its pinned manifest digest, in a named volume; the host ollama and port 11434 are never used |
| agent | every attempt runs in a container from an image built on a pinned base; there is no host fallback |
| limits | 200 turns, 7 days per instance, `NANNA_MAX_INACTIVITY_SECS=0`, model timeout 86400 s, `num_ctx` 65536 |

The settings are frozen into `run.json`; a resume with any of them changed is refused. The model's output is not claimed to be deterministic: the procedure is, the sampling is not unless `BENCH_SEED` is set, and even then ollama on a GPU or with another thread count can differ.

## Parameters

| variable | default | meaning |
|---|---|---|
| `BENCH_CPU_PERCENT` | 100 | percent of all logical CPUs: `CPUQuota = percent x logical CPUs`; decimals allowed |
| `BENCH_MEM_PERCENT` | 100 | percent of total RAM: `MemoryMax`, with `MemorySwapMax=0` |
| `BENCH_CPUSET` | unset | pin the slice to these CPUs; needs the cpuset controller delegated to the user manager and fails clearly otherwise |
| `BENCH_SEED` | unset | forced into every chat request as `options.seed`, and recorded |
| `BENCH_THREADS` | unset | forced into every chat request as `options.num_thread`, and recorded |
| `BENCH_GPU` | `auto` | `auto`, `none` or `rocm`; the ROCm image and `/dev/kfd` when available. CPU limits do not bound the GPU |
| `BENCH_ROOT` | `~/.local/share/nanna-bench` | where run directories live |
| `BENCH_RELEASE` | unset | release label for `summary.json` |

The defaults are not 50. Release scripts that want 50/50 set it explicitly.

The script creates one systemd user slice, `nannabench_<sha12>.slice`, applies the limits, reads `cpu.max`, `memory.max`, `memory.swap.max` and `cpuset.cpus.effective` back from the cgroup and refuses if they differ from the request. The driver, the builder, the model server, every agent container and every scoring container run under that slice (`--cgroup-parent`). A sampler records `cpu.stat`, `memory.peak`, OOM events and pressure (PSI) every 5 s.

## Output

In `$BENCH_ROOT/lite-<sha12>/`:

| file | content |
|---|---|
| `run.json` | frozen settings, the cgroup limits read back for each start, binary hashes, agent image, model server facts |
| `locks.json` | every pinned digest |
| `limits.json`, `samples.json`, `samples.jsonl` | parameters, effective limits and aggregated telemetry; the raw samples |
| `summary/summary.json` | schema 1, for the release page; the raw samples are in `summary/samples.json` |
| `archive/`, `state/`, `s/runs/` | per-attempt transcripts and patches, harness state, official scorer reports |
| `kpi-dataset/` | the KPI export, with the same limit telemetry |

`gold_unscorable.json` lists instances whose gold patch cannot be scored here, each with a reason. It is empty until the gold validation has been run.

## Layout

`lite.sh` starts `lib/main.py`. `lib/benchlib/` holds the logic (limits, cgroup, settings, locks, build, model server, pipeline). `lib/scorer/` (scoring, audit, sittings), `lib/record/` (recording shim, container runner, analysis) and `lib/kpi/` (sampler, export, summary) are internal modules and have their own README files; they are not entrypoints. Tests: `python3 -I -m unittest discover -s scripts/bench/tests`, and the same in each of the three module directories (`-s tests`).
