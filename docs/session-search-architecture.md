# Session Investigation and Federated Search Architecture

## Purpose

Bcode provides session investigation through application-owned read boundaries rather than requiring
skills, frontends, plugins, or external processes to understand or open canonical session storage.
Search extends that investigation boundary with optional derived providers. It never changes the
authority of canonical session history.

## Canonical investigation boundary

The per-session canonical `events` table remains authoritative. The session domain owns decoding,
sequence semantics, compatibility reporting, and bounded canonical reads. Current read classes are:

* bounded history pages for ordinary navigation;
* bounded around-sequence windows for hydrating stable event locators;
* bounded typed inspection pages for failed tools, permissions, selection changes, runtime work,
  compactions, and terminal outcomes;
* explicit complete history for export and debugging, with its full-history cost clearly separated
  from normal reads.

The daemon exposes these operations through portable IPC/client contracts. CLI commands and skills
consume those contracts. They do not open `catalog.db`, `session.db`, WAL files, projection tables,
or other persistence implementation details. The CLI exposes backend-neutral structured search
filters for canonical session IDs, working directory, timestamp bounds, tool name/status,
provider/model/agent identity, import source, content category, and stable semantic match fields. The
CLI also exposes terms, phrase, prefix, regex, and fuzzy match modes so unsupported provider features
remain explicit during planning rather than being approximated. Ordinary search remains the
default; `--deep` explicitly selects the plan policy that may invoke cold scan providers. CLI JSON
flattens each hit into stable automation fields (session/event locator, content and match field,
canonical timestamp when hydrated, bounded preview/truncation, provider rank/score, and hydration
outcome) alongside explicit query/corpus completeness, provider reports, failures, execution class,
and a normalized terminal outcome.

Normal investigation reads are non-mutating. They do not migrate, repair, rebuild, reindex, or
silently reinterpret unsupported canonical state. Missing, damaged, incompatible, and stale state is
reported explicitly according to the session persistence architecture.

## Public read semantics

Bounded history and inspection contracts use canonical event sequence ordering. Forward reads return
ascending sequences; backward reads select from newest to oldest but return the selected page in
chronological ascending order for presentation. Cursors are inclusive canonical sequence locators.
`next_cursor`, when present, identifies the first canonical candidate not returned by the current
page. Reissuing the same immutable canonical query is safe and deterministic. Session events are
append-only, so a retry may observe a newer tail but cannot change the identity or meaning of an
already committed sequence.

Read requests are side-effect free and therefore safe to retry or deliver more than once. Responses
do not acknowledge durable progress and cursors do not imply reconnect-safe retention beyond
canonical session history. A request has one terminal response: success or a normalized error.
Late/stale process-local updates cannot reopen that response. Missing sessions, incompatible active
ownership, future/unknown formats, stale projections, exceeded bounds, and repair-required damage
have distinct public error classifications.

A normal history page or around window returns at most
`MAX_SESSION_HISTORY_READ_EVENTS` events. Structured inspection returns at most
`MAX_SESSION_INSPECTION_EVENTS` matches and decodes at most
`MAX_SESSION_HISTORY_READ_EVENTS` prefiltered canonical candidates per page. Persisted durable event
payloads are bounded at append boundaries by event-kind-specific rules; generic durable
contributions are capped at 64 KiB. IPC framing and client request timeouts provide additional
transport bounds. Complete selected-session export is explicitly exempt from normal-read event-count
bounds and must never be reused as ordinary search hydration.

## Backend-neutral contract

The provider contract is `session-search/v1`, declared in
`packages/session-search/bpdl/session-search.bpdl` and generated into
`bcode_session_search::contract`. Providers answer its checked frames and declare it in their
manifests.

Query operations are `search`, `capabilities`, and `status`. Maintenance operations are
`apply-batch`, `remove-session`, `purge` and `rebuild`; every operation is a command, since an
interface cannot mix queries and commands. The daemon and providers keep the domain types in
`packages/session-search` (sets, bounds, validation and the batch digests providers retain) and
convert at the boundary (`bcode_session_search::wire`); a negated query clause travels as an
optional clause, and a missing one is refused when it is read. The contract defines bounded boolean text queries,
explicit terms/phrase/prefix/regex/fuzzy modes, structured session filters, deterministic portable
sort/cursor envelopes, canonical event locators, provider-local ranks/scores, capability negotiation,
coverage/freshness/status, normalized errors, and idempotent ingestion batches.

