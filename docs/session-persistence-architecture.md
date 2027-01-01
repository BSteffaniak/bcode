# Session Persistence Architecture

See [Child sessions](child-sessions.md) for immutable recursive session relationships, bounded discovery, and activity observation semantics.

See [Session storage tiering](session-storage-tiering.md) for the implemented bounded storage
measurement command and the remaining transparent-compression design.

## Resuming an external agent with a selected model

For agents that support model changes, the first submission after recovery restores the last
explicit choice through a canonical configuration mutation. A refused or uncertain restoration
prevents prompt delivery and leaves queued text pending. Only a committed busy or unavailable
response authorizes a fresh attempt on a later submission. Its identity includes the generation
and that refusal's event sequence. The `restore_refusal/current` locator identifies the latest
such completion. While an attempt is uncertain or permanently refused, the same identity fences
replay. A newer acknowledged user switch supersedes the older choice.

After a committed unavailable response, automatic release of the same queued input waits
30 seconds, doubling after each further unavailable response up to five minutes. The next
release after the delay can retry even without new turn evidence. The daemon tracks this
delay in memory per session, generation and submission. Restarting clears the delay while
the queue identity and canonical retry evidence persist. An acknowledged model switch
ends the pending restoration, so the next idle release can send the original queue head
immediately. Ordinary input from an attached client waits behind earlier messages in FIFO
order. Submissions outside the client queue can try immediately. A busy refusal still
waits for new turn evidence.

The `explicit_model/current` locator points to the original ordinary open or the latest
acknowledged selected open or model change. Usage and permission-mode observations cannot
change that choice. A separate `configure_coverage/current` locator advances with every
configuration claim, including permission changes and requests that fail or stay pending.
Before advancing coverage, the writer retains any newer acknowledged model discovered in
the uncovered history in the same transaction. Successful model completions update the
choice independently, in completion order.

Older writers may leave either locator behind. Normal reads check the mutation index for
configuration claims after the later locator and check the initial open if the model locator
is absent. They never write these indexes. Only acknowledged model switches count toward the
16-switch catch-up limit. A separate work budget bounds legacy inspection to 128 uncovered
claims. Neither limit applies to already covered history. If either limit is exceeded, run
`bcode session reindex <session-id>` under exclusive maintenance ownership. It rebuilds the model
locators from strict canonical events before recovery is retried.

## Checked model changes

The revision is the latest canonical `model_changed` event sequence (zero before any selection).
The actor checks it under the append guard, so unrelated events do not invalidate a picker.
Checked daemon changes include an optional `execution_fingerprint` in the same event. This is
an execution-config digest, not a credential or a source of authority. Like `external_auth_binding`,
it is omitted when absent. A bounded lookup by revision verifies the submitting caller's effective
configuration. A missing fingerprint on an exact account requires reselection. No projection
backfill is needed. The digest covers only values that differ from the build's defaults, so a
rebuilt daemon verifies an unchanged configuration even when the build added, removed or
re-defaulted fields the configuration never set; a digest recorded by the earlier full-field
form still verifies a configuration this build serializes identically. A changed account,
provider or model still requires reselection.

A checked change always records a concrete provider. A selection that names none (a model-only
change such as `/model NAME`) keeps the session's explicitly selected provider, else takes the
caller configuration's default provider, else the daemon's only model provider, and is rejected
when none resolves. The turn therefore verifies the same provider it runs on rather than
re-resolving an automatic provider against configuration defaults. Bindings recorded with the
automatic provider by earlier builds still require one reselection.

A changed configuration alone is refreshed at submission admission. When an interactive
submission's caller has an explicit effective configuration, the latest selection is an explicit
user choice whose fingerprint no longer verifies, and the selection the submission would run is
still the recorded provider, model, account and external connection, admission records a new
checked `model_changed` for that same selection with the current fingerprint before accepting the
submission. The refresh goes through the manual set-model path, so it applies the same account,
connection and skill-policy checks and the same revision CAS; any failure leaves the binding
untouched and the turn reports the reselect error as before. Because the refresh precedes the
acceptance, the turn's check that the binding precedes its trigger still holds. A successful
refresh appends a presentation-only `plugin_status_note` (source `bcode.model-selection`, note
`execution-binding-refreshed`) saying the binding was refreshed because the configuration
changed. Recovery-only paths, host-produced follow-ups, a selection naming the automatic provider
or default model, and a caller without an explicit configuration never refresh. A recovery recipe retains an exact account by its secret-free reference
(see "Queued input after daemon loss"); replay resolves that same account again and never
substitutes another account, profile or pool.

## External credential connection selection

`model_changed` carries an optional `external_auth_binding`: the approved external credential
connection selected with the model, never credential material. It is omitted from the durable JSON
when absent, so existing history is unchanged and the event schema and writer epoch stay the same.
Migration `081_session_state_external_auth_binding_column` adds the matching nullable
`session_state` projection column, written by the `model_changed` projection. Existing sessions read
`NULL`, which correctly means no connection, so no backfill or replay is needed; a reindex rebuilds
the column from events. Restoring a session's selection reads it from the projection like the model
itself, and dispatch revalidates the approval on every request.

## Session origin and import provenance

The application that created a session (`SessionOrigin`) is an optional field of the canonical
`SessionCreated` event, and an import's content digest is an optional field of
`SessionImported`. Both are omitted from the durable JSON when absent, so existing sessions are
byte-for-byte unchanged and the event schema and writer epoch stay the same; older builds decode
newer sessions and ignore the fields.

`manifest.json` caches the origin and import summary for listing. Opening a session reads them
from at most the first three canonical events (the creation prefix); this is a bounded point read,
never a replay. Listing never reads events, so a session whose manifest is missing is listed
without an origin and regains it when opened. Nothing backfills older sessions. Origin is display
and filter data only: it selects no storage, routes no execution and grants no authority.

## Managed harness notification-gate storage upgrade

Writer epoch 21 retains event schema 55 and requires immutable `NotificationGateV1`
proof roots for exact-attempt work inventories. The private root binds the source tree,
a source-keyed terminal-continuation witness tree, deduplicated eligible sources, and
an exact canonical coverage observation. Coverage changes replace bounded gate metadata
rather than enumerating a historical roster. Summary, page and item verification use
the same retained gate; failed/interrupted counters and pinned historical observations
are preserved. Unknown origins never establish eligibility.

The `session-writer-epoch-20-to-21` transition is an exclusive, backup-protected
migration, not a normal-open or read-side rebuild. Migration-owned writer-scoped
normalization validates old typed operations and removes only their derived host
commitments. The existing chronological target prepares each event against the already
ingested prefix, persists its regenerated commitments, then ingests the canonical
projector once. Schema-53/54 conversion follows the same single replay into schema 55;
writer-chain edges do not cause additional projection passes. Canonical observation
semantics, sequences, provenance and timestamps remain unchanged.

The canonical projector owns reverse keys, membership-version locators and proof nodes.
Migration does not duplicate that inventory. Exact `keys(op)` locator verification and
full private-proof validation precede successful receipt publication and writer-contract
advancement. Epoch-20 writers cannot mutate epoch-21 storage; missing or corrupt current
proofs require explicit maintenance. Current-format repair retains and verifies existing
canonical commitments instead of accepting old commitments or silently replacing them.

## Native harness terminal-evidence upgrade

Writer epoch 19 and event schema 54 introduce the closed observation variants
`SubmissionConsumed`, `SubmissionResultObserved`, and `NativeTurnTerminal`. The
`session-writer-epoch-18-to-19` migration is owned by session migration and runs through
exclusive upgrade/maintenance coordination, with the existing backup, interruption recovery,
receipt and strict-target validation sequence. Epoch-18 writers cannot write an epoch-19 store;
unknown future epochs or event schemas are rejected without mutation.

Schema-53 events remain recognized historical input. Conversion changes the event envelope to
schema 54 while preserving sequence, timestamp, session, provenance and original event semantics.
Historical acceptance, result and settlement observations are not converted into terminal outcomes
or replay authority. The newly introduced closed variants are rejected if presented as schema 53.

The migration replays normalized canonical events through the existing typed migration-target
projector hooks. Harness-operation projection owns `terminal_coverage_v2`, exact native-frame
attribution, result/terminal/settlement and gap keys in `turn_evidence`; migration does not maintain
a second key inventory or reconstruct native evidence. Historical pages receive coverage for
what they actually contain, never synthesized terminal dispositions. Projector finalization and
strict validation precede advancing the writer contract. Missing or incompatible coverage in
normal reads or appends remains maintenance-required: those paths do not replay history or
silently rebuild the projection.

## Compaction synthesis recovery

Writer epoch 17 adds indexed operational compaction-synthesis checkpoints without changing event
schema 52. `CompactionSynthesisCheckpoint` is a versioned envelope in a canonical
`TraceEvent::ProviderEvent` with no turn ID. Its reserved `turn_evidence` lookup key is separate
from model-turn evidence. The host owns the opaque accepted-synthesis payload and source/policy
identity; the checkpoint itself is never model-context content. A retirement record remains the
latest evidence rather than exposing an older accepted synthesis. Accepted synthesis can be reused
after cancellation or restart, but recording it does not advance the compaction marker: only the
full atomic compaction commit publishes the marker and context changes. Persistent sessions commit
marker plus retirement transactionally; in-memory sessions validate and publish both events in one
serialized actor command without an intervening await. The latter is process-local, not durable
restart evidence.

The known, lossless `session-writer-epoch-16-to-17` edge uses the existing exclusive migration
path to rebuild derived projections, including `turn_evidence`, from canonical history. Event
schema and checkpoint details are not downgraded or rewritten for this edge. Strict projector
validation must succeed before the writer contract advances to 17, fencing epoch-16 and earlier
writers that cannot retain the new evidence. Unknown checkpoint envelopes remain preserved in
canonical history and fail current projector validation; unknown writer epochs are rejected rather
than migrated backward, including when opened by another artifact.

This edge adds no ownership or recovery mechanism. Migration still requires exclusive maintenance
coordination, refuses live owners regardless of artifact identity, verifies the retained backup
before mutation, and uses the existing transactional rebuild/rollback path. Interruption or failed
validation leaves the prior writer contract and canonical authority intact; a later verified owner
can retry. Normal bounded reads do not replay history or repair this projection.

### Original-activation recovery and uncertain outcomes

Automatic compaction also uses a version-2 provider-retry checkpoint, separate from the version-1
synthesis envelope. It retains the original activation and execution counters, selected compaction
plan and protected phase. Recovery verifies canonical activation evidence, the exact original
execution descriptor and session ownership. Config-recovery sources are replayed under the
daemon's own `[config_recovery]` policy, never one a stored reference names: by default any file
the launch loaded, wherever it or a symlink to it points (`..` resolved first); with
`reads = "confined"`, only the session root, the configuration directory and `allowed_roots`.
Either way a file whose content changed since capture is refused. Recovery does not select
replacement-daemon defaults. FIFO dispatch
requires the same session, activation sequence, submission ID and turn target as the oldest
activated record. It neither reactivates input nor skips unresolved work.

A safe point is resumable; a dispatched local chunk requires exact canonical accepted-chunk proof.
A reservation alone does not prove acceptance. Interrupted native dispatch or local dispatch
without that proof settles the original activation as an unresolved-outcome error without request
replay. Cancellation and existing terminal outcomes retain their semantics. Later admitted work
can reuse validated local carry after settlement; that is not evidence that an ambiguous provider
operation had no effects. Manual compaction has no automatic original-turn recovery authority.

Optional overflow diagnostics retain bounded, control-character-filtered normalized provider
code/message (128/1,024 characters). Recovery failures can preserve the original overflow alongside
the later failure; older checkpoints may omit it. Typed public inspection excludes these details.
This extends compaction recovery, not general replay of arbitrary interrupted provider/tool work.
See [Model-specific context compaction](model-specific-context-compaction.md) for host checkpoint
identity, packing, attempt allowances and evaluation limits.

### Bounded inspection and presentation privacy

`bcode session compaction-status <session-id> [--before SEQ] [--limit N] [--json]` exposes a
version-1 typed historical page through the application boundary. It scans bounded indexed
candidates and verifies canonical evidence, with byte/structural allowances and explicit degraded
coverage. Limits are 1..=200 candidates (default 50), not matching entries. Continue with the
returned cursor unchanged even when an incomplete page has no entries. Reads do not repair,
reindex, replay history or restore execution state.

Only closed phase/resume/blocker vocabulary and optional validated counters are presented. Missing
legacy progress is not fabricated; checkpoint presence alone does not establish resumability.
Operation keys, summaries, source manifests, arbitrary provider diagnostics and opaque carry remain absent.
Versioned body-free compaction diagnostics expose only validated operation digests, activation/request
identities, closed outcomes/reasons and response sizes/digests. These observations are not execution
authority; missing terminal evidence is not completion. The commit observation is part of the same
atomic marker/retirement publication, including in-memory sessions; normal inspection never reconstructs
or backfills missing observations.
Historical terminal evidence cannot reopen work.

