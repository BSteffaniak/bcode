# Workflows V2: audit and design

Status: **Implemented.** Part 2 describes the shipped architecture; [`workflows.md`](workflows.md) is the authoring guide.

This document replaced the earlier workflow stack with a clean-slate durable engine and a plane-based
graph UI. Part 1 records the stack that was replaced and why. Part 2 defines the new architecture and
supersedes the thirteen earlier workflow documents.

## Settled direction

* Workflows are generic, structured, durable procedures that are first-class for LLM and agent work.
  They are usable interactively, headlessly in CI, and as the substrate for agent orchestration.
* Clean slate. There is no backward compatibility and persisted workflow data is dropped. The old
  stack is deleted first, then rebuilt.
* There is one format-neutral canonical model. TOML, YAML, TS and Lua representations interoperate.
  TS and Lua may run real logic; crash safety inside such logic is the author's responsibility.
* The durable engine follows pi-durable's semantics, adapted to bcode:
  * an atomic commit line;
  * versioned task state machines that checkpoint per phase;
  * joins on owned child tasks (`allSettled`, `failFast`, `any`);
  * durable sleep and typed signals;
  * an ownership tree with bottom-up abort;
  * idempotent submissions;
  * read-only watchers;
  * a watchable live task graph.
* Scope is the workflow engine only. An agent step is a child bcode session that keeps its existing
  persistence.
* The TS (QuickJS) and Lua (mlua) runtimes are bundled plugins that users can disable.
* Loops, evals, code review and git procedures, and packages and templates are rebuilt on the new
  core.
* Triggers have one extensible architecture, demonstrated with cron, git and file events, headless CI,
  and external signals or webhooks.
* The graph UI shows a static outline before a run and a live, growing task tree during and after it.
  Fan-outs appear as foldable clusters. The same UI component is hosted in `/workflows`, in a
  standalone `bcode-workflows` binary, and in the bundled `bcode workflows` subcommand.
* Generic graph mechanics live in BMUX.
* Secondary goal: do not preclude standard data-pipeline DAGs (partitioned, asset-style). Keep the
  door open with minimal hooks, without bending the agent-first design around them.

---

## Part 1: Audit

### 1.1 Size

| Area | Lines | Notes |
|---|---|---|
| `packages/workflow-store` | 107,427 | 138 files. At least 46% is tests. `representation/` alone is 31.5k lines. |
| `packages/workflow` | 34,423 | `lib.rs` is 26.7k lines. About 33% is tests. |
| `plugins/workflow-plugin` | ~26,000 | `tui.rs` is 11.2k lines, with 21 `too_many_lines` allows. `authoring_tui.rs` is 4.7k lines. |
| `packages/workflow-view` (+models) | 3,196 | |
| `packages/workflow-discovery` | 2,463 | |
| `packages/server` workflow code | ~40,600 | 16.3k of this is `workflow_representation/` routing. |
| `plugins/loop-plugin` | 17,865 | Builds the loop and goal graphs imperatively. |
| Client / IPC / CLI | ~105 client methods, ~121 IPC variants, ~50 `WorkflowCommand` variants | |
| Docs | 13 files, ~3,800 lines | |

About 230k lines in total, roughly 40% of them tests. The tests mostly characterise compatibility,
coexistence and coverage gaps.

### 1.2 Concepts in today's model

Load-bearing:

* **Definitions:** a content-hashed node/edge graph with JSON Schema I/O per node.
* **Runs**.
* **Activations:** a scheduled node instance.
* **Attempts:** a dispatch try, carrying a dispatch identity.
* **Receipts:** owner acknowledgement used for restart reconciliation.
* **Validated outputs**.
* **Gates:** input, approval, mutation approval and user pause.
* **Per-run execution authority fencing**.
* **Read/write resource claims**.
* **Live run-graph edits:** staged, validated, then published.

Vestigial, or present only to support the migration:

* the legacy vs `Version2` **representations** and four server "admission families";
* semantic-history coverage proofs, the public-event journal, contributor evidence and inventory
  generations;
* obligations, continuations-as-runs and recovery barriers;
* the per-construct capability matrix (`Supported` / `InProcessOnly` / `Unsupported`);
* a four-variant call-target identity built from authoring, draft, revision, preset, package, lock and
  export;
* a second, closure-based in-process executor (`WorkflowBuilder` / `Workflow::run`).

### 1.3 Root causes of "lost the plot"

1. **Online migration instead of cutover.** A second storage family was built beside the legacy one.
   As a result, every read, control and repair path needed representation-aware adapters. At least 11
   concepts are stored twice, across 165 `workflow_*` tables, indexes and triggers.
2. **No single commit log.** Events, outputs, receipts, attempts and history live in separate tables.
   About 12k lines then exist to *prove* that history is complete. With one atomic log, completeness
   holds by construction.
3. **Defending against our own older binaries.** Database triggers and write guards exist to catch
   compatible artifacts that skip semantic events.
4. **Contracts ahead of runtimes.** Retry nodes, retry edges, recursion and pending publication are
   serialisable but unsupported. This produced the capability matrix and the "unavailable" plumbing:
   511 "Unsupported" mentions and 343 "unavailable".
5. **Identity sprawl.** Authoring, draft, revision, preset, package, lock, export and run-graph
   revision all feed into what is being run.
6. **Two execution engines** with different semantics: the in-process SDK and the durable daemon.
7. **God files.** `workflow/src/lib.rs` is 26.7k lines and the plugin's `tui.rs` is 11.2k. The status
   surface is an 80-field struct with six receivers. Its event handler is 514 lines and its `poll` is
   438 lines.
8. **Invariant drift.** Hard-coded call-depth and descendant caps (8 and 64) contradict the
   recursive-composition invariant.
9. **Docs written as change logs.** 47 lines say "partial", "not yet implemented" or "outstanding",
   and docs disagree with code (for example, fan-out and retry support).
10. **Product behaviour in generic plumbing.**
    * About 25 workflow-specific methods sit on the generic `PluginTuiHost`.
    * `PluginTuiSurfaceUpdate` hard-codes `Workflow*` variants.
    * The chat TUI hosts workflow-specific streaming.
    * There are three command surfaces: the palette, the plugin's `workflow-ui <action>` CLI and the
      host's `bcode workflow` tree.

