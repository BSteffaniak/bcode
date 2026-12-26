# Model-specific context compaction

Bcode applies automatic compaction policy to an effective concrete model ID. Unspecified
model-specific fields inherit from `[model.compaction]`.

```toml
[model.compaction]
mode = "auto"
backend = "auto"
proactive_threshold_percent = 90
keep_recent_tokens = 20000
experimental_adaptive_packing = false

[model.compaction.models."gpt-5.6-sol"]
provider_plugin_id = "bcode.amazon-bedrock"
mode = "proactive_and_overflow"
proactive_threshold_tokens = 268000
```

Use the reported provider and effective model IDs. Optional `provider_plugin_id` prevents an
override matching an identically named model from another provider. Absolute
`proactive_threshold_tokens` takes precedence over percentages and measures the estimated complete
candidate input request. The trigger is capped at safe input capacity after output reserve and
safety margin. Billing accounting can differ: leave a buffer below hard pricing boundaries.
Defining a threshold alone does not enable proactive compaction; select `proactive` or
`proactive_and_overflow`. Backend `auto` prefers supported provider-native compaction, otherwise local.

## Continuation safety

Recent retention preserves complete tool exchanges, not necessarily an entire long-running user
turn. Parallel batches and unresolved calls stay together. Local synthesis processes chronological,
attributed source fragments from complete selected conversational units. Oversized user directives
are fragmented without dropping their endings. Tool results use bounded, untrusted context
projections; compaction does not preserve every artifact byte.

Structured summaries separate current user scope with canonical source references from derived
continuation facts. Only user corrections can supersede conflicting user scope; assistant or tool
claims cannot authorize work or remove restrictions. Summaries are assistant recollection, never
system instructions. Legacy attribution is not invented. Existing scope/supersession validators
remain in the synthesis path; incomplete, invalid or oversized output is rejected, not clipped.
Request-only guidance and assembled provider requests are not portable summary sources.

### Host-preserved user context

New capacity-aware operations use `bcode.compaction.protected.v1`. The host preserves selected
canonical user records byte-for-byte in chronological order, with source sequences and complete
fragment coverage. The model returns only `bcode.compaction.recollection.v1` derived continuation
sections. There is no scope extraction, reconciliation or supersession field in this response.
Unknown fields are rejected; invalid destructive proposals cannot remove restrictions.

Model-context projection restores complete protected bodies as historical **user** messages,
followed by assistant recollection. They are not system instructions. Later explicit corrections
retain normal user chronology and scope; independent earlier constraints remain available. Prior
accepted scope remains explicitly legacy attributed recollection, never promoted to exact user text.
No normal read replays canonical history to reconstruct older user records.

#### User records stored by reference

Verbatim protected records may occupy at most half of the carried summary storage bound; the rest
stays available to derived continuation. Every user message, including automatic host or plugin
notifications delivered as user turns, is a protected record, so in a long session the records alone
eventually exceed any fixed bound. When they do, the host stores records by reference instead of
copying them: a reference names a span of canonical user sequences (`sequence` through
`through_sequence`), the number of user records it covers and their exact byte count. The canonical
event log holds their exact text; nothing is clipped or rewritten. Order of selection:

1. an earlier exact duplicate of a later verbatim message (its text stays in view);
2. the oldest record, keeping the founding (first) request and the newest message;
3. the founding request;
4. the newest message, only when it alone exceeds the bound (also while its fragments still arrive).

Adjacent complete references merge into one span, so references stay bounded by the verbatim
records around them. Selection is deterministic, so checkpoint verification reproduces it from
canonical source. The synthesis request that moves records to a reference still shows their exact
text, and a host note names them so the continuation carries their still-applicable requirements,
restrictions and open requests. Model-context projection renders each span as assistant recollection
naming its sequences, never as user text and without reading canonical history.

A summary containing a reference uses format `bcode.compaction.protected.v2` (identical to v1 plus
the optional `reference` on a record); a summary without one stays v1. Events carrying a v2 summary
record the `write_incompat` storage feature `compaction_user_references`: older builds project such
a summary as opaque recollection and cannot continue its compaction chain.

The host validates exact offsets, coverage, source/manifest identities and retained legacy scope
on resume. New checkpoints contain `protected_contract: 2` (records beyond the verbatim bound are
stored by reference); `protected_contract: 1` checkpoints resume under their verbatim-only contract
and may not contain references. Older executors reject unknown contract values. Packing has a
distinct compatibility identity. Operation lookup retains its frozen namespace
so a changed prompt cannot hide exhausted or unresolved work. Incompatible retained operations
continue through the existing fenced recovery path, not an allowance reset. Old scope-edit response
contracts below remain compatibility handling, not the new synthesis path.