Regex and fuzzy semantics are requested explicitly and may only be routed to providers advertising
the corresponding capability. Unsupported behavior is returned as `unsupported_query`; it is never
silently approximated. This includes filters on facts that no searched record can have together,
such as a model when trace metadata is not indexed. `content_can_pass`, next to the projection, says
which content carries which facts. The planner leaves out a provider whose content cannot pass the
filters, and refuses the search only when no provider is left. A sort order holds over all matches
of a provider, and its pages are cut from that order. Provider scores are opaque and only comparable
within one provider response. Cursors carry provider identity and query fingerprint but keep backend
pagination state opaque. The fingerprint covers the query, the filters, the match mode, and the sort
order. The hit limit and the deadline bound one step and may differ in the next one.

The contract crate depends on portable session models and serialization only. It contains no
Tantivy, SQL, daemon, renderer, or generic plugin-host implementation types. The server's initial
session-search adapter is a real caller: it discovers service registrations, requests typed
capabilities/status, validates provider identity and response bounds, and invokes one exact provider.
Federated routing remains a subsequent application-layer phase.

## Search ownership

Session search is a session-domain capability implemented through versioned typed plugin services.
The shared contract is backend-neutral but intentionally not domain-neutral: it models session text,
content categories, structured filters, canonical event locators, provider capabilities, freshness,
and coverage.

The generic plugin host owns only discovery, loading, lifecycle, isolation, typed invocation,
cancellation plumbing, concurrency, and payload bounds. It does not own search semantics, content
routing, ranking, indexing policy, or canonical session access.

Search providers own their implementation details, including:

* backend schemas, tokenization, ranking, and query conversion;
* derived index/corpus files and confined storage paths;
* checkpoints, commits, merge/compaction policy, caches, and quotas;
* corruption detection, purge, and rebuild behavior;
* accurate capability, freshness, exclusion, truncation, and degraded-state reporting.

A provider never opens canonical Bcode databases and never writes canonical session state. It
receives bounded versioned search records projected by Bcode from finalized semantic events.

The standard distribution includes Tantivy and compressed deep-output search while preserving
independent compile-time feature paths. Host-owned distribution policy enables both bundled local
providers by default while keeping their query routes distinct: Tantivy serves ordinary transcript
search, and compressed shell/tool-output scans require explicit deep query intent. Either provider
can be disabled independently; disabling compressed search also stops its ingestion and storage I/O.
When `storage_root` is omitted, the application supplies a lazy authorized provider root under
`<state>/derived/plugins/<artifact-namespace>/<plugin-id>/`; generic plugin plumbing only transports
that optional path and providers still perform confinement checks. Exact artifact namespaces prevent
concurrently runnable daemon versions from sharing mutable derived state. Daemon lifecycle cleanup
removes a managed namespace root only after its daemon record is positively classified stale;
ambiguous records, invalid identities, symlink boundaries, and explicit storage overrides fail
closed or remain untouched.

## Complete disablement

Session investigation remains available when no search provider exists. Global
`[session_search].enabled` is independent from generic plugin selection and defaults to `true`. When
false, the daemon starts no search ingestion worker, schedules no dirty work, exposes no active search
provider inventory, invokes no query or maintenance operation, and sends no session content to a
provider; canonical list/history/around/inspection/export APIs remain available. Search providers can
also be absent at compile time, disabled at runtime, or excluded from a content route. A disabled
provider:

* opens no provider index or corpus;
* starts no indexing or scan workers;
* receives no session content;
* allocates no backend writer/cache resources;
* cannot affect session creation, append, listing, attach, history, export, or structured inspection.

The operational acceptance matrix spans layers: the architecture guard verifies compile-time absence;
configuration tests verify global enablement parsing/defaults; contract planning tests verify route
disablement and unsupported future capabilities; server tests verify no inventory/query/maintenance/
ingestion under global disablement and sanitize malformed providers; provider tests verify retained data
after disable, explicit purge, quota behavior, confined paths, incompatible versions, and sensitive
content defaults.

Disabling a provider does not delete its data. Re-enabling the same configured provider root reuses
retained compatible derived state. Purge is a separate explicit maintenance operation requiring the
exact provider identity and provider-defined confirmation token; it revalidates root confinement at
deletion time and removes only the provider directory while preserving its parent. Tantivy is one
possible provider implementation and must remain confined to its provider crate and feature path.
Its types and query language do not enter shared contracts.

## Search-record projection

Providers receive an allowlisted searchable projection, not raw `SessionEvent` values or serialized
event payloads. Projection policy explicitly chooses finalized content such as titles, user and
assistant messages, optional reasoning, commands, bounded tool output, errors, and compact metadata.
For ingestion, the selected provider's advertised content kinds are the host allowlist: Bcode derives
each independent sensitive-category gate from those capabilities and filters projected records again
before invoking the provider. A provider therefore cannot receive a content category it did not
advertise, while provider configuration may conservatively omit categories from its capabilities.
New event fields do not become searchable automatically.