### 1.4 UI today

* `/workflow` opens two plugin surfaces: `workflow.status` (Discover and Runs modes) and
  `workflow.author`.
* Catalogs, tabs, panes, the inspector and text input use BMUX components properly.
* The **graph is hand-rolled**, about 700 lines. It uses Kahn layering, fixed 20×4 cards, straight
  connectors painted cell by cell, and hand-drawn borders. It has no routing, folding, zoom, vertical
  scroll or minimap, and it falls back to a list on cycles or narrow widths.
* Graph geometry is computed separately for painting, keyboard navigation and mouse hit-testing. They
  use different areas, so hit regions probably drift from what is painted. Tab lists are defined twice,
  and preview truncation counts `chars()`. All of this violates the BMUX layout rules in `AGENTS.md`.
* The authoring "graph canvas" is a list, even though node x/y positions and groups are persisted.
  Prompt-to-draft generation with a repair loop exists.
* A second, stringly typed legacy renderer (`surface_lines` over raw command JSON) remains as a
  fallback.

Worth carrying forward as ideas:

* renderer-neutral run and catalog projections;
* exact identity selection (run, node, attempt, child session);
* a live child-session view inside the inspector;
* typed actions with enabled/disabled reasons;
* explicit loading, stale, degraded and disconnected states;
* a schema-driven launch form that retains rejected values;
* remappable keymap scopes and narrow-terminal page degradation;
* the edge-kind glyph vocabulary;
* prompt-to-draft generation.

### 1.5 Agent-facing tools today

These tools are available only inside a running workflow. Agents use workflows mainly for **dynamic
self-expansion**: spawning parallel worker sub-agents, joining their typed results and continuing.

| Tool | Purpose |
|---|---|
| `execution_context` | Paginated reads of graph and output, with JSON-pointer projection |
| `contributor_evidence` | Reads recorded tool evidence from contributing executions |
| `stage_task_group` / `stage_delegation` | Parallel workers, a join, then a continuation |
| `stage_agent_task` / `stage_prompt_task` | Stage a single agent or prompt task |
| `stage_run_graph_edit` / `publish_run_graph_edit` / `accept_run_graph_publication` | Raw graph edits |

Every mutation is staged and then published. Payloads are opaque JSON strings.

### 1.6 Real requirements: what actually uses workflows

* **Loop and goal (`loop-plugin`) are the only product-wired workflows.**
  * They are built in Rust as a repeat loop: implementation agent, then evaluation agent with strict
    structured output, then a blocker branch to an approval or input gate, then a deterministic
    judgement block, all inside `repeat_while`.
  * Goal variants patch prompts and targets onto the graph. Swarm mode lets the agent spawn worker
    child sessions through `stage_delegation` and `stage_task_group`.
  * The graph is patched through untyped `serde_json` configuration surgery. This is the main
    fragility.
* **Eval's `Workflow` executor** runs `bcode goal …` as a subprocess and polls
  `bcode workflow inspect-run|activity-run|…`. Eleven swarm and introspection suites depend on it. The
  other executors (Command, Agent, DirectTool, Replay) and the prompt-cache eval are unaffected, apart
  from type references. `SessionProgress*` types live in `workflow-view-models`, but they are not
  workflow types.
* **Workflow-block providers:**
  * `shell exec`;
  * `harness.*` (six blocks, plus `await`);
  * `loop.judgement.evaluate`;
  * `eval.suite.validate` (unused);
  * `provider_auth.security.inspect`.
* **Code review and git:** no live dependency. The git and review blocks were removed earlier
  (`0fda13dc3`), so `docs/git-workflow-blocks.md` is stale and `code-review-plugin` has four orphaned
  operation constants. No templates are declared anywhere.
* **Examples and fixtures:**
  * `examples/workflows/` has 11 packages and 14 sources.
  * `fixtures/workflow-components/` has near-duplicates of those.
  * `fixtures/workflows/` has format-parity fixtures.

  None of these is wired to a product feature. The step vocabulary they use: `needs`, `prompt` (typed
  I/O, profile, target, `read_only`, `tool_allowlist`), `run`/`uses`, `package_call`,
  `input_expression`, `approval`, `input`, `when`, `repeat`, `parallel` and `run_limits`.
* **`packages/ralph`** is a separate, older loop system with its own SQLite store, `/ralph` and
  `bcode ralph`. It does not depend on the workflow stack, but it duplicates the loop concept.

### 1.7 Ideas worth keeping (concepts, not code)

* **Typed dataflow:** JSON Schema I/O per step; bounded, deterministic transforms over
  `input`/`state`/`deps`.
* **Per-step effect and reconciliation class:** `ReadOnly`/`Mutating`, combined with
  `IdempotentReplay`/`ReceiptStatus`/`RepairRequired`. This is exactly what decides whether replay is
  safe after a crash. It maps directly onto pi-durable's effect sandwich (commit intent → effect →
  commit outcome).
* **Retry eligibility by failure class:** an ambiguous mutation never replays; denial, schema failure
  and cancellation are terminal.
* **Authorization before effects:** deny, ask (a durable wait) or allow. The permission profile is
  pinned at admission and inherited by children.
* **Join policies:** `WaitAll`/`FailFast`/`CollectOutcomes` correspond to pi's
  `allSettled`/`failFast`/`any`.
* **Agent output policies:** structured output with bounded correction, and "retained contribution",
  where the model fills a single field.
* **Shell results as typed evidence:** exit/signal facts, digests, bounded previews and artifact spill.
  Assert on exit codes, not text.
* **Children pin exact identities.** Dispatch never re-resolves "latest".
* **Others:**
  * per-run ownership leases;
  * terminal outcomes that cannot be reopened;
  * rejecting unknown versions instead of guessing;
  * bounded keyset pagination.

### 1.8 Invariants that constrain the design

These come from `INVARIANTS.md`. Changing any of them requires explicit approval.

* **Plans remain dynamically revisable during execution.** This includes adding, replacing, removing
  and rewiring planned work.
* **Recursion is supported, governed by configurable policy,** not fixed ceilings.
* **Execution does not prescribe collaboration strategy**.
* **Workflow availability is independent of daemon artifact identity.** Several daemons, including
  different versions, can admit and execute independent workflows in the same state location.
  Authority is per run and transferable.
