# Atlas daemon contracts

These daemon, IPC and client contracts let a zoomable frontend such as Atlas keep many sessions
live cheaply. They are described in the [Atlas plan](atlas-tui-plan.md) under "Daemon and IPC
work". Every contract is bounded, non-owning and non-mutating: it reads maintained derived state
and in-memory observations, never replays or repairs history, and reports damaged state as
degraded rather than failing the whole request.

None of these contracts is a durable resume protocol. Deliveries are state transfer; after a
gap, an overflow or a daemon restart, a client takes a fresh bounded snapshot.

## Glances

A glance is the card-band summary of one session.

```rust
BcodeClient::session_glance(&self, session_ids: Vec<SessionId>)
    -> Result<SessionGlanceBatch, ClientError>
SessionApplication::session_glance(&self, request: SessionGlanceRequest)
    -> Result<SessionGlanceBatch, SessionApplicationFailure>
```

* **Request bounds.** One to `MAX_SESSION_GLANCE_BATCH` (64) distinct session ids. Empty,
  oversized or duplicate requests are rejected before any storage access.
* **Result.** `SessionGlanceBatch { entries, observed_at_ms }`, one `SessionGlanceEntry` per
  requested id in request order. An entry's `glance` is a `Result`: an absent session reports
  `session_not_found`, unreadable metadata reports `session_glance_unavailable`, and a session
  claimed by another state location reports the usual location failure. One bad entry never
  fails the batch.
* **Fields of `SessionGlance`.**
  * `title`, `parent_id` and `updated_at_ms` come from the cached non-owning session summary.
  * `activity` is the own-session `SessionActivity` used by activity pages, including
    `evidence.current_operation` and the concurrent activity states.
  * `pending_interactions` is the observed permission waits plus input waits.
  * `model` is the selected provider and model from the session-state projection.
    `display_name` is the configured presentation label when one exists; otherwise frontends
    present `model_id`.
  * `usage` holds cumulative metered tokens, cost totals in micro-units per currency, and
    whether every request has a cost estimate. It is read from the maintained usage
    projection.
  * `preview` is the latest committed user or assistant message from the transcript
    projection, cut to `MAX_SESSION_GLANCE_PREVIEW_BYTES` (512) UTF-8 bytes on a character
    boundary. Streaming deltas never appear in a preview.
  * `children` counts direct children from one page of at most 128 entries of the parent's
    relationship index. `more` means the count is a lower bound, and `complete: false`
    means the index is not trustworthy, which does not prove that a child is absent.
  * `coverage` is `Complete` only when every field came from current state. Otherwise it is
    `Degraded`, and `issues` explains why. For example, a usage or transcript projection
    behind canonical history is reported, not rebuilt.
* **Cost.** Each glance reads one cached summary, in-memory activity, one projection read
  through the session owner (or an operation-local read handle for a non-resident session)
  and one index page. A glance never acquires ownership or loads a session runtime.

### Glance watches

Glance watches extend activity watches rather than adding a second projection.
`SessionActivityWatchScope` gains a `glance: Vec<SessionId>` field (at most 64 distinct ids),
and `SessionActivityWatchSnapshot` gains a matching `glance: Vec<SessionGlanceEntry>` in scope
order. A scope may consist of glances alone.

* The existing watch machinery applies unchanged. Projections are shared between identical
  scopes, deliveries are complete replacements with `Initial`/`Changed`/`Reset` semantics,
  sequences are contiguous per watch, and a snapshot larger than the delivery budget ends the
  watch with `activity_watch_limit`.
* A glance watch recomputes on lifecycle and activity changes of a watched session, on
  committed assistant messages and model usage for that session, and on child creation under
  it. Streaming deltas do not recompute it.
* Semantic comparison ignores summary update times and evidence checkpoints, so timestamp-only
  changes do not produce deliveries.

## Catalog deltas

`Event::SessionCatalogUpdated` carries `delta: Option<SessionCatalogDelta>` alongside the
revision. A delta names the distinct sessions whose catalog rows may have changed after
`from_revision`, through the event's revision.

```rust
SessionCatalogWatcher::next_change(&mut self) -> Result<SessionCatalogChange, ClientError>
pub struct SessionCatalogChange {
    pub revision: u64,
    /// `None`: refresh visible catalog pages from the revision alone.
    pub changed: Option<Vec<SessionId>>,
}
```

* **Attribution.** The catalog records which session each revision changed. Native session
  mutations and removals are attributed to their session. Source loads, invalidations,
  refreshes and import discovery are not attributable, and any of them in the range
  suppresses the delta.
* **Bounds.** The daemon keeps the most recent 1024 revisions. A delta names at most
  `MAX_SESSION_CATALOG_DELTA_IDS` (64) sessions. A range that reaches past the retained
  window, contains an unattributable revision, or exceeds the id bound is sent without a
  delta.
* **Coalescing.** Revisions coalesce exactly as before. A delta covers every revision since
  the last event sent to that connection, or since it subscribed, so a coalesced event still
  names every changed session.
* **Conservative.** A delta may name sessions the client already refreshed, and a named
  session may have been removed. Clients re-read named sessions, for example with a glance
  batch or a catalog page, and treat a missing session as removed.
* **Client checks.** `next_change` accepts a delta only when `from_revision` is not later than
  the revision the watcher last observed (from `initial_snapshot` or a previous change), and
  only within one connection lifetime. After a reconnect to a replacement daemon, whose
  revisions restart, the first change reports `changed: None`. `next_revision` and
  `next_snapshot` keep their revision-only behavior.
