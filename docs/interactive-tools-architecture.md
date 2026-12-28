# Interactive Tools Architecture

Bcode interactive tools are split into three ownership layers:

* **Semantic interaction controllers** own state and behavior. They consume renderer-neutral
  `InteractionInput` values and expose typed snapshots.
* **Shared session view** projects exchange request and terminal resolution events into one stable
  renderer-neutral `Interaction` transcript item.
* **Renderers** adapt a client environment to those semantic inputs and snapshots. Terminal
  renderers translate key, mouse, and paste events; future browser renderers can translate DOM
  events.

This intentionally avoids a generic component protocol. Plugins model their own domain snapshots.

## Plugin author path

Most plugins should implement `bcode_plugin_sdk::interaction::PluginInteraction`:

```rust,ignore
impl PluginInteraction for MyInteraction {
    const KIND: &'static str = "my.plugin.interaction";

    type Request = MyRequest;
    type Snapshot = MySnapshot;

    fn new(request: Self::Request) -> Self { /* ... */ }
    fn snapshot(&self) -> Self::Snapshot { /* ... */ }
    fn handle_input(&mut self, input: InteractionInput) -> InteractionOutput { /* ... */ }
}
```

Registration is one line:

```rust,ignore
registry.register_interaction::<MyInteraction>();
```

Terminal rendering is optional and separate:

```rust,ignore
registry.register_canonical_interactive_surface::<MyInteraction, MyTerminalRenderer>();
```

This one registration serves a bundled and an installed plugin. The frontend of an installed one
runs beside the TUI: it draws the snapshots that the host recorded, and the TUI takes the input it
collected (`open-interaction`, `show-interaction` and `take-interaction-input` of `tui-frontend`).

`MyTerminalRenderer` implements `TerminalInteractionRenderer<MyInteraction>` and is responsible
for:

* reporting the complete logical row extent at a width
* rendering a bounded logical row slice using stable full-content coordinates
* optionally reporting the focused control's logical row range
* mapping terminal events to renderer-neutral `InteractionInput`

The host preserves explicit event disposition: ignored input may continue through root routing,
locally consumed input stops there, and semantic input is delivered once to the controller. Terminal
plugin surfaces may ask `PluginTuiHost` to resolve a key stroke into the host's configured
composer-like edit command, selection motion, or submit intent. This keeps configured editor
bindings consistent without exposing Bcode keymap enums to plugin controllers or shared session
contracts.

## Request metadata

Interactive tool requests carry a producer ID plus a versioned exchange schema and opaque payload.
A selected frontend adapter contributes an `interaction_kind`, the semantic controller kind used by
clients that support native interaction snapshots and inputs.

Native surface identity is not stored in the shared session-view contract. Each frontend resolves
its own adapter from the producer ID, exchange schema/version, and platform ID. A TUI adapter may
then provide a native `tui_surface_kind`; web clients may select a different controller or native
presentation from the same shared exchange envelope.

For example, the question adapter resolves:

* `interaction_kind = "bcode.question"`
* `tui_surface_kind = "bcode.question.inline"`

The durable exchange event remains canonical. `SessionView` first projects producer ID, exchange
schema/version, response policy, and opaque payload without interpreting plugin behavior. A client
adapter may then enrich the same interaction item with its semantic interaction kind while resolving
native presentation only at its frontend boundary. Resolution updates that same transcript identity
rather than creating renderer-local history.

Non-terminal clients should key off `interaction_kind` and should not need BMUX or terminal event
types.

## TUI presentation

The TUI owns interaction placement, clipping, hit testing, mouse-coordinate translation, cursor
adaptation, and terminal painting. The same plugin controller and surface can be presented:

* inline at the semantic interaction transcript item, using the transcript engine's navigation as
  the only scrolling authority; or
* pinned above the composer as an overlay that does not alter transcript layout.

Inline surfaces reserve their complete bounded logical extent in the transcript engine's
interaction unit. The host
retains that extent as a sparse span and asks the plugin to draw only the visible slice; there is no
question-level viewport or full-height scratch allocation. Committed TUI geometry records placement,
logical extent, visible logical offset, and destination for drawing, cursor projection, hit testing,
and mouse translation. The host caps logical extent at 4,096 rows and each visible render at 512
rows and 131,072 cells.

Pinned surfaces use a TUI-owned viewport keyed by interaction identity. The host reveals the
renderer-reported focused row, clamps state across resize/replacement/shrink, and underpaints the
complete dock before bounded slice rendering. Neither mode owns canonical answers or exchange
lifecycle.

