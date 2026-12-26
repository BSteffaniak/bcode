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
  only within one connection lifetime. Reaching a replacement daemon, whose revisions restart,
  is itself a change with revision 0 and `changed: None`, because changes made before the
  watcher subscribed again are not announced. `next_revision` and `next_snapshot` report the
  replacement in the same way.

## Bounded subtree probe

A probe returns, for each requested session, enough state for a collapsed panel to show
rolled-up activity without recursion.

```rust
BcodeClient::probe_session_subtrees(&self, session_ids: Vec<SessionId>, rollup_limit: usize)
    -> Result<SessionSubtreeProbeBatch, ClientError>
SessionApplication::session_subtree_probe(&self, request: SessionSubtreeProbeRequest)
    -> Result<SessionSubtreeProbeBatch, SessionApplicationFailure>
```

* **Request.** One to `MAX_SESSION_SUBTREE_PROBE_BATCH` (32) distinct session ids, and a
  `rollup_limit` in `1..=MAX_SESSION_SUBTREE_PROBE_ROLLUP` (64). Typical use is probing the
  children returned by one `query_child_sessions` page.
* **Result.** `SessionSubtreeProbeBatch { entries, observed_at_ms }` in request order. Each
  entry's `probe` is a `Result`. Absent, damaged and foreign-location sessions fail per entry
  and never fail the batch.
* **Per session (`SessionSubtreeProbe`).**
  * `activity` is the session's own activity, resolved with recorded outcomes like an
    activity page.
  * `rollup` (`SessionChildRollup`) covers the session's direct children, read from its
    relationship index (at most `rollup_limit` of them). It reports `observed`, and how many
    are `running`, `queued`, `waiting` (permission or input), `failed` (failed or
    interrupted), `idle` and `unknown`. Activity states are concurrent, so one child can count
    in several categories. Child activity comes from in-memory observations only, so a
    nonresident child counts as `unknown` rather than a guessed outcome. `more` means the
    counts are lower bounds. `complete: false` means the index cannot be trusted.
  * `has_descendants` is `Some(true)` when the session has an indexed child, `Some(false)`
    when its trustworthy index is empty, and `None` when the index cannot be trusted.
* **Boundedness.** The roll-up aggregates over one level: the probed session's direct
  children. Nothing deeper is read at request time, and no subtree aggregates are maintained,
  so nothing can go stale. Deeper state is discovered by probing the next level, which keeps
  recursion client-driven with no limit on depth or tree size. Work per request is at most
  32 cached summary reads, 32 recorded-outcome reads, 32 index pages and
  `32 × rollup_limit` in-memory activity observations. Child storage is never opened.

## Multiplexed session subscriptions

One dedicated connection carries many subscriptions. It replaces opening one connection per
watched session. The existing per-connection APIs (`watch_session*`, activity watch
connections, hosted observations) keep working unchanged.

```rust
BcodeClient::open_session_subscriptions(&self, budgets: SessionSubscriptionBudgets)
    -> Result<SessionSubscriptions, ClientError>
SessionSubscriptions::capabilities(&self) -> &SessionSubscriptionCapabilities
SessionSubscriptions::subscribe(&self, target: SessionSubscriptionTarget)
    -> Result<SessionSubscription, ClientError>
SessionSubscriptions::is_closed(&self) -> bool
SessionSubscriptions::closed(&self)            // resolves when the connection ends
SessionSubscription::id(&self) -> u64
SessionSubscription::recv(&mut self) -> Option<SessionSubscriptionDelivery>
SessionSubscription::unsubscribe(self) -> Result<bool, ClientError>
bcode_session_view::follow::follow_session_view_subscribed(
    &SessionSubscriptions, SessionSubscriptionTier, SessionObservationRequest,
    &mut impl SessionViewSink)
```

### Targets

* `Activity { scope }` takes a `SessionActivityWatchScope`, so one subscription can cover
  activity targets, direct-child windows (child events) and glances. It is served by the
  shared activity-watch projection, so identical scopes share work. Deliveries are
  `Payload::Activity { delivery }` with the watch's own `Initial`/`Changed`/`Reset`
  semantics.
* `Window { tier, request }` takes a `SessionObservationRequest`: the latest bounded transcript
  window projected into a `SessionViewSnapshot` by the daemon. Deliveries are
  `Payload::Window { envelope }`. Renderers consume these semantic snapshots and never raw
  events.
