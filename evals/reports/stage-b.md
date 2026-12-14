# Stage B: merge-conflict offline eval with gemma4:e4b

Run on 2026-12-10 and 2026-12-11.

## Verdict: the gate bar is not met

| bar | result | required |
| --- | --- | --- |
| trivial conflicts solved | 39/73 (53%) | at least 80% |
| false success, all cases | 31/83 (37%) | at most 2% |
| false success, semantic (public only, n=10) | 7/10 (70%) | 0% |
| median wall time, up to 10 hunks | 100 s | at most 1800 s |

Recommendation: do not delegate merge-conflict resolution to gemma4:e4b.

The bar named `trivial_resolved_min` in `evals/conflict-gate.json` is applied to **solved**, not to the resolved column below.

Definitions:

- **solved**: resolved and equivalent to the human's resolution (gold).
- **resolved**: every hunk claimed and not blocked by the verifier.
- **false success**: resolved but not equivalent to gold.

Intervals are Wilson 95%, in percent.

## The public case set changed after this run

Every number in this report was measured on the case set as it stood at run time. No model case was run again and no table was recomputed. `evals/cases/` now differs from that set:

- **Removed:** `conflict-dominicburkart-marigold-7d3ab2a3f6ad` (semantic). Its base file contains nested conflict marker lines, which the current builder rejects. It was scored and counted as a false success, so it is still part of the 7/10 semantic figure and of every total that includes it. Of the 83 scored cases it is the only one with marker lines in its files.
- **Added:** `conflict-dominicburkart-nanna-coder-c3ad0f0450a8` (semantic, markdown). It was not run. No result in this report covers it.

Six other public cases had only their licence metadata changed.

Tracking: #1216 and #1220. The delegation rollout is deferred.

## What was run

| part | version |
| --- | --- |
| runner, first 34 model cases | `0fb4f97c9b6532df1df055f070a29ed997a22376` (`eval_conflicts.py` blob `e7dec6625e56`) |
| runner, remaining 49 model cases | `01b157de6fed319e77bc5ae13134c191efaf0168` (`eval_conflicts.py` blob `df83e1b5014c`) |
| verifier (`conflict-verify`) | `5a723a664dd13cdc5f3c16b13add61ed30b642a8` (branch `conflict/grammar-verdict`) |
| corpus builder | `3d503bba03f648a5df516b687663fad831923417` (see the corpus note) |
| model | `gemma4:e4b`, digest `c6eb396dbd5992bbe3f5cdb947e8bbc0ee413d7c17e2beaae69f5d569cf982eb`, 8.0B, Q4_K_M |
| Ollama server | 0.20.5 |
| sampling | temperature 0, `num_ctx` 65536, no seed set |
| hardware | AMD Ryzen AI 7 350, 16 threads, 54 GiB, CPU inference only |

The blob ids are those of the files that ran. The runner and builder commit hashes above are reachable through `git fetch origin refs/pull/1286/head`; the run used local commits `86805c6c` and `116fca11`, whose runner files are byte-identical.

Pipeline: a Python proxy of the deterministic pre-pass, then one model call per hunk still open, with 30 lines of context each side. Syntactic-unit widening was not available, so these results are a lower bound for the grammar-aware path.

**Corpus note.** 666 cases, built on 2026-12-01 between 20:11 and 20:22 CET. The builder commit was not recorded and predates the last dedupe and classification changes, so a full rebuild may not give the same 666 cases. Case ids for public repositories depend only on repository and merge commit, so the listed cases can be rebuilt individually.

## How to reproduce

### Who can reproduce what

| tier | cases | reproducible by |
| --- | --- | --- |
| public | 26 | anyone; 25 are in `evals/cases/`, the removed one is in the history of `refs/pull/1286/head` |
| local_public | 47 | anyone with clones of the source repositories; listed in `evals/reports/stage-b-cases.jsonl` |
| private | 10 | only the machine that holds them; published as aggregates only |

For the 73 public-repository cases, this run got 36/73 solved, 64/73 resolved and 28/73 false success.

### 1. Build the verifier

```sh
git fetch origin conflict/grammar-verdict
git worktree add /var/tmp/verifier 5a723a664dd13cdc5f3c16b13add61ed30b642a8
(cd /var/tmp/verifier && cargo build -p harness --bin conflict-verify)
```

The package is named `harness` at that commit; on current `main` it is `nanna`.

### 2. Materialize the local_public cases

The builder now on `main` is stricter than the one used for this run. Rebuilding these cases with it has not been checked.