Transport-level deltas, replaceable progress, raw event JSON, binary artifacts, and trace blobs are
not indexed as independent session-search records. Terminal-like output is normalized through a
versioned bounded pipeline before crossing the provider boundary. Search records retain canonical
session/event locators and enough coverage metadata to report source bytes, indexed bytes,
truncation, and policy exclusions.

Search hits are derived candidates. Canonical surrounding context is hydrated through bounded
session reads using stable locators. Missing or stale locators are surfaced rather than guessed.

## Federation and query planning

A session-search coordinator at the application boundary discovers provider capabilities and plans
queries across configured content routes. The generic plugin runtime retains its resolved selection
inventory so explicitly disabled or configured-unavailable search providers can be reported before
loading; non-loaded providers are identified only by the `session-search` plugin naming convention or
a plugin-owned `session_search_provider = true` configuration marker. Routes may identify primary,
fallback, parallel, or disjoint-coverage providers. Queries are not broadcast blindly when providers
overlap.

Eligible providers may execute concurrently with bounded concurrency, independently configured
per-provider deadlines capped by an overall deadline, and end-to-end cancellation. Timed provider
calls cancel the generic runtime invocation token propagated through the plugin ABI before returning
their terminal timeout; dropping a future alone is not treated as cancellation. Planning has an explicit portable execution class: ordinary search rejects every scan provider with
an explicit deep-required outcome and applies a configured canonical sequence-lag threshold, while
only an explicit deep request (the CLI `--deep` flag) may select scan providers and relax freshness.
Fast indexed results are not held indefinitely by cold or deep scans. Provider scores are
opaque and are not treated as directly comparable across backends. Results are grouped or combined
using backend-neutral rank information, then deduplicated by canonical locator.

Canonical semantic records carry only native Bcode-owned metadata. The ingestion coordinator enriches
approved records from the canonical session summary with normalized working directory and, for
imported sessions, the stable import `source_id`. It does not copy external session IDs, source
database paths, source schemas, or other source-persistence details. Original source-native history
remains owned by source-specific skills and import plugins.

Every v1 response is one bounded terminal aggregate; partial provider response streaming is deferred.
Every provider contribution or failure identifies its terminal stage, elapsed time, requested/searched
or hydration-affected content, completion, timeout/failure classification, stale checkpoints, content
exclusions, truncation, quotas, and covered ranges. Failed canonical hydration adds a hydration-stage stale-provider outcome and makes query/coverage
completeness false rather than leaving a successful provider report unqualified. Future persisted
event schemas/kinds, projection schemas, writer epochs, and ownership classify as incompatible;
inconsistent migration history, invalid canonical sequences/rows/compaction markers, stale
projections, and unavailable/corrupt canonical DB state classify as repair-required. Failed
hydration never substitutes another event or returns guessed canonical content. Query-execution
completeness and corpus-coverage completeness are distinct.

### Searches in several steps

One response is one bounded step of each selected provider. A provider that did not read everything
returns `next_cursor`, its progress in parts, and `query_complete = false`; it never reports a step
that hit a limit, a deadline, or a cancellation as complete. The request limit bounds the hits of each
provider in one step, and aggregation keeps all of them, because no later step returns them again.

`bcode_session_search::continuation::SearchRun` collects the steps for every frontend. It keeps the
open cursors, merges the hits by locator, retains failures until a later step makes up for them, and
owns the plain wording of the result. A failed or cancelled step leaves its cursor open. A run is
complete, so that a missing match is a real answer, only when every step was answered to its end and
nothing was left out. The daemon keeps no state between steps.

Reports name what was left out, with a count:

* `not_indexed`: sessions in scope that the provider holds no records of;
* `behind_history`: sessions with canonical events after the provider's checkpoint;
* `not_verified`: sessions whose canonical tail this step did not compare with the checkpoint;
* `outdated_index`: sessions indexed by a projection that left out records, which ingestion replaces;
* `rebuild_required`: sessions whose index does not fit their history, which ingestion refuses;
* `truncated_text`: matching candidates of which only a part is indexed;
* `unreadable_index`: parts of the index that are missing or damaged;
* `index_changed`: the index of an offset-paged provider changed between two steps;
* `unknown_sessions`: the session catalog was not ready, so the scope could not be checked.