* **Active execution is ownership-fenced.** Detaching a workflow from its session is exempt from
  fencing.
* **Normal interactive paths are bounded,** but there is no fixed limit on graph size or lifetime.

Consequence: pi-durable assumes **one writer per storage**. Our commit line therefore has to be
**scoped per run**, with a per-run ownership lease, rather than being a single global log.

### 1.9 Graph rendering: BMUX already has most of it

The bdagster lift is largely done.

* **`bmux_arrange` (1.7k lines)** is a pure, deterministic layered layout:
  * cycle breaking and longest-path layering;
  * zone-contiguous crossing reduction;
  * isotonic placement and component packing;
  * folding by zone;
  * lineage queries.
* **`bmux_tui_components::plane` (8.4k lines)** provides:
  * an eased camera with zoom, pan and anchor;
  * a spatial index for hit-testing;
  * pointer gestures (click, hover, box-select, context, overview jump);
  * braille S-curve connectors with ink priority;
  * item detail levels (card, pill, point);
  * live embedded components;
  * nested tinted zones, an overview and a zoom slider;
  * `ArrangedPlane`, an adapter from an arrangement to the plane.

Both are parity-tested against bdag, and bdagster now keeps only domain adapters.

Missing for bcode (new, additive BMUX work):

1. **Stable incremental arrangement.** Today every layout is a full batch, and adding a single node can
   reorder or repack everything. A live, growing task tree needs order hints or seeding from the
   previous arrangement, plus pinned items.
2. **Item motion.** Only the camera animates. Nodes need eased old→new transitions and
   caller-clocked status animation.
3. **Folded-cluster summary items:** a count plus rolled-up status for fan-outs.
4. **Authoring gestures:**
   * item drag;
   * connect/rubber-band edges;
   * ports on item bounds;
   * pinned manual positions that survive relayout.
5. **Small lifts from bdagster** (~200 lines): a selection lineage helper and anchor/restore across
   relayout. These would let bdagster drop its own copies.

`bmux_mermaid` has its own layered (Sugiyama) layout for Mermaid diagrams; its README tracks
unifying it with `bmux_arrange`, which is BMUX's concern rather than Bcode's.

### 1.10 Hosting pattern: what to copy

* **`bcode git` is not embedded in the chat TUI.** Its UI owns the whole terminal, and its host trait
  is effectively unused. Copy its crate layering (models ← domain ← UI ← {CLI binary, plugin}) and its
  feature-gated bundling. Do not copy:
  * the terminal-owning `run()`;
  * the CLI parser duplicated between the plugin and the binary;
  * the 750 ms theme polling.
* **`bcode-review` is the right precedent for a standalone binary that talks to the daemon.** It has a
  UI library with a rich host trait, a shared CLI-parser crate, and a standalone binary that finds the
  installed bcode through `BcodeClient::for_installed_bcode`.
* **The bcode daemon is already the live authority for workflows,** so workflows need no git-style
  sidecar daemon.
* **Target shape:** a workflow UI *component* that renders into a given area, behind a
  `WorkflowUiHost` trait. Three hosts drive it:
  * a plugin surface for `/workflows`;
  * an in-process `StaticCliRegistration` for `bcode workflows`;
  * a client-backed standalone `bcode-workflows` binary.

  Workflow-specific methods and update variants leave the generic plugin SDK and the TUI host.

### 1.11 Existing trigger building blocks

* **File and git events:** `packages/git/live` already provides a robust watcher. It uses `notify` with
  FSEvents/inotify/polling and liveness fallback, and coalesces events through an `Engine`/`Hub`.
* **Headless CI:** `bcode run` / headless mode, plus the GitHub Actions workflows.
* **Event-subscription precedents:** the plugin observer interfaces `settled-turn-observer/v1` and
  `host-failure-observer/v1`.
* There is **no cron scheduler**, and **no webhook or signal ingress** beyond the CLI's
  `provide-input` and `resolve-approval`.

### 1.12 Data-pipeline DAG compatibility (secondary goal)

Reference: a production partitioned-asset pipeline.

* **Shape:** shallow (depth 5–7) and very wide (thousands of dynamic partitions per asset).
* **Scale:** about 130 sensors and about 125 schedules.
* **Change propagation** is content-addressed.
* **Concurrency** is limited by named pools and priorities.
* **Backfills** are batched.

Minimal engine hooks that keep the door open:

* a **stable step key** scoped to the definition, separate from the task-instance ID;
* an optional **partition key** on tasks and submissions, plus a registry of dynamic partition sets;
* a durable **output record** per (step key, partition), holding a content hash, the code version and
  upstream version references, appended atomically in the commit line. This record is what lineage
  and change cascades query;
* **triggers with persisted cursors** whose identity does not depend on deployment layout;
* **idempotency keys** on submissions, which pi-durable's `requestId` already provides;
* **admission control by pool and priority**;
* **batch tasks that settle per partition**.

The following can be libraries rather than engine features:

* automation policies;
* sweeps;
* content cascades;
* backfill chunking;
* validation checks;
* IO stores;
* freshness monitoring.

### 1.13 Deletion blast radius (delete-first)

| Consumer | Effect when the stack is deleted |
|---|---|
| `packages/server` (~40.6k workflow lines), client, IPC, CLI, plugin, plugin-sdk, TUI | Workflow plumbing removed |
| `plugins/loop-plugin` | `/loop`, `/goal` and `bcode goal` stop working until ported |
| Harness, shell, model and eval plugins | Lose the block contract |
| `packages/eval` | The Workflow executor and its 11 suites lose their target. Other executors only need type-reference cleanup. |
| `packages/bcode` | The SDK `AgentStep`, the `typed_workflow` example and tests |
| `packages/config` | `WorkflowsConfig` |
| `bundled-plugins` | The workflow plugin feature |
| `xtask/src/architecture/sql.rs` | Its tests use the workflow store as fixture names. There are no allowances to shrink, because the store used only typed Switchy APIs. |
| `INVARIANTS.md` | Workflow sections |
| Docs | 13 docs, plus stale `git-workflow-blocks.md` and orphaned review constants |
| `examples/workflows`, `fixtures/workflow*`, `scripts/release-*-workflow-lifecycle.sh` | Removed |