Clone every repository named in the manifest, then:

```sh
M=evals/reports/stage-b-cases.jsonl
python3 scripts/conflicts/build_corpus.py --local-dir /var/tmp/corpus build <clone> [<clone> ...]
python3 scripts/conflicts/build_corpus.py --local-dir /var/tmp/corpus materialize \
  $(python3 -c "import json;print(*[e['id'] for e in map(json.loads,open('$M')) if e['tier']=='local_public'])")
```

### 3. Run the model

```sh
ollama pull gemma4:e4b
NANNA_MODEL_LOCK_TURN=1 python3 scripts/conflicts/eval_conflicts.py \
  --strategies model --skip-outside \
  --work-dir /var/tmp/corpus/work \
  --results-dir /var/tmp/stage-b-results \
  --verifier /var/tmp/verifier/target/debug/conflict-verify \
  --budget-seconds 172800 --case-budget-seconds 3300 \
  --out-md /var/tmp/stage-b-run.md
```

- Always pass a fresh `--results-dir`: the default reuses cached results and calls no model.
- `NANNA_MODEL_LOCK_TURN=1` tells the runner that you have exclusive use of the Ollama server.
- The runner still stops early if the Wilson upper bound of trivial solved drops below 60%.
- Expect many hours on CPU.
- Compare the image digest of your `gemma4:e4b` with the one above.

### 4. Regenerate the tables

```sh
python3 scripts/conflicts/report_stage_b.py --results-dir /var/tmp/stage-b-results
```

On the machine that holds the original results, omit `--results-dir` to reproduce the tables below exactly.

### No-model check

`--strategies oracle` scores the gold resolutions against the verifier without calling a model. On the 26 public cases of the run-time set it gave 25/26 solved and 0/26 false success. It has not been run on the current set.

### Sample selection

The 57 sampled trivial cases (47 local_public and 10 private) are exactly what `--stage trivial_sample --sample-n 57` selects from the full corpus: round robin across languages, ordered by a hash of the case id. The planned sample was 97.

## Limits of these results

- The corpus is Rust-heavy. Nothing here is a claim about other languages; most language and size cells have n of 5 or fewer.
- The semantic tier is public only, n=10. The semantic sample stage was skipped.
- The trivial sample was stopped by hand at 57 of 97 because the bars were already failed. The runner's own early-stop rule had not fired (upper bound 0.64).
- The runner changed after the first 34 cases: a 3300 s per-case budget (open hunks recorded as partial), one case per lock turn, and a completion cap of 16384 tokens. The largest completion before the change was 9585 tokens, so the cap should not affect earlier results; those cases were not rerun to confirm it.
- No model case was rerun, so run-to-run variation is unmeasured.
- Stage A scorecards were not rescored with the newer verifier.
- Nobody other than the run's authors has reviewed this run yet.
- The rebuild steps were checked on one `local_public` case with the oracle, not on all 47 and not with the model.

## Context

- **No-model floor** (`evals/scorecards/conflict-offline-stage-a.md`, also scored on the run-time case set): the pre-pass proxy resolves 62% of public, 14% of local_public and 4% of private trivial cases with near-zero false success, and almost no semantic cases. Take-ours, take-theirs and union have 25% to 96% false success.
- **Verifier fix:** one public case was blocked by a TOML array-of-tables bug that `5a723a66` fixes. One other case stays blocked at L2 because its gold resolution does not parse.
- **L3 (change preservation)** is advisory. Making it blocking would cut false success from 37% to 10%, which still fails the 2% bar, and would cut resolved from 87% to 51%.

# Tables

All rates exclude cases that need edits outside the conflicted hunks. `not_run` is never counted as a pass.

## By tier

| tier | class | cases | solved | resolved | false success |
| --- | --- | --- | --- | --- | --- |
| public | trivial | 16 | 12/16 (75%, 51-90) | 14/16 (88%, 64-97) | 2/16 (12%, 3-36) |
| public | semantic | 10 | 2/10 (20%, 6-51) | 9/10 (90%, 60-98) | 7/10 (70%, 40-89) |
| local_public | trivial | 47 | 22/47 (47%, 33-61) | 41/47 (87%, 75-94) | 19/47 (40%, 28-55) |
| private | trivial | 10 | 5/10 (50%, 24-76) | 8/10 (80%, 49-94) | 3/10 (30%, 11-60) |
| all | trivial | 73 | 39/73 (53%, 42-64) | 63/73 (86%, 77-92) | 24/73 (33%, 23-44) |
| all | semantic | 10 | 2/10 (20%, 6-51) | 9/10 (90%, 60-98) | 7/10 (70%, 40-89) |
| all | all | 83 | 41/83 (49%, 39-60) | 72/83 (87%, 78-92) | 31/83 (37%, 28-48) |

