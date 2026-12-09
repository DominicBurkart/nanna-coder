# SWE-bench run recording and failure analysis

Records every model exchange of a nanna SWE-bench run, archives each attempt, and clusters the failures. Python standard library only; Linux only (`PR_SET_PDEATHSIG`).

It changes nothing in nanna: it runs it in a container and sits between `harness-score` and the `nanna` binary through `NANNA_HARNESS_BIN`, and between `nanna` and ollama through `--ollama-url`. It adds no timeout to model requests and does not limit turns.

## The agent runs in a container

The shim never runs `nanna` on the host; without an image `prepare` refuses and a shim without one exits 70. Linux with rootless podman; the commands below need `podman` 6 or later.

    ID=$(podman build -q image)
    python3 -I record.py prepare --image "$ID" --podman "podman --remote --url unix://SOCKET" ...

Build the image from `image/Containerfile`: a base pinned by digest whose libraries match the host that built `nanna`, with git and Python. `run.json` records the image ID, its digest and the base; the shim runs that ID only and each `attempt.json` names it. Every invocation, `agent --help` and the preflight included, runs in its own container with:

- `--network=none`, `--cap-drop=all`, `--security-opt=no-new-privileges`, `--read-only`, `--log-driver=none`, `--pids-limit=-1`, no memory or CPU limit;
- two named volumes and no host path: one holds a copy of the binary, the relay, the report and the agent transcript; one holds a copy of the instance checkout, mounted at the checkout's own path. No SELinux label option is given and no host policy changes;
- only `HOME=/tmp` and `NANNA_NUM_CTX`, `NANNA_MAX_INACTIVITY_SECS`, `NANNA_MODEL_TIMEOUT_SECS`, `NANNA_NO_ENSURE_POD`, `RUST_LOG` from the environment;
- a relay (`image/relay.py`) that gives the agent a loopback URL and passes its connections over a Unix socket in the first volume, which the shim connects to from the host and joins to the recording proxy. Nothing else is reachable.

`nanna` gets the same flags; only the values of `--output-json`, `--transcript-jsonl` and `--ollama-url` point inside the container, and the results are copied to where the caller asked.

While an attempt runs, the checkout path is a symlink to its volume, so a patch can be captured whatever stops the attempt. When the attempt ends the volume is copied back to a real directory and the container and volumes are removed. If the shim is killed, the relay loses the host and stops the agent; `record.py recover --shim SHIM_DIR`, which the next attempt also runs, salvages the transcript, restores the checkout and removes what is left. Only containers and volumes labelled `nanna.swebench.run` with this shim's value are removed. A container that cannot be started is an infrastructure failure (`container_failed`).

If the volume of a stopped attempt was removed before it was recovered, for example by pruning, its partial diff is lost: `recover` says so, writes `recovery.json` in the attempt directory and leaves an empty directory at the checkout path, so that `harness-score` records the attempt as interrupted with a diff it could not capture.

## What the proxy forwards

Only `POST /api/chat`, `POST /api/show` and `GET /api/tags`, matched exactly. Anything else, including another spelling or a query string, is answered 403, recorded as `refused` and never reaches the model server.

A `POST /api/chat` that fails with 500, 502, 503 or 504, or whose connection is reset or cut, is sent again after 5, 15, 30, 60, 120 and 240 s (`--chat-retry-pauses`). It happens only while nothing has reached the agent, so a non-streaming reply is held back until it is complete. No retry starts after `--chat-retry-window-secs` (3600) from the first send, or when the pause and another attempt as long as the last one would not fit in 95 % of the agent's own request timeout (`--model-timeout-secs`, else 300 s), or once the agent has left. After the last retry the failure is passed on, and nanna's own retries of that turn each get the same budget. Every retry is recorded as `upstream_retry` with its pause and reason; `run.json` holds the settings.

## Before a run