Canonical event storage, history/range/source-page APIs and export retain exact evidence. Semantic
observation/presentation uses payload-free copies of compaction-synthesis checkpoint events rather
than publishing their private carry. This is presentation redaction, not mutation, retirement or a
replacement authority for canonical history. Request-only context must not enter durable carry or
markers implicitly.

## Provider retry recovery

Recoverable provider timeouts, network failures and provider-internal errors use the existing
host retry policy. Built-in transient and no-progress recovery starts at two seconds and doubles
up to ten minutes; unlimited retry is the default, while explicit retry opt-outs, custom rules
and finite limits remain authoritative. Consecutive failures share a backoff counter even when
the matching policy changes. Policy-specific counters still enforce each configured attempt
limit. Only a successful provider round resets recovery counters. Cancellation interrupts both
provider waits and backoff.

Writer epoch 16 adds indexed provider-retry evidence to the existing `turn_evidence` projection.
The event schema remains 51: checkpoints are versioned host-owned details of canonical
`TraceEvent::ProviderEvent` records, written regardless of optional trace configuration.
The latest checkpoint retains the activation sequence, next provider round, completed tool-round
count, source output positions, policy counters and absolute retry deadline. An indexed lookup
reads at most one retry checkpoint alongside existing terminal/output evidence; unrelated session
history cannot hide it. The epoch-15-to-16 migration rebuilds derived evidence through the normal
exclusive migration path; older writers are fenced from silently discarding retry evidence.