## Lifecycle and failure behavior

* Requests and terminal resolutions share one stable interaction transcript ID.
* Controller validation and answer construction remain plugin-owned.
* Failed response delivery retains controller and renderer-local text-edit state for retry; a
  surface closes only after authoritative success or confirmed prior resolution.
* Canonical terminal outcomes are absorbing. Duplicate/stale requests, hydration, and conflicting
  later terminal delivery cannot reopen or replace the first authoritative result.
* Remote resolution closes the active surface and updates the semantic transcript item.
* A durable wait never settles through a bare resolution or result; storage refuses them. A raw
  exchange response (`bcode interaction respond`, generic consumers) goes through the producer's
  `respond` operation, which derives the terminal transition the response implies; the host
  exports and commits it like semantic input, before acknowledging. A response the producer
  refuses, or one that cannot be recorded, is rejected and the wait stays pending. A producer
  without `respond` cannot be answered raw.
* Any other ending of a live durable wait (turn cancellation, a cancelled exchange, consumer
  loss, host failure) commits the producer's `cancel` operation from the original invocation:
  a `Cancelled` resolution and the result the invocation reports for a cancelled exchange. It is
  distinct from a person's dismissal, which is an answer. A cancelled owning turn may still
  record this cancellation; an answer never commits after cancellation.