Protection has a real capacity cost: user records are never shortened or clipped. Generated
continuation can be consolidated, but the complete projected request must still fit the selected
capacity and required reclaim. If protected content cannot fit even after storing records by
reference (only legacy attributed scope remains verbatim), no marker is published and the
`compaction_protected_capacity` error preserves the boundary when even the protected-context sizing floor cannot fit. Compaction is not unlimited archival compression.

Operation diagnostics use `compaction_diagnostic_v1`, exposed by bounded `session compaction-status`
inspection. A SHA-256 identifier correlates the exact private operation namespace without exposing
it. Each activation has a separate identifier; every provider attempt carries its actual request ID,
contract and synthesis chunk/repair position (consolidation uses its own attempt and no source chunk).
Contract/schema, complete-response capacity, semantic merge and consolidation rejection paths retain
closed reason codes, byte counts and digests, never response bodies. Incomplete/oversized streamed
responses report their rejection without pretending a digest of partial text represents a complete
response. Request dispatch intent, returned/failed/blocked/cancelled outcomes, activation failure,
publication validation/commit intent and publication outcomes are separately observable. A dispatch
intent is not proof of provider dispatch or settlement.

Diagnostic append errors propagate rather than silently dropping evidence. The committed observation
(including canonical marker sequence) is appended **atomically with marker and checkpoint retirement**
in both durable and memory storage; stale or failed commits cannot leave a false committed diagnostic.
A crash or unavailable store can leave an activation/request without an outcome: inspection does not
fabricate one or claim complete transport evidence. Observations never confer retry, resume or
publication authority and do not reset budgets. Failures before operation resolution have an activation
ID but explicitly no operation ID. Legacy rejection diagnostics remain readable without fabricated
correlation. Unknown versions or invalid/untrusted fields surface degraded evidence without exposing
arbitrary text. No historical data is repaired or backfilled during inspection.

### Scope-update compatibility contract

Local synthesis uses `packages/server/src/context_compaction_synthesis.rs`. The model is asked for
`bcode.compaction.scope-update.v1`, containing `current_scope`, `reconciles`, and `continuation`.
This is a response contract, not a new durable summary format: the host merges accepted updates
into the existing `bcode.compaction.scope.v2` envelope.

* Omitted unchanged scope is copied verbatim by the host. Exact echoes are allowed; paraphrasing
  established scope under its completed source is rejected rather than silently normalized.
* New scope cites eligible canonical user sequences. A newer user source contributing this chunk
  may declare older sources in `supersedes`. These are per-response changes, not an accumulating
  authorization history. Updates reject sequence-only supersession when that source contains
  multiple distinct statements: it cannot safely identify which independent restriction changed.
  Repair retains the protected scope and records the correction as unresolved rather than
  inventing broader permission. Legacy full envelopes retain their existing group-replacement
  compatibility semantics.
* `reconciles` explicitly names unfinished user sources contributing further fragments in this
  chunk. Each named source needs replacement scope under the same canonical sequence, including
  when its final fragment corrects a provisional interpretation. Completed or unrelated sources
  cannot be reconciled. Unfinished status advances only after acceptance.
* `continuation` replaces the previous derived continuation. The prompt asks the model to carry
  forward relevant evidence, blockers and unresolved work; the host does not independently prove
  that this replacement retains every fact.

Compatibility with full `bcode.compaction.scope.v2` responses remains strict: omission of unchanged
established scope is an error, not an implicit update. A full response may replace scope only through
eligible supersession or unfinished-source reconciliation; reconciliation cannot silently retire
an established provisional source without replacement scope. Free-text legacy summaries remain
unverified derived input, not newly attributed user authorization.

Legacy full-envelope supersession replaces an entire source-sequence scope group. The prompt requires the
replacement to preserve independent applicable restrictions, but the validator does not mechanically
prove that a partial correction retained every other restriction from that same source. Host copying
protects unchanged groups; it does not establish semantic completeness of new scope, replacements or
continuation. Keep this limitation distinct from successful structural validation.

### Carry budgets and bounded repair

The legacy compatibility path reports remaining JSON-encoded continuation space after serializing
established scope with an empty continuation, and applies its 6,000-character merged-envelope guard.
That legacy character accounting is not the current capacity-aware token policy described below.
Escapes count toward serialized guards; protected scope is never clipped to fit. If scope plus a
valid continuation cannot fit the applicable guards and complete-request capacity, synthesis fails
without advancing the marker. Host preservation reduces unnecessary regeneration but does not
guarantee compaction progress.

Repair uses typed rejection reasons, including invalid JSON, unsupported format, invalid source or
supersession, unauthorized scope changes, missing scope, invalid reconciliation, and wire/carry
budget failures. The repair prompt retains the complete base carry and selected source fragments.
It attaches the rejected response whole as an untrusted diagnostic JSON string only within the
attachment allowance; otherwise it explicitly reports the attachment unavailable or oversized.
Rejected output is not canonical evidence. After a restart without a retained rejected response,
the repair prompt does not assume that the previous reserved attempt succeeded.

