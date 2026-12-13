# Workflow examples

Small, curated workflow definitions. Each one shows one feature and is a starting point to copy.
[Writing workflows](../../docs/workflows.md) is the reference for every field used here.

Examples are not installed. To run them, add this directory to the repository roots in
configuration, or copy files into `<workspace>/.bcode/workflows`. Then run one by name:

```text
bcode workflows run hello --input '{"path": "."}'
```

Steps of kind `agent` and `shell.exec` run when the agent step adapter and the shell plugin are
installed. Definitions that use them validate either way.

## Definitions

| File | Shows |
|---|---|
| [`hello.workflow.toml`](hello.workflow.toml) | A shell step feeding an agent step through `needs` and an `input` expression. |
| [`approval.workflow.yaml`](approval.workflow.yaml) | A typed `wait` gate with a timeout, and a `when` guard on what follows it. |
| [`parallel-review.workflow.yaml`](parallel-review.workflow.yaml) | A `map` fan-out with `all_settled` and a concurrency limit, agent responses checked against a schema, and run limits and a default retry under `policy`. |
| [`loop-until-done.workflow.toml`](loop-until-done.workflow.toml) | A `loop` that fixes and checks until `until` holds or `max` iterations ran, reading `iteration` and `previous`. |
| [`compose.workflow.toml`](compose.workflow.toml) | `call` steps that run `hello` and `approval` as child runs and combine their outputs. |
| [`nightly-check.workflow.toml`](nightly-check.workflow.toml) | A `cron` trigger with a time zone and a missed-tick policy, mapped into the run input, plus a `manual` binding. |
| [`deploy-on-push.workflow.yaml`](deploy-on-push.workflow.yaml) | A `signal` trigger that also accepts webhook deliveries, mapping either payload into the input. |

## Formats

[`formats`](formats) holds one definition, `greet`, in TOML, YAML and JSON. The three files
read to the same definition with the same content hash. Its `sleep` step and `retry` shorthand
show how shorthands lower to the canonical form.

## Packages

[`release`](release) is a package. Its manifest,
[`workflow-package.toml`](release/workflow-package.toml), lists three members and exports two:

* `release/changelog` drafts a changelog entry. It takes `params` (`since`).
* `release/tag` calls `release-verify`, a member that is not exported, and then tags the
  release.

Two more packages combine shell steps, agent steps and `call` into everyday git work:

| Package | Exports |
|---|---|
| [`code-review`](code-review) | `code-review/diff` reviews the changes since a base revision (`--input '{"base": "origin/main"}'`); `code-review/commit` reviews one commit. Both call the internal `code-review-findings`, an agent answering with schema-checked findings. `code-review/commit` has a `git.commit` binding, `main`, that reviews every new commit on a branch in the repository the event names (`working_directory: event.repo`); set its `repo` first. |
| [`git-sync`](git-sync) | `git-sync/sync` calls the internal `git-sync-update` (fetch, then rebase onto the upstream, aborting a rebase that conflicts), runs a check command, has an agent summarise the incoming commits and pushes when asked (`--input '{"check": "cargo test", "push": false}'`). Its `cron` binding, `workdays`, syncs every half hour on weekdays in the directory its `working_directory` names; set it first. |

## Script workflows

[`scripts`](scripts) holds two workflows written as programs. Each is discovered when its
runtime plugin is installed.

| File | Shows |
|---|---|
| [`review.workflow.js`](scripts/review.workflow.js) | JavaScript: a durable `wf.map` over a definition body next to an agent, joined with `wf.all`. It has explicit keys, `meta` schemas and an `outline` for previews. |
| [`approval-loop.workflow.lua`](scripts/approval-loop.workflow.lua) | Lua: draft and approval rounds, keyed per round so a rerun reattaches to earlier rounds. It has a typed `wf.wait` with a timeout and `wf.log`. |

## Checks

Tests keep every example valid:

* [`packages/workflow/tests/examples.rs`](../../packages/workflow/tests/examples.rs) discovers
  this directory and requires every definition and package export to be ready with no
  diagnostics. Trigger kinds that plugins provide, such as `git.commit`, are stood in for
  there; the git plugin's
  [`triggers`](../../plugins/git-plugin/tests/triggers.rs) tests check the `code-review/commit`
  binding against the real kind and admit a review run for a new commit. It requires every definition to round-trip through all three formats with an
  unchanged hash, the `formats` trio to be one definition, and the example triggers to bind
  and admit an event.
* The `examples` tests of `workflow-js-plugin` and `workflow-lua-plugin` discover the scripts
  and run them end to end with stand-in agents.

A new example must be added to the expected names in `examples.rs`.