Must move before deleting: the `SessionProgress*` types in `workflow-view-models`, which eval and
bcode use and which are not workflow types.

---

## Part 2: Design

### 2.0 Decisions from the audit

* **The commit line is per run,** and one daemon owns it at a time through a transferable lease.
  Cross-run views (catalog, lineage, triggers) read indexes that are maintained in the same
  transaction as the run commit that changes them.
* **Plans can be revised while running in two ways:** by spawning child tasks dynamically (from
  scripts and agents), and by typed **plan edits** committed to the run log. Plan edits may touch only
  work that has not started. Started work is changed by aborting or superseding it, never by
  rewriting it.
* **`packages/ralph` is deleted** in the same sweep as the old workflow stack.
* **Eval's Workflow executor is deleted** and later rebuilt on the new run watch/inspect API.

### 2.1 Mental model

There are five concepts, and the rest is built from them.

| Concept | What it is |
|---|---|
| **Definition** | Canonical, format-neutral data: steps, data wiring, policies. It is content-hashed, and its identity is `(name, hash)`. TOML, YAML, TS and Lua are representations of it. |
| **Run** | One execution of one definition. It owns exactly one commit line and one lease, and has a root task. |
| **Task** | A durable state machine in the run's tree. A task has a kind and version, an input, a checkpoint and an owner. Its status is pending, running, waiting, sleeping, completing or terminal. Its outcome is completed, failed, aborted, orphaned or faulted. Every step becomes a task. |
| **Signal** | A typed value delivered to a task from outside: an approval, a typed input, a webhook payload or a cancellation reason. Approval and input gates are simply tasks sleeping on signals. |
| **Document** | Typed JSON state scoped to a run or a task and changed only inside commits. Examples: progress docs, loop state, an agent's retained contribution. |

Everything visible is committed first. A UI, CLI or agent tool watching a run is a read-only
subscriber to its commit line. Nothing infers state from side tables.

### 2.2 The engine (`packages/workflow`)

**Commit line.** Each run has a strictly ordered sequence of commits `(run_id, seq)`.

* A commit atomically writes:
  * task records and state transitions;
  * document operations;
  * output records;
  * signal consumption;
  * plan edits;
  * index projections.
* Commits are guarded by the run's **lease epoch**. A writer whose epoch is stale is refused inside
  the same transaction. That refusal is the whole fencing story: there are no receipts, barriers or
  coverage proofs.
* Storage uses SQLite through Switchy's typed query and schema APIs only (see the durable SQL policy in
  `AGENTS.md`). The run log is the authority. Projections such as the task table, catalog rows and
  output records are derived and written in the same transaction. Normal reads never rebuild a
  projection from the run log.

**Lease.** `runs.lease = (daemon_id, epoch, heartbeat_at)`.

* A daemon acquires a run by committing `epoch + 1`. It may do so only when the run is unowned, the
  current holder has released it, or the heartbeat has expired.
* Any daemon (any version) can admit new runs. Each run is driven by exactly one daemon at a time.
* Detaching a run from its session is a plain metadata commit that needs no lease, as the existing
  invariant requires.

**Tasks** follow pi-durable's model:

* phases with checkpoints;
* `waiting { on, policy: all_settled | fail_fast | any }` on owned children;
* `sleeping { until?, signals? }`;
* a `completing` hold while owned work drains;
* bottom-up abort.

Two refinements:

* **Effect class per task kind**, which decides recovery when a phase was cut off mid-effect:
  * `pure`: rerun.
  * `idempotent`: rerun.
  * `reconcilable`: the phase committed an external handle (a memo) before the effect, and recovery
    polls or reattaches through that handle.
  * `unsafe`: fail with `interrupted`, and never replay automatically.

  The agent step is `reconcilable`: the session ID is committed before the session starts, and a
  restart reattaches to that session. Shell steps declare `idempotent` or `unsafe`.
* **Failure classes** are `transient`, `terminal` and `ambiguous`. Retry policies apply only to
  `transient`. Denial, schema failure and cancellation are terminal.

**Identity and the hooks that keep data pipelines possible.**

* Every task carries a stable **`step_key`**, its path in the definition such as `review/workers[3]`.
  This is separate from its task ID.
* Tasks also carry an optional **`partition_key`**.
* A completed step writes an **output record**: `(definition, step_key, partition_key, content_hash,
  code_version, upstream: [output refs])`. Inspection, lineage, caching and change cascades all read
  this one record. Agent workflows ignore partitions and get lineage for free.
* Submissions carry an **idempotency key**. Resubmitting with the same key returns the existing run.

**Admission** is the point where all policy is pinned:

* the permission profile, inherited by children (not implemented: a definition with one is refused);
* configurable limits: depth, descendants, concurrency, budget and wall time, with no hard-coded caps;
* named **pools** and a **priority** used to order runs. A pool's limit is configured on, and
  enforced by, each daemon's engine over the runs it drives. A run has one driver at a time, so
  pools need no cross-daemon coordination; with several daemons the effective bound is the sum
  of their limits, which deployments size accordingly.

**One engine.** There is no separate in-process executor. Tests and embedded uses run the same engine
over an in-memory storage backend.

### 2.3 Definitions and representations

The canonical model lives in `packages/workflow/models` and is plain serde data:

```text
Workflow { name, version, description,
           input: Schema, output: Schema, params: Schema,
           steps: [Step], output_from: Expr,
           policy: { limits, pool, priority, permissions, retry }, triggers: [TriggerBinding] }
Step     { key, kind: StepKind, needs: [key], when: Expr?, input: Expr,
           output: Schema?, retry?, timeout_ms?, effect?, partition?: PartitionMapping }
```

Built-in step kinds form a small set. Everything else is contributed by plugins.

