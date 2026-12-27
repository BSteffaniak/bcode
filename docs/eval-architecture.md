# Eval Architecture

Bcode evals are a leaf capability for measuring agent, tool, prompt, and model behavior without infecting normal runtime crates.

## Boundary Rule

Eval crates are edge crates. They may depend on Bcode runtime/domain crates to execute and observe behavior, but no core/runtime/domain crate may depend on `bcode_eval` or `bcode_eval_models`.

Allowed dependency direction:

```text
bcode_cli -> bcode_eval -> bcode_eval_models
                         -> bcode_tool / bcode_model / bcode_session_models / ...
```

Forbidden dependency direction:

```text
bcode_tool / bcode_model / bcode_session / bcode_server / bcode_tui -> bcode_eval*
```

Eval-specific concepts live in eval suites, run artifacts, reports, and comparison outputs. If evals need more runtime telemetry, that telemetry must be generally useful in the owning domain and must not mention eval concepts.

## Goals

* Run reproducible suites across cases, variants, and repetitions.
* Compare tools, prompts, models, agent profiles, command workflows, and execution strategies.
* Preserve raw measurements and artifacts so scores can evolve without invalidating old runs.
* Support deterministic CI gates and local exploratory reports.
* Keep suite manifests declarative and reviewable.
* Keep execution, judging, scoring, reporting, and baselining independently extensible.

## Non-goals

* Core crates do not expose eval-specific APIs.
* Eval runs do not mutate normal session stores except through the ordinary public behavior being evaluated.
* Scores are not the source of truth; raw observations and judge results are.

## Crates

### `packages/eval/models`

`bcode_eval_models` owns stable serializable schema types:

* suites, cases, variants, judges, scoring weights, and run configuration
* run manifests and environment snapshots
* observations, measurements, artifacts, diagnostics, and judge results
* repetition/case/variant/run summaries
* comparison, baseline, and regression reports

The crate is intentionally lightweight and has no orchestration logic.

### `packages/eval`

`bcode_eval` owns implementation:

* suite loading, validation, and normalization
* run planning and artifact directory creation
* workspace isolation
* executor dispatch
* judge execution
* measurement collection
* summary, comparison, baseline, and regression reports

### `packages/cli`

The CLI is an edge integration. `bcode eval ...` should be a thin wrapper around `bcode_eval`.

## Suite Model

A suite is made of:

* run defaults
* environment capture settings
* score weights
* variants
* cases

Variants describe what changes between runs: command templates, environment overlays, prompt overlays, model/profile metadata, tool allowlists, or executor-specific settings.

Cases describe the task, fixture, prompt, timeout, case-specific environment, and judges.

## Execution Model

The implemented executor is command execution. It is intentionally general enough to evaluate shell workflows, direct CLIs, or full Bcode agent runs by invoking the existing `bcode` executable with explicit arguments.

Command templates receive concrete environment variables:

* `BCODE_EVAL_RUN_ID`
* `BCODE_EVAL_SUITE_ID`
* `BCODE_EVAL_CASE_ID`
* `BCODE_EVAL_VARIANT_ID`
* `BCODE_EVAL_REPETITION`
* `BCODE_EVAL_WORKSPACE`
* `BCODE_EVAL_PROMPT`
* `BCODE_EVAL_ARTIFACT_DIR`

The commands of executors and judges, and the isolated daemon of an agent, do not inherit the
variables that name the caller's Git repository, such as `GIT_DIR` in a hook. A suite can set them in
`env` for command variants. `GIT_CEILING_DIRECTORIES` keeps Git from finding a repository around the
output directory. A shared daemon keeps its own environment, so none of this holds for its commands.

This keeps the eval package leaf-only while still allowing full product behavior to be evaluated through normal public interfaces.

`BCODE_EVAL_RUN_ID` is the id of the run and its output directory, not of the suite.

A repetition that cannot be prepared, executed or judged is recorded with that outcome, and the
others still run. Only a run directory that cannot be written ends a run early. `fail_fast` and a
caller's exhausted execution budget stop admitting repetitions; the summary lists those that never
ran.

## Outcomes

Repetitions, judges, comparisons, regression reports and runs carry an `outcome`:

* `passed`: it ran and met every requirement. Nothing else counts as a pass.
* `failed`: it ran and missed a requirement.
* `timed_out`: it ran into its time limit, whatever the judges say about what it left behind.
* `grader_error`: it ran, but grading it broke, such as a missing expected file or an invalid regex.
* `not_measured`: it did not run, or the value to judge was never recorded.

A repetition takes the outcome of its execution unless that passed. Then a required judge that
failed decides before one that broke, and that before one without a value. A judge command that
runs into its own limit fails the repetition. An agent turn that ends in an error, is cancelled or
reaches the tool-round limit failed; one without an available provider was not measured. A
negative control of a workflow passes only when the run completed without claiming success; one
that crashed was not measured.

A group, such as a run, passed only when everything in it passed. Otherwise it takes the first
outcome in the order above that occurs in it. Required comparisons count like repetitions.

`passed` stays in the result file and is true only for the outcome `passed`. `pass_rate` is the
share of passes among the repetitions that ran. Result files without `outcome` still load: the
outcome is derived from what they recorded, which can take back a pass that an older runner gave to
a command over its time limit or to an agent whose model turn ended in an error. Their latency
included judging. It is loaded as `wall_time_with_judging_ms` and compared with no other.