The host derives the session reasons from the catalog, provider checkpoints, and canonical tails. A
session counts as current only when this daemon has read its tail and the files of its store have not
changed since. Size and modification time of these files are compared at every step, so a commit by
another daemon is noticed, and so is one that was never ingested because a daemon stopped or a quota
was exhausted. One step reads at most 32 tails, of the most recently changed sessions first, and all
of this shares one deadline. A read does not wait for a session that another daemon has open, because
that daemon keeps the database locked, and a slow read gives up after half a second or a quarter of the
deadline. Such a session is left alone for a few seconds when it is locked or the read had less than half a
second, and otherwise for a minute.
The step reports the sessions it did not check as `not_verified`; the next search reads on. A session
that stays open in another daemon stays `not_verified` until it is closed there. A session that another daemon creates after this daemon loaded its catalog is not in scope
until the catalog is loaded again.

After it starts, and after its queue of sessions overflowed, the daemon compares the tails of indexed
sessions with their checkpoints, at most 32 sessions at a time with a pause in between. It queues the
ones that go on after their checkpoint for ordinary ingestion, also when a daemon or a backfill stopped
in the middle of them. It comes back, after pauses of up to five minutes, to sessions that were locked or
slow, to enabled providers that did not answer or do not accept writes, such as degraded or rebuilding
ones, and to a catalog that did not load. It neither indexes sessions that no provider holds nor replaces an outdated projection of a session that did not go on; that remains
with backfill or the next commit.

A commit is ingested into every provider that is ready. The session stays queued, within the bounded
retries, as long as an enabled provider that should hold it failed or was not available.

An ordinary search also names the content that providers hold and that only a deep search reads.

## Compatibility inventory and canonical migration

The daemon exposes a read-only compatibility inventory independent of provider discovery. It scans
stable bounded catalog pages and classifies sessions as ready, migration-required, owner-blocked,
temporarily locked, repair-required, format-incompatible, or missing. Portable results include only
safe known writer/schema facts, typed action and retryability, bounded category totals, and capped
samples. Envelope inspection is scalar and bounded; released kind/schema classification belongs to
the migration inventory and unknown future input fails closed. Inventory never decodes complete
history, repairs projections, writes indexes, or mutates canonical sessions.

Canonical migration and derived backfill are separate explicit workflows. Bulk migration uses exact
confirmation and the migration domain's backup, receipt, normalization, transactional target, and
validation path. Search backfill may report migration-required or blocked sessions but cannot start
canonical migration. Conversely, canonical migration has no provider knowledge. This separation
keeps disposable provider state outside canonical authority.

## Complete historical backfill coordination

The complete coordinator snapshots enabled provider identities and traverses every selected catalog
page through bounded per-provider slices. A slice deadline resumes at the first unvisited session;
it does not skip the rest of a page or become a terminal provider failure. Providers continue after
another provider/session blocker. Fresh canonical tails and provider checkpoints drive bounded
convergence when catalog revision changes. Progress and terminal responses retain capped categorized
issue summaries and use `needs_attention` for completed coordination with blockers, separately from
coordinator failure.

Provider checkpoints and canonical tails are durable facts used by explicit re-invocation. Aggregate
operation IDs, revisions, cursors, snapshots, and event envelopes are transient notification state:
they do not define retention, acknowledgment, replay, or conflict behavior and do not promise
reconnect-safe or durable resume. After restart, explicitly invoke backfill again; checkpoint-based
idempotency reconstructs remaining work.

## TUI product flow

`/search`, the command palette, the configurable global-search key, and picker `Ctrl-F` all route to
host-owned federated search effects. The frontend owns interaction state, bounded rendering, stale
result suppression, keyboard selection, and canonical hit navigation; query planning, provider
eligibility, privacy/deep policy, hydration, and coverage semantics remain server-owned. Ordinary
search excludes scan providers. Deep search is explicit and its high-volume local storage/privacy
impact must remain visible. Canonical migration inventory/execution and disposable provider backfill
must be presented as separate confirmed actions.

## Ingestion and maintenance