| Kind | Purpose |
|---|---|
| `agent` | A child bcode session. Fields: `prompt`, `profile`, `model`, `tools` policy, and `context`, which is `fresh`, `fork` or `shared`. The `response` field is one of the following: <br>• `text` <br>• `schema`, with bounded correction <br>• `contribute(field)`, where the model fills one field and the host keeps the rest |
| `call` | Runs a child workflow pinned to its exact `(name, hash)`. Recursion is allowed, subject to admission limits. |
| `map` | Fans out a sub-step or sub-workflow over a list, with a join policy and an optional concurrency limit. Each element is its own task, keyed `step[i]`. |
| `loop` | Repeats a body until an `Expr` holds or `max` iterations are reached. On exhaustion it either fails or emits an outcome. |
| `wait` | Sleeps until a typed signal arrives (approval or input) or a timeout expires. Covers approval, input and external-event gates. An optional `prompt` expression gives the question a gate shows. |
| `sleep` | Waits until a time or for a duration. |
| `script` | Runs a TS or Lua entry point in a runtime plugin (§2.4). |
| `<plugin>.<op>` | A plugin-contributed step, such as `shell.exec` or `harness.start`, through the versioned `workflow-step/v1` contract, which declares its schemas and effect class. |

**Expressions** for `input`, `when` and `output_from` are CEL. They are bounded and deterministic over
`input`, `params`, `steps.<key>.output`, `item` and `iteration` (§2.10).

**Representations.**

* TOML and YAML are the canonical model serialized directly. Converting between them is lossless.
* A TS or Lua file can do one of two things:
  * **Build** a static definition by exporting data, which then behaves exactly like TOML.
  * **Be** a `script` workflow (§2.4).

**Packages and templates.**

* A **package** is a directory with a manifest. It exports named definitions, and the package lock is
  just the content hashes of its members.
* A **template** is a definition with `params`, contributed by a plugin manifest.
* Discovery keeps today's good parts:
  * deterministic precedence across `.bcode/workflows`, `workflows/`, configured roots and user roots;
  * bounded, non-recursive scans;
  * invalid sources shown as diagnostics.
* There are no drafts, revisions or presets as store concepts. Authoring edits files.

### 2.4 Script workflows (TS and Lua)

* A script runs as a single `script` task. Its API calls create child tasks in the run:
  `wf.agent(...)`, `wf.step(...)` (any step kind, such as `shell.exec`), `wf.call(...)`, `wf.map(...)`,
  `wf.wait(...)` and `wf.sleep(...)`.
  Each child gets a key: either one the author passes, or the call's position in the script.
* After a crash, the script **reruns from the top**. A call whose key already has a child task attaches
  to that child, or takes its result if it has finished, instead of spawning a new one. This is cheap,
  bounded idempotency rather than full deterministic replay.
* Side effects outside the `wf.*` API are the author's responsibility, as decided.
* A script may export an optional `outline` (declared step keys and their shape) so the UI can preview
  it before it runs.
* Runtimes are bundled, disableable plugins behind one versioned `workflow-runtime/v1` contract:
  `workflow-js-plugin` (QuickJS, `bcode.workflow-js`) and `workflow-lua-plugin` (mlua,
  `bcode.workflow-lua`). The runtime itself runs in the host process (§2.8, plugin contracts);
  a disabled runtime plugin leaves its files in the catalog with a `runtime_disabled`
  diagnostic.

### 2.5 Triggers

A trigger is a plugin-contributed kind behind `workflow-trigger/v1`. A binding is
`(trigger kind, config, target workflow, input mapping)`, declared in the definition or in config.

* The daemon hosts active bindings. Each binding has a durable **cursor** whose identity is the
  binding, not where or how bcode is deployed.
* For each event, the trigger produces a submission with an idempotency key derived from the event.
  Advancing the cursor and admitting the run happen in **one commit**, so an event is never lost and
  never runs twice.

Initial kinds, enough to prove the concept:

| Kind | Notes |
|---|---|
| `manual` | `/workflows`, `bcode workflows run`, and agent tools |
| `cron` | A durable schedule. Missed ticks follow a policy: `skip`, `latest` or `all`. |
| `signal` | Named external events from `bcode workflows signal <name> --json ...`. An optional loopback HTTP ingress for webhooks is an open decision (§2.10). |
| `git.commit`, `git.ref`, `fs.change` | Contributed by `git-plugin` on top of `packages/git/live`: new commits on a branch, refs created, moved or deleted (including pushed remote-tracking refs), and files matching globs changed. |

CI is not a trigger kind. CI uses `bcode workflows run --headless --wait --json`, which returns
deterministic exit codes and a machine-readable run summary.

### 2.6 Agent-facing tools

Inputs are typed schemas, not opaque JSON strings.

| Tool | Purpose |
|---|---|
| `workflow.run` | Start a workflow (by name or inline definition). Optionally wait for it. |
| `workflow.spawn` | Inside a run: add child tasks under the caller's task. These can be `agent`, `call` or `map` tasks, with a join policy. Replaces the old `stage_task_group`, `stage_delegation` and `stage_*_task` tools. |
| `workflow.edit_plan` | Typed plan edits on work that has not started. |
| `workflow.context` | Paginated view of the run tree, outputs and documents, with JSON-pointer projection. |
| `workflow.signal` | Deliver a signal to a task the caller is allowed to address. |

**As built.** The tools are contributed by `workflow-plugin` (`tool/v2`) and run in the
daemon against its hosted engine.

* **Who calls.** The host names the calling session in the tool's workspace context. A live
  `agent` task whose memoed session is that session is the caller's step, so no extra
  linkage is stored: the agent step already commits its session id before the session exists.
* **`workflow.run`** from inside a step admits a child run of the caller's task
  (`Engine::submit_child`): it inherits the run's pinned policy, so `max_depth` and
  `max_descendants` govern recursion through runs. Elsewhere it admits a top-level run
  associated with the calling session.
* **Child runs are owned work.** A run admitted under a task (`call` steps and
  `Engine::submit_child` alike) is part of that task's ownership tree. The task's `completing`
  hold waits for its live child runs, and cancellation intent on the task (an abort mark or a
  held failure) asks for the abort of each live child run once the mark is committed: an
  `AbortRequested` record on the child's own line, which needs no lease, so it reaches the
  child whichever daemon drives it. The task's abort handler runs only after its child runs
  ended, so abort stays bottom-up across runs. The request is derived from committed state on
  every pass, so a crash between the mark and the request loses nothing: the run's next owner
  asks again, and a repeated request is harmless. A child run whose owning task ended without
  it is aborted the same way. Session detachment stays exempt: it changes only the
  association.