Repair still consumes the existing second durable slot for that chunk, not a new retry allowance.
Exhaustion reports a rejected synthesis and leaves the old marker unchanged; accepted earlier chunks
remain durable. Experimental packing budgets the real repair formatter, bounded diagnostic escaping
and reconciliation eligibility as well as the original request, then checks actual request capacity
again. Capacity checks can still reject work; reservations are not refunded.

### Capacity-aware section synthesis

Current local synthesis asks for `bcode.compaction.section-update.v1`. Its derived continuation
contains versioned `decisions`, `active_work_blockers`, `findings_evidence`, and `background`
sections. Ordinary updates append new evidence; omitted sections and established scope are
host-preserved. Explicit consolidation replaces derived sections only and cannot advance source
coverage or change user scope. Statement-targeted supersession names both the exact old statement
and its newer user-attributed replacement, preserving independent siblings. Older full-envelope
responses retain strict compatibility validation, including explicit provisional-source replacement.

The old 6,000-character acceptance ceiling is not used for current capacity-aware operations.
A frozen resolved policy uses the shared semantic estimator on complete before and retained
requests, including real summary framing, retained history, system/tool overhead, output reserve,
and safety margin. The preferred 2,000-token target is guidance, not an acceptance ceiling.
Larger valid summaries may be accepted if the actual retained request fits and ordinary compaction
reclaims space. Explicit same-boundary reconstruction uses capacity-only validation; it may grow.
Independent allocation limits remain 65,536 summary bytes and 262,144 response bytes; they are not
token estimates or a guarantee of retaining arbitrarily much information. Scope and coverage checks
remain mandatory in addition to capacity checks.

The complete resolved policy and resource guards are frozen in checkpoints. Append-only tail changes
do not replenish request allowances; final assembled-request validation still checks actual capacity.
Consolidation has independently persisted finite reservations and an explicit unresolved phase.
Interrupted consolidation cannot be certified complete by an earlier accepted source chunk.

## Implemented durable local checkpoint path

The current implementation is in `packages/server/src/context_compaction_checkpoint.rs`, with
session contracts in `packages/session/models/src/compaction_checkpoint.rs` and
`packages/session/src/compaction_checkpoint.rs`. These are operational evidence, not a second
history store or execution authority. Original canonical history remains authoritative; only a
committed compaction marker changes model context.

The actual `SessionManager` APIs are:

* `session_compaction_checkpoint(session_id, key)`: bounded exact-key canonical lookup.
* `append_compaction_checkpoint(session_id, key, payload)`: serialized operational append;
  `None` records retirement without erasing evidence.
* `commit_compaction_checkpoint(session_id, CompactionCheckpointCommit)`: validates expected
  checkpoint sequence, prior marker and ordered source identities, then atomically publishes the
  final marker and checkpoint retirement. Persistent sessions use the storage transaction;
  in-memory sessions validate and publish both events in one serialized actor command, without an
  intervening await. In-memory evidence does not survive process loss.

The version-1 `CompactionSynthesisCheckpoint` envelope is a reserved canonical
`TraceEvent::ProviderEvent`, independent of optional tracing. It has a bounded operation key
(1,024 UTF-8 bytes) and host-versioned payload (256 KiB maximum). Session storage enforces envelope
bounds; the host interprets source, carry and allowances. A disposable indexed projection locates
the latest exact-key event and verifies it against canonical evidence. Missing, corrupt or
incompatible required state fails closed, without recent-history scanning or read-time reindexing.
Storage uses the existing typed Switchy/session transaction path, not new raw SQL. Writer/projection
compatibility and migration are session-owned; see [session persistence](session-persistence-architecture.md).

The operation namespace includes the prior marker, concrete provider/model, authentication-profile
reference, tool projection limit, planning policy, and synthesis prompt/format. It excludes the
active turn and newly selected prefix: appended follow-ups do not hide accepted work or reset its
budget. The host freezes the covered boundary, canonical source digest and chunk-digest manifest;
resume reconstructs that boundary and verifies source, manifest and packing policy. This is not a
promise to accept arbitrary configuration changes or a general source-generation certificate.
Publication accepts at most 4,096 source identities and checks them transactionally. New tail events
remain outside the frozen boundary; a changed marker/source conflicts rather than silently rebasing.

`LocalCheckpoint` retains structured evidence, next chunk, user-source and unfinished-source sets,
and per-chunk request counts. Accepted carry is saved only after merged synthesis validation passes
and unfinished-source bookkeeping is updated. Later fragments may reconcile the same unfinished
directive; unrelated established scope remains subject to preservation/supersession checks. Resume
restores these sets rather than inferring completion from summary text. No streaming delta becomes
accepted carry.