Canonical append succeeds or fails independently of search. Only the existing post-commit mutation
notification may mark a session dirty. The server coalesces loaded-provider notifications in a
bounded 1,024-session set; duplicates collapse and overflow/subscriber lag records an explicit
rescan-required bit rather than allocating unbounded work. A detached worker discovers providers,
reads at most each provider's advertised record limit from forward canonical history, applies the
allowlisted finalized-event projection, validates the portable batch, and invokes `apply_batch`.
The worker also enforces advertised text limits and can advance through an event-only page using an
explicit indexed-through sequence without fabricating searchable records. A scheduling slice drains at
most 16 pages per provider and requeues remaining work. Providers whose status reports a
non-writable state (degraded, rebuilding, quota exceeded, corrupt, disabled, or unavailable) are
skipped before any canonical read so an unavailable provider costs no per-attempt session work.
Retryable failures requeue the session with exponential per-session backoff (100 ms doubling to a
one-minute cap) and park it after eight consecutive failures until the next canonical commit re-marks
it; a new commit always clears the backoff. Deferred sessions remain in the bounded dirty set but are
not due until their backoff elapses, so repeated worker wakeups never re-attempt them early. This
keeps catch-up bounded and detached from canonical interaction while preventing a persistently
failing provider from becoming a hot loop of provider discovery and canonical reads. Bounded
operational metrics record dirty-batch
size, page events, batch records/text bytes, per-session duration, completion/failure, retry, park,
and slice
requeue without session IDs or provider-controlled labels. Retry classification treats stale generation,
checkpoint conflict, quota exhaustion, disabled content, invalid requests, and typed response
incompatibility as terminal for the dirty item; only transient transport/service failures retry.
Before any provider invocation, ingestion also refuses to overlap an active canonical migration,
requires checkpoint generation fingerprints to match current canonical identity plus writer/event/
search-record/normalization/policy versions, and rejects checkpoints ahead of the current canonical
tail after repair or truncation. Explicit backfill reports active migration as a retryable per-session
failure; generation mismatch or canonical-tail regression requires explicit provider rebuild before
backfill. These guards do not treat checkpoints as reconnect-safe transport resume.
Provider-side expected sequence/text checks remain the atomic stale-write guard. The host additionally
validates that every apply-batch acknowledgment has the requested batch identity, requested terminal
sequence, and outcome-consistent record count; conflicting duplicates are terminal rather than being
mistaken for successful progress. Canonical deletion commits a durable provider-owned generation
tombstone with the same Tantivy commit marker as document removal, so in-flight or post-restart stale
batches for the deleted generation cannot recreate derived records. Provider coverage
includes retained indexed text bytes alongside the sequence checkpoint so the next bounded batch can
satisfy cumulative limits.
That checkpoint is provider-owned durable state, not a reconnect-safe transport cursor; the transport
defines no retention, acknowledgment replay, or conflict protocol beyond each idempotent invocation.

Provider-owned checkpoints advance only after derived data is durably published. Checkpoints bind to
a versioned SHA-256 of stable canonical session identity, creation identity, and import/fork lineage
facts/cutoffs, plus projection, normalization, content-policy versions, quota, and the provider's
exact configured content-kind allowlist. Mutable title, activity, working-directory, and client-count
fields do not change generation. A changed content allowlist or quota produces explicit degraded,
rebuild-required status rather than reusing prior coverage; canonical generation mismatch likewise
produces terminal stale or rebuild-required state before paging and never causes silent reuse or
merge. The fingerprint also carries the revision of the projection. Coverage under the fingerprint
of any earlier revision of the same session stays searchable and is reported as `outdated_index`;
the next ingestion of that session, by a commit or by backfill, removes it and indexes the session
again in ordinary bounded pages. Opening an index or searching it starts no such work. A failed
engine open (for example a Tantivy writer lock still held by another daemon on a shared state root)
is reported as degraded and remembered, but it is retried at most once per 30-second cooldown rather
than permanently until explicit rebuild, so a transient lock resolves without maintenance once the
other process exits.

Historical backfill, full rebuild, policy-change reindexing, and purge are explicit cancellable
maintenance operations. Provider routing is query-time policy, not derived-state identity. Changing a route may leave
compatible provider data retained but immediately changes which providers are selected; disabling a
route performs no hidden deletion. A provider upgrade or provider-owned content-policy change must
validate retained schema/tokenizer/projection/policy/configuration state and report incompatible or
rebuild-required rather than reuse uncertain data. Mutable canonical summary metadata does not create
a new canonical history generation: rename emits a new title record, and records projected after a
working-directory change receive the new summary directory without rewriting earlier historical
records. Import completion and fork lineage do change the generation fingerprint because they define
canonical provenance.

The complete coordinator uses cooperative application-owned scheduling between bounded provider
slices. Ordinary federated queries and incremental ingestion already in flight finish before the next
maintenance slice, and newly waiting ordinary work is admitted before maintenance reacquires its
slice. This prevents a catalog-wide run from monopolizing provider work while preserving bounded
maintenance progress. Canonical writes remain outside this scheduler and never wait on provider work.

The public client/IPC/CLI boundary exposes provider-scoped purge, empty rebuild, bounded
single-provider backfill, and a complete explicit coordinator. `bcode session search-backfill`
snapshots every enabled provider with historical-ingestion support in deterministic plugin-ID order;
`--provider` scopes that snapshot to one enabled provider. The daemon, not the CLI, traverses stable
bounded catalog pages and existing bounded ingestion batches. It repeats bounded passes when the
catalog revision changes and returns an explicit retryable stale result if the catalog cannot converge
within the pass limit. Reissuing the command consults provider-owned sequence/text checkpoints and
deterministic batch identities, so a crash after provider publication but before daemon progress
publication does not duplicate derived documents.