* **`workflow.spawn`** commits owned children under the caller's task from outside its phases
  (`Engine::spawn_tasks`): `agent`, `call` and `map` tasks keyed `<step>/<key>`. The join
  policy is committed with them as a task-scoped `bcode.join` document (`JoinGroup`), and the
  scheduler applies it like a `fail_fast` wait: a failed member of a `fail_fast` group, or a
  completed member of an `any` group, aborts the rest. The agent task sleeps while its session
  works, so it does not itself wait on them; the tool only watches for the join, and the
  agent task's `completing` hold keeps its outcome and output record back until the group
  drained. All of it is committed state, so it survives a crash and restart. Nesting through
  spawn is bounded by `[tools] max_spawn_depth` and per-call size by `max_spawn_tasks`, both
  configurable.
* **`workflow.signal`** and **`workflow.edit_plan`** address the runs of the caller's call tree,
  or the runs the calling session started.
* **`workflow.context`** reads the caller's run by default: an overview with the step's input
  and upstream outputs, or paginated `tasks`, `task`, `outputs`, `documents` and `children`
  views with JSON-pointer projection.

### 2.7 UI

**Projection.** `packages/workflow/models` defines renderer-neutral graph and inspector projections
built from the run log: nodes keyed by `step_key`, edges, clusters (a `map` or `loop` produces a
cluster) and status. Before a run starts, the outline comes from the definition, or from the script's
`outline`. A live graph merges that outline with the task nodes by `step_key`, so it shows the whole
plan from the start: each started block contributes its plan document as plan edits left it, the
definition's outline stands in until the root block starts, a `map` or `loop` body is outlined as
`<step>/<body step>` until its first element or iteration exists, a script's declared children turn
live in place, and planned members of a finished cluster show as skipped.

**Component.** `packages/workflow-ui` (`bcode_workflow_ui`) is a BMUX component that renders into a
given area. It depends on bcode only through the workflow models, the keymap and a
`WorkflowUiHost` trait covering:

* catalog and run subscriptions;
* control actions and signals;
* opening a child session;
* theme, keymap and redraw;
* clipboard and URLs.

It does not depend on the plugin SDK, client, server or TUI crates. An xtask architecture rule
enforces this.

The component has four areas:

* **Discover:** the catalog, an outline preview, and a schema-driven launch form that keeps rejected
  values.
* **Run plane:** `bmux_arrange` plus `plane` through `ArrangedPlane`, with:
  * `step_key` used as the stable item ID;
  * clusters as zones that can be folded into summary items;
  * live status inks and pulses;
  * incremental, stable relayout as tasks appear;
  * anchor restore around the selected node.
* **Inspector:** a `panel_group` beside the plane with these tabs:
  * overview;
  * input and output;
  * attempts and failures;
  * signals and gates;
  * a live child-session view;
  * definition and lineage.
* **Author:** the same plane in edit mode. You can drag, connect, add and remove steps, edit them in
  the inspector, and pin positions. Saving writes the definition back to its file
  representation.

**Hosts.**

| Host | Mechanism |
|---|---|
| `/workflows` | A plugin surface in `workflow-plugin` that adapts `PluginTuiHost` to `WorkflowUiHost`. Workflow-specific methods and update variants leave the generic plugin SDK and the TUI host. |
| `bcode workflows` | An in-process `StaticCliRegistration` that uses the shared parser in `packages/workflow-ui/cli`. |
| `bcode-workflows` | A standalone binary that finds the installed bcode with `BcodeClient::for_installed_bcode`, following the `bcode-review` pattern. |

There is one command name, `workflows`. The palette, plugin CLI and host CLI collapse into a single
CLI tree that is owned by the plugin.

**Hosts as built.**

* `/workflows` is the plugin surface `workflows`, opened by the plugin command `workflows.open`
  (slash `workflows`, palette "Workflows: Open"). An argument names a catalog entry, whose
  launch form opens, or a run (`WorkflowUi::open_target`); a run id opens at once, and any
  other name is resolved against the catalog and then the run list once they load. The
  argument completes in bcode's composer through the plugin's `composer/v1`
  contribution: the catalog seen from the invocation's canonical workspace (resolved by the
  host through `workspace-access/v1`), the workflows of recent runs and recent run ids. It is a root surface, so it takes
  the whole chat screen. Its host reaches the service through the
  same `ServiceHost` as the command line, and takes the theme, clipboard and redraws from
  `PluginTuiHost`. Opening an agent step's session is bcode's own session navigation
  (`PluginTuiAction::OpenSession`): bcode suspends the surface, lends the chat to the session,
  and bcode's exit key in that chat returns to the suspended surface with its state, so the
  selection is where it was.