Decode rejects inconsistent retained acceptance state before automatic recovery consults its cursor:
accepted carry needs nonempty continuation and an exact user-source set equal to retained scope
sources plus unfinished sources; scope statements must be nonempty and cite retained users. Cursor,
request-count, format and carry bounds are also checked. Full source/manifest verification remains a
separate requirement for synthesis resume. A cursor or reserved request alone is not proof that a
chunk was accepted, and decode integrity does not establish semantic retention or execution authority.

Each provider attempt reserves and saves a slot before dispatch, including repairs and ambiguous
interrupted attempts. Accepted chunks are skipped on resume; reservations are not refunded, except
for a request that was never sent because its turn was cancelled first, for example during the
credential lookup or the wait before a retry.
The two-attempt-per-chunk limit of an operation survives restart. The source bounds remain: 32 base chunks, 2,000-byte fragments and legacy 16,000 input bound.
Current carry uses the frozen capacity policy and independent byte guards described above; the
6,000-character limit applies only to the legacy compatibility validator. These are not interchangeable token units. The implementation does **not** provide the
previously proposed six independent reservation/creation/acceptance APIs, nor a general durable
ledger of elapsed time, decoded bytes or every recovery allowance.

Cancellation is checked through provider processing and final publication under the marker-commit
gate. Invalid synthesis, unfinished sources, cancellation or insufficient net reclaim leave the
old marker unchanged; previously durable carry can be reused by later admitted work. Atomic marker
plus retirement prevents a half-published boundary. Normal ownership, admission and policy checks
still govern execution: accepted carry alone cannot reopen a cancelled turn, prove an ambiguous call
had no effects, or authorize automatic daemon recovery. Original-activation recovery uses a separate
protected checkpoint.

Cancellation cleanup drains bounded provider events and records the latest cumulative usage only
when that same invocation supplies an explicit `TurnFinished`. A local cancellation token, a
preterminal usage snapshot, or a provider's scratch artifact cannot certify request settlement.
Without authoritative final evidence the reservation remains consumed and recovery reports an
unsettled-request blocker. Setup, synthesis, and publication execute as separate awaited stages
on the owning task; task-local recovery authority and publication fencing are not transferred to
detached work.

### Cancelled and blocked operations

A cancellation that somebody requested is a known end, not an uncertain failure. The checkpoint
records it apart from a crash or a lost connection. The next admitted turn that needs the
compaction replaces the cancelled operation the way manual compaction does: version-2 abandonment
keeps the old checkpoint, its spent requests and accepted chunks, and gives the replacement its own
bounded allowance. When recent history cannot prove the whole operation (another operation ran in
between, or it is too long ago), or the chain already holds eight supersessions, the cancelled
operation is retired and a fresh one starts under the same key, without its accepted chunks. A
replacement has a deadline. When it is cancelled while no request is outstanding, it can go on until
then, and after the deadline it counts as cancelled and is replaced in the same way. The
old checkpoints stay in canonical history either way. An older build rejects a checkpoint that
records a cancellation as incompatible rather than resuming it.

Every other block stays: a request without a known outcome after a crash or a lost connection, a
spent allowance, an unresolved consolidation. When it stops a compaction after a context overflow or
an output limit, the error names `/compact` as the way out. That is an operation of its own, and the
marker it publishes moves the session past the blocked one. A blocked proactive operation shares its
key with `/compact`, which therefore does not replace it: its notice names the explicit recovery
commands, which can abandon an unresolved request.

A provider-native operation has one reservation, written before the call. A requested cancellation
marks it as cancelled, also when the turn is cancelled after the native answer but before the
marker is published, and a later compaction starts a new native operation. A reservation that a
crash or a failure left stays unresolved: `auto` continues with local synthesis, and
`provider-native` fails until the backend is set to `local` and `/compact` is run.

## Protected automatic compaction recovery

Automatic proactive and overflow compaction can persist a version-2 provider-retry checkpoint,
implemented in `packages/server/src/compaction_recovery.rs` and
`packages/server/src/provider_retry_recovery.rs`. This is distinct from the version-1 local
synthesis envelope. It binds the original activation, retry counters, round/output positions and
selected compaction plan to a protected phase. Manual compaction does not acquire this automatic
turn-recovery authority.

Recovery verifies the original execution descriptor and session ownership; it does not
substitute the replacement daemon's configuration. Config-recovery sources are replayed under the
daemon's `[config_recovery]` read policy (any loaded file by default, or confined roots), and a
source whose content changed since capture is refused. A recovery dispatch matches the activated FIFO record by session ID,
activation sequence, submission ID and turn target. It cannot skip the oldest unresolved
submission, activate input twice, or replay tool work. Terminal turn evidence stays terminal.