- `prepare` refuses a binary whose `agent --help` does not list `--model-timeout-secs` and `--transcript-jsonl` (the report schema 2 agent contract).
- `prepare --no-model-parameters` sends the model server only `GET` requests; each attempt still records the parameters.
- `prepare` then runs the real binary once in a container, in an empty temporary repository, against a loopback stand-in for ollama, with `NANNA_NO_ENSURE_POD=1`. No model is used. It refuses to write the shim unless a user message in the first chat request contains the task prompt. It checks the binary as it is at that moment.
- `nanna` from `main` at `d04ead83` does not put the prompt in any request, so `prepare` refuses it. Fixing that is outside this directory and blocks the pilot.
- `nanna`'s model client gives each request 300 s by default and the agent does not retry. The shim passes through whatever `--model-timeout-secs` the caller sends and records it per attempt.
- Pass `--timeout-secs` to `harness-score` explicitly: without it each instance gets 1800 s. Give `prepare` the same value as `--runner-timeout-secs`.

## Use

    cd scripts/bench/lib/record
    DATA=/path/outside/the/repo
    python3 -I manifests.py subset --manifest manifests/lite-pilot-50.json \
        --dataset "$DATA/lite.jsonl" --out "$DATA/pilot.jsonl"
    python3 -I record.py prepare --out "$DATA/shim-pilot" --real-bin /abs/path/nanna \
        --source-dir /abs/path/checkout-the-binary-was-built-from \
        --bench swe-bench-lite-pilot --scenario nanna__x86_laptop --model gemma4:e4b \
        --dataset "$DATA/pilot.jsonl" --dataset-id SWE-bench/SWE-bench_Lite \
        --dataset-revision b0dde1093fe417d83b7184254edf8199c1f0dff5 \
        --runner-timeout-secs SECONDS_YOU_PASS_TO_HARNESS_SCORE \
        --image "$(podman build -q image)"

`prepare` prints the `export NANNA_HARNESS_BIN=...` line and the run directory. Then run `harness-score` as usual with `--dataset "$DATA/pilot.jsonl" --dataset-name SWE-bench/SWE-bench_Lite` (its default dataset name is Verified).

After each `harness-score` sitting, after `--finalize`, and after any separate scorer run:

    python3 -I record.py ingest --run RUN_DIR --state-dir STATE_DIR [--scorer-dir DIR]...
    python3 -I analyze.py --run RUN_DIR --dataset "$DATA/pilot.jsonl" \
        --manifest manifests/lite-pilot-50.json --out NEW_REPORT_DIR

`--scorer-dir` is any directory holding `logs/run_evaluation/<run>/<model>/<instance>/`, such as one run directory of an external scoring script. `STATE_DIR/verify` is picked up automatically.

Runs whose model directory is `gold`, and their `gold.*.json` summaries, are control runs: nothing is copied from them. Output for any other model is copied in full only when its patch equals an archived attempt's patch; otherwise only `report.json` is kept, because the patch and the scorer logs could hold gold content. The originals stay in the scorer directory. Nothing under `unlinked/` counts as an attempt or a result.

Prepare a new shim for each new binary, dataset or setting; the shim exits 70 without running a binary that changed since `prepare`. `--commit` and `--runner-timeout-secs` are recorded as declared; neither is checked.

## Layout