* `PluginNotifications { interface_id }` carries the change notifications every loaded
  provider of one plugin service interface pushes (see
  [Plugin notifications](#plugin-notifications)). Deliveries are
  `Payload::PluginNotifications { snapshot }`.

### Budgets and capabilities

`SessionSubscriptionBudgets { live, windows, activity, plugins }` requests subscription counts
per class.
The daemon clamps each count to its ceiling and reports the result once, in
`SessionSubscriptionCapabilities`. Clients read limits from the capabilities and do not hard-code
them.

| Class | Counted targets | Per-connection ceiling | Snapshot bytes | Update budget |
| --- | --- | --- | --- | --- |
| `live` | `Window { tier: Live }` | 8 | 1 MiB | 10,000 |
| `windows` | `Window { tier: Window }` | 32 | 256 KiB | 10,000 |
| `activity` | `Activity` | 64 | activity delivery budget (256 KiB) | n/a |
| `plugins` | `PluginNotifications` | 8 | 256 KiB | n/a |

Window subscriptions of both tiers are also bounded across the daemon
(`daemon_window_subscriptions`, 128). Activity subscriptions are bounded across the daemon by
the activity-watch admission limits. A subscription beyond a budget is rejected with
`session_subscription_budget` or `session_subscription_capacity`. A window request beyond its
tier's limits is rejected with `session_subscription_invalid_window`.

### Ordering and duplicate delivery

* Each subscription has a client-chosen id that is unique among the connection's live
  subscriptions. Deliveries carry `subscription_id` and a zero-based contiguous `sequence`
  within that subscription. There is no ordering between subscriptions.
* The daemon writes the `SessionSubscribed` response before the subscription's first delivery,
  and the `SessionUnsubscribed` response after its last delivery.
* The daemon never sends a delivery twice. Every delivery is a complete replacement of the
  subscription's state, so applying the latest one is always correct.
* A terminal `Payload::Ended { reason }` is always a subscription's last delivery. A window
  observation that ends (gap, limit, source closed) first delivers its own `Ended` envelope,
  then `Ended { SourceEnded }`. A failing activity watch ends with `Ended { Failed { code,
  message } }`.

### Backpressure, gaps and resynchronization

* **Daemon side.** One task per subscription reads the next state only after the previous
  delivery was written. Sources therefore coalesce: activity projections keep the latest
  replacement, and window observations keep their own bounded projection state. No
  per-subscription queue grows. A delivery that cannot be written within the event-send
  timeout disconnects the connection, which ends every subscription on it.
* **Client side.** Each `SessionSubscription` retains at most its latest undelivered
  replacement and its terminal delivery. A consumer that falls behind skips intermediate
  replacements, and the `sequence` then jumps. This is not an error because every delivery is
  a complete replacement.
* **Gaps.** Continuity that the source cannot coalesce ends the subscription explicitly (for
  example a window observation's `Gap` or `LimitReached`). Resynchronize by subscribing again,
  which delivers a fresh bounded snapshot. Nothing is replayed.

### Teardown and daemon restarts

* `unsubscribe` waits for the daemon to stop the subscription. Dropping a `SessionSubscription`
  unsubscribes in the background. Dropping `SessionSubscriptions` closes the connection.
* Closing the connection releases every subscription, activity watch and observation it owns.
  Cancellation on the daemon is observed only while a subscription is waiting for its source,
  never during a write, so frames are never cut short.
* When the connection is lost (daemon restart, shutdown announcement or transport failure),
  every open subscription receives a client-produced `Ended { ConnectionLost }`, and
  `is_closed` becomes true. Daemons are disposable: open a new `SessionSubscriptions` and
  subscribe again. Execution is unaffected by any subscription ending.
* `follow_session_view_subscribed` resubscribes with backoff after a window observation ends,
  and reports `Disconnected` when the first subscription is rejected or the connection is lost.

### Plugin notifications

A `PluginNotifications { interface_id }` subscription pushes plugin-contributed data changes,
so a client such as Atlas never polls plugins. The plugin side and the consumer rules are in
[Plugin change notifications](plugins.md#plugin-change-notifications).

* **Sources.** The first subscription to an interface opens one notification stream per loaded
  provider of it; later subscriptions share them, and the last one to leave cancels them. A
  stream that fails is reopened with back-off (1 s doubling to 60 s) under a new stream
  identity. A provider that does not implement the watch is reported `Unsupported` and is not
  retried.
* **Deliveries.** The first delivery is immediate. Each one is a complete
  `PluginNotificationSnapshot`: every provider (at most 64) with `stream`, `status`
  (`Starting`, `Live`, `Unsupported` or `Unavailable { code, message }`), the contiguous
  `sequence` of notifications received on that stream, the provider's latest opaque
  `revision`, and the `scopes` changed after `since_sequence`, the sequence this subscription
  was last sent for that stream. Scopes widen to `None` ("everything") when the daemon's
  64-notification log no longer reaches back, when a notification was unscoped, or when the
  snapshot would exceed its byte budget.
* **Coalescing and duplicates.** Provider streams fold notifications into shared state and
  wake subscribers; each pump builds its snapshot only after the previous delivery was written,
  so a slow subscriber receives fewer, wider deltas. A repeated delivery is harmless: an
  unchanged `sequence` means nothing to re-read.
* **Gaps.** A consumer that skipped a delivery (the client keeps only the latest), or that sees
  a new `stream` for a provider, re-reads that provider in full. Provider additions and
  removals are visible as entries appearing and disappearing. The plugin set is pinned when the
  daemon starts, so enabling, disabling or upgrading a plugin arrives as a daemon replacement:
  the subscription ends with `ConnectionLost`, and the first snapshot after resubscribing
  resynchronizes every provider once. Stream identities are seeded from the daemon's start
  time, so a replacement daemon's streams never match ones already applied.

## Latest milestones

`SessionMilestoneQuery` gains `newest_first: bool` (default `false`). A newest-first query
returns up to `limit` (at most 200) milestones in descending publication order, so an outline
can read the latest N without paging through older entries. `after_sequence` is then an
exclusive upper cursor, and the page's `next_after_sequence` continues toward older entries.
The read is the same bounded indexed projection query as ascending pages.

```rust
BcodeClient::session_milestones(&self, session_id, SessionMilestoneQuery {
    after_sequence: None, limit: n, newest_first: true,
})
```