A `Safe` phase can resume. A `Local` dispatch can resume only if canonical accepted-chunk evidence
proves that exact reserved chunk was durably accepted. A reservation alone is insufficient.
Interrupted native dispatch and local dispatch without accepted evidence terminate with an
unresolved-outcome error and do not replay the request. Cancellation retains cancellation semantics.
Once the old activation settles, later admitted work may reuse valid local carry; this is not proof
that the interrupted provider call had no effects. Retained native snapshots still require normal
provider/model/authentication/format compatibility checks.

Overflow recovery can additionally retain an optional bounded diagnostic from the normalized
provider error: code and message are control-character-filtered and capped at 128 and 1,024
characters respectively. Failure can report the original overflow alongside the recovery failure.
Older records without that diagnostic remain supported. These operational details are not exposed
by the secret-safe compaction inspection page.

## Bounded compaction inspection

`bcode session compaction-status <session-id> [--before SEQ] [--limit N] [--json]` reads typed
historical compaction evidence without restoring or executing a checkpoint. The default limit is
50, with 1..=200 indexed candidates per page, not matching entries. Follow the returned continuation
cursor unchanged, including after an empty page with `has_more`. Byte and structural exhaustion,
unsupported evidence and failed validation are reported as degraded coverage, not guessed progress.

The versioned page exposes closed phase/resume/blocker values and optional validated counters.
Older lifecycle evidence does not imply recorded counters or resumability. It omits operation keys,
summary/carry text, source manifests, provider diagnostics and opaque checkpoint payloads; historical
terminal entries are not live work. This bounded observation is neither execution authority nor
repair and does not replay history.

Canonical history/range/source-page and export APIs retain exact event evidence. Semantic
presentation uses payload-free copies of operational compaction-synthesis checkpoints instead of
publishing private carry; redaction does not rewrite or retire canonical records. Request-only
context remains excluded from durable checkpoint and marker content.

## Experimental adaptive packing

`experimental_adaptive_packing` is implemented and ships **disabled by default**, including inherited
model-specific opt-in support. Disabled mode preserves legacy chunks. Enabled mode merges complete
chronological chunks only when complete original and repair requests fit the selected model's safe
input capacity, with a conservative carried-summary reserve. Actual synthesis requests are checked
again against capacity. Fragments are not clipped, reordered or split by packing. Packing identity
is checkpointed; switching policy cannot reinterpret retained work. This changes request packing,
not recent-tail retention, and is experimental pending semantic quality evaluation.

Native compaction is not made resumable by local checkpoints. Explicit native recompaction includes
the previous marker, retaining existing provider/model/authentication/format compatibility and
portable fallback behavior. Local carry cannot certify an interrupted native request or opaque
snapshot as reusable. Request-only data must not leak through either path.

Adaptive packing version 2 reserves feasible token-based carry headroom, not the independent
maximum allocation guards as hypothetical escaped model input. Both the complete initial request
and targeted repair must fit. A rejected response is optional untrusted diagnostic material; repair
omits the entire attachment when it cannot fit, without clipping canonical source or accepted carry.
Actual synthesis requests retain their capacity checks, and incompatible retained packing identities
require explicit replacement rather than silently reinterpreting accepted work.

## Evidence and remaining gaps

The offline gate is `scripts/check-compaction-eval.sh`: verifier tests, repeated explicit compaction,
automatic cancellation/restart/crash cases, explicit failed-operation recovery, policy mismatch,
stale/duplicate candidate checks, and forced consolidation drivers using an identified fake-provider
binary and isolated state. Held synthesis/consolidation gates also require an unrelated session's
exact admitted turn to complete before release. The drivers retain evidence and fail rather than
skip missing preparation, consolidation or canonical settlement.

The progressive growth fixture alone does **not** establish reclaim: a carry above 6,000 characters
can be valid without any consolidation. `run_consolidation.py --finish-consolidation` separately
requires an observed production consolidation request, meaningful carry shortening, positive frozen
net-reclaim requirement, atomic marker and the original turn's completed outcome. Its interruption
mode instead exercises cancellation and explicit recovery; it does not claim successful compression
under the old pressure. These are executable gate requirements, not a claim that an unrun binary
has passed them.

Restart/crash fixtures retain a genuine original execution descriptor with private config
inside the session root; config confinement must not be relaxed to make a fixture recoverable.
The recorded restart/crash cases exercise original-activation unresolved-outcome settlement without
targeted cancellation, then later admission and accepted-carry reuse. They do not demonstrate replay
of ambiguous work or lossless semantic retention.