The foreground command creates an addressable operation, waits on bounded process-local revisions,
prints bounded aggregate progress, and requests cancellation on Ctrl-C. Detached start/status/wait/
cancel remain available. Operation IDs, revisions, progress snapshots, and catalog cursors are lost on
daemon restart and define no reconnect-safe replay protocol. After restart, issue a new explicit
command; provider checkpoints are the durable derived continuation boundary. Historical traversal is
never scheduled by startup, listing, attach, ordinary history, rendering, model-context construction,
or ordinary search.

The bounded single-provider primitive may run directly or as an addressable daemon operation with a
generated ID, bounded status, revision-based wait, and idempotent cancellation. It selects either
explicitly named canonical sessions or at most 256 catalog sessions filtered by summary update
timestamps and an explicit stable continuation cursor, applies a bounded wall-clock deadline, and
processes no more than 1,024 provider-sized canonical pages per session. Complete orchestration owns
that cursor internally. Both forms resume from provider-owned durable sequence/text checkpoints,
report incomplete/failure/deadline state, and use cancellation-propagating deadlines for provider
ingestion calls. Neither hands canonical storage paths or event envelopes to providers.

Canonical deletion remains authoritative and occurs first; after success the
server best-effort invokes each loaded provider's typed `remove_session` with the expected generation,
without rolling canonical deletion back on provider failure. The Tantivy provider writes a confined
provider-owned rebuild marker before destructive reset. If interrupted, status reports `rebuilding`
and normal use fails closed until the exact confirmed rebuild is retried. Successful rebuild removes
the marker only after creating a compatible empty index. This marker records lifecycle state only; it
is not an acknowledgment/replay log. The rebuild operation
is deliberately provider-local: an exact provider-specific confirmation detaches live reader/writer
state, removes only its own files from the canonicalized confined derived root, and creates an empty
index and checkpoint at current versions. It does not read or replay canonical history; daemon-owned
maintenance must refill it through bounded idempotent batches. Full historical work runs only after
the explicit backfill command; daemon startup, catalog listing, attach, ordinary history, rendering,
model-context construction, and ordinary search never schedule it. The check after a start only
continues sessions that a provider already holds. Search failure, quota exhaustion, corruption, or
provider absence never delays or rolls back canonical session writes.

## Large-output search

Large shell/tool output is an explicit deep-search category. The shared planner rejects requests that
name `shell_output` or `tool_output` under ordinary execution even if an indexed provider advertises
those categories; callers must opt into deep policy. For an ordinary request with no explicit content
filter, the coordinator materializes the provider request's content set and removes shell/tool output
before crossing the plugin boundary. This prevents an accidental policy change or provider capability
expansion from making ordinary transcript search scan or expose large output.

The first implementation is a separate provider-owned independently compressed chunk scanner. Two
supported canonical exports supplied 1,835 events and about 1.98 MiB of JSONL; gzip reduced the two
exports to about 12.0% combined size. Event-line p50/p95/p99/max were 476/2,033/19,726/53,453 bytes,
and an `rg` troubleshooting-term scan completed in roughly 0.01 seconds with about 6.2 MiB maximum
RSS. These complete envelopes overstate normalized projection storage, but establish high
compressibility and scan-shaped queries without direct persistence access.

Bounded Tantivy output indexing would duplicate all accepted text and couple cold output to the
transcript index; normalized plain text plus `rg` retains linear duplicate storage and process/output
hardening; database FTS adds another database/index runtime without measured benefit. Independent
compressed chunks preserve the measured storage advantage while permitting bounded decompression,
cancellation, per-chunk checksums/corruption isolation, source ranges, and provider-owned quotas. The
shared contract remains backend-neutral, and transcript Tantivy rejects large-output categories.

Large normalized shell/tool output may use a provider specialized for compressed chunks or bounded
scanning rather than the transcript index. Shared records identify each chunk with bounded canonical
source byte start/end offsets plus a zero-based ordinal and finalized chunk count. Captured stdout and
stderr remain separate typed records with independent accounting because canonical data does not
preserve trustworthy interleaving; terminal-mode combined tails remain combined. Provider-owned
chunks must be independently bounded,
checksummed, confined, and cancellable to scan. Ordinary search can exclude cold output; explicit
deep search reports its longer-running providers and partial coverage.