* The inspector's Session tab shows a glance at the agent step's session: its activity and
  latest messages (`SessionGlance`, service operation `session-glance`, read from one bounded
  backward history page and the session's activity), refreshed every two seconds while the tab
  shows it. bcode's session view cannot be embedded, because the component depends on no
  bcode crate; the glance is plain data any host can show. The `workflows.*` keymap
  actions are registered with bcode, which validates their overrides, and the surface applies
  `[tui.keybindings.scopes."workflows.*"]`.
* The inline experience in the chat is a transcript card: a `workflow.run` result carries a
  `bcode.workflow.run` artifact that the plugin's visual adapter renders as the run's status
  and step list.
* `bcode workflows` and `bcode-workflows` run the UI with the standalone loop, which can hand
  the terminal to `bcode tui <session>` to open an agent step's session and resume after it.
  `bcode-workflows` (`packages/workflow-ui/standalone`) connects with
  `BcodeClient::for_installed_bcode`, or `--bcode`, and hosts no engine of its own.
* The standalone hosts present bcode's appearance: `ServiceHost::with_bcode_appearance`
  resolves `[tui.theme]` under the palette and profile saved in user state (or the workflow
  UI's own `[apps.workflows.theme]`), as the standalone git and review apps do, when the UI
  starts, and an appearance watcher restyles it when configuration, user state or theme
  files change.

**BMUX work (additive).** These items gate the run plane and authoring:

* stable incremental arrangement (seeding from the previous arrangement, pinned items);
* eased item transitions and a caller-clocked status animation hook;
* folded-cluster summary items;
* drag and connect gestures with ports;
* lifting lineage and anchor helpers from bdagster.

### 2.8 Crate layout

| Crate | Role |
|---|---|
| `packages/workflow/models` | Canonical definitions, task and run records, signals, view projections. A leaf crate. |
| `packages/workflow` | The engine: commit line, lease, scheduler, storage, built-in step kinds, the `manual`/`cron`/`signal` triggers, TOML/YAML codecs, discovery |
| `packages/workflow-ui` (+ `cli`, `standalone`) | The UI component, the shared CLI parser, and the `bcode-workflows` binary |
| `packages/workflow-ui/models` | Host-neutral UI view types shared by the component and its hosts. A leaf crate. |
| `packages/workflow-ui/client` | The `workflow/v1` service client the CLI and the standalone binary use |
| `plugins/workflow-plugin` (+ `models`) | Product surface: commands, `/workflows`, CLI registration, agent tools, the `agent` step adapter; `models` holds the service's BPDL contract (`workflow/v1`) |
| `plugins/workflow-js-plugin`, `plugins/workflow-lua-plugin` | Script runtimes |
| Existing plugins | Contribute steps (`shell.exec`, `loop.judge`) and triggers (`git`/`fs`) |

The daemon hosts the engine through thin server routing. The server holds no workflow product logic.

**Plugin contracts and how they cross the boundary.** Plugins extend the engine through four
versioned service interfaces, declared in plugin manifests like any other service, so only
enabled plugins contribute. Their typed payloads live in `bcode_workflow_models::contract`, so
contributing plugins depend on the models crate only.

| Contract | Crosses the boundary as | Engine side |
|---|---|---|
| `workflow-step/v1` | Typed service calls: `describe`, then one `run` call per task phase, carrying the run's working directory. A long effect answers `pending` with a handle; the engine commits it, sleeps durably and resumes with it. `abort` tells the plugin an aborted task's work should stop. | `PluginStepKind` implements `TaskKind` and forwards each phase; it checks declared schemas and applies the declared effect class (memo before a reconcilable call, an open effect around an unsafe one, and for a handle the plugin lost, a restart or `interrupted`). |
| `workflow-trigger/v1` | Typed service calls: `describe`, then repeated `poll` calls carrying the binding's cursor. The plugin keeps nothing durable and may wait, bounded, for a change before answering. | `PluginTriggerKind` implements `TriggerKind`; every returned event goes through the sink, which admits the run and advances the cursor in one commit. |
| `workflow-runtime/v1` | A typed `describe` call only. A script calls back into the engine on every `wf.*` call, which a request/response boundary cannot carry, so the runtime is linked into the host process (as the bundle's TUI registries are) and runs while its plugin is enabled. | `LinkedRuntime` entries from the workflow plugin's build (`registration::linked_runtimes`, one cargo feature per runtime, selected by the bundle when it bundles the runtime's plugin); a linked runtime whose plugin is disabled is replaced by a `DisabledRuntime` that reports `runtime_disabled`. |
| `workflow-template/v1` | A typed `describe` call returning each template's source text and format. | `collect_contributions` parses each source like a definition file and returns the templates, which the host passes to discovery; a source that does not parse is skipped with a diagnostic. |

`bcode_workflow::collect_contributions` is the one entry point: given the host's
`PluginServices` port (providers of an interface, and a typed call) and the linked runtimes, it
returns the task registry (host kinds, plugin steps and `bcode.script`), the script runtimes,
the trigger kinds and the templates, with a diagnostic for everything skipped.

**Hosting as built.**

* `workflow-plugin` owns the engine's thread in the daemon. It opens `<state dir>/workflow/workflows.db`,
  drives runs with `Engine::drive` (whose heartbeat renews leases independently of scheduling
  passes), supervises triggers, and rediscovers the trigger roots periodically. Plugins are also
  activated by short-lived local hosts, so the engine starts on its own only in the process
  registered as the daemon of its state directory; elsewhere it starts only when a service call
  reaches it.
* The service is `workflow/v1`, declared in `plugins/workflow-plugin/models/bpdl/workflow.bpdl`
  over the BPDL `workflow-model` and `workflow-ui-model` records, so callers and the plugin
  exchange checked frames. Plugin services answer requests and cannot push, so live views are
  long polls with a cursor: `watch-run` returns the commits after the caller's sequence number
  plus a fresh snapshot, and `watch-runs` and `watch-catalog` return the list or catalog when its
  revision changes.
* `packages/workflow-ui/client` implements `WorkflowUiHost` and `WorkflowCliHost` over the
  service, through `BcodeClient` or any other transport. `bcode workflows` runs on it, and so can
  `/workflows` and `bcode-workflows`.
* Step kinds, script runtimes and trigger kinds come from `registration::collect_registrations`,
  run once when the engine starts. It builds the base registry (built-ins and the `agent` step)
  and base triggers (`manual`, `cron`, `signal`), adds the linked in-process steps, and passes
  the rest to `collect_contributions`. The plugin's `PluginServices` is
  `ApplicationPluginServices` over a `BcodeClient` of its own daemon, the same route the agent
  step takes: `providers` comes from the daemon's listing of its enabled plugins' services
  (`ListPluginServices`, taken once per engine and kept in plugin-id order), and `call` is
  `invoke_plugin_service` under the call's timeout, through the daemon's normal plugin
  routing. A plugin has no handle on the daemon's plugin runtime, so the client route is the
  one available. The diagnostics (skipped contributions, disabled runtimes and steps, an
  unreachable plugin listing) are logged when the engine starts and added to every catalog's
  catalog-level diagnostics.
* `shell.exec` is served by `shell-plugin` through `workflow-step/v1`, like any other
  plugin step:
  * **Long commands.** A `run` call starts the command as a job named by the task's
    idempotency key and waits for it, bounded; a command still running answers `pending`
    with the job as its handle, and each later phase waits on it again. A repeated first call
    (after a timed-out call) finds the running job instead of starting another.
  * **Abort.** The contract's `abort` operation reaches the plugin for an aborted task that
    called it before, and kills the job's process group. A call in flight when the abort is
    requested is left at once, through the running phase's abort signal.
  * **The working directory.** `StepRunRequest.working_directory` carries the run's
    directory, which relative `cwd` values resolve against.
  * **Restarts.** Jobs live in the daemon process. After a restart a handle is unknown and
    the step answers `handle_unknown`: the engine fails the task as `interrupted` (the kind
    is `unsafe`) or, for a step declared `idempotent`, starts it again.

  A run whose plugin steps have no registered kind, because their plugin is disabled, is
  refused at admission with `step_kind_unavailable`.
* **Idle daemons stop.** The host's own connections to its daemon (the agent step's session
  calls and the plugin-service calls) are held only while a call runs, so between calls they
  are not attached clients and do not keep the daemon from an idle-only stop. Workflow runs
  are durable and do not keep a daemon alive by themselves: work in flight does (a running
  agent turn, a running plugin call), while a run parked on a timer, a signal or a gate does
  not. Stopping deactivates the plugin, which stops the engine and releases its run and
  trigger leases; the next daemon of the state location adopts the runs. Timers, cron ticks
  and trigger events are handled while a daemon runs; missed cron ticks follow the binding's
  policy.
* With `[plugins.config."bcode.workflow".webhook] enabled = true`, the host starts the loopback
  webhook listener (`bcode_workflow::webhook`, the `webhook` feature) once the engine is up,
  and stops it when the host stops: on deactivation, or when the plugin is disabled.
* Runs carry a `working_directory`, set from the submitter's workspace and inherited by
  child runs. Agent and shell steps work there.
* The agent step talks to the daemon's own sessions as a client. When a run belongs to a session,
  the agent's session is its child, with an id committed before the spawn. Otherwise a top-level
  session is created and its id committed right after. `context = "fork"` derives a session
  from the run's session (the derivation source is committed first, so a retry is identical),
  and `context = "shared"` runs the turn in the run's session.
* A daemon that dies mid-turn leaves its sessions' work unscheduled. The next daemon of the
  state location recovers them itself: at startup for every session holding a dead owner's
  lease record, and whenever it later takes a session over from one (the session layer
  announces such takeovers). Recovery ends the lost turn as interrupted and schedules queued
  input, so the agent step needs no attachment to keep a session scheduled. It continues a
  turn only when the turn ended as interrupted or the daemon that schedules the session shows
  it idle; a session another daemon may own is waited on.

### 2.9 Rebuilt features

* **Loop and goal** become bundled definitions instead of Rust graph surgery: the loop plugin
  contributes the `loop` and `goal` templates through `workflow-template/v1` and the
  `loop.judge` step through `workflow-step/v1`. Loop state travels between iterations as the
  judge's output (`previous`): feedback, the no-progress count and goal checkpoints. Swarm mode
  asks the working agent to use `workflow.spawn`. The commands `/loop`, `/goal` and `bcode goal`
  stay as thin launchers over `start-run`, and link to the run in `/workflows` instead of owning
  a UI. A goal whose planner needs the user parks on a `clarification` wait and plans again
  with the answer. Continuing a finished loop or goal starts a new run whose `continues`
  parameter names the earlier run and carries its state; the earlier run is never changed.
* **Eval** gets a `workflow` executor that starts any catalog entry through `start-run` in an
  isolated daemon and observes it through `watch-run` and `inspect-run`, capturing outcome,
  timing and every step's output. The swarm suites are ported with loop and goal variants.
* **Code review and git sync** become example packages: shell plus agent steps plus `call`, with a
  `git.commit` and a `cron` binding. Trigger bindings gained a `working_directory` mapping so
  triggered runs can work in the repository an event names.
* **Engine additions made for these:** a `map` or `loop` step's `input` becomes its body's `input`,
  so a loop can work on what earlier steps produced; a `wait` step's `prompt` is shown on its
  gate.
* **Packages and templates** work as described in §2.3.

### 2.10 Resolved decisions

1. **Expression language: CEL.** Definitions store expressions as CEL source text. Evaluation sits
   behind an engine-owned `ExpressionEvaluator` boundary, so the CEL crate never leaks into the
   models or the public contracts. The long-term goal is an in-house, CEL-compatible implementation
   that replaces the crate without changing any definition.
2. **Webhook ingress.** `bcode workflows signal` always works. In addition, an **opt-in** loopback
   HTTP listener in the daemon accepts token-authenticated webhook deliveries for `signal` bindings.
   Exposing it externally (tunnel or proxy) is up to the user. The listener is `bcode_workflow::webhook`
   (feature `webhook`), configured from the workflow plugin's configuration and started by the
   workflow host in the daemon. It refuses non-loopback addresses and requests without the
   token, and maps `POST /webhooks/<target>` to `Engine::emit_webhook`.
3. **Partitions.** The core reserves `partition_key`, the output/lineage records and a step's
   `partition` mapping (`PartitionMapping { key }`, which evaluates the key). Dynamic partition
   registries and batch tasks are designed later, on top of the core, without churning it.

### 2.11 Phases

1. **BMUX prep**, which can run in parallel with phases 2 and 3: incremental arrangement, transitions,
   cluster summaries, and the bdagster lifts.
2. **Delete sweep.**
   * Delete:
     * the workflow crates and server workflow code;
     * client, IPC and CLI workflow plumbing;
     * workflow methods in the plugin SDK and TUI;
     * the loop-plugin workflow coupling and the eval Workflow executor;
     * `packages/ralph`;
     * the old workflow docs, examples and fixtures.
   * Move the `SessionProgress*` types to their owning domain first.
   * Remove the hard-coded caps from the invariant wording only if wording changes are needed. The
     invariants themselves stay.
3. **Engine core.**
   * Models, the commit line, the lease, tasks, signals, sleep, child tasks, output records and
     admission.
   * A memory backend and a SQLite backend.
   * Crash-injection and lease-fencing conformance tests.
4. **Definitions and steps.**
   * The canonical model and TOML/YAML codecs.
   * Built-in kinds, `agent`, and `shell.exec`.
   * Discovery and packages.
   * The `bcode workflows` CLI, including headless CI mode.
5. **UI.** The component, the three hosts, Discover, the live run plane and the inspector.
6. **Loop, goal and agent tools.** Port loop and goal, add `workflow.spawn`, `context` and `signal`,
   and rebuild the eval executor.
7. **Script runtimes.** The JS and Lua plugins, call-key reattachment, and outlines.
8. **Triggers.** The contract, plus `cron`, `signal` and `git`/`fs`.
9. **Authoring and bundles.** The plane editor and the review and git example packages.
   Prompt-to-draft generation is not built.