Fake-provider fixtures establish structural coverage, attribution, cancellation, durable carry,
request-only exclusion and actual post-marker request composition. Their canned marker language
is not evidence of natural-language understanding. No live semantic retention evaluation has run.
The [retention corpus and scoring protocol](../fixtures/evals/compaction/README.md#natural-language-retention-evaluation)
predeclare that separate comparison. The executable corpus adapter currently uses independent
accumulated-prefix diagnostic trials: the supported CLI cannot append role-faithful assistant/tool
batches to an existing session. Enforceable provider-spending budgets and other frozen-protocol
boundaries remain barriers; operation/wall limits do not substitute for a spending cap. Live mode
remains blocked, not merely awaiting a flag. Adaptive packing remains default-off; real-model
quality and semantic retention across repeated compactions remain unproven. Structural validators
do not make compaction lossless.

## Single local execution engine

All admitted local synthesis uses capacity-first packing and replacement narrative updates.
Fixed-character packing is not a runtime execution option. The migration domain reconstructs
known historical source manifests solely to validate conversion, never to dispatch old batches.
An ownership-fenced atomic supersession preserves the original canonical checkpoint, verifies
terminal request settlement, retains accepted evidence and carries every consumed reservation
forward. Only the unprocessed source suffix is repacked. Complete accepted selections require no
new synthesis request. Unknown formats and unproved settlement remain explicit blockers.
Conversion has one durable additional request allowance; daemon restart and repeated submission
cannot replenish it. Its dispatch allowance cannot invalidate a complete settled candidate.

## Modern capacity-first synthesis

New local operations try the complete selected source in one request, using the canonical
estimator and actual request schema. Only infeasible complete inputs use chronological packing.
Retired character-batched checkpoints are converted once through migration-owned source validation;
their old packing policy is never used for dispatch. The old experimental config switch remains
parseable but does not select an execution engine.
Section-update v2 replaces supplied derived narrative sections while protecting instruction
provenance and exact supersession targets. V1 remains append-only for old responses/checkpoints.
Allocation/serialization guards still fail closed rather than clipping content. Reference-backed
oversized checkpoints are not implemented by this path.

Automatic corrective deadlines gate provider dispatch, not accepted evidence publication.
Completed settled checkpoints can finish host-only validation/commit after dispatch expiry.
When a corrective grant follows a restart, finalization uses that same grant rather than
reapplying the older restart deadline; pending or incomplete corrective work cannot publish.
Restart deadlines likewise gate provider dispatch: once every chunk is accepted and settled, an
elapsed restart deadline does not block publication, while incomplete restart work cannot publish.
Public application errors distinguish restart deadline expiry, corrective deadline expiry, and
corrective allowance exhaustion without exposing provider response bodies or credentials.

## Automatic response-contract continuation

Local synthesis and derived consolidation request separate typed JSON schemas through provider/model
feature negotiation. Native strict output is used only when guaranteed; the bounded compatibility path
still validates output on the host. Optional/null section patches preserve unchanged content. Schema
compliance never establishes source authority, coverage, supersession, or retained-request capacity.
Public response diagnostics contain request identity, contract, response size/digest and bounded safe
validation guidance, not response bodies or arbitrary deserializer error text.

An ordinary compaction can automatically continue a settled response-contract rejection without a
repair command. Admission verifies the exact canonical failed attempt and unique terminal usage for
every reserved request, after validating the frozen source manifest and budget. It preserves accepted
chunks and old reservation counters. A durable, one-shot contract-versioned continuation permits at
most two corrective attempts at the failed chunk and at most 64 additional requests / 300 seconds for
the remaining operation. Its counters/deadline survive daemon replacement and repeated submissions;
no further grant is minted after exhaustion. Missing settlement, corruption, incompatible source or
unknown state fails closed. This is bounded new synthesis, not corruption repair or ambiguous replay.

When the rebuilt main request still exceeds actual input capacity after successful compaction, the
same turn can attempt at most three additional capacity passes, each requiring boundary progress.
All passes use canonical request accounting and retain the protected current context. A repeated
boundary or exhausted pass allowance terminates with an actionable capacity failure rather than
clipping evidence or dispatching an oversized request.

## Automatic recovery of known policy incompatibilities

An admitted manual or automatic compaction internally replaces a structurally valid original
checkpoint whose known synthesis/capacity/packing policy is incompatible. It first records the
failed attempt and verifies canonical terminal evidence for every old reserved provider request.
The existing ownership-fenced atomic supersession preserves the original checkpoint and spent
allowances, and gives one distinct replacement at most 64 provider requests and 300 seconds.
The original planning mode, protected current-turn cutoff and reclaim requirement remain in force.
Replacement operations never receive another automatic allowance; cancellation, corruption,
unknown formats and uncertain provider outcomes do not authorize replacement. For a retired
batching manifest, fresh synthesis may select a larger structurally complete prefix when the
old prefix cannot support continuation capacity. The host verifies that the old source remains
an unchanged prefix, respects the current-turn cutoff, and retains the archived checkpoint and
spent requests. Expanded selections do not reuse partial accepted carry or claim it covers new
source. The session transaction fences replacement source against the exact rejection event,
not the older checkpoint: source appended after that checkpoint is eligible, but source at or
after the rejection is not. Exact source hashes, checkpoint identity, prior marker and tail
remain checked atomically. Failed automatic recovery records its final error separately from
the intermediate incompatibility that triggered it. Normal session
reads remain non-mutating. This is new bounded compaction work, not conversion of old summaries
or a replay of their provider calls; no prepare/restart commands are needed for this supported case.

## Explicit abandonment of unresolved summary responses

Version-2 compaction restart requests explicitly authorize abandoning unresolved summary results,
not declaring provider settlement. `session compact --prepare-restart --abandon-unresolved` prepares
an exact candidate without provider work; executing that candidate is a separate authorized admission.
Every reservation must have a unique canonical request identity. Completed usages remain completed;
missing outcomes remain unknown and counted as spent. Atomic supersession retains abandoned request
identities in its pointer and prevents publication through the retired checkpoint generation.
No tools or project mutations are replayed. Cancellation, source/marker changes, concurrent owners,
unknown formats, missing identities and conflicting evidence still block admission. Version-1 callers
continue to require authoritative settlement. An explicitly admitted manual Compact action uses
version 2 when converting a blocked historical operation: it may abandon missing summary results,
retains spent accounting and accepted evidence, and fences the old checkpoint before new synthesis.
Background/model-turn recovery remains version 1. Repeated manual actions cannot replenish a
converted operation's allowance or reopen cancelled work. No repair flags are needed for this
manual recovery path.

## Explicit recovery of other failed unpublished operations

This is distinct from rebuilding a committed summary. `session compact ID --prepare-restart`
with `--restart-operation-id UUID`, `--restart-max-provider-requests N`, and
`--restart-timeout-ms MS` returns a bounded, read-only preparation. A successful preparation
contains a `restart` request with exact checkpoint, terminal and prior-marker identities; a
blocker is not permission to retry or increase allowances. Preparation does not dispatch a model
request or confer ownership.

Save the returned `restart` object, review it, then explicitly submit
`session compact ID --restart-request /absolute/request.json --json`. Admission rechecks fenced
ownership and canonical identities. The distinct replacement operation receives only its explicit
new allowances and reconstructs the frozen source prefix. Old accepted carry, consumed reservations
and terminal evidence remain canonical; they are not rewritten as current-policy checkpoints.
A stale selection cannot authorize dispatch. Duplicate admission is not permission to repeat
provider work. Ambiguous provider outcomes, incomplete terminal usage evidence and unsupported
formats remain blocked, including interrupted consolidation without settled request evidence.
Known policy incompatibility is not permission to reinterpret or silently discard retained state.
Explicit preparation and admission page canonical evidence from the selected checkpoint (including
up to 511 earlier operation events), rather than requiring that checkpoint to be in the latest
512 events. Reads are limited to 128 events per page, 16,384 events and 32 MiB in aggregate;
missing pages, unsupported events and exhausted bounds fail closed. Ordinary model-turn usage
is not counted as settlement of compaction requests. The current tail remains independently
identity-fenced; intervening conversation never becomes permission to replay an uncertain call.

When the operation's terminal rejection is no longer in the latest 512 events, discovery scans at
most 4,096 events forward from the retained checkpoint for the first complete rejection that
closes the activation which saved it. A fully settled (version-1) selection whose span to the
current tail exceeds 2,048 events, or whose tail contains later conversation, is proven from two
bounded segments instead of everything since: the operation's own window (a Started trace up to
511 events before the checkpoint through its first rejection, which must settle every reserved
request) and, when a later activation re-admitted the same operation, that re-attempt's own
Started/rejection pair, which must report the operation blocked or repeat the same rejection and
must not reserve, settle or publish anything for it. Intervening conversation is not read and
confers no settlement; checkpoint generation, prior marker, source prefix and exact tail remain
compared atomically by the session transaction. Version-2 abandonment keeps the contiguous
contract, so later work after an unresolved request still blocks abandonment.