The selected provider format uses independently decompressible chunks of at most 256 KiB
uncompressed normalized UTF-8 and at most 64 projected records. A finalized invocation is split only
at UTF-8 boundaries; huge logical lines may span chunks and retain source byte ranges plus ordinal and
finalized count. Each chunk has a versioned manifest entry containing provider/session/generation,
canonical sequence and record locators, content/stream identity, source ranges, normalized byte count,
compressed byte count, compression algorithm/version, and SHA-256 of both normalized and compressed
bytes. The manifest and chunk index are provider-owned derived state, published atomically only after
chunk fsync/checksum verification. A corrupt or missing chunk degrades only its advertised range and
is never interpreted as an empty successful match.

Initial provider limits are 256 KiB uncompressed and 128 records per invocation, 256 MiB normalized
bytes per session, 8 GiB compressed bytes per provider, 64 MiB decompressed cache, two parallel scans,
200 hits, 4 KiB previews, and the shared request deadline. Compression-ratio validation rejects a
chunk whose declared uncompressed size exceeds the bound before allocation; no query allocates from
compressed metadata alone. Quota exhaustion preserves already-published chunks, refuses advancement,
and reports incomplete coverage without automatic eviction. Cancellation is checked before opening
each chunk, before/after decompression, while scanning bounded text, and before returning each hit.

One step reads at most 128 chunks. Its cursor names the index, the range of chunks that the search
covers, and the next chunk and record, together with the counts so far. Chunk identifiers only grow,
so chunks that are published between two steps are read by a last pass over the newer range, and
removed sessions do not move the position. A cursor of a rebuilt index or of another query is refused
as `invalid_request`. An index of an earlier release gets its identity when it is opened, with one
manifest write and without reading a chunk.

The Tantivy provider pages by rank instead, so an added, removed, or re-weighted record can move a hit
over the boundary of two steps. Its cursor therefore carries the identity of the index view of the
first step. The search goes on when the view differs, but reports `index_changed` and is not complete.

V1 scan semantics are literal terms/phrases and bounded Rust-regex syntax over normalized UTF-8; the
provider advertises only implemented features and makes no exact `rg` compatibility claim. Regex is
compiled once under request bounds, rejects unsupported/pathological forms through the existing typed
unsupported/invalid-request outcomes, and scans no more than the deadline/concurrency/corpus limits.
There is no age-based tiering or implicit eviction. Transcript and large-output routes remain disjoint
by content kind; canonical-locator deduplication remains the deterministic defense if a future route
overlap is explicitly introduced.

The first implementation is independently compressed chunk scanning; Tantivy, external `rg`, and FTS
remain measured alternatives rather than active large-output backends. Shared session search semantics
do not depend on that provider-local choice.

## Privacy and resource controls

Reasoning, command text, tool arguments, shell output, other tool output, permissions, diagnostics,
traces, and artifacts have independent projection-policy gates. The default projection includes
shell command text but excludes reasoning, shell output, tool arguments, successful generic tool
output, permissions, runtime diagnostics, traces, and artifacts. The Tantivy provider separately
requires sensitive categories to be explicitly allowlisted before accepting projected records.
Commands, arguments, reasoning, and tool output may contain credentials or private data; enabling a
category copies its bounded normalized text into disposable provider-owned derived storage until
explicit purge. Trace projection includes only allowlisted semantic
summaries and identifiers; trace blobs, blob paths, opaque metadata, and request/output payloads are
excluded. Artifact projection includes only identity, producer, schema, title, and reference count;
opaque metadata, storage URIs, and artifact bytes are excluded. The output text of a tool result that
carries an artifact is projected next to that record, under the same policy gate as any other tool
output.

Projection records report original source bytes, retained/inspected source ranges, normalized bytes,
indexed bytes, truncation, and normalization/policy versions. Split shell stdout/stderr records retain
their own canonical byte totals rather than inheriting an invocation-wide total; aggregate invocation
bytes remain explicit metadata.

Provider ingestion has explicit resource bounds at every current layer:

* one normalized record is capped at 64 KiB;
* one portable batch is capped at 256 records, 4 MiB normalized text, and 8 MiB serialized payload;
* one canonical session is capped at 256 MiB cumulative normalized text per provider;
* one federated query is capped at eight concurrent providers, 200 hits per provider, 4 KiB previews,
  and explicit per-provider/overall deadlines;
* the Tantivy provider defaults to a 32 MiB writer cache (15 MiB minimum) and a 2 GiB derived-state
  quota; configured quota and content-policy changes require explicit rebuild;
* the asynchronous server drains at most 16 bounded pages per provider/session scheduling slice and
  retains at most 1,024 coalesced dirty sessions.

The current transcript provider has no automatic eviction: reaching any bound preserves committed
derived state, stops or narrows advancement, and reports incomplete/quota state. A future large-output
provider must define its own total corpus, chunk, cache, concurrency, and retention bounds before it
can be enabled; these transcript limits do not pre-decide that backend.