The root is `--root`, else `$XDG_DATA_HOME/nanna-swebench-runs`, else `~/.local/share/nanna-swebench-runs`. The configuration lives in the shim directory, not in the environment, so a caller that clears the environment cannot redirect it.

    <root>/<commit sha>/<bench>/<scenario>/
      run.json                      commit, dirty flag, binary and dataset sha256, dataset revision,
                                    model digest and parameters, ollama version, settings
      <instance_id>/attempt-NNN/
        attempt.json                argv, limits, binary sha256, model digest
      agent_transcript.jsonl      the agent's own --transcript-jsonl, when requested
        transcript.jsonl            every request, response, error, disconnect, timing, token count
        stdout.log  stderr.log
        agent_report.json           only when nanna wrote one
        container.json              names of the attempt's container and volumes
      unsubmitted.diff            partial patch of an attempt the harness did not submit (ingest)
        finish.json                 exit code, terminal reason, wall time, loaded context length
        patch.diff                  from the harness predictions (ingest)
        harness/state.json          harness-score state; later versions are state-2.json, ...
        scorer/<run>__<model>/      report.json, test_output.txt, run_instance.log, patch.diff
      <instance_id>/unlinked/       harness output, or a scorer report, that matches no attempt
      <instance_id>/harness/attempt-diffs/   every <id>.attempt-N.diff of the state directory
      harness/  scorer-summaries/

Nothing is overwritten: a changed file gets a numbered sibling. An instance is identified when `--prompt` equals a dataset row's `problem_statement`, alone or followed by a blank line, `Hints:` and its `hints_text` (both forms that `harness-score` builds). Other prompts are filed under `unidentified-<hash>`, listed in the report and left out of its counts and clusters. If an attempt cannot be recorded before nanna starts, the shim exits 70 without running it.

## Transcript format

One JSON event per line: `request`, `response_start`, `response_chunk` (streaming), `response`, `client_disconnect`, `upstream_error`, `client_write_error`. Requests are flushed and synced before they are forwarded; chunks are flushed but not synced one by one.

A write that fails is cut back to the last whole line and leaves an empty `transcript.jsonl.incomplete` beside the transcript; the run continues, except that a request that cannot be recorded is refused. Reading skips damaged lines, and `transcript.reconstruct(events, broken)` collects the requests that can no longer be rebuilt instead of raising. The report counts and lists incomplete transcripts: a failed write, a damaged line, an unrebuildable request, missing response chunks, or a finished run with an unanswered request.

A chat request stores only the messages after the prefix it shares with an earlier request (`base`, `prefix_len`, `prefix_sha256`) and stores the other body fields only when they change. `prefix_changed` marks rewritten history. `transcript.reconstruct(transcript.read_events(path))` rebuilds each request body and checks its sha256. When Python cannot re-serialise a body byte for byte, the original is stored as well. Request headers are not stored.

## An unreachable model server

The agent talks to the proxy, so it never sees a refused connection and its own connection retries do not apply. The proxy therefore keeps trying to connect for up to 600 s, with pauses doubling from 1 s to 120 s, records each as `upstream_retry`, and then answers 502. Apart from the chat retries described above, a request is sent upstream once. `--model-connection-retries 0` turns the wait off.

## Terminal reasons

With a schema 2 report and exit 0 the reason is the report's `terminal_reason`, and `finish.json` records its `infrastructure_failure`. A run asked to follow the contract that leaves no such report is `no_report`, `pod_failure`, `exit_N` or `signal_NAME`; stderr is not interpreted. A run without the contract flags is classified from exit code and stderr: `agent_finished`, `agent_incomplete`, `no_report`, `iteration_limit`, `action_escalated`, `model_request_timeout`, `model_error`, `agent_error`, `cli_error`, `pod_failure`, `exit_N`, `signal_NAME`. An attempt without `finish.json` was killed; analysis uses the harness `timeout` reason when the state has one, else `killed_before_finish`.

## Analysis

Each attempt also carries the event counts of its `agent_transcript.jsonl` (`agent_events`, `model_retries`, `truncated_replies` by reason, `run_ended`); unknown events and fields are accepted, and a missing file gives null.

`analyze.py` writes `features.jsonl` (one row per instance, from its latest attempt), `clusters.json` and `report.md`. The report's turn limit section gives, per instance, the turns used, the limit in force, whether it was hit, the wall time when it was, the patch, the verdict, the last turn in which an edit tool changed a file, and whether any attempt ended by a time limit instead (`timeout`, `wall_clock_exceeded`, `inactivity_timeout`, `model_request_timeout`). Instances not known to be resolved are grouped by outcome, terminal reason, patch (none, empty, nonempty), test pattern, most frequent tool error, whether one identical call was made 3 or more times, suspected context overflow, whether the client dropped a model request, and whether any request contained the task prompt. The representative is the member with the median turn count.