**`bcode eval run` exits non-zero whenever the run did not pass, without any flag.** A script or CI
step that only wants the report has to accept these statuses:

| Status | Meaning |
|---:|---|
| 0 | the run passed |
| 10 | it failed |
| 11 | it timed out |
| 12 | grading broke |
| 13 | something was not measured |
| 1 to 4 | the command itself did not work |

`eval compare --fail-under-pass-rate` and `eval regressions --fail-on-regression` use the same
statuses. A regression check that could not be made, such as for a variant without a baseline or a
limited metric that one side lacks, is not measured, so it does not exit with 0.

## Judges

Judges are composable and structured. Implemented judges:

* `exact_diff`: compares the post-run diff against an expected patch file.
* `command`: runs validation commands in the isolated workspace.
* `file_snapshot`: compares a workspace file to an expected file. A missing workspace file fails.
* `regex`: asserts a regex appears or does not appear in a target file, stdout, stderr, or diff.
* `metric_threshold`: enforces numeric metric bounds.

Each judge emits a structured result with an outcome, optional score, diagnostics, measurements, and artifacts.

## Measurements

Measurements are raw, durable, and namespaced by string keys. Standard metrics include:

* `wall_time_ms`: the execution without judging, recorded before the judges run
* `command_exit_code`
* `stdout_bytes`
* `stderr_bytes`
* `diff_bytes`
* `diff_files_changed`
* `diff_additions`
* `diff_deletions`
* token counts of an agent, each only when the provider reported it
* judge-specific timing and pass/fail metrics

Future agent/session adapters should map existing provider/tool/session telemetry into eval measurements without changing core types.

## Improvement Campaigns

Self-improving eval work is tracked as durable campaigns under `target/bcode-evals/improvements`.
A campaign contains a baseline generation and a lineage of later generations.
Each generation records:

* parent generation and branch
* delta kind, summary, risk, rationale, patch, and overlays
* optional eval run artifact directory
* metric deltas versus parent and baseline
* verdict and promotion eligibility

A generation is compared with its parent only when both have a run. Without a parent run the
verdict is `no_baseline`; repetitions without a verdict on either side make it `needs_review`, and
so does a run that missed a required comparison or another gate although its repetitions improved.
Neither is recommended for promotion. A reviewer can promote any generation that has a run with a
pass and a parent with a run, and no other.

A campaign keeps absolute run paths and can itself be moved.

This makes iterative prompt/tool/policy experiments replayable and auditable. The campaign history is append-oriented so users can inspect every change, jump back to earlier generations, and later branch new improvement paths without losing evidence.

## Artifact Layout

Runs are stored under an output root, defaulting to `target/bcode-evals/runs`. A run ID whose
directory already holds files is refused: remove the directory or choose another ID.

```text
<run-id>/
  run.json
  suite.snapshot.toml
  events.jsonl
  summary.json
  summary.md
  cases/<case-id>/variants/<variant-id>/repetitions/<n>/
    result.json
    observations.jsonl
    metrics.json
    diff.patch
    stdout.log
    stderr.log
    workspace/
```

`diff.patch` holds only changes inside the workspace. For a workspace that is a git repository, such
as one copied from a fixture, it is the output of `git diff`, which does not list untracked files. Any
other workspace below the run's directory has nothing to compare with, even when the output root lies
inside a repository. Its files are listed with their contents, sorted by name in each directory:

* At most 64 KiB of a file and 1 MiB in total are listed. A `[truncated: ...]` line says what is
  missing.
* A binary file is only named, and so is a symbolic link, with its target. An entry that cannot be
  read is noted. `.git` is left out.
* When the contents of a file are left out, the repetition gets a warning. An `exact_diff` judge then
  breaks, and so does a `regex` judge of the diff that finds no match, because neither can tell
  (`grader_error`). Judge large or binary results with a `command` or `file_snapshot`.
* `diff_files_changed` counts all files and links, also those that are not listed. `diff_bytes`
  includes the size of contents that are left out. `diff_additions` and `diff_deletions` are 0.

A fixture used in place is compared with the repository that holds it, limited to the fixture's
directory, or listed when no repository holds it. The state before the run is not recorded: edits
that were not committed before it, by the author or by an earlier repetition, count as changes of the
run. Commit or stash them first, or use `temp_copy`.

The layout is intentionally database-free so failures are inspectable with ordinary tools.

## Scoring and Comparison

A metric that no repetition recorded is shown as `n/a` and earns no score, unlike a measured zero.
A comparison without a baseline says so instead of comparing with zero.

Correctness should usually gate success. Aggregate reports preserve per-judge pass/fail and raw metrics, then compute weighted variant scores from correctness, efficiency, speed, cost, and stability dimensions.

Comparison reports identify:

* winner by weighted score
* per-variant pass rates and averages
* per-case regressions
* metric deltas
* newly failing/flaky cases

## Baselines and Regressions

A baseline records a selected run for a suite. Regression checks compare a new run with a baseline and report correctness drops, metric increases, and new failures. Baseline files are sidecars under the eval output root and do not affect normal runtime state.