Provider ingestion has three independent content bounds before a batch may cross the plugin boundary:
individual normalized record text, aggregate normalized text and serialized payload for one invocation,
and cumulative normalized text for one canonical session. The session aggregate is carried as an
expected prior byte count that providers compare with atomically retained accounting; it is quota
coordination, not a durable-resume cursor. Providers additionally enforce writer-memory and total
derived-storage quotas. The Tantivy provider enables LZ4 postings and Zstd columnar compression while
keeping Tantivy default features, stopwords, and stemming disabled; a deterministic release benchmark
records the resulting latency, commit, reopen, and storage-amplification behavior in
`docs/session-search-baseline.md`. Reaching a quota preserves valid derived data, stops or narrows
advancement, and reports incomplete coverage. It does not silently claim completeness or mutate
canonical history.

Per-provider enablement is represented by loaded provider inventory plus explicit backend-neutral
content routes. Routes select provider IDs with primary, fallback, parallel, or disjoint semantics;
providers omitted from an applicable route are not invoked. Shared query AST/filter semantics remain
backend-neutral even though deployment configuration names concrete provider plugins.

Provider status is the operational source for active provider identity, execution kind, advertised
content policy/features, shared projection versions, index/quota/document/pending counts, degraded
reason, and per-session generation/tail/checkpoint/content/byte/completeness/exclusion state.
Explain-plan carries the explicit backend-neutral routes plus selected and excluded providers. CLI
text and JSON expose those contracts without reading provider files.

Remote providers fail closed independently of ordinary/deep policy. Discovery, loading, routing, or
an explicit deep request is not authorization: the portable plan policy must separately set
`allow_remote = true` before a provider advertising `Remote` execution can be selected to receive
projected session content. Frontends do not currently expose that opt-in by default.

Provider paths are canonicalized and confined to authorized, explicitly configured derived-state
roots. A provider root must be an absolute non-root directory rather than a file, traversal,
filesystem root, or symbolic-link provider boundary. Existing roots are canonicalized; new roots use
a canonical parent plus one final provider-owned component. Tantivy stores only its `index/` and
versioned checkpoint files there. Destructive operations revalidate the boundary. The Tantivy
provider deletes only files that carry the names of its own, and refuses to delete anything, or to
begin an index, in a directory that holds other files. Provider errors are passed through the shared
credential sanitizer before character-bounded truncation. The server rejects previews and diagnostic
messages above 4 KiB and bounds opaque scores, record IDs, and cursors; Tantivy creates UTF-8-safe
bounded previews. Session-search metrics use fixed host-owned names without query text, session IDs,
paths, or provider-controlled labels. Focused tests cover credential-shaped diagnostics, oversized
responses, and UTF-8-safe truncation. Remote providers require separately approved configuration and
the explicit portable `allow_remote` authorization described above before receiving session content.

Operational setup, supported CLI workflows, status interpretation, maintenance, recovery, and
measured limits are documented in [`session-search-operations.md`](session-search-operations.md).

## Frontend and skill boundary

Public search and investigation contracts remain portable. Renderers adapt shared semantic results
without owning provider workflows or canonical session state. The TUI owns terminal layout and
interaction only.

The TUI preserves local canonical-summary filtering as a renderer-only picker capability, distinct
from transcript search. Ctrl-F explicitly starts bounded transcript search from the current picker
query. The renderer uses the portable client contract asynchronously through a 150 ms replaceable,
generation-gated effect; it shows a bounded multi-result list with canonical summary titles, exact
hydrated timestamps when available, content kind, provider/rank, bounded preview/truncation,
hydration state, and in plain words what was searched and what was left out. A key goes on with an
unfinished search and keeps the results and the selection; cancel stops a running step first. Inline
`deep:`, repeatable `content:<kind>`, and repeatable `provider:<id>` controls map to typed portable
policy/filters; shell/tool output fails closed without explicit deep mode. Enter can navigate only an
exact canonical hydration, using the normal bounded `AroundSequence` projection attach and canonical
sequence anchor. Stale, deleted, damaged, unavailable, or mismatched hydration is non-navigable.
Provider previews never become canonical transcript history, and renderer search state is ephemeral.
Provider deadlines and cancellation remain application-owned; task replacement is not a
reconnect-safe replay protocol.

The intended `bcode-session-history` skill contract is to use supported Bcode commands and report
session IDs, query scope, content/provider coverage, truncation, freshness, and failures. A native
session workflow must not fall back to direct database access when optional providers are absent or
coverage is incomplete. The installed user-config skill still requires a separately authorized
migration before it satisfies this contract; architecture documentation does not treat that external
file as already migrated. A 2026-08-01 write attempt was rejected by the active filesystem permission
boundary before changing the skill.