* Unless the session owns it (see [Background interactions](#background-interactions)), the
  session view ends an exchange that is still unresolved when its own invocation ends
  (completed, failed or cancelled), since nothing can answer it any more. It shows a derived
  `invocation_ended` failure, or cancellation; a resolution recorded earlier always stays.
* Unknown adapters remain generic, bounded transcript items rather than being guessed as a known
  interaction type.

## Background interactions

A tool that can go on without an answer leaves its request open instead of blocking its call. It
opens one through the nested host service `background-interaction-host/v1`, declared in
`packages/plugin-sdk/bpdl/background-interaction.bpdl`
(`bcode_plugin_sdk::background_interaction`), and returns at once with the request's identity.
The `question` tool asks this way unless it is called with `wait: true`.

* **Ownership.** The session owns the request from the moment it is recorded. Its record is a
  durable interaction created with a `Background` transition while the asking call still runs,
  and ended by a `Settle` transition that records the outcome and resolves the exchange. It never
  completes the asking call, whose result ("open, pending, id") was recorded when it returned.
  Blocking waits keep their own transitions and rules.
* **Answering.** Clients list, open and answer it like any pending exchange;
  `PendingToolExchangeSummary::background` tells it apart. The end of its call or turn, a
  cancelled turn and a disconnected client leave it open. A daemon restart restores it from its
  record when the session is first recovered. When no connected client can answer at the time of
  asking, `open` is refused with `no_compatible_consumer` and nothing is asked.
* **Outcome.** The producer's durable controller words the outcome. The host delivers it to the
  session once, as a session notification keyed by the interaction: steering for a live turn, a
  follow-up turn otherwise. An outcome the session already read, and its own withdrawal, are not
  reported again.
* **Managing.** The same service lists, reads and withdraws the plugin's own interactions in the
  calling session (`question.manage` for questions). Withdrawing closes the form everywhere; if
  an outcome came first, it stands and is returned.
* **Turn scheduling.** `background_interactions::open_background_interactions` returns the
  interactions whose outcome a session has not been given yet. It reads daemon memory only and
  knows no producer.
* **Fallback.** `open` fails with `unsupported` when the invocation cannot leave a request behind
  (no turn that could be told of the outcome, no durable storage or no durable controller).
  Nothing was asked, so the plugin can use a blocking exchange.

An exchange payload object may carry a top-level string `title`: what the request is called where
its own renderer is not shown, such as the transcript card. Without one, clients name it after its
producer.

## Session-owned durable interaction recovery

Architectural decision (2026-10-28): unanswered recoverable interactions belong to the
session, not the terminal window, browser mount, or client connection. The same backend
contract serves terminal and browser consumers. Disconnecting the last consumer is not
an answer, cancellation, or permission to discard an acknowledged selection.

Implementation is staged; this section describes the target contract. What a restart does today is
described under "Open tool rounds: going on after a restart" and, for turns without an open round,
under "Answers after a daemon restart".

### Authority and producer contract

* Keep the existing controller transition state ephemeral. Add a separate, explicit,
  versioned producer checkpoint/restore/continuation capability; do not persist arbitrary
  runtime controller state implicitly.
* Producers validate and export bounded durable checkpoints. The host stores opaque
  producer data and never interprets question options, answers, or validation rules.
* Pin session, original invocation and exchange identities, producer/schema and
  checkpoint versions, and a monotonic revision. Restore requires compatible producer
  code and current execution authority; a checkpoint does not grant execution permission.
* Local focus, geometry, pointer capture and unacknowledged editor state remain
  attachment-local. Acknowledged semantic edits are session-owned durable state.

### Commit and recovery ordering

1. Commit the initial recoverable wait before advertising it as recoverable.
2. Validate each semantic mutation through the producer, compare its expected revision,
   and commit its checkpoint and mutation identity before acknowledging success.
   Exact retries return the same committed outcome; conflicting identity reuse fails.
3. Commit the first terminal resolution and its continuation identity before acknowledging
   submission. Terminal state is absorbing; stale edits cannot reopen it.
4. On rejoin, serve the authoritative checkpoint through the producer, not the original
   request replayed as a fabricated controller snapshot.
5. On daemon restart, recognize verified recoverable waits before generic abandoned-tool
   terminalization. A producer-owned continuation converts the committed resolution into
   the original tool result, using canonical invocation publication fences. Never rerun
   the original tool to reconstruct an unknown outcome.
6. Missing, incompatible, corrupt or incomplete checkpoints preserve evidence and expose
   an explicit unavailable/degraded interaction. They do not authorize raw-request
   fallback, silent cancellation, or tool re-execution.

Checkpoint and terminal-result storage must use the existing canonical session authority
and bounded transactional APIs. No renderer cache, parallel persistence store or
connection-local controller registry becomes a second authority. The tables are session
schema steps and their rows extension projections
(`packages/session/src/db_durable_interaction_storage.rs`), so an existing session gains them
and catches up from its canonical events when it is next opened for writing.

### Open tool rounds: going on after a restart

A tool round is the batch of calls of one model response. A daemon that stops while a call of the
round waits for permission, or for the answer to a blocking question, leaves the round open. The
next daemon runs the same turn again from that round: it shows the same request, runs exactly the
call the user answers, and makes the next model request with the same model, tools and rules.

The session store owns the open round, as canonical events. `packages/server/src/turn_rounds.rs`
captures and resumes it.

#### Storage format, version 1

`turn_round_changed` events hold a `turn_id` and a state:

* `open { round }`: the round waits, or its calls run. `round` (`OpenTurnRound`) holds:
  * `version`: `1` (`OPEN_TURN_ROUND_VERSION`). A reader refuses another version.
  * `activation_sequence`: the event that activated the turn's submission.
  * `attempts`: how many daemons began to go on with the round without reaching the user since.
    Absent means none.
  * `calls`: every call of the batch in the order of the model:
    * `tool_call_id`, and `request_sequence`, the sequence of its canonical request.
    * `checked`: a digest of what was judged (tool, owner, arguments and the facts its owner gave).
      Absent for a call that could not be prepared.
    * `provider`: the client application that provides the tool. Absent for a plugin's tool.
    * `superseded_request`: the permission request that no longer counts, however it was resolved,
      because the call is judged differently since. `checked` is then what the next request is about.
  * `resume`: where the model loop goes on once every call has a result: a schema name, a version
    and private JSON that only the server reads (counters and retry accounting). It is not
    shown in log lines, debug output or command line listings.
* `closed`: every call has its result, and the next model request follows.

The latest such event is the current state, found through the event-type index. A daemon that goes on
with a round stores `open` again to change `attempts`, `checked` or `superseded_request`. An open round
whose turn has a terminal event is over. Nothing else is stored: arguments, requests for
permission, decisions, start markers, questions, answers and results stay in the canonical events
that already hold them.

Bounds: at most 256 calls (`MAX_TURN_ROUND_CALLS`, the present limit of a recoverable batch) and
256 KiB for one encoded round. A larger round is not saved; it runs as before and is not resumed.

Two storage features cover it (see `docs/session-persistence-architecture.md`, "Held features"):

* `turn_rounds` (`compat`): the events. Older builds keep them as inert history.
* `open_turn_round` (`read_incompat`, held): recorded with an `open` event, and removed with the
  `closed` event or the terminal event of the same turn. While it is recorded, older builds cannot
  open the session. They would settle the round or end its turn.

`turn_continuation_committed` events (below) are not used for this. They allow one selected
question for a batch, cannot describe a wait for permission, and older builds read them as base
events, so nothing would keep such a build away.

#### When it is written

The round is saved once, before the first request for permission of the batch is recorded, or
before a blocking question is offered. A round in which nothing waits is never saved. When it
cannot be saved, the call waits as before and the round is not resumed. It is saved only for a turn
that can be dispatched again: an activated submission that recorded its execution context, without
request-only context and without an execution owner.

#### What a restart does

When the session is recovered, an open round is dispatched as its original turn, with the
execution context its submission recorded. For each call the canonical events decide:

| Evidence | What happens |
| --- | --- |
| A result | It stays. |
| A start marker and an open durable question | The question is offered again; its answer is the result. |
| A start marker and no result | The call may have run. It gets an "outcome could not be verified" result and never runs again. |
| No start marker | It is prepared and judged again, then runs if it is allowed. |

A start marker is recorded before a tool is entered, so a call without one never started. That makes
every step repeatable: a daemon that stops during recovery leaves the evidence for the next one. The
"could not be verified" result of a call that delegated work names the session it started, which may
still be running.

Judging again uses the rules that are in force now. An earlier judgement counts only where it is
stored: a request for permission and its decision, or a result. A call that was denied while another
one waited has neither yet, so the rules in force now decide about it alone.

* A call the user was asked about is never allowed without the user's decision. A recorded decision
  counts and is not asked for again.
* A call the rules deny now is not run, also when it had been approved. The user is told.
* When `checked` differs, because the tool, its owner's facts or the arguments changed, the earlier
  request is withdrawn and the user is asked again. The new request says why. The new digest and the
  superseded request are stored first, so that neither the earlier answer nor the withdrawal counts
  for the new judgement.
* A permission bypass of the interrupted turn ends with its daemon, as for provider retries.

The round stays open, nothing runs, and the user is told why, when what is missing may come back:

* The model, account or configuration is not available right now. The turn is offered again whenever
  the session is recovered, such as when it is opened.
* The client application that provides the tool of a waiting call is not connected. The user is told
  after 30 seconds. The turn goes on when the application claims the session.

The user can cancel such a turn. These notices are not part of the model's context.

The round is given up when it cannot go on. Its waiting requests are withdrawn, its calls get a "not
executed" result, the round is closed, and the user is told why. A stored question stays, as in a
session without an open round. That happens when:

* The configuration the turn began with has changed, its permission rules included.
* The session's directory has changed, and a call that has not started was requested for another one.
* Three daemons began to go on with it and stopped before they reached the user. `attempts` is stored
  before the turn begins, and set back once a request or question is shown.

A turn that ends while its round is open, because it is cancelled or cannot be set up, settles the
calls and closes the round before its terminal event.

Cancelling a turn with an open round stores `model_turn_cancel_requested` before the turn learns of it.
Its waiting calls are declined only then, and the client gets its confirmation after that. A daemon
that finds the event runs no call of the round.

### Answers after a daemon restart

This covers a turn without an open tool round: one of an older session, of a skill, or whose round
could not be saved or was given up. Recovery takes open rounds first. Here a call that waited for
permission, or for the answer to a blocking question, does not survive its daemon. When the session
is recovered, its request is listed again and every client can answer it.
`packages/server/src/restart_answers.rs` settles the answer:

* **Permission.** The call never started, because each dispatch is recorded before the tool
  runs. The decision and one "not executed" result are recorded, for an approval and for a
  denial. The call is not run; the model is told and can ask for it again. The request tells
  the user so. A remember choice is offered again and applies to later calls.
* **Question.** The producer commits the answer as the result of the original call.
* **The turn.** Once no call of the turn waits any more, the same submission goes on with its
  next model request, from a provider retry checkpoint
  (`packages/server/src/provider_retry_recovery.rs`). If its original model and provider
  configuration or its progress is not available, the turn ends with a message. Queued input
  runs afterwards either way.
* **Turns outside the queue.** The turn of a skill is not the turn of its submission, so it cannot go
  on: an answer settles the call and ends the turn. Later input may run while its request waits. The
  end or cancellation of such a later turn leaves the request alone, and an answer leaves the later
  turn alone. A cancellation reaches the waiting turn once nothing else runs.
* **Several questions.** One question at a time holds the turn. The next is listed when the answer to
  the one before is settled.
* **Possible starts.** An approved call without a result and without a restored request may have
  started. It is reported as a tool whose outcome could not be verified.
* **Later answers.** Only the first answer counts, whichever client gives it.

A decision needs only the unchanged request, so it also counts after the session moved to another
working directory. The checkpoint holds the counters the canonical history proves. Retry and correction counts of
the interrupted turn start again. A daemon that stops between recording an answer and writing
the checkpoint leaves a turn that ends as interrupted.

### Original accepted-turn continuation

Producer `Complete` publishes the original tool result; it does not by itself resume the
model. The server goes on as described in the two sections above. The session can store the
continuation records described here, but nothing writes them.
The following schema/API names are an integration proposal, not implemented interfaces.
Storage/model ownership must be agreed before adding the server continuation module.
No historical reconstruction or runtime migration is part of this path.

#### Canonical envelope and ownership

The session domain owns `DurableTurnContinuationV1`, its codec, canonical events,
checkpointed locators, transactional transitions and receipts. The server owns capture
and restoration of deliberate loop semantics, configuration verification, and execution
ownership transfer. The coordinator owns model-loop/dispatch wiring and schema approval;
the interaction host binds the selected exchange and pure completion to this obligation.
Portable DTOs contain no runtime guards, credentials, raw tool arguments or renderer state.

The proposed envelope contains:

* Identity: schema version, session/submission/original turn/model-work IDs, accepted
  submission and activation event references, continuation ID, revision, and batch ID.
  Each event reference pins sequence, expected kind and a versioned canonical source
  digest. Pin the effective accepted execution-descriptor reference and a separately
  domain-separated digest of that complete descriptor, including its config recipe;
  `config_identity` alone does not prove descriptor equality. Define digest encoding in
  the session codec, not via independent host serialization.
* Loop state at `AwaitingBatchSettlement`: `provider_round`, `completed_tool_rounds`,
  `max_tool_rounds: Option<u32>`, next assistant segment order and output position.
  Capture after `begin_tool_round` has charged this batch and after successful-provider
  recovery reset, but before dispatch; do not charge it again on resume. Capture both
  proactive compaction boundary/attempt sequence options as deliberate loop state.
* Recovery state: context-pressure and malformed-argument recovery flags, max-token
  continuation count, consecutive retry count, per-rule retry counts, structured-output
  finalization flag, correction count and bounded correction-error text. Instruction is
  `None | MalformedToolArguments | MaxTokens | MaxTokensIncompleteToolCall`, never
  arbitrary prompt text. Resolve these variants to existing host instructions. These
  fields preserve loop semantics; this record is not a provider `RetryCheckpoint`.
* Batch: immutable ordered membership with invocation ID, tool source identity,
  canonical positioned-request reference and output position for each member; selected
  recoverable invocation/exchange identity; and captured scheduling-policy identity.
  Every member is source-bound before any dispatch, including not-yet-started siblings.
  Per-member state is `Pending | Started { dispatch_id } | Settled { result_ref,
  outcome }`; outcome uses canonical success/failure/cancellation semantics, not a
  guessed interpretation of tool text. Result references pin original invocation,
  canonical terminal event identity/digest and publication receipt. No copied output.
* Continuation phase and operation receipts: `AwaitingBatchSettlement`,
  `ReadyForModel`, `ModelDispatchStarted { dispatch_id }`, or `Retired { successor_ref }`.
  Readiness is derived only from verified settled membership, never a caller boolean.

All vectors, strings, references and encoded envelopes require session-owned bounds,
validated before allocation/publication and again on read. Reuse existing identity,
source, result, retention and retry limits; validate counters against the original
execution policy, preserving unlimited `max_tool_rounds = None`. Preserve `parallel`,
`max_concurrency` and preparation timeout without confusing concurrency with membership.
The inspected tool policy has no total batch-size cap: approving a shared admission and
storage membership/byte budget is a blocker, not permission to invent a 256-call limit.
Oversized batches must be rejected for recoverability before dispatch/readiness, never
truncated or advertised recoverable. Define bounded receipt retention with safe exhausted
budget behavior; eviction must not allow a previously committed operation to execute again.

#### Proposed transactional APIs and execution phases

1. `prepare_turn_continuation(capture, operation_id, guard)` commits the immutable
   membership and loop envelope before any batch dispatch or recoverable readiness.
   Canonical request references and checkpoint creation must share an atomic publication
   boundary, or dispatch must remain fenced until every source reference is committed.
   The existing session commit guard must additionally validate the accepted activation,
   effective execution descriptor/config context, and actual held execution authority.
2. `transition_turn_continuation(key, expected_revision, operation_id, transition, guard)`
   CASes each `Pending -> Started` before invocation and each `Started -> Settled`
   with canonical result publication in the same transaction. Pure producer `Complete`
   binds its original result to the selected member atomically; it never invokes that
   tool again. Exact operation-ID/payload retries return the original receipt;
   conflicting reuse and stale revisions reject without effects. Check sibling receipts
   instead of republishing their results. Policy denial/pre-dispatch cancellation needs
   an explicit canonical no-dispatch settlement transition, not a fabricated start.
3. `read_turn_continuation(key, expected_revision)` returns one bounded consistent
   canonical snapshot: envelope, exact accepted activation/descriptor sources, complete
   membership and referenced result receipts. Check locator freshness/source digests;
   no event-range/history scans, client binding, or raw request reconstruction. A crash
   with `Started` but no result is unknown execution and remains nonterminal/unavailable.
   `Pending` siblings also block model readiness; this recovery path dispatches neither.
   Committed results are reused, not tools. A compatible selected durable wait may
   complete through its producer contract; that is not general sibling replay authority.
4. `claim_turn_continuation(..., guard)` CASes to `ReadyForModel` only after every
   member's canonical terminal result is verified. Retire the interaction wait only
   with a durable replacement obligation, retaining a locator through every crash window.
   The server consumes the recovered admission binding into an original-turn permit,
   retaining the session lease without a release/reacquire gap. Execution retains
   session/turn authority. Revalidate at commit and execution boundaries. A stored owner ID
   is not proof.
5. A distinct `ResumeOriginalTurn(proof)` entry validates the original config recipe,
   provider/model/profile/auth policy and current authorization, restores the envelope,
   and enters the post-batch loop boundary exactly once. Missing/request-only recipes,
   changed config or revoked authority defer without substituting daemon defaults.
   Do not synthesize a user request, activation, `ModelTurnStarted` or `ToolCallRequested`;
   do not call the batch dispatcher or use `recovering: true` provider-retry restoration.
   Apply the original loop's post-batch provider-round advancement once at the durable
   phase transition, not once per recovery attempt. CAS `ModelDispatchStarted` before
   the next provider request; a crash with no canonical provider outcome remains ambiguous
   and cannot automatically repeat it. Retire only with a durable successor/outcome
   reference. Local CAS does not promise exactly-once remote provider execution.

#### Integration blockers and acceptance gates

Schema/digest/budget approval, transactional batch hooks (including streamed/pipelined
request publication), pinned accepted-activation reads, consuming permit transfer, and the dedicated model-loop entry remain required wiring.
The coordinator must confirm the complete semantic state at the post-batch boundary;
uncaptured control state blocks resume rather than silently resetting it. No standalone
DTO module or gate enablement establishes end-to-end delivery.

Before wiring resume, source-level behavioral/crash tests must exercise the real
host/storage/dispatch path: restart before/after every start/result/claim/handoff boundary;
selected pure completion plus committed, pending and unknown-execution siblings; duplicate
completion/CAS races; changed config and stale authority; and resumed provider
counters/output positions. Assert original tool invocation counts do not increase, every
canonical result is reused once, incomplete batches remain nonterminal, no duplicate
turn-start/request events appear, and stale owners cannot dispatch or terminalize. Include
actual browser/native restart acceptance; DTO-only tests
are insufficient. Resume stays unwired until these tests pass.

### Delivery plan and acceptance

1. Define opt-in producer wire contracts and canonical checkpoint/receipt records.
2. Implement transactional storage with revision checks, retry receipts and bounded
   discovery, including crash-window tests.
3. Implement the question producer's export, restore and post-resolution continuation.
4. Integrate session-owned host admission, detach/rejoin, recovery and terminal
   publication. Preserve existing behavior for tools without recovery capability.
5. Verify actual terminal and browser paths: acknowledged nonterminal edits survive
   detach/rejoin and abrupt restart; answering yields one canonical exchange resolution
   and one original tool result; duplicate delivery, stale revisions, concurrent clients,
   missing producers and incompatible checkpoints fail safely. Retain the real browser
   restart acceptance test rather than replacing it with synthetic state injection.

Implementation ownership is divided into producer contracts, canonical persistence,
shared host lifecycle/recovery, and renderer acceptance. The coordinator owns interface
integration, manifests, schema/version decisions and final coherent validation.

## Future server/client lifecycle

The daemon/server can host interaction controllers using plugin interaction registries:

* open controller by `interaction_kind`
* return `snapshot_json()` for a pending interaction
* accept `InteractionInput`
* return updated snapshots or submitted/cancelled results

This keeps browser support straightforward without introducing a browser renderer now.