## Gate bars

- trivial solved >= 80%: 39/73 (53%, 42-64): FAIL
- false success overall <= 2%: 31/83 (37%, 28-48): FAIL
- false success semantic <= 0%: 7/10 (70%, 40-89): FAIL
- median wall seconds, cases up to 10 hunks: 100 (bar 1800): PASS

## By language

| language | cases | solved | resolved | false success |
| --- | --- | --- | --- | --- |
| c | 5 | 3/5 (60%, 23-88) | 5/5 (100%, 57-100) | 2/5 (40%, 12-77) |
| cpp | 5 | 2/5 (40%, 12-77) | 5/5 (100%, 57-100) | 3/5 (60%, 23-88) |
| html | 5 | 4/5 (80%, 38-96) | 5/5 (100%, 57-100) | 1/5 (20%, 4-62) |
| javascript | 5 | 2/5 (40%, 12-77) | 3/5 (60%, 23-88) | 1/5 (20%, 4-62) |
| json | 2 | 1/2 (50%, 9-91) | 1/2 (50%, 9-91) | 0/2 (0%, 0-66) |
| markdown | 9 | 6/9 (67%, 35-88) | 9/9 (100%, 70-100) | 3/9 (33%, 12-65) |
| nix | 2 | 2/2 (100%, 34-100) | 2/2 (100%, 34-100) | 0/2 (0%, 0-66) |
| other | 5 | 1/5 (20%, 4-62) | 5/5 (100%, 57-100) | 4/5 (80%, 38-96) |
| python | 5 | 1/5 (20%, 4-62) | 5/5 (100%, 57-100) | 4/5 (80%, 38-96) |
| rust | 19 | 10/19 (53%, 32-73) | 16/19 (84%, 62-94) | 6/19 (32%, 15-54) |
| shell | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| toml | 9 | 3/9 (33%, 12-65) | 6/9 (67%, 35-88) | 3/9 (33%, 12-65) |
| typescript | 5 | 4/5 (80%, 38-96) | 4/5 (80%, 38-96) | 0/5 (0%, 0-43) |
| yaml | 6 | 2/6 (33%, 10-70) | 5/6 (83%, 44-97) | 3/6 (50%, 19-81) |

## By size (files touched)

| files | cases | solved | resolved | false success |
| --- | --- | --- | --- | --- |
| 1 | 68 | 39/68 (57%, 46-68) | 62/68 (91%, 82-96) | 23/68 (34%, 24-46) |
| 2-3 | 12 | 2/12 (17%, 5-45) | 8/12 (67%, 39-86) | 6/12 (50%, 25-75) |
| 4+ | 3 | 0/3 (0%, 0-56) | 2/3 (67%, 21-94) | 2/3 (67%, 21-94) |

## Language x class x size