Gold patches are read only to count how many gold files the agent's patch touches, and none of their content is written. The scorer's `eval.sh` is not archived because it embeds the gold test patch, but test output and scorer logs can quote test code. Keep the archive and the dataset where the agent cannot read them.

## Limits

- Context overflow is a guess: a drop in `prompt_eval_count` while a conversation grows, a count at 95% of the loaded context length, or a body larger than 4 bytes per context token. ollama can report only newly evaluated prompt tokens when it reuses its cache, which causes false positives.
- nanna's HTTP client does not stream. When it gives up on a request, the proxy closes the upstream connection, as a direct connection would, and records `client_disconnect`.
- `harness-score` kills the agent on its own timeout. The transcript and logs survive; `finish.json` and the agent report do not exist, and a patch exists only if the harness captured one.
- A harness state is linked to an attempt once and then recognised by its state directory and metrics, so later rewrites (for example by `--finalize`) stay with that attempt. On first sight the state file's modification time and `wall_secs` choose the attempt. If the file was rewritten before the first ingest, the state is linked only when the instance has a single attempt that is consistent with it: a finished run for a completed state, a killed run for a timeout, a nonzero exit for another failure, none of them longer than `wall_secs`. With several attempts it lands in `unlinked/` and the report may show `killed_before_finish` for a harness timeout. A harness failure that followed a zero exit, or that records `wall_secs` 0, also stays unlinked in that case. Ingest after each sitting.
- Scorer output is linked by identical patch text; with identical patches the latest attempt gets it.
- Command output is recorded as nanna sent it to the model, so any truncation nanna applies is preserved.

## Manifests

| file | ids | dataset and revision |
|---|---|---|
| `manifests/lite-pilot-50.json` | 50 | `SWE-bench/SWE-bench_Lite` @ `b0dde1093fe417d83b7184254edf8199c1f0dff5` |
| `manifests/lite.json` | 300 | same |
| `manifests/verified.json` | 500 | `SWE-bench/SWE-bench_Verified` @ `78f471bf655a3137b2e8a75af1501690ec009ec3` |
| `manifests/lite-verified-overlap.json` | 93 | ids in both |

The pilot allocates 50 across repositories in proportion to Lite (largest remainder, ties by name) and takes the lowest `sha256(seed, id)` in each, so it does not depend on input order or Python version. Lite has 12 repositories; `pallets/flask` (3 instances) gets none.

<https://www.swebench.com/lite.html> links both the `SWE-bench/` and `princeton-nlp/` Lite datasets. At `princeton-nlp` revision `6ec7bb89b9342f664a54a6e0a6ea6501d3437cc2` the 300 ids, patches, base commits and problem statements are the same; the test lists differ for `sympy__sympy-13177`. The 93 shared instances have identical patch, test patch, base commit, problem statement and test lists in the two pinned datasets.

The pinned JSONL is the test parquet shard converted with pyarrow, one `json.dumps(row)` per line. `manifests.py` checks the resulting sha256:

    python3 -I -c 'import json,sys,pyarrow.parquet as pq
    open(sys.argv[2],"x").write("".join(json.dumps(r)+"\n" for r in pq.read_table(sys.argv[1]).to_pylist()))' \
        test-00000-of-00001.parquet lite.jsonl

To regenerate, run `manifests.py build` with the two JSONL files, ids, revisions and parquet hashes.

## Tests

    for t in tests/test_*.py; do python3 -I "$t"; done

They use a fake ollama, a fake nanna and a stand-in for podman on loopback. They are not wired into CI.