## Automatic recovery of provider-failed operations

An operation is classified as blocked by provider availability only when its latest dispatch ended
in an observed, normalized pre-output provider failure whose request identity is settled in the
retained request state (for example unavailable account credentials, an outage or overload),
including when bounded transport retries were then exhausted. Unresolved or interrupted requests,
cancellation, output-before-error, retired formats, policy incompatibility and consistency failures
are not provider-classified and still require explicit recovery.

A provider-classified block is not dispatched again while credentials may still be unavailable.
Proactive evaluation reads at most the latest 64 events for a terminal usage record of a
non-compaction provider request after the blocked checkpoint. Until one exists, the turn reports
that automatic recovery is pending. Once one exists and the threshold requires compaction, the host
records a canonical re-admission Started/rejection pair, prepares a version-1 settled restart for
the blocked checkpoint and supersedes it through the existing ownership-fenced discovery pointer:
the original checkpoint, its spent requests and its failure evidence remain canonical. The
replacement receives at most 64 provider requests and 300 seconds and may select a fresh,
structurally complete prefix fenced before the re-admission rejection when that covers more history
than the stale frozen prefix; it never extends or reuses old accepted carry. A chain that already
holds three supersessions receives no further automatic replacement (the resolver still bounds every
chain to eight), and each blocked checkpoint generation is attempted at most once per daemon
process. A failed attempt records `compaction_recovery_failed`; the operation then remains blocked
and the notice gives the explicit recovery commands.