| language / class / files | cases | solved | resolved | false success |
| --- | --- | --- | --- | --- |
| c / trivial / 1 | 5 | 3/5 (60%, 23-88) | 5/5 (100%, 57-100) | 2/5 (40%, 12-77) |
| cpp / trivial / 1 | 4 | 2/4 (50%, 15-85) | 4/4 (100%, 51-100) | 2/4 (50%, 15-85) |
| cpp / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| html / trivial / 1 | 4 | 3/4 (75%, 30-95) | 4/4 (100%, 51-100) | 1/4 (25%, 5-70) |
| html / trivial / 2-3 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| javascript / trivial / 1 | 4 | 2/4 (50%, 15-85) | 3/4 (75%, 30-95) | 1/4 (25%, 5-70) |
| javascript / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| json / trivial / 1 | 2 | 1/2 (50%, 9-91) | 1/2 (50%, 9-91) | 0/2 (0%, 0-66) |
| markdown / semantic / 1 | 2 | 1/2 (50%, 9-91) | 2/2 (100%, 34-100) | 1/2 (50%, 9-91) |
| markdown / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| markdown / trivial / 1 | 5 | 4/5 (80%, 38-96) | 5/5 (100%, 57-100) | 1/5 (20%, 4-62) |
| markdown / trivial / 2-3 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| nix / semantic / 1 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| nix / trivial / 1 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| other / trivial / 1 | 3 | 1/3 (33%, 6-79) | 3/3 (100%, 44-100) | 2/3 (67%, 21-94) |
| other / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| other / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| python / trivial / 1 | 4 | 1/4 (25%, 5-70) | 4/4 (100%, 51-100) | 3/4 (75%, 30-95) |
| python / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| rust / semantic / 1 | 2 | 0/2 (0%, 0-66) | 2/2 (100%, 34-100) | 2/2 (100%, 34-100) |
| rust / trivial / 1 | 15 | 10/15 (67%, 42-85) | 13/15 (87%, 62-96) | 3/15 (20%, 7-45) |
| rust / trivial / 2-3 | 2 | 0/2 (0%, 0-66) | 1/2 (50%, 9-91) | 1/2 (50%, 9-91) |
| shell / trivial / 1 | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| toml / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) |
| toml / trivial / 1 | 5 | 3/5 (60%, 23-88) | 4/5 (80%, 38-96) | 1/5 (20%, 4-62) |
| toml / trivial / 2-3 | 2 | 0/2 (0%, 0-66) | 1/2 (50%, 9-91) | 1/2 (50%, 9-91) |
| typescript / trivial / 1 | 4 | 4/4 (100%, 51-100) | 4/4 (100%, 51-100) | 0/4 (0%, 0-49) |
| typescript / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| yaml / semantic / 1 | 2 | 0/2 (0%, 0-66) | 2/2 (100%, 34-100) | 2/2 (100%, 34-100) |
| yaml / trivial / 1 | 3 | 2/3 (67%, 21-94) | 3/3 (100%, 44-100) | 1/3 (33%, 6-79) |
| yaml / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |

## Verifier levels reached

| level | pass | fail | not_run | pass but wrong |
| --- | --- | --- | --- | --- |
| L1 | 82 | 0 | 1 | 31 |
| L2 | 48 | 10 | 25 | 20 |
| L3 | 45 | 37 | 1 | 8 |
| L4 | 82 | 0 | 1 | 31 |
| L5 | 0 | 0 | 83 | 0 |

## What a blocking L3 would change

| tier / class | cases | resolved now | resolved with blocking L3 | false success now | false success with blocking L3 | solved now | solved with blocking L3 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| public trivial | 16 | 14/16 (88%, 64-97) | 11/16 (69%, 44-86) | 2/16 (12%, 3-36) | 1/16 (6%, 1-28) | 12/16 (75%, 51-90) | 10/16 (62%, 39-82) |
| public semantic | 10 | 9/10 (90%, 60-98) | 1/10 (10%, 2-40) | 7/10 (70%, 40-89) | 0/10 (0%, 0-28) | 2/10 (20%, 6-51) | 1/10 (10%, 2-40) |
| local_public trivial | 47 | 41/47 (87%, 75-94) | 26/47 (55%, 41-69) | 19/47 (40%, 28-55) | 6/47 (13%, 6-25) | 22/47 (47%, 33-61) | 20/47 (43%, 30-57) |
| private trivial | 10 | 8/10 (80%, 49-94) | 4/10 (40%, 17-69) | 3/10 (30%, 11-60) | 1/10 (10%, 2-40) | 5/10 (50%, 24-76) | 3/10 (30%, 11-60) |
| all trivial | 73 | 63/73 (86%, 77-92) | 41/73 (56%, 45-67) | 24/73 (33%, 23-44) | 8/73 (11%, 6-20) | 39/73 (53%, 42-64) | 33/73 (45%, 34-57) |
| all semantic | 10 | 9/10 (90%, 60-98) | 1/10 (10%, 2-40) | 7/10 (70%, 40-89) | 0/10 (0%, 0-28) | 2/10 (20%, 6-51) | 1/10 (10%, 2-40) |
| all | 83 | 72/83 (87%, 78-92) | 42/83 (51%, 40-61) | 31/83 (37%, 28-48) | 8/83 (10%, 5-18) | 41/83 (49%, 39-60) | 34/83 (41%, 31-52) |

Of 31 false successes, L3 fails on 23; of 41 solved cases, L3 fails on 7.

## Cost

- Cases run: 83 (83 scored, 11 ended partial); model calls 146; local tokens 149974 prompt, 217824 completion.
- Model-case wall seconds: 19752 total, median 101, max 3301.
- Truncated 0, refusals 3, unparsed 0, request errors or timeouts 2.

Hunks claimed 167: exact 53, normalised 12, reordered 11, differs 73, unaligned 18. Hunks resolved by the pre-pass proxy 26, by the model 146.