A version-1 checkpoint authorizes recovery at two points, in both of which the next step is a
provider request and nothing of the turn runs: during a provider-only backoff interval, after
failed-attempt cleanup; and after a daemon restart, once every tool call of the interrupted turn has
its canonical result because the user answered what the turn waited for (see "Answers after a daemon
restart" in [`interactive-tools-architecture.md`](interactive-tools-architecture.md)). The second kind
has no backoff and no spent attempts. It is retired before another provider attempt or tool execution can begin.
Version-2 protected automatic compaction recovery is described above. Restart
recovery retains nonterminal work and verifies the original submission execution descriptor and
session ownership before dispatching the same activation. It restores remaining backoff,
limits and source positions without activating input again or replaying tools. A mismatched or
unavailable execution context defers recovery rather than selecting replacement defaults. Terminal
turn evidence is never reopened. An interrupted attempt after checkpoint retirement is not proven
safe by an older checkpoint; general in-flight/provider/tool reconciliation remains outside this
recovery contract, which never dispatches a tool.

## Prompt acceptance and conversation activation

Session event schema 48 and writer epoch 12 distinguish durable prompt acceptance from
model-visible conversation input. `SubmissionAccepted` preserves the prompt, requested placement,
resolved turn target, and immutable execution options. Acceptance is visible to transcript/history
but excluded from model context. `SubmissionActivated` assigns that input to its consuming turn
at its activation sequence; `SubmissionCancelled` terminalizes pending input without adding it to
model context. Activation is not evidence that a provider request ran or that the instruction was
fulfilled.

The current SQL migration catalog preserves append-only contract order independently of
lexicographic identifier order. Existing durable identifiers remain unchanged; new operations
follow the released ledger prefix even when their names sort before an existing operation.
Ledger classification compares completed membership against that contract prefix, not the
unspecified row order returned by storage. Unknown, incomplete, duplicate, or gapped histories
remain rejected. Known prefixes continue through the exclusively owned automatic upgrade path.

The session-owned submission projection supports bounded exact lookup and acceptance-ordered
pending pages. It is derived from canonical lifecycle events, checkpoint-validated, and rebuilt
only through authorized maintenance or migration. Pending payload is retained independently of
context compaction. Activated conversation snapshots feed request construction, compaction, and
request-only context capture; a follow-up's conversation position is its activation, not its earlier
acceptance. Presentation retains one submission identity rather than rendering activation as a
second prompt.

Independent queued-turn admission retains a `TurnReceipt` derived from the acceptance sequence;
conversational steering instead has a `SubmissionReceipt` and an explicit target turn. Scheduling,
execution-option compatibility, safe tool/provider boundaries, and ownership-authorized recovery
remain application/runtime responsibilities. A durable pending record is not authority to repeat
an ambiguous provider or tool effect.

The known epoch-11 upgrade preserves historical events and turn receipts without synthesizing
submission targets, cancellation, or replay obligations. Historical `UserMessage` events retain
their original interpretation. Migration runs through exclusive domain-owned coordination, never
as repair during an ordinary context/history read. Unsupported or ambiguous state fails closed.

## Turn environment snapshots

Turn preparation explicitly records enabled dynamic environment and repository facts as a
`SystemMessage` before provider execution. This uses the existing model-visible event contract;
no schema conversion or historical backfill occurs. The stable session-model snapshot prefix
identifies these messages as context-only in the shared session-view projection, so both live
updates and replay omit them from the conversation without changing provider input or history.
The snapshot labels its contents as historical
observations superseded by later snapshots and tool observations. Ordinary bounded context reads
and compaction retain it as canonical system context. Compaction groups a snapshot with its
user turn rather than treating it as a separate system-message boundary, so protecting the active
turn also protects its prompt. Ordinary status/system messages retain their existing boundaries.
Static application instructions,
request-only skill context, invariant reminders and retry guidance are not included in this capture.

Capture occurs once during initial turn preparation. Recovery keeps existing canonical snapshots
and supplies fresh observations only as request-time context after historical messages, so repeated
recovery does not append duplicate snapshots and older observations do not follow the refresh.
If interrupted before the initial capture, recovery still supplies current facts without backfilling
history. It does not rerun tools or rewrite earlier snapshots.
Snapshot content is limited to the enabled environment/repository sections and their existing
field/command-output bounds; no credential values or arbitrary environment dump are captured.
Paths, branch names and repository status are nevertheless potentially private session content.
Runtime labels and scalar environment values are bounded to 80 characters and control characters
are replaced with spaces, including when truncated. This is data-shaping, not a secret detector:
users must treat enabled repository paths/status as retained private content. Application policy
remains in the current static instructions; historical observations do not grant permission or
change execution policy. Recovery facts follow historical snapshots and retry guidance follows
them; request-builder tests verify that order and an unchanged static prompt.
Each capture adds history and consequently some cached-input cost until ordinary compaction
removes it from active context. Recovery recapture and long-lived growth require dedicated
verification; successful cache measurements alone do not establish those lifecycle properties.

## Steering and queue inspection

CLI `send --steering` requires a compatible active turn. If none is available, the
server returns `steering_unavailable` before accepting input; it does not queue a
new task. Use ordinary `send` for independent work or `--follow-up` for an explicit
queued continuation. Composer and legacy `submit_prompt` callers retain their
existing fallback semantics; SDK callers can use `steer_prompt` for strict steering.
Compatibility compares effective model/provider/reasoning selections while keeping
permission, tool, interaction-route, captured-context, and execution policy immutable.
Retries preserve the originally accepted target, including after that turn ends.

`session pending SESSION_ID --after SEQUENCE --limit 32 --json` reads an indexed,
acceptance-ordered page of pending submissions. The page includes actual targets,
lifecycle records and execution-context blockers. `after` is exclusive; limits are
1 through 128. Follow `next_after` while `has_more` is true. This observes a mutable
queue, not a snapshot or durable event stream: restart without `after` to observe
earlier items. Reading does not activate input, repair projections, or resume work.
Plain CLI acceptance output resolves the actual target through canonical lookup;
JSON receipts keep their existing identity/sequence contract.

Worker progress is evidence, not task admission. Orchestration skills can use
bounded worker history reads without sending each status report as a steering or
follow-up prompt. Worker outcomes (a delegated turn that settles, fails, is
interrupted, or waits on the user) are delivered to the parent as session
notifications; see [`orchestration-runtime.md`](orchestration-runtime.md).

### Queued input after daemon loss

New independently queued submissions retain a versioned execution recovery recipe.
The recipe contains bounded configuration-source references and a verification digest,
plus the selected model and named authentication policy; it never contains effective
configuration TOML, credential values, or a process-environment dump. Configuration
replay uses the captured layer order and context/profile selection, not the replacement
daemon's defaults. Authentication is materialized again through the provider-auth
owner; credential refresh does not authorize a different model or account policy.
Transient settings without verified declarative sources remain explicitly unrecoverable.

An exact account selection is recorded as the descriptor's `account_reference`, a secret-free
account reference, with no model profile, auth profile or pool names. Replay reads the recipe's
configuration sources, routes that account under them, and resolves its complete credential set
again before the input runs; an account that was removed or signed out leaves the input pending
with an unavailable context. The resumed turn still verifies the account against the session's
current selection and its execution fingerprint. Request-only recipes (workflow and spawned-session
launches) never carry an account. Descriptors without the field parse and replay exactly as
before. Builds that predate the field would ignore it and replay the recipe without the account,
so an event whose descriptor names one uses the `write_incompat` storage feature
`submission_account_recipe`. External auth bindings remain unrecoverable.

When no configuration file selects the model and the remembered startup choice does, the
descriptor carries that choice by value as `startup_selection`: provider, model, account name and
nonsecret settings. Replay applies it to the recipe's configuration sources, where a model that
they select meanwhile still wins and makes the digest differ. `startup.toml` is not read again.
Builds that predate the field ignore it; the configuration they replay has no model, so the digest
differs and the input stays pending. This is the `compat` storage feature
`submission_startup_recipe`.

Runnable pending input runs in acceptance order. An item whose recipe is missing or changed
stays pending, visible and unmodified, but does not hold up the items behind it: the
dispatcher passes over it and tries it again with a bounded backoff (5 seconds doubling to
5 minutes; a new daemon tries every item once). It never guesses such an item's settings. Input
owned by a workflow execution still holds its place until that execution recovers it. An
activated submission without terminal evidence always comes first, even when older input was
passed over before it.

A host follow-up (a session notification, an observer follow-up, or steering carried forward)
is accepted with the execution recipe of the submission that started the session's latest
turn. Steering has no recipe and is never that source. A pending host follow-up without a
runnable recipe, including one stored by an earlier build, is recovered from the latest
activated submission: its replayable recipe, looking back only past other host follow-ups, is
recorded with an ordinary recovery authorization. When the latest submission has no recipe
either, an older one is not substituted; the follow-up waits for that submission's client or a
later submission.

`session queue-status SESSION_ID` returns the bounded oldest-item observation and
application-owned blocker independently of the visible history window. Shared frontend
state presents the same blocker and available actions after attach/reconnect.

Other submissions without a runnable recipe require an explicit recovery decision:

* `session prepare-resume SESSION_ID SUBMISSION_ID --expected-accepted-sequence SEQUENCE`
  returns the exact proposed execution confirmation without activating the message.
* Review the provider, model and named authentication policy, then submit the saved
  confirmation with `session resume-pending SESSION_ID --confirmation FILE --operation-id ID`.
* `session cancel-pending SESSION_ID SUBMISSION_ID --expected-accepted-sequence SEQUENCE
  --operation-id ID` cancels only that pending message, not active work or the whole queue.

Reuse an operation ID only for an identical retry. Stale, conflicting, unsupported, or
no-longer-pending requests are rejected. Recovery authorization is append-only canonical
history and does not rewrite the accepted text, turn target, ordering, or permissions. Queued-input
recovery is not permission to repeat an interrupted tool with an unverifiable outcome
or reopen an authoritative terminal turn.

### Turns lost with their daemon

The next daemon ends the turns a stopped daemon was running, without waiting for a client and
without running their input again: they finish with an error whose message says that the daemon
stopped. Work recorded as active identifies such a turn. Activating input and recording the start
of its work are separate appends, so a daemon can also stop between them. An activated queue head
followed by no event that could belong to its turn never started, and it ends the same way. Later
input then runs. The check holds the turn admission lock and leaves a turn alone that is starting
in this daemon.

A turn that waits for a permission or for the answer to a blocking question is not ended. Its request
is shown again, and the answer decides how the turn goes on (see "Open tool rounds" and "Answers after
a daemon restart" in [`interactive-tools-architecture.md`](interactive-tools-architecture.md)).

A native tool request alone does not show that the tool ran. Outside a saved round, recovery
reports when a positioned request has no recorded dispatch in a complete, stable interval.
A start marker precedes execution, so even that marker cannot prove what effects occurred.
A matching tool contribution or exchange also makes the effects uncertain even when
the start marker is absent. Recovery never retries these calls. Inspect the tool results
and workspace before sending new input. An accepted background job exit
remains a submission and says nothing about the pending call's outcome. Activity can still
show the interruption as failed while steering for that exact turn awaits redirection. The
reader verifies up to 16 pending acceptances against the turn interval. Overflow, conflicting
evidence or a separate follow-up prevents that inference. Steering accepted before the
recorded turn start also falls outside that interval. Live work takes precedence. Pending
steering still protects the worktree from removal until it can be redirected and handled.

A daemon without lifecycle observations may report unknown activity until takeover. Reopen the
session on the owning daemon to trigger recovery and check `bcode session queue-status` if
input remains blocked. Zero local work alone does not establish that the turn ended. A job
exit beside a request and a newly started server do not establish why the previous owner
stopped making progress.

### Explicitly ending an interrupted interactive turn

Any other activated submission with no matching live turn remains a FIFO blocker. It cannot be
resumed as new input or removed with `cancel-pending`: either would conceal possible effects.
After inspecting its history, use `/queue end-interrupted` in the TUI (or the command palette), or
`bcode cancel SESSION_ID --turn-id TURN_ID` with the exact turn ID from the oldest activated
record reported by `session queue-status`. This explicitly ends that turn without replaying
tools or clearing later input. The normal pending-input recovery controls apply to any later
message missing its execution configuration.

The application verifies session ownership, the exact interrupted queue head, absence of live
or scheduled execution, current tool/work projections, and bounded invocation ownership evidence.
Missing, stale,
foreign, oversized, or unverifiable evidence fails closed without guessing. Active recovery
reads at most 129 tools and 257 work records (one overflow sentinel), and at most 1024 events
per tool; these are recovery-page budgets, not session-lifetime limits.

Unresolved permissions are denied and unfinished tools receive error results explicitly saying
that prior effects may have occurred. Runtime work settles before the turn's cancellation terminal
is appended; this terminal clears only its activated queue entries. Each append checks the inspected
canonical generation. A conflict stops the operation rather than silently rebasing; a retry
reobserves unfinished work, and an already terminal turn is never reopened or duplicated.
No accepted text, target, or prior event is rewritten. The durable event schema is unchanged;
existing terminal-event projections govern queue visibility and reconnect behavior.

## Canonical storage and authority

A Bcode session id maps to exactly one canonical database within the state location that owns it:

```text
<sessions-root>/<session-id>/session.db
```

This is the current regular-file layout. The [approved clean-break compression rollout](session-storage-tiering.md#approved-clean-break-rollout) retains this layout; a directory-format transition is not required solely to exclude older readers. Any future layout migration must preserve canonical authority, verify exclusive ownership, and provide interruption-safe recovery outside normal bounded reads.

`<sessions-root>` is the canonical session store root of one resolved state location. See
[State Locations](state-locations.md) for selection precedence. Exactly one state location owns a
session's canonical storage, and the path within that location derives only from the session ID.

The `events` table in that database is the authoritative ordered session history. Canonical event
rows are append-only and sequence-contiguous. Writer epochs, daemon namespaces, exact produced-artifact
identities, protocol versions,
and build fingerprints never select a different session root, directory, database, or history.
They are compatibility and routing metadata only. Exact artifact identity chooses a matching daemon
endpoint, never a different session database. Multiple artifact versions therefore share canonical
session storage while runtime leases prevent conflicting ownership.

A state location is likewise not selected by writer, build, process, or frontend identity, and an
unavailable or unverifiable location is never resolved to a substitute location: substituting one
would manufacture a second canonical storage path for the same session IDs. Aggregated discovery may
span locations, but it confers no authority — a session's mutations, ownership, and repair apply only
to the location that owns its canonical storage. When more than one location claims the same session
ID, the conflict is surfaced and no location is opened as authoritative until an explicit maintenance
operation resolves it.

Other authoritative session-owned state, such as composer drafts, lives in explicitly designated
tables in the same per-session database. It is authoritative for that state but is not transcript
history.

The default production session root is resolved only by
`bcode_config::default_session_store_dir()`. Low-level session APIs accept an explicit root for
tests, imports, and isolated stores, but all production default paths use the same canonical root.
`bcode_session::db::session_dir_path` and `session_db_path` own per-session path construction.

### Reserved request-context observation detail

`SessionTracePayload::ProviderEvent` retains its existing fields and positional variant layout.
Only host-produced `event_type = "request_context_observation"` assigns typed meaning to `detail`:
`RequestContextObservationReference` version 1 carries provider request ID, host request ordinal,
originating model-request event sequence and a `TraceBlobRef`. Ordinary provider details are never
parsed as references. Older readers may display the unknown event as opaque diagnostics; they do
not acquire observation semantics. No canonical schema/writer epoch change or migration is needed
for this string-value extension. Historical JSON and named/positional BMUX compatibility tests
exercise the unchanged payload shape, including trailing-field alignment.

The parser rejects details over 4096 UTF-8 bytes before JSON decoding, unknown versions/fields,
invalid identities/digests, non-JSON artifacts and incomplete or oversized artifacts (131072 bytes).
The envelope does not grant locator authority: supported trace export must resolve its canonical
event, validate confined storage and verify complete bytes. Unknown future envelopes remain opaque
canonical content and unsupported observation evidence; normal reads never repair or reinterpret
them. Renderers and search must use locator-safe summaries for this reserved event, not display or
index its detail. This requirement must be wired before enabling production capture.

Capture remains explicitly opted in through model-request observability settings, with bounded
exact-request bookkeeping and terminal cleanup. Reference/envelope APIs perform no writes. A
producer holding a validated content-free lineage may assemble the model-owned artifact without
retaining request bodies; consumers must validate it against the independently exported exact
request and producer event. Missing, truncated, foreign or conflicting captures are unavailable
and cannot prove delivery or quality.

### Turn execution options

Each admitted user turn persists its provider-neutral `TurnExecutionOptions` inside the canonical
`user_message` event before scheduling. The nested execution-options schema is versioned
independently because adding a defaulted option does not alter the outer event kind or binary enum
layout. Version 4 adds `permission_mode`; payloads from supported earlier versions decode the
missing field as `enforce`, while a bypass value paired with an earlier nested version is rejected.
This additive nested change does not advance the session event schema or writer epoch: current
writers still preserve every canonical event and older current-format turns retain an unambiguous
safe meaning. No read-path migration, repair, or replay is needed.

Launch-selected permission and tool modes are therefore ephemeral only until admission. Once a
turn is admitted, queued execution and supported recovery use the canonical event value rather than
client connection, renderer, environment, configuration, or daemon-global state.

The one exception narrows permission: a recorded `bypass` applies only while the session's runtime
permission mode (daemon memory, never persisted) has not stepped out since. A queued turn starting
after a step-out, or a turn resumed after a daemon restart before its session is stepped into bypass
again, runs enforcing; the canonical event keeps the admitted value. See
[Runtime session permission mode](permissions.md#runtime-session-permission-mode).

## Positioned durable transcript events

Session event schema 42 and writer epoch 6 introduced positioned durable assistant segments,
reasoning activities, and tool requests. The corrected model-context projection uses schema version
3 so affected sessions require explicit `bcode session reindex` before additional turns. Bounded
transcript attach now selects directly from a bounded canonical tail instead of trusting the obsolete
derived transcript index, remaining bounded and non-mutating while explicit reindex can rebuild the
index. `TurnOutputPosition` values place different output kinds in one application-turn semantic
ordering domain after host rebasing. Durable completion revises the matching live semantic identity
instead of creating an arrival-ordered replacement row. Epoch-5 history remains readable as legacy
sequence-ordered input; migration does not invent output positions that were never recorded.

This durable ordering does not make live checkpoints durable. Ordered assistant/reasoning appends,
active presentations, and terminal tombstones remain bounded actor-owned state as described below.

## Agent selection on submission

Cycling agents is local draft state and does not write a session event. Foreground submissions
carry the selected agent in `UserMessage.admission.execution.agent_profile`; acceptance commits
that selection with the message. Queued turns retain their own execution profile. A different
agent cannot steer an already active turn and is queued as a separate turn instead.

A choice that no message carried yet is stored as one `AgentChanged` event in two cases: before the
session is unloaded, and before a message goes to a native agent, whose submission does not name the
agent. Otherwise the session would go on with the agent of its last message, which may be allowed
more. Choices made in between are not stored.

Runtime and view projections derive the committed selection from accepted inputs. Reopen reads
the latest input metadata and the latest `AgentChanged` event with bounded queries; the later one
counts. The server does not retain a second independent agent-selection cache.
Model context projects transition notices only between differing recorded selections; the notices
are not additional durable messages and do not authorize execution.

## Live-only progress boundary

Intermediate provider argument fragments, request previews, execution frames, replaceable progress,
and ordered assistant/reasoning text appends, checkpoints, revisions, and terminal tombstones are not
session facts. They use `SessionLiveEvent` and are retained only in bounded in-memory registries while
the owning turn or invocation is active. They never receive a durable event sequence and must not be
written to `session.db`, projection indexes, catalogs, manifests, finalized artifact metadata, trace
blobs, crash reports, or structured log fields. Daemon restart intentionally discards
this state; attach within the same live process may hydrate bounded checkpoints, but those checkpoints
are state transfer only and do not imply durable or reconnect-safe resume.

Completed assistant response segments and completed structured reasoning activities cross the durable
boundary as correlated semantic facts. Their durable events finalize or replace matching live items
without promoting partial live text, guessing missing bytes, or persisting intermediate operations.
The durable boundary begins with complete semantic facts: a validated tool request, required
permission request/resolution, lifecycle facts that remain meaningful after reload, a complete
assistant response segment, and the terminal result or finalized artifact. A complete assistant
segment persists its application turn ID, stable turn-local segment ID/order, and complete text so
live finalization, bounded replay, and fresh replay use the same semantic identity. Append,
revision, offset, checkpoint, truncation-window, and live tombstone state remain replaceable
progress and never cross this durable boundary. Session append validation rejects transient
contributions and any new durable contribution with `Progress` placement. Persistence decoding
retains historical durable or unplaced contributions for compatibility, but those decoded paths
are not writable extension points.

```text
provider/plugin intermediate update
  -> bounded server live-state registry
  -> SessionLiveEvent checkpoint/delta
  -> SessionView transient projection
  -> renderer-native presentation

complete assistant segment / request / permission / terminal result
  -> SessionEvent append
  -> canonical session.db history and durable projections
```

Reconnect may restore only the current bounded active checkpoint. It does not replay missed live
deltas. Daemon restart therefore discards incomplete assistant/reasoning text rather than promoting
it to a durable message; only already-committed complete assistant segments survive. Completing
provider argument assembly does not retire a result-targeted request preview: the bounded preview remains active through permission and execution so reconnect can restore it. The
server first persists and publishes the complete `ToolInvocationResultRecorded` semantic fact, then
retires the live preview. Cancellation, failure, timeout, retry/supersession, or host-owned teardown
that cannot produce a canonical result removes active state directly. Daemon restart intentionally
drops every preview while durable request/result history remains authoritative.

## On-disk layout

```text
<sessions-root>/
  <session-id>/
    session.db             # authoritative database
    session.db-wal         # database implementation sidecar
    session.db-shm         # database implementation sidecar
    manifest.json          # derived discovery/display cache
  session-artifacts/
    <session-id>/          # session-owned tool artifacts, sibling of canonical storage
  background-jobs/         # durable background-job registrations (plugin, job, owning session)
  delegation-queues/       # markers of sessions whose delegation queue has dispatchable work
  catalog.db               # global summary cache and draft-session state
  catalogs/
    <build-namespace>/
      catalog.db           # retired summary cache and possible draft-session state
  locks/                   # cross-process coordination
  leases/                  # live compatibility-owner metadata
```

`<sessions-root>` belongs to one resolved state location and may be placed on a different volume from
the state root. Non-session durable state — the daemon registry, daemon images, logs, settings,
runtime permissions, traces, and derived data — stays under `<state-root>` and is not moved
by a session-root override. See [State Locations](state-locations.md).

Session artifacts are a sibling of the canonical `<session-id>/` directory rather than nested inside
it, because migration backup walks the canonical directory recursively and nesting bulk artifact bytes
would make every canonical backup copy them. Canonical discovery only accepts directory names that
parse as a session ID, so the named sibling is ignored by catalog scans.

Classification:

* `session.db` is authoritative for canonical events and session-owned database state.
* WAL/SHM files are database implementation sidecars and must be handled through Bcode's Turso
  repair path.
* Materialized projection tables are derived from canonical events and may be rebuilt only by a
  controlled migration, reindex, or repair operation.
* `manifest.json` and catalog `sessions` rows are disposable discovery/display caches. Missing,
  stale, or build-scoped summary state must never hide a canonical session directory or replace
  canonical event history.
* Catalog `composer_drafts` rows are authoritative for draft-session composer state. A catalog
  database therefore cannot be deleted as a wholly disposable cache until maintenance has
  preserved any authoritative draft rows it contains.
* Lock and lease files are coordination metadata, not session history.
* `background-jobs/` registrations are coordination metadata, not session history: they let
  another daemon resume following plugin-owned background jobs (see
  [background commands](background-commands.md#host-contract)). A daemon reads them at startup
  and then every minute (bounded), holds each one's file lock while it follows the job, and
  removes it once the job's exit was delivered, or once the session shows that it will not be.
* `delegation-queues/` markers are coordination metadata, not session history: one small versioned
  file per session whose delegation work queue has queued tasks and dispatch not paused. The
  dispatcher writes and removes it as the queue changes; at startup a daemon scans the directory
  (bounded) and rechecks each named session by reading its latest `delegation_queue_changed` event,
  so sessions released cleanly resume dispatch without a catalog-wide scan or any history replay.
  A marker never decides what is dispatched; one whose queue is no longer dispatchable, or whose
  session no longer exists, is removed.

## Explicit model account selection

A user-selected provider account is canonical selection state, not a new default. Event schema 59
adds optional `ModelChanged.account_reference`; writer epoch 28 fences older writers that would
ignore that reference. The same append transaction updates the nullable `session_state` account
reference column (migration `083_session_state_account_reference_column`). Actor loading and resume
read that projection without replaying history. Older model selections have no explicit account.
An ordinary model selection, switching back to configured defaults, or selecting an external
credential connection clears the reference in the same model-change event.

Only the account reference accompanies the provider and model in durable history. Credentials,
provider endpoint/dialect settings, and transient client profile settings are not persisted with
it. The server reconstructs the route from the enabled provider's offline startup model choices
and enriches exact membership through the centralized model catalog. Discovery is caller-config
and context scoped, includes configured and runtime-enrolled accounts, and bounds accounts, source
model counts, and elapsed provider work. Metadata-only discovery rejects sources larger than 64
account records (including pool members)
with an explicit scope-limit error before cloning candidate names; it does not return a silently
truncated catalog. Provider work also has an aggregate deadline, reported as incomplete on expiry.
Discovery does not perform inference or authenticate
remotely; local credential presence is not proof of remote readiness.

Selection checks exact account ownership, context visibility, the complete required credential set,
and exact model membership before appending any event. This explicit selection preflight unlocks
only the owned vault and discards the material; passive discovery checks declared metadata and
vault-file presence without unlocking. Request-target resolution revalidates metadata and routing;
execution revalidates and materializes the complete owned credential set, never filling missing
fields from the daemon environment. Missing, deleted,
wrong-owner, or wrong-context accounts fail closed without substituting another account or pool.
Same-plugin transient client defaults cannot overwrite the explicit account or its provider-owned
route. An unavailable account remains selected on resume so the next dispatch reports failure
rather than silently using configured credentials.

## Native delegation intents

Event schema 60 adds the optional `child_session_created.spawning.delegation` intent and the
`always_ask` turn permission mode; writer epoch 29 fences older writers that would drop the intent
or misread the mode. No projection column is added: delegation checks read only a child's first
canonical event. Historical inputs at schema 59 or earlier carrying either are rejected rather
than guessed. See [native delegation](native-delegation.md).

## Delegation work queue

A session's delegation work queue ([native delegation](native-delegation.md#work-queue)) is
canonical session state stored as `delegation_queue_changed` events. Each change appends one event
holding the whole bounded queue; the latest such event is the current queue, located through the
existing `idx_events_event_type` index, so reading it never replays history and needs no
projection. The event that enqueues tasks also carries their delegation requests, and later
snapshots refer to that event by sequence instead of repeating prompts; started and cancelled tasks
drop the reference. The events use the `compat` storage feature `delegation_queue`: a build that
does not know it keeps them as inert history and simply does not dispatch queued work, and nothing
it appends or derives depends on the queue.

## Outcome ledger

A session's outcome ledger ([native delegation](native-delegation.md#outcome-ledger)) is
canonical session state stored as `outcome_ledger_changed` events. Each change appends one event
holding the whole bounded ledger; the latest such event is the current ledger, located through the
existing `idx_events_event_type` index, so reading it never replays history and needs no
projection. The events use the `compat` storage feature `outcome_ledger`: a build that does not
know it keeps them as inert history, and nothing it appends or derives depends on the ledger.

## Queued work

A skill invocation (`/skill`) and a manual compaction (`/compact`) wait in the same queue as
messages. Each is a submission whose `work` names what to run; its `text` is what the user typed.
Its whole lifecycle is recorded as `work_submission_changed` events: accepted, started, finished,
cancelled, and the recovery changes a pending message has. The acceptance is durable before the
caller is told that the work is queued, and its sequence is the work's place among messages. The
rules of "Prompt acceptance and conversation activation" and "Queued input after daemon loss" hold
for it, including the execution recipe, `session pending`, `cancel-pending` and `resume-pending`.

* **It runs at most once.** The start is recorded before anything the work does. Work that is
  started, not finished, and run by no live daemon was interrupted with its daemon: before the next
  item the session's actor records it as `finished` with outcome `interrupted` and says so in the
  conversation. It is never run again. A skill whose own turn had already begun is an interrupted
  turn like any other: that turn is recorded as failed, which reports it.
* **It adds nothing to the conversation by itself.** What started work contributes has the events it
  always had: `skill_invoked`, the skill's `user_message` and turn, and the compaction boundary.
  Model context is therefore the same for a build that does not know queued work.
* **Another build never takes it for a prompt.** The events use the `compat` storage feature
  `work_submissions`: a build that does not know it keeps them as inert history, goes on reading and
  writing the session, and runs only the messages. Work it passed over keeps waiting for a build
  that knows it. A plain `submission_accepted` that carries `work` is refused.

Queued work is stored apart from the base `submissions` projection, which every build reads as
prompts, in the `work_submissions` extension projection (version 1, schema steps
`work_submissions.table` and `work_submissions.operations`). Lookups and pending pages merge both by
acceptance sequence. Only a build that maintains the projection appends its events, so a checkpoint
behind the tail hides nothing. The first event records the feature, so a session without it holds no
queued work. One that records the feature but lost the checkpoint reports `ProjectionStale` instead
of an empty queue, until `bcode session reindex` rebuilds the projection with the others.

A fork or other derivation does not copy these events: the work is the source session's to run.
Restarting a compaction and rebuilding a summary stay requests of the client that waits for them
and are not queued durably.

## Host approval decisions

Event schema 61 adds `host_decisions` to managed observation-page records (native approvals the
host answered for the user, decided before the page was committed) and an optional `reason` on
approval answers; writer epoch 30 fences older writers that would drop them. No projection column
is added. Historical inputs at schema 60 or earlier carrying either are rejected rather than
guessed. See [managed external sessions](managed-external-sessions.md).

## Catalog discovery

Catalog discovery is best-effort, bounded, and non-mutating:

* Enumerate UUID-shaped directories directly under the canonical session root.
* Merge namespaced catalog rows, legacy catalog rows, and manifests as display caches. Known legacy
  manifest schemas remain eligible for bounded display discovery; unknown future schemas and
  inconsistent identities fail closed without opening the session database.
* Ensure every directory containing `session.db` remains represented even when all caches are
  missing or stale.
* Do not run schema migration, projection rebuild, repair, or full canonical replay while listing.
* A damaged session should remain visible with degraded or repair-required state rather than
  disappearing from the catalog.

The session list of the TUI shows the first catalog page at once. Older pages, activity, sessions of
other programs and those that `elsewhere-sessions/v1` plugins know are added as they arrive. It reads
at most eight pages of 256 until the user asks for older ones, and opens no session store of its own.

Build-namespaced catalogs may coexist because their summary rows are rebuildable caches. They do not
create build-specific session storage and cannot choose which session history is opened. Any
retired catalog database must still be treated as potentially containing authoritative
`composer_drafts` rows until explicit maintenance has inspected and preserved them.

## Retired catalog namespaces

`bcode session retired-catalogs` inventories directories under `sessions/catalogs/` without
mutation. Reports include namespace classification, daemon-evidence disposition, catalog/WAL/SHM
sizes, authoritative draft count, proposed action, and errors. `--apply` is explicit maintenance.

Cleanup fails closed when matching artifact/build/namespace daemon evidence is live or ambiguous,
or when any registry record is malformed. It rechecks that evidence after acquiring the session
catalog maintenance lock. The retired and active catalogs are opened through typed `Database`
operations; retired draft rows are copied only when their `updated_at_ms` is strictly newer than the
active row. Equal or older retired drafts are reported as conflicts and skipped. Both databases are
closed before the complete namespace directory is removed, and the retired one only counts as closed
once its log is empty. Individual WAL/SHM files are never removed independently. Repeating cleanup
after successful removal is an idempotent empty inventory.

## Generic session derivation

Current-format session branching is implemented as generic session derivation rather than a
fork/clone persistence API. A caller captures a bounded source snapshot and submits a versioned
request containing an exact generation, inclusive cutoff, idempotency identity, optional initial
composer draft, and producer-owned namespaced lineage.

The session layer reads canonical source events in bounded ascending pages and writes each bounded
page with one transaction that updates canonical events and every affected projection together.
The destination is built beneath `.derivation-staging/<operation-id>/`, outside catalog and normal
session discovery. After canonical/projection validation, the session database, manifest, and
staging directory are synchronized; the complete session directory is then atomically renamed to
its one canonical path. Catalog publication and actor adoption occur only after that rename.

Versioned operation receipts under `.derivation-operations/` hold request fingerprints, monotonic
progress, destination identity, and immutable terminal outcomes. They are operation coordination,
not canonical transcript authority. Identical retries return the same terminal result; conflicting
duplicates fail closed. A retry that arrives while the operation runs waits for it and returns its
result; it never touches the running operation's staging or receipt. Leftovers of a call that ended
without an outcome are removed only once no call runs the operation. Explicit bounded housekeeping
may remove only staging owned by nonterminal receipts and never removes canonical destinations or terminal receipts.

A derivation whose lineage selects a source prompt starts right before that prompt, possibly in the
middle of the source's work. That work stays with the source:

* Submissions not delivered or cancelled within the prefix are left out, so the destination never
  runs them.
* Turns, runtime work, and tool calls the prefix leaves open are recorded as ended.
* Permission requests the prefix leaves unanswered, including those of pages, are recorded as not
  approved. The source's own requests stay pending, and only there can they be answered.
* Events that name operations only the source can own or continue, such as durable interactions,
  turn continuations, delegation queues, outcome ledgers, and milestones, are not copied.
* A conversation with a native harness is copied as plain user and assistant messages. The native
  session keeps its one owner.

Cancellation is checked before reads, after bounded writes, before finalization, and immediately
before publication. Cancellation and failures remove operation-owned staging and cannot expose a
partial destination. Historical `session_forked` events are not a current session event and remain
classified only by the migration domain; there is no old-to-new lineage conversion.

## Catalog update lifecycle

Canonical event append updates the actor's current summary and publishes committed mutation
notifications immediately. The server's live catalog therefore remains current independently of
on-disk cache persistence. Persistent summary-cache updates are handed to one session-manager-owned
coordinator that retains only the newest pending summary per session and flushes all pending
sessions after a fixed maximum delay. Sustained activity cannot extend that deadline indefinitely,
and queued memory is bounded by session count rather than event count.

Each flush acquires catalog coordination for one bounded operation, writes the drained summaries in
one transaction, and closes the database through Switchy's backend-neutral `Database` lifecycle.
An [incomplete checkpoint](#closing-a-database) does not fail the flush. Delayed writers compare
`updated_at_ms` and cannot replace newer catalog rows. A failed pre-commit batch is merged back into
the latest-value queue without failing the canonical append. Explicit deletion removes pending
summary state and is serialized with catalog persistence so delayed work cannot resurrect a deleted
row. Graceful daemon shutdown requests a final bounded flush; abrupt shutdown remains safe because
canonical session databases remain authoritative.

Until its batch is committed, the owning daemon reads a changed or deleted session from the queue: a
page of all working directories merges the queued summaries, and those of the batch being written,
with the rows of `catalog.db`. The change is therefore visible as soon as it is announced, and the
read neither writes nor waits for a flush. Sessions that are only on disk are queued by the search
at daemon start. Until that ends, the page reports `Loading`, and a reader that saw this is notified
of the end.

Draft-session composer reads and writes are synchronous because their catalog rows are authoritative,
not derived summaries. They use the same bounded database lifecycle but never enter the asynchronous
summary queue.

## Session database open modes

Per-session access is split by capability:

* `open_existing_turso_in_root` opens an existing database without creating directories, running
  DDL, or rebuilding projections.
* `initialize_turso_in_root` creates a new database with the complete current schema and refuses to
  overwrite an existing database.
* `migrate_turso_in_root` requires borrowed `SessionMaintenanceGuard` and `SessionWriteGuard`
  capabilities. Schema migration, full derived-projection replay, validation, and writer-contract
  advancement commit in one transaction.
* Compatibility `open_turso*` entry points initialize only missing databases. Existing databases
  use the non-migrating open.

The migration runner (`switchy_schema`) is always given a transaction that Bcode began, for session
databases as for the catalog, the settings and the review databases. It then makes every change in
that transaction, including the creation or upgrade of the table that records the migrations, and
takes no lock of its own (a row that a crashed process would leave behind, and that others wait
for). An interruption leaves the database as it was. The catalog, settings and review databases
begin the transaction only if a migration is pending, so any other open does not write them.

The recording table has had a `run_order` column and a unique `id` since the runner numbers the
migrations. A table from before is upgraded together with the next pending migration, never alone.
Earlier builds read and extend either form: they name their columns, and `run_order` is nullable.

Health, doctor, diagnosis, catalog, and audit paths remain non-migrating. A normal session-manager
load may migrate only storage classified as known legacy after it acquires exclusive per-session
maintenance ownership. All other maintenance remains explicit.

## Explicit bounded bulk migration

Bulk canonical migration is a server-owned maintenance workflow layered on the existing per-session
migration service. `SessionBulkMigrationStart` selects stable bounded catalog pages and either
inventories compatibility without mutation or, after exact confirmation, starts or joins the
existing per-session migration operation. The aggregate coordinator never implements a second
historical decoder or target path: released-format planning, frozen decoding, backup creation,
normalization, transactional current-target migration, projection rebuild, strict validation, and
receipts remain owned by `bcode_session_migration` and the policy-free current migration target.

Mutation requires `migrate-supported-sessions`. Each eligible session acquires exclusive maintenance
ownership before backup or canonical changes. A live owner or maintenance lock is reported as a
bounded blocker while later sessions continue. Verified backups and migration receipts are durable
per-session evidence; current canonical classification makes explicit re-invocation idempotent.
Search providers are not consulted or invoked by canonical migration.

Historical usage migration preserves the facts actually recorded by the historical writer. Existing
embedded cost observations are retained as evidence and can seed the disposable cost projection.
Migration does not consult the current catalog or guess missing provider/model attribution. Explicit
repricing can value any historical request with sufficient recorded facts using a caller-supplied
snapshot; missing identity or billing context remains unavailable. Repricing changes derived state,
not canonical history.

Aggregate operation IDs, revisions, cursors, progress, and outcome samples are bounded daemon-local
notification state. They define no retention, acknowledgment, replay, or conflict protocol and are
therefore neither reconnect-safe nor durably resumable. After daemon restart an old aggregate ID is
unavailable; the user explicitly invokes inventory or migration again. Durable current-session
classification and receipts determine which sessions still require work. Cancellation is
cooperative between per-session units and does not roll back a completed session migration.

## Current runtime and migration boundaries

`bcode_session` owns only the current writer contract, current event model, current projections,
and bounded current-session reads and writes. Historical payload DTOs, released writer-epoch
planning, historical classification, and conversion belong to the dedicated
`bcode_session_migration` domain crate. Historical DTOs must not leak into session models, client
protocols, or runtime APIs.

Transitional exception: `bcode_session` still contains historical compatibility and migration
implementation while extraction into `bcode_session_migration` is completed. This exception is
limited to existing migration paths; new historical policy or legacy-format handling must not be
added to `bcode_session` or `bcode_session_models`.

The intended dependency graph is one-way:

```text
server composition -> bcode_session_migration -> bcode_session migration-target API
server composition -> bcode_session
client/TUI -> typed session-open operation models
```

`bcode_session` must not depend on `bcode_session_migration` in the final architecture. The current
migration-target API is deliberately narrow: bounded canonical pages, transactional canonical-row
replacement, current projector ingestion/finalization, strict validation, and final writer-contract
advancement. The migration service owns source classification, epoch planning, historical decoding,
backup evidence, operation progress/terminal state, and orchestration. The server composes the
migration service with current session loading and ownership; clients and the TUI only observe typed
operation snapshots.

A migration plan records every monotonic released epoch edge for audit, but canonical history is
normalized directly to the final current representation in one bounded traversal. It is not replayed
once per epoch edge or once per projection. Runtime canonical rows remain append-only; the sole
encoding-rewrite exception is an explicit, exclusively owned writer-epoch migration transaction.
That transaction preserves event sequence, timestamp, session identity, provenance, ordering, and
semantics while rebuilding every current derived projection.

Migration order is mandatory:

1. classify the source without mutation;
2. refuse migration while any live runtime owner exists;
3. acquire the maintenance coordinator and then the maintenance write lock;
4. create and verify a retained backup and its evidence manifest;
5. begin the database transaction;
6. normalize canonical events and rebuild projections in bounded pages;
7. reject unresolved compatibility issues and validate all current write-readiness invariants;
8. write the migration receipt;
9. advance the writer epoch as the final transactional mutation;
10. commit and atomically adopt the corrected runtime lease before publishing terminal `Ready`.

The receipt records source and target epochs, stable ordered migration-step IDs, source and target
ordered payload digests, event count, converted/retired-known counts, backup identity, and completion
time. Backup evidence records source identity, source/target writer contracts, copied database and
sidecars, byte counts, and verification status. Receipts are current audit metadata, not runtime
branches for old behavior.

Corrected runtime ownership is one daemon instance per session, with any number of clients routed
through that owner. Lease metadata includes writer epoch and a non-empty daemon instance identity
(including for servers that publish no daemon record); missing or empty daemon instance ids are
never compatible with any owner, including records written by older builds. Schema-v3
owner records are published by locking and synchronizing a unique temporary file before atomic
rename; the owning actor retains that locked file handle. Liveness for v3 comes from lock evidence,
not PID identity. Schema-v2 records retain conservative PID-based classification for compatibility,
and malformed or unknown owner metadata is unverifiable and never pruned as stale. A live older
daemon is never forced out or migrated underneath: it continues until release, idle close, graceful
stop, or process exit. A newer daemon waits or reports actionable owner metadata without taking the
database lock. Maintenance-to-runtime handoff must have no unowned writable gap, and an older writer
must not reacquire after epoch advancement.

## Automatic known-legacy migration

Known lossless upgrades are separate domain-owned maintenance operations, not mutations performed
by bounded catalog/history/model-context reads. The background storage worker now invokes that same
upgrade coordinator for supported historical sessions before current-only compression or access-age
initialization. Its completion path closes storage and releases exclusive ownership without a
runtime actor, attached client, runtime lease handoff, or meaningful-access update. Normal read
paths must continue to report migration-required state rather than executing this work themselves.

The first-load handoff description below documents the existing foreground adapter; it does not
authorize adding migration side effects to normal read APIs. Foreground upgrade coordination and
background maintenance share the operation registry, so concurrent requests do not start duplicate
upgrades. A background observer never cancels an upgrade admitted by another caller.

Normal first load is serialized per session. The manager inspects the migration ledger and durable
storage contract without mutation, then follows one of these paths:

* Current storage: acquire a compatible runtime lease and recheck compatibility while ownership is
  held. If its canonical envelope schemas are released historical inputs rather than current, route
  first open through the same exclusive migration operation before strict current decoding.
* Known legacy storage: acquire exclusive maintenance ownership and the maintenance write lock,
  reopen and reclassify, migrate atomically, validate write readiness, and transition maintenance
  ownership directly into a compatible runtime lease.
* Unknown migration ids, dirty or failed migration records, future writer epochs, unsupported
  contract schemas, malformed canonical history, or ledger/contract inconsistencies: fail closed
  without mutation.

Automatic known-legacy migration acquires exclusive maintenance ownership and the maintenance write
lock, creates and byte-verifies a retained copy of the complete session directory, and only then
calls `migrate_turso_in_root`. Migration strictly validates contiguous canonical
sequences and session identity, preserves canonical events and drafts, rebuilds all required derived
projections through the same projector functions used by normal append, verifies checkpoints at the
canonical tail, and updates the writer contract only when validation succeeds. Any live session
owner blocks migration. Unknown, future, dirty, ambiguous, or corrupt storage still fails closed.

## Session storage features

Several Bcode builds share one state location: the installed Bcode and every application that
hosts Bcode in-process (BMUX, bdata and others), each on its own release schedule. A session's
compatibility is therefore decided by what the session contains, not by which build touched it
last. Any build may open, drive and automatically upgrade a session unless the session uses a
storage feature that build cannot handle safely.

### Feature era

Writer epoch `31` starts the feature era and is the last writer epoch. Its migration edge from
epoch `30` is an ordinary exclusive, backup-protected migration that adds the feature tables below
and leaves canonical payloads unchanged. From then on:

* `session_storage_contract.writer_epoch` stays `31`. Builds from before the feature era see a
  future epoch and fail closed, as they always have.
* The canonical event schema stays `61`. New event kinds and fields are storage features, not
  schema versions.
* The legacy migration ledger (`__bcode_session_migrations`) is frozen at the ids of epoch `31`.
  Later schema changes are schema steps (below).
* Every feature-era build understands everything up to epoch `31`: the canonical events of schema
  `61` and the projections listed under "Canonical append and projections". That base requires no
  feature records.

### Features

A storage feature is a named capability of stored data that some builds lack: a new event kind or
field, a new projection, a column or index that every append must maintain. Each feature has
exactly one class, fixed when it is defined:

| Class | A build that does not know the feature |
| --- | --- |
| `compat` | Reads and writes the session; ignores and preserves data of the feature. |
| `write_incompat` | Reads the session; must not write it (it would drop or misread the data). |
| `read_incompat` | Must not decode the data; the session is unavailable to it. |

A feature is `compat` only if ignoring it can never make an older writer's appends or derived
state wrong. Otherwise it is `write_incompat`. `read_incompat` is reserved for representations an
older decoder cannot even preserve (for example a changed payload encoding).

* **Recorded by use.** `session_storage_features` (feature id, class, first event sequence,
  introducing build, recorded time) holds the features a session's content uses. A feature is
  recorded in the same transaction as the first event or row that uses it. Opening, reading,
  upgrading, or appending events that do not use a feature never records it.
* **Recorded per event.** An event's stored payload lists the features it uses
  (`storage_features`, each with its class); base events list none. The encoder derives the list
  from the event, so it cannot disagree with the payload, and a build that meets an unknown
  feature in an event knows its class without consulting the session.
* **Gates.** A build may write a session only if it knows every recorded `write_incompat` and
  `read_incompat` feature. It may read the session only if it knows every recorded
  `read_incompat` feature. A recorded class this build does not recognize counts as
  `read_incompat`. Unknown `compat` features never block.
* **Unknown compat events.** An event whose features include an unknown `compat` feature decodes
  as inert history (`InertHistory { event_type, payload }`): preserved, listed in history, ignored
  by model context and projections. An event that fails to decode without such a feature is
  damage, as before. A `compat` feature therefore adds either a new event kind or fields that
  older decoders already ignore; a field inside a strictly decoded nested type cannot be `compat`.
* **Read-only open.** A session with an unknown `write_incompat` feature opens as
  `DegradedReadOnly`: history, observation and catalog work, and every mutation is refused with
  `session_requires_features`, naming each feature and the build that introduced it.

### Held features

A feature that describes a state, not a kind of data, is held: it is recorded in the transaction of
the event that begins the state and removed in the transaction of the event that ends it. Its class
binds other builds only in between. A held feature is never listed in an event, because the event
outlives the state; the events themselves use a `compat` feature. Removing a held record is the only
way a recorded feature goes away.

### Known features

| Feature | Class | Used by |
| --- | --- | --- |
| `harness_follow_up_questions` | `read_incompat` | Managed transport releases and recovery intents that contain unanswered prompts. Older readers reject the extra field. |
| `permission_request_owner` | `write_incompat` | `permission_requested` events owned by something other than a tool call (`owner`, with an empty `tool_call_id`): the external resources of a `page` fence. |
| `page_resources_resolved` | `compat` | `page_resources_resolved` events: the resource state of a `page` fence and its fetched rendering (presentation only). |
| `submission_account_recipe` | `write_incompat` | `submission_accepted` and `submission_recovery_authorized` events whose execution descriptor names an exact account (`account_reference`). |
| `delegation_notify_opt_out` | `read_incompat` | `child_session_created` events whose delegation intent records `notify_parent: false`. |
| `delegation_queue` | `compat` | `delegation_queue_changed` events: a coordinator's delegation work queue (see "Delegation work queue"). |
| `outcome_ledger` | `compat` | `outcome_ledger_changed` events: a coordinator's outcome ledger (see "Outcome ledger"). |
| `compaction_user_references` | `write_incompat` | `context_compacted` and `provider_context_compacted` events whose (portable) summary uses `bcode.compaction.protected.v2`: protected user records stored by reference to canonical sequences (see `docs/model-specific-context-compaction.md`). |
| `submission_startup_recipe` | `compat` | `submission_accepted` and `submission_recovery_authorized` events whose execution descriptor carries a remembered startup choice (`startup_selection`). |
| `background_interactions` | `read_incompat` | `durable_interaction_committed` events that create (`background`) or resolve (`settle`) an interaction the session owns instead of its invocation (see `docs/interactive-tools-architecture.md`). |
| `work_submissions` | `compat` | `work_submission_changed` events: skill invocations and compactions waiting in the session's queue (see "Queued work"). |
| `turn_rounds` | `compat` | `turn_round_changed` events: the open tool round of a turn (see "Open tool rounds" in `docs/interactive-tools-architecture.md`). |
| `open_turn_round` | `read_incompat`, held | A session with an open tool round. Recorded with `turn_round_changed` `open`; removed with `closed` or the turn's `model_turn_finished`. |

### Schema steps

Schema changes after the feature era are schema steps in `__bcode_session_schema_steps` (step id,
feature id, applied time). A step belongs to a feature and may only add: a table, a nullable or
defaulted column, or an index that no append depends on for correctness. A builder that is not
additive in this sense is a `write_incompat` feature of its own and its step is applied only to
sessions that record the feature. Builds ignore applied steps they do not know; they never compare
step lists.

### Extension projections

A projection added after the feature era is an extension projection with its own id, version and
owning feature, and its own row in `projection_checkpoints`. A changed projection is a new
projection id beside the old one, never a version bump in place, so builds that know only the old
one keep maintaining it. Each build advances only the checkpoints of projections it maintains.

An extension checkpoint behind the canonical tail means an older build appended events; it is not
damage, because canonical history is authoritative. Opening the session for writing catches it up
from its checkpoint in bounded pages before the session is used. A checkpoint ahead of the tail,
an unknown version of a known projection id, or a missing checkpoint for a projection whose
schema steps were applied remains `ProjectionStale` or repair-required.

A projection may name the storage feature that every event it projects records. A session without
that feature holds no such event, so the projection starts at the canonical tail without a read of
the history; one that records the feature but has no checkpoint is damaged.

New sessions are initialized with every schema step and extension projection this build
maintains, checkpointed before their first event. Opening an existing session for writing, at
first load or when an owned actor reopens its database, catches the projections up before the
first append.

### User input history

The base `input_history` projection (`input_messages`) indexes every accepted submission,
including those a producer submitted for the session: any submission whose admission carries a
turn origin, such as host notifications, observer follow-ups, workflow turns and CLI producers.
Composer input history and `has_user_message` describe only what the user wrote, so they read the
`user_input_history` extension projection (version 1, schema step `user_input_history.table`,
table `user_input_messages`), which indexes user messages and accepted submissions without a turn
origin, plus managed harness deliveries, which carry no origin.

Every build keeps maintaining `input_messages`, so builds that know only the base projection are
unaffected. Reads stay bounded and non-mutating:

* With a current checkpoint, rows come from `user_input_messages`.
* With a checkpoint behind the canonical tail (an older build appended), rows through the
  checkpoint come from `user_input_messages` and later rows from `input_messages`, which cannot
  tell producer submissions apart, until the next write open catches the projection up.
* Without a checkpoint of this version (a session this build has not yet opened for writing),
  rows come from `input_messages`.

An attachment carries only the newest of these inputs: at most 100, with at most 64 KiB of text
(`SESSION_INPUT_HISTORY_PAGE_ENTRIES`, `SESSION_INPUT_HISTORY_PAGE_BYTES`). The lengths are read
before the texts, so that no longer text is read. When older inputs exist,
`Attached.input_history_older_before` names the sequence they come before, and a client reads them
with `SessionInputHistoryBefore`, one page of the same size at a time. A page always contains at
least one input, however long, so that a client gets through the whole history; an attachment does
not, and may leave even the newest input to a page.

The cursor and the request are additions within the protocol version. A daemon that does not know
them sends every input and no cursor, so that a client never asks it for a page. A client that does
not know them shows the inputs that the attachment carries.

Session titles still derive from the first accepted submission, whoever produced it.

### Active skills

The skills active in a session (activated, and not deactivated since) are derived from its
`skill_activated` and `skill_deactivated` events. The `active_skills` extension projection (version
1, schema step `active_skills.table`, table `active_skills`) keeps one row per active skill, and the
session actor loads the set when it opens the session. The daemon keeps no other copy: attaching,
at whatever window, never changes the set, and activation and deactivation take effect with their
event.

Reads stay bounded and non-mutating, and never report an incomplete set:

* The loaded set answers while it reflects the canonical tail. When another daemon appended while
  this one had released the session, the projection answers.
* With a checkpoint behind the canonical tail, or none (a session this build has not yet opened for
  writing), the skill events after it are folded in through the event-type index, in pages. No other
  event is read.
* A checkpoint ahead of the tail, or an unreadable row or event, is an error of the active skills
  alone: the session still opens, attaches and reads. Tool calls are denied, and changing the model
  is refused, rather than judged as if no skill were active.

### The model to return to after a skill

The model changes of a session record whether the user, the configuration or a skill made them. The
`model_choice` extension projection (version 1, schema step `model_choice.table`, table
`model_choice`) keeps, in one row, the sequence of the last `model_changed` event that no skill made.
Reading that choice is one row and one event, however many changes skills made since. When a skill
that is in force started is the `activated_event_seq` of the `active_skills` projection.

The projection records no storage feature. In a session that an older build wrote it is seeded on
the next write open: the event-type index finds the event, and the checkpoint is set to the tail
without a replay of the log. A checkpoint behind the tail is caught up like the others. Until then,
a read looks at the model changes after the checkpoint, newest first, through the event-type index,
and stops at the first that no skill made. A checkpoint ahead of the tail is an error, never a
session without a choice.

### Automatic upgrade on open

First load keeps its exclusive upgrade path and runs, in order, under maintenance ownership:

1. migration of pre-feature-era storage into epoch `31` (with backup, as for every released edge);
2. the missing schema steps of every feature this build maintains;
3. backfill of new extension projections, or their seed from indexed reads where one projection can
   do that, and catch-up of lagging ones.

Steps 2 and 3 are additive and run in one transaction without a backup. None of them records a
feature or changes the contract row, so upgrading never narrows which builds can use the session.

### Ownership across builds

A session still has one runtime owner at a time. A lease is compatible only with the same daemon
instance; it no longer compares writer epochs. Different builds take turns: an owner releases an
idle session, and the next build to need it acquires the lease.

## Durable writer contract

`session_storage_contract` contains a singleton versioned writer epoch. Mutation-capable processes
advertise their epoch in session leases and validate the durable row before mutation. The current
writer contract is epoch `26` with event payload schema `58`. Epoch `25` (schema `57`) fenced
selected-model managed operations; epoch `24` and schema `56` are reserved and never input.
Epoch `26` (schema `58`) fences managed native-parity records (reasoning, native tool results,
native usage, display metadata and mid-session configuration requests); the `25`→`26` edge
preserves canonical payloads and advances only the schema and writer contract. Epoch `27`
(schema `58`) folds native harness usage into the required session usage projection; an epoch-26
writer would append native usage without maintaining it. The `26`→`27` edge preserves canonical
payloads and rebuilds every current projection, which is how epoch-26 sessions catch up. Epoch `23`
retained event payload schema `55`. Epoch `22` introduced
canonical managed-tool claim/start metadata and its disposable claim projection. Epoch `23` adds
`events.managed_tool_key` and `idx_events_managed_tool_key`: independently indexed reserved
claim/result identities on the canonical event rows, populated atomically with each append.
The bounded claim API strict-loads indexed canonical evidence before treating a missing projected
claim as absence and cross-checks projected claim/start/result sequences. Deleted or stale claim
rows and unavailable identity indexes fail closed; they never authorize replay. This does not
provide authenticity against arbitrary coordinated modification of canonical event rows.

Epoch-22 stores, including partially populated representations, require exclusive migration before
current reads or writes. Chronological normalization writes the canonical identity column before
projector ingestion. Before publishing the writer contract, the migration verifier visits canonical
events in bounded pages, recomputes each key from strict payload decoding, compares the stored
column and authenticates claim projections against exact canonical events. This full verification
is maintenance-only, never a routine read repair. Earlier writers are fenced by the durable epoch
comparison. Epoch `21` notification commitments remain intact; only epochs through `20` replace
old host-derived commitments during migration.

Epoch `12` added durable submission lifecycle projections. Epoch `11` histories
upgrade without inferred submission obligations; earlier supported upgrades retain their existing
migration chain. Epoch `8` adds private original billing capture and disposable staging
through exclusive migration. Epoch `7` adds separated derived cost and first-observed request
timestamps through exclusive migration. Epoch `6` sessions also rebuild the cumulative
usage projection alongside every existing required projection. Earlier recognized legacy epochs
follow the same complete migration chain. That rebuild applies
terminal tool lifecycle events to the transcript and tool-run projections, so an invocation that
finished before its result record was persisted no longer remains falsely `running`. The
session-compatibility projection records its canonical-tail checkpoint and any opaque event
sequence/kind/schema issues; a current projection with issues is inspectable but read-only.

A known pre-contract migration prefix with no contract table/row is legacy epoch `1`. A missing
contract after the migration ledger says contract initialization completed is inconsistent and
repair-required. Future epochs are never downgraded or automatically migrated.

Up to epoch `31` the writer epoch changed whenever an older writer could no longer preserve canonical
append atomicity or required projections. Epoch `31` is final; later changes are storage features
(see "Session storage features"). Epoch values govern compatibility, never filesystem location.

## Lock order and ownership

The required lock order is:

1. session maintenance coordinator;
2. session write lock;
3. database connection/transaction.

Ordinary compatible writers share maintenance coordination and serialize write critical sections.
Mutating maintenance holds the coordinator exclusively, refuses every live owner, and then acquires
the write lock. Never acquire these capabilities in reverse order.

Schema-v3 owner publication uses `std::fs::File` locking: `flock` on Unix and `LockFileEx` on
Windows. The live guard retains the locked published file handle through its full lifetime. CI runs
the focused cross-process lease suite on Linux, macOS, and Windows so platform lock, rename, crash,
and stale-classification behavior cannot silently diverge.

A loaded actor owns the runtime lease rather than the manager registry. It releases database/event
caches and the lease atomically when its attached-client count and typed ownership-guard counts are
all zero. Queued commands, runtime work, and plugin invocations carry clone-safe typed guards through
their terminal persistence boundary; dropping the final guard triggers actor-side reevaluation.
Summary/catalog state and broadcast brokers remain available without retaining or reacquiring a
runtime lease. A later mutation or protected activity reacquires through the actor before opening a
runtime database or write lock. Explicit owner release uses this same serialized quiescence decision
and reports stable blocker categories without cancelling work or detaching clients.

## Ownership activity matrix

| Activity | Ownership carrier | Terminal boundary |
| --- | --- | --- |
| Attached client | Actor client registration | Actor detach or rolled-back/cancelled attach reply |
| Queued prompt, skill, or compaction | `QueuedCommand` guard in the queue item | Command terminal processing, send failure, queue drain, or runtime exit |
| Active turn and nested permission/exchange work | Queue guard retained by the runtime command | Turn terminal persistence and invocation-sink flush |
| Registered runtime work | `RuntimeWork` guard in the registry entry | Terminal durable runtime-work event and result persistence |
| Plugin invocation and input route | `PluginInvocation` guard in the active registration | Registration drop after trailing canonical events |
| Known-legacy migration | Exclusive maintenance coordinator, write guard, then handed-off runtime lease | Failed handoff drops maintenance; successful handoff is adopted and actor quiescence reevaluated |
| Bounded history/projection/composer/input reads | None | Read completion |
| Event/runtime-work subscriptions and attach forwarders | None beyond an actual attached client registration | Receiver/forwarder drop |
| Background invariant selection | Bounded task/catalog snapshot only | Selector task completion or stale-task cancellation |
| Cached session database connection | Actor-owned `SessionDb` handle, never handed out as a clone | Explicit backend close during quiescent release or idle timeout, verified terminal before release is reported |

No state envelope or snapshot in this matrix implies durable reconnect/resume. Durable resume would
require an explicit retention, acknowledgement, replay, and conflict contract.

### Release completeness

Releasing runtime ownership relinquishes the lease and the database connection together. Dropping a
cached handle is not sufficient: `SessionDb` wraps a shared connection, so a surviving clone would
keep the backend connection and its process-level file locks alive after the lease record was
already removed. That produces an orphaned lock with no owner record, which no ownership recovery
command can resolve because owner resolution starts from lease metadata.

Quiescent release therefore closes the connection through the backend lifecycle and probes it before
reporting success. When the connection cannot be proven terminal, release reports a blocked outcome
carrying `database_handle_retained` instead of claiming success, so a retained handle is surfaced
rather than concealed. That condition reaches clients as the typed
`SessionOwnershipBlocker::DatabaseHandleRetained` release blocker. Actor database accessors return
borrows rather than clones so the compiler keeps the actor the sole owner of the runtime handle.

An actor without a runtime lease never caches a database opened for a read. Its accessor returns
an operation-local handle instead; owned actors borrow their cached runtime connection. Scoped read
handles are dropped before the reply, including error and abandoned-reply paths, so a health,
history, search, or observation request cannot re-pin a released session until the idle timeout.
Compound reads reuse one scoped connection for their database queries. Reads do not acquire writer
ownership, and active clients or typed ownership guards continue to benefit from connection reuse.

Read-only and diagnostic paths deliberately do not close. Closing checkpoints the WAL and rewrites
`session.db` and `session.db-wal`, which would make a normal read mutate canonical storage. Those
paths drop their local handle instead, which releases the connection without mutation.

Failed migration preparation likewise awaits transaction rollback but does not call checkpointing
close on its private, unshared connection. Dropping that local handle preserves the pre-existing
database and WAL bytes and the original migration error. Successful migration still commits and
checkpoints explicitly; releasing a shared runtime connection still uses verified terminal close.

`bcode session diagnose` does not dead-end when the canonical database is locked. It reports the
lock error together with lease observations and every verified live daemon candidate (namespace,
artifact, instance id, pid, build fingerprint, writer epoch, classification, and whether a lease
record names it), without opening or mutating canonical storage. Only daemons with verified identity
evidence are reported, so unverifiable ownership still fails closed.

Daemon registry records are disposable and can be missing for a daemon that is still running. Owner
resolution therefore also accepts the running daemon on the invoking build's own pinned endpoint,
after verifying its executable, build, and state location, but only when every live lease record
for the session names that daemon's exact instance id and pid. Diagnosis reports it as a
`PinnedEndpointVerified` candidate. This fallback serves the non-destructive `release-owner` and
owner-routed reads; `stop-owner` and `kill-owner` still require a verified registry record.

## Historical daemon record classification

Daemon registry cleanup uses one conservative classification based on four independent facts:
current-build readiness, exact decoded endpoint identity, raw endpoint reachability, and process
identity from PID, process start time, executable path, and executable digest. Exact responsive
historical daemons remain controllable through their verified IPC endpoint. A historical process
whose protocol cannot be decoded is preserved when independent process identity is exact; Bcode
does not invoke its cached executable because an unknown historical CLI cannot be proven to stop
without spawning or replacing a daemon. Such records require an explicitly reviewed force action.
Responsive identity mismatches and unverifiable evidence are preserved and refused. Only an
unreachable record with positive missing/reused-process evidence is stale and removable. Cached
images referenced by every preserved record remain retained.

## Historical epoch-root recovery

An earlier, reverted implementation briefly wrote sessions beneath:

```text
<state-dir>/session-storage/writer-epoch-2/
```

Only `bcode_session_migration` may recognize this exact historical path or decide which entries are
recoverable. Current `bcode_session::migration_adapter` code supplies lease coordination and the
canonical atomic rename primitive without owning historical-layout policy. The path is migration
input, never an active session store.

Recovery rules:

* Never open the historical root through normal `SessionManager` access.
* Relocate a complete session directory atomically only when no live owner exists and the canonical
  destination is absent.
* Never merge, overwrite, or silently choose between duplicate historical and canonical sessions.
* Report live-owner blocks and destination conflicts for diagnosis.
* Remove empty historical coordination/root directories after successful relocation.
* Repeated recovery is idempotent.

## Relocation between state locations

`bcode session relocate` moves sessions from one state location to another. The session-migration
domain owns the move. The caller supplies exclusive maintenance ownership of the session in both
locations.

* Staging is `<sessions-root>/relocating-<session-id>/` in the destination. Its advisory lock is held
  for the whole move. Pruning takes the same lock before it deletes anything.
* The session and its artifacts are staged, verified and synced. Artifacts are published first,
  where nothing refers to them yet. One no-replace rename of the session directory is the step that
  moves the session.
* Between disks, the source is retired with one rename after the publication is synced, and then
  deleted. No reader sees a partial session in either location. On one disk the source directory
  itself is renamed.
* Artifacts also stay at the source, because recorded absolute URIs name them. The destination gets
  verified copies, which share disk blocks where the filesystem can. They are never hard links,
  because some artifacts are written in place.
* Artifacts already at the destination, for example from an earlier move, are kept when their content
  is equal, whether raw or compressed. If the session itself is not at the destination, a different
  one is renamed to `<name>.kept-<n>` and the source's version takes its place. If the session is
  there, a different artifact is a conflict, and the plan reports it.
* A symbolic link or special file blocks the move of that session.
* After an interruption there is at least one complete copy, and the same command finishes the move.
  When both locations have the session, the source is removed only if the staging journal proves
  that the destination was published from the unchanged source, or if the destination contains
  everything in the source. Otherwise it is a destination conflict.
* The report has one outcome for each session, and one failure does not stop the others.

## Canonical append and projections

A canonical append and all required projection updates are one transaction. Before insertion, the
append path validates:

* the durable writer epoch and the session's recorded storage features;
* the next contiguous event sequence;
* every required projection schema;
* every required projection checkpoint against the prior canonical tail.

The required projections are the base set (`milestones`, `submissions`, `turn_evidence`,
`session_state`, `input_history`, `transcript`, `tool_runs`, `artifact_references`, `runtime_work`,
`session_usage`, `context_occupancy`, model context and children) plus the extension projections
this build maintains. The append records any storage feature the event uses for the first time.

Each projector advances its checkpoint only after its projection update succeeds. Within one append
transaction, all checkpointed projections are advanced together by a single multi-row upsert once
every projection update has succeeded; this preserves the same atomic outcome (no checkpoint is
visible without its projection, and any failure rolls back the complete append) while keeping the
number of statements per canonical append bounded. Each Turso statement is a full round trip, so the
append hot path treats statement count as a first-class cost. Missing, stale, incompatible, or
discontinuous required projections reject and roll back the append.

Turso opens a fresh connection per transaction, and on its default `temp_store` every
`INSERT ... RETURNING`/`UPSERT` result buffer is an ephemeral table backed by a new temporary
directory per statement. Bcode sets `PRAGMA temp_store = MEMORY` on every session and catalog
connection and at the start of every append/maintenance transaction. Temp objects never outlive a
statement, so this changes no durability property of canonical rows or the WAL; it removes a
`mkdir`/`open`/`fcntl`/`rmdir` cycle from each write statement. The release-mode
`benchmark_canonical_append_path` test (run explicitly with `--ignored`) is the reference
measurement for this path.

`manifest.json` is refreshed from the append path only when a display field changes or the
activity timestamp has drifted beyond a short interval; releasing the idle database handle writes
the final summary. Because the manifest is a disposable display cache and the catalog coordinator
coalesces independently, this cannot change canonical history or discovery correctness — a session
directory is discovered from `session.db` regardless of manifest freshness.

## Connection lifetime

Turso takes an exclusive `fcntl` lock on `session.db` for every non-read-only open, and Bcode runs
without Turso's experimental multi-process WAL. A held connection therefore excludes every other
process — other daemon artifact versions, doctor/repair, migration — until it is dropped. That is
why the invariant *released session ownership is completely released* is enforced by closing the
connection whenever ownership ends (quiescent release after a top-level mutation, idle timeout, or
shutdown), rather than by pooling connections across ownership boundaries.

Inside one ownership span the opposite rule applies: the session actor owns exactly one
`SessionDb` and every path reuses it. A persistent load opens the database once and threads that
handle through compatibility check, lease re-check, write-readiness validation, projected-state load,
and into the actor as its write handle. Summary refresh, write-readiness re-validation, bounded
history reads, and health probes for a loaded session all route through the actor's cached handle
instead of opening a second connection to the same file. Only an *unloaded* session may be probed
with a short-lived direct open. The `session.db.open_total` counter is the reference measurement:
`loading_and_probing_a_session_opens_its_database_once` asserts one open per cold load and zero for
subsequent health probes. Per-transaction `connect()` calls inside Turso create logical connections
on the already-open database (shared pager, WAL, and page cache) and cost single-digit microseconds;
they are not file opens and are not pooled.

### Closing a database

Bcode counts on a commit when the commit itself succeeds, because Turso then has synced it to the
write-ahead log. Closing a database also moves the log into the database file (a truncating
checkpoint), and any other connection of the same process that reads or writes the database prevents
that. The commits then stay in the log, and the next open reads them.

So an incomplete checkpoint is an outcome of a close, and does not fail the work before it.
`SessionDb::close` and `GlobalSessionDb::close` return `DatabaseClose::CheckpointIncomplete`, log a
warning, and still end their connection. Ownership is released as after any other close. Every other
failure of a close stays an error.

The outcome does not mean that the data is safe. Turso reports I/O errors, failed syncs and
corruption of a checkpoint in the same way as a reader, so the cause is unknown. Whatever needs the
proof stops at it: the moves and removals below, and the migration of a session.

A connection is closed once and dropped after a failure. Turso starts its log over in memory before
it syncs the database file. When that sync fails, a second truncating checkpoint would find nothing
to copy, and a sync that succeeds after a failed one does not prove that the pages reached the disk.
It would then truncate the only durable copy. For the same reason nothing retries with a new
connection: it shares that state in memory with every other handle of the process to the file. Only
once all of them are gone does the next open read the log from disk again.

The next close without other readers empties the log. Two more things keep it from growing without
limit when checkpoints stay incomplete. Turso moves the log into the database file when a commit
finds more than 1000 new pages in it, but it reuses the log only on a later write of the same open
database. So opening a session or the catalog for writing first tries to empty a log of more than
4 MiB, and then opens the database again. Maintenance that writes, the compression of history pages
and the reconciliation of children, does the same. Read-only opens leave it alone. Only a reader
that never ends, or a disk that fails, could keep the log growing.

The log is part of the database, so a database file is never copied, moved or removed on its own
while the log may hold commits:

* Staged sessions (new children, derivations, prepared harness sessions), the source of a migration
  backup and a retired catalog are closed with `close_with_empty_log`. It tries once and fails with
  `SessionDbError::LogNotEmptied` when the checkpoint does not complete. Staged sessions are checked
  once more just before the rename that publishes them.
* Session relocation, migration backups and repair backups handle the complete directory (repair of
  a catalog: the database with its sidecars) under exclusive ownership. They must work after a
  crash, so they take a log that still holds commits along with its database.
* Deleting a session removes its directory with the log, because its history is to go.

Required projections include current session state, input history, transcript spans, tool runs,
artifact references, runtime work, cumulative request-deduplicated session usage and derived
cost valuations, request-context occupancy, model context, and turn receipts. Normal reads never
silently rebuild them. Bounded session attach returns the compact usage summary independently of the
resident transcript window, so reconnecting or loading older transcript pages cannot change the
session-wide token or cost totals.

### Original provider billing data

Writer epoch 9 retains optional `original_usage` privately in the canonical event JSON envelope,
not in `SessionEvent`, `SessionTokenUsage`, or frontend snapshots. Normal reads validate but omit it;
the explicit normalization path reads it directly through the session owner. Migration preserves
this envelope field alongside the event. Existing normalized-only events need no invented backfill.
The evidence has no separate version field; the existing writer/IPC boundaries protect older code
from dropping it. Raw report contents are absent from debug formatting and model-context projection.
The normal history/export CLI remains a normalized event export, not an evidence backup.

Repricing now stages offline provider normalization in bounded pages before the write transaction.
`usage_valuation_staging` is disposable and never a read authority. Successful publication verifies
the source event checkpoint and cost revision, then atomically replaces normalized usage and costs
and updates token/currency totals together. Failed normalization leaves the prior projection intact;
failed/interrupted staging is discarded on the next attempt. Canonical events are never rewritten by
renormalization. An unavailable provider normalizer produces a maintenance failure rather than a
fallback to potentially buggy normalized facts. Records without original evidence continue using
recorded normalized facts.

### Usage facts and replaceable cost projections

Canonical model-usage events contain request identity, first-observed event time, normalized token
buckets, and provider billing context. New runtime writes do not embed calculated cost. Older events
retain their embedded estimates as historical evidence; migration may seed disposable projections
from that evidence but never rewrites usage or makes the old estimate a pricing authority.

The session actor owns a request-deduplicated usage projection. Request costs occupy a separate
`cost_json` column. A new request is initially unpriced; normal execution supplies the catalog-resolved
tariff and atomically appends usage facts with its derived estimate. Missing usage or prices remain
unavailable. The model-catalog domain owns conversion from recorded billing facts to normalized
pricing and never resolves the session's currently selected model to price an earlier request.

`bcode session reprice SESSION_ID --from RFC3339 --to RFC3339 --catalog snapshot.json` is explicit
maintenance through the owning daemon. It applies exactly the supplied CatalogDocument to requests
first observed in `[from, to)`. It stages corrected normalization before opening the publication
transaction, then adjusts cumulative currency and token totals; publication failure rolls back the
operation. This maintenance operation
serializes with that session's appends until commit; it is not a background job. A client timeout
alone does not cancel or roll back an already admitted transaction. Repeating it with the same
snapshot and unchanged usage yields the same amounts. Requests outside the range
are unchanged. Missing or ambiguous pricing produces unavailable cost, not a fallback to earlier
prices. The report identifies the snapshot revision and SHA-256 and reports the new totals. No
historical-tariff archive, automatic repricing, or canonical history mutation is involved.

Native harness usage observations (managed observation pages and managed external-backend
observations) are request contributions in the same projection, keyed
`external:{generation}:{observation_id}` and committed in the observation's append transaction.
Each is one immutable terminal observation: an identical redelivery is idempotent and a conflicting
one rejects the append. A vendor-reported cost is recorded as that request's cost and is never
valued by a supplied catalog; repricing and renormalization skip these requests. A harness that
reports no cost (for example a subscription) contributes tokens with no cost estimate, so it is
neither priced nor counted as unavailable. The live summary is published after these appends too.

Attach and live `UsageSummaryChanged` transfers include a canonical through-sequence and a derived
cost revision. Normal appends advance the former; explicit repricing advances the latter even when
no events were appended. Clients reject older valuation revisions and older checkpoints within a
revision. Repricing can legitimately lower totals; model switches, transcript paging, and reconnects
cannot. IPC 36 defines this transfer; it is not a durable-resume protocol.

Writer epoch 8 adds separate cost and request timestamp columns plus the timestamp index. Existing
stores upgrade through exclusive migration coordination, retaining canonical event bytes. Normal
attach never scans history or reprices. Explicit reindex discards range-specific valuations; rerun
repricing with the desired supplied snapshot afterward.

Bounded accounting reads are available through `SessionManager::session_usage_page` and
`bcode session usage SESSION_ID --query '<SessionUsageQuery JSON>'`. The CLI prints one page;
continuations supply both `next_after` and the returned generation. No collection or repair runs.
Each entry includes secret-safe evidence availability (completion, report count, capture issue),
not raw reports or a promise of recoverability. Reads look up at most one canonical usage envelope
per matching contribution; a missing envelope fails closed.

Provider capture budgets limit retention, not billing interpretation. OpenAI usage decoding reads
known fields from borrowed JSON before applying the original-evidence byte budget. Oversized or
unsafe evidence remains explicitly incomplete even when normalized accounting succeeds. Responses
context observations reuse this normalized result rather than independently decoding usage.
An empty retained report set cannot be recovered by repricing; missing counters are never guessed.

Bounded accounting reads return
normalized request contributions and separately stored valuations, never private billing evidence
or historical embedded-cost fallbacks. Reads use the existing primary-key index with a maximum of
256 examined contributions per call, then apply the first-observed timestamp range. An empty page
can therefore have a continuation; consumers must inspect `next_after`, not entry count. Page
continuations require the accounting checkpoint and cost revision from the first page. Changes
invalidate continuation rather than mixing valuations across generations. Missing or stale
projections fail without repair. In-memory-only sessions currently report this capability as
unavailable. This is a bounded source API, not yet a cross-session dashboard or reporting index.

## Normal bounded reads

Normal attach and history paths use database projections and bounded range queries. They do not full
replay canonical events or invoke repair. Full history remains available for explicit export,
diagnosis, and maintenance.

Model context begins at the latest valid local or provider compaction boundary and reads the current
projection. Missing, stale, incompatible, or corrupt projections remain repair-required. Rebuilds
and known legacy migrations run only through explicit maintenance commands.

## Repair and maintenance

Maintenance commands are explicit:

* `bcode session export <session-id>` is the pre-cutover escape hatch. It performs a read-only
  strict canonical-event JSONL export through the non-migrating existing-database open and does not
  load the runtime session, acquire write ownership, migrate, repair, or reindex storage.
* `bcode session diagnose <session-id>` reports writer, migration source/target/steps, projection,
  canonical-tail, owner/waiting, retained-backup, and recovery-guidance state without mutation.
  Repeated diagnosis is byte-preserving for current, legacy, damaged, and future stores.
* `bcode session doctor [<session-id>] [--catalog|--scan]` diagnoses database and WAL state without
  mutation. It never migrates, repairs, or reindexes; follow its result with an explicit maintenance
  command only when needed.
* `bcode session repair` acquires exclusive maintenance ownership, creates backups, and performs
  only supported database-sidecar/tail repair.
* `bcode session reindex` acquires maintenance and write capabilities before rebuilding projections.

Repair uses Bcode's native Turso stack. Stock SQLite checkpoint/repair is not the primary recovery
path. Catalog listing, picker display, normal attach, and paged history must never invoke repair.

### Expected migration duration

Release-acceptance measurements on 2026-05-10 used a debug test build on the current development
host. The generated stores and command are deterministic; these measurements are diagnostic
reference points rather than universal deadlines:

| Events | Final storage | DB growth | Final WAL | Peak RSS | Total | Backup copy | Backup verify | Reprojection | Commit | WAL checkpoint | Readiness |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 237,568 B | 233,472 B | 0 B | 220,659,712 B | 196 ms | 2 ms | 1 ms | 143 ms | 0 ms | 1 ms | 1 ms |
| 5,000 | 4,030,464 B | 4,026,368 B | 0 B | 221,396,992 B | 11,153 ms | 6 ms | 5 ms | 10,676 ms | 19 ms | 0 ms | 26 ms |
| 50,000 | 40,046,592 B | 22,851,584 B | 0 B | 221,003,776 B | 171,365 ms | 132 ms | 106 ms | 154,391 ms | 505 ms | 8 ms | 564 ms |

Commands:

```text
BCODE_MIGRATION_BENCHMARK_PROFILE=small cargo test -p bcode_session benchmark_generated_legacy_session_migrations -- --ignored --nocapture
BCODE_MIGRATION_BENCHMARK_PROFILE=medium cargo test -p bcode_session benchmark_generated_legacy_session_migrations -- --ignored --nocapture
BCODE_MIGRATION_BENCHMARK_PROFILE=large cargo test -p bcode_session benchmark_generated_legacy_session_migrations -- --ignored --nocapture
```

The same host measured current-session preparation over 100 runs at 5,768 µs median, 6,433 µs
p95, and 6,911 µs maximum. The enforced release gate is p95 at or below 25 ms. Migration release
gates are 1,000 / 30,000 / 240,000 ms total duration and 1 / 8 / 32 MiB database growth for the
100 / 5,000 / 50,000-event profiles, with final WAL required to be zero after checkpoint. Peak RSS
must remain effectively event-count-independent across those profiles; the recorded release
baseline range is 220.7–221.4 MB. These
ceilings deliberately provide headroom over the measured debug-build results while still catching
order-of-magnitude regressions:

```text
cargo test -p bcode_session benchmark_current_session_preparation_latency -- --ignored --nocapture
```

The current daemon also enforces a 25 ms p95 gate for preparation after runtime ownership has
already established the store as current. Across 30 runs per profile, the 100 / 5,000 / 50,000-event
stores measured 6 / 5 / 7 µs p95. The fast path is keyed by the live runtime lease itself rather
than an independent cache, so it cannot outlive ownership or bypass first-open writer/ledger
classification:

```text
cargo test -p bcode_session benchmark_current_session_preparation_is_event_count_independent -- --ignored --nocapture
```

The table's peak RSS is `/usr/bin/time -l` maximum resident set size for the complete isolated test
process, so it is a conservative process high-water mark rather than migration-only allocation.
Across these profiles it remained effectively flat (220.7–221.4 MB). DB growth and peak RSS are
now measured, and the final WAL was zero bytes for every profile. These runs still had a separate
checkpoint after the commit, which the "WAL checkpoint" column shows. Today the close after the
migration empties the log, and nothing checkpoints before it.

Storage speed, canonical payload size, projection mix, retained sidecars, and host load all affect
elapsed time. During healthy work, the TUI reports the active stage and stage-local natural units. A
large session can spend most of its time rebuilding indexes. Investigate when progress stops
changing rather than treating these host-specific figures as a timeout. Capture
`bcode session diagnose <session-id>` and `bcode server status --verbose` for support; metrics
operators should compare `session.migration.*_duration_ms` stage histograms to total migration
duration.

### Migration troubleshooting

Start every investigation with the full session UUID:

```text
bcode session diagnose <session-id>
bcode server status --verbose
```

The diagnosis command is read-only. Preserve the complete session directory and every reported
retained backup before running maintenance.

* **Waiting for ownership:** Another daemon or client may still own the session. Inspect the verbose
  server status, close the owning client normally, and wait for ownership to clear. Do not delete
  lease files or terminate a process solely to bypass ownership checks. If ownership remains after
  all owners have exited, run `bcode session doctor <session-id>` before considering repair.
* **Locked with no reported owner:** A database lock can outlive its lease record, in which case
  owner resolution reports no verified owner even though the database is locked. Run
  `bcode session diagnose <session-id>` to identify the holding daemon, then use
  `release-owner`/`stop-owner` against that daemon. Because Bcode intentionally supports many
  concurrent build-specific daemons, never stop a daemon that is still serving other clients; a
  daemon legitimately serving other sessions is not a stale owner.
* **Backup failure:** Migration does not begin mutation until backup verification succeeds. Check
  the reported filesystem error, free space, destination permissions, and destination conflicts,
  then retry normal open. Keep any retained backup path reported by Bcode. Do not replace the
  session database with a partial backup.
* **Unsupported future writer:** The store was last written by a newer Bcode build. Do not run
  repair, reindex, or migration with this older build; use a build that supports the reported
  writer epoch.
* **Structural corruption or repair-required:** Malformed canonical JSON, sequence gaps, session-id
  mismatches, dirty migration history, and stale/incompatible projections fail closed. Capture
  `bcode session diagnose <session-id> --json`, then use `bcode session doctor <session-id>` and a
  supported `repair` or `reindex` command when its diagnosis recommends one. Never edit the
  database or WAL directly.
* **Degraded/read-only completion:** Trustworthy but unsupported event semantics remain visible
  through bounded history while writable attach is disabled. Preserve the backup and diagnosis
  output, then upgrade to a Bcode build that understands the reported event/schema. Repair must not
  discard or reinterpret opaque events merely to make the session writable.

A stalled or failed migration must remain visible as a classified terminal state. Retrying,
leaving the picker, or disconnecting an observer must never silently downgrade the failure or
remove its retained backup path. `WaitingForOwnership` is reserved for non-terminal acquisition
progress. A concrete live-owner refusal terminates as `Failed` with `OwnedByOtherDaemon`; after the
owner releases, retry starts a fresh operation rather than rewriting the terminal result.

## Finalized artifact references

Finalized plugin artifacts are resolved through the `artifact_references` projection, keyed by
artifact id and reference key. It stores generic producer/schema identity, storage URI, content
type, projected length, availability/completeness, checksum, and finalizing event sequence.

Artifact range reads use this projection and bounded file ranges. The projection checkpoint must
equal the canonical event tail. Missing/stale projection state surfaces `ProjectionStale`; malformed
state surfaces repair-required. Relative and supported legacy absolute/file references are accepted
only after canonical path confinement beneath the session artifact root.

Artifact-bearing presentation updates and contribution events are admitted by the server while
holding the producer's invocation registration, before forwarding best-effort presentation work to
a scoped queue. Queue saturation or delayed presentation consumption cannot discard artifact
finalization. Normal registration release marks only genuinely unfinished references abandoned;
a committed canonical result retires matching live references regardless of their prior live status.
Canonical commitment also closes presentation admission, so delayed updates cannot reopen it.

Range reads resolve the bounded canonical reference first. Before a canonical reference exists,
a registered live prefix remains available. Abandoned live state never overrides a committed
reference or conceals durable compatibility/projection failures. Ownership and storage-read admission
remain held through content access; no read repairs projections or replays history.

Live artifact revisions and persisted finalizing event sequences are separate domains. A live
reference may already be finalized before its canonical event is observed. Clients identify a
persisted range by `finalized_event_seq`, never by numeric revision ordering or `finalized` alone.
Persistence supersedes live state even when its sequence is smaller; stale live updates cannot
replace persisted state. Transport preserves delivered byte offsets across this transition and
rejects obsolete in-flight completions without replaying previously delivered bytes. Presentation
warnings clear only after successful delivery and recovery of every tracked stream for the invocation.

## Non-negotiable invariants

* A session id has one canonical database path.
* Writer epoch and build identity never choose storage location.
* The `events` table is canonical history.
* Catalogs, manifests, projections, and in-memory state are derived.
* Catalog damage cannot hide canonical session directories.
* Normal reads do not migrate, repair, or full replay.
* Known legacy migration requires exclusive maintenance ownership and may run only during first real
  session load.
* Unknown, future, dirty, ambiguous, or corrupt storage fails closed. Unknown storage features
  follow their class: `compat` is preserved and ignored, `write_incompat` opens read-only and
  `read_incompat` is unavailable.
* A session requires only the storage features its content uses; opening or upgrading never adds
  one.
* Historical duplicate roots are never merged automatically.