The per-turn blocked notice names the consequence (context is not being reduced) and either the
pending automatic recovery or the exact commands:
`bcode session compact ID --prepare-restart --restart-operation-id UUID
--restart-max-provider-requests 64 --restart-timeout-ms 300000`, then
`bcode session compact ID --restart-request /absolute/request.json --json`.

## Bounded local provider retries

Current capacity-aware local checkpoints include an optional version-1 `request_state` host
extension. Older hosts reject that unknown field rather than executing it as an older checkpoint;
old checkpoints remain unchanged and do not implicitly receive retry allowances. Every provider
dispatch remains reserved before execution. Normalized pre-output provider failures retain typed
retry classification/hints and exact request identity; transport loss, cancellation, output-before-
error and process loss remain unresolved and cannot authorize automatic replay. Terminal failure
identities are execution evidence, not fabricated terminal billing usage.

Transport retries do not consume a summary-validation repair slot. They share the normal provider
retry classifier, configured opt-outs/finite limits, provider/catalog rules and delay calculation,
with an independent cumulative ceiling of eight extra requests and a five-minute dispatch window
for the frozen operation. These limits cannot renew on another submission or daemon replacement.
Successful responses reset consecutive backoff/policy counters, not cumulative charges. Push and
poll consumers use the same output-before-error and cancellation rules. Consolidation uses the
same bounded retry path.

A failed policy-recovery diagnostic is not a second synthesis attempt or terminal outcome.
Recovery discovery selects the actual `compaction_finished` rejection; intervening
`compaction_recovery_failed` reports are accepted only after a closed activation with the same
owner, and remain part of the exact compare-and-supersede evidence. This lets a later manual
Compact replace known incompatible work without deleting the old checkpoint, reopening an
activation, settling an unknown provider response, or advancing the context boundary on failure.

Blocked proactive operations are reported once per activation and are not dispatched on every
subsequent tool round (provider-classified blocks are recovered as described above). Ordinary generation may continue only while the normal input-capacity
check permits it; capacity exhaustion reports explicit recovery-required failure. Semantic
rejection diagnostics record safe reason, response size and digest before repair; response bodies
are excluded. Aggregate request totals are not a promise that the current chunk is dispatchable.
Use `session compaction-status` for lifecycle/blocker observations; generic `session inspect
... compactions` selects committed compaction markers.

Explicit restart now recognizes provider failures and exhausted operations while preserving
settlement requirements. `--prepare-restart --abandon-unresolved` authorizes new bounded work
without claiming the missing old response was effect-free. It can retain an accepted prefix only
when source manifest, packing, policy and carry bookkeeping are exact. Inherited prefix charges
remain counted but are not misidentified as requests dispatched by the replacement operation.
Source or capacity changes use the existing conservative reconstruction path. Original canonical
checkpoints and request charges are never reset or overwritten.

The offline gate includes rejected-summary/overload recovery, retry opt-out and finite/cumulative
limits, daemon replacement without allowance renewal, explicit settled restart, and explicit
abandonment after cancellation/restart/crash while verifying accepted-prefix reuse.

## Reconstructing an already stale summary

Ordinary compaction cannot recover evidence omitted by an earlier summary. Explicitly use
`session compact ID --rebuild-summary --expected-marker SEQ` to reconstruct the selected latest
marker from canonical source history. The owning session's serialized command path replaces the
summary at the same boundary, leaving the uncompacted tail intact. Pending submissions and old
summaries are not source evidence.

Recovery has explicit `--rebuild-max-events`, `--rebuild-max-pages`, `--rebuild-max-decoded-bytes`,
`--rebuild-max-provider-requests`, and `--rebuild-timeout-ms` bounds. Invalid/exhausted allowances,
changed source generations, cancellation, missing evidence or invalid synthesis leave the marker
unchanged. It may call the selected model; it is neither normal-read repair nor guaranteed semantic
recovery. Conflicts require a new explicit selection, not silent retry.
