# Atlas: a zoomable session plane TUI

Status: in progress. The renderer-neutral crates `bcode_atlas_models`
(`packages/atlas/models/`) and `bcode_atlas` (`packages/atlas/`) implement milestone M1; see
[Renderer-neutral core](#renderer-neutral-core). The `bcode-atlas` terminal frontend
(`packages/atlas-tui/`) implements M2 to M4 on top of it; see
[Terminal frontend](#terminal-frontend). The plugin extension points of milestone M6 are in place in the core; see
[Plugin extension points](#plugin-extension-points-m6). The binary name is still a proposal.

Atlas is a new terminal frontend for Bcode, built from scratch and not derived
from the current TUI. The whole interface is one infinitely zoomable plane built
on the BMUX `plane` component. When you are zoomed in on a session, it reads
like a conventional coding-agent chat: a transcript with a composer. Zoom out,
and the same session becomes a panel among its subagents, its sibling sessions,
its project, and every other session in the catalog. You can zoom manually or
click to fly to anything, recursively, and everything stays live.

## Product decisions

These were decided up front and act as acceptance criteria for the plan.

| Topic | Decision |
| --- | --- |
| Child placement | By default, children are nested **inside** the parent panel, inline in its transcript where they were spawned. The placement policy is a view setting; the alternatives are a side gallery and an external graph with connectors. |
| Panels | Every session panel can be dragged and resized. |
| Snap | Selecting a panel flies the camera to it. The panel **morphs to fill** the viewport, and its content ends at native 1:1 cells. Terminal resizes keep it filling the screen. |
| World scope | Zooming all the way out shows **every session in the catalog**, grouped into zones. The grouping (project, worktree, date and so on) is a view setting. |
| Arrangement | Layout is automatic and stays stable as the data grows. A panel you drag is pinned, and pins persist per view. |
| Mid-zoom content | Generic items use the plane's automatic detail ladder. Transcripts and other content where it matters use purpose-built renderers for each zoom band. |
| Input focus | Typing goes to the **selected panel's composer** at any zoom. Plane navigation uses modifier chords. |
| Rollout | A **separate binary** that attaches to the same daemon. The current TUI is untouched. |
| Scope | The plan may add BMUX plane capabilities upstream and new daemon/IPC contracts where the current ones fall short. |

## Constraints inherited from the codebase

* **BMUX plane today** (locked revision `a8c243ca8`, `bmux_tui_components::plane`):
  * Camera, animated `focus`/`frame`/`reveal`, and zoom-around-point.
  * A spatial index and an overview.
  * Connectors, zones and clusters.
  * `ArrangedPlane` with stable incremental arrangement (`arrange_with`), plus `ItemTransitions` and `PlaneAnchor`.
  * Live items embedding any `Component`, with input routed through `LiveInput`.
  * A detail ladder of `Live → Reflowed → Thumbnail → Label → Point`. Each level can be overridden per item through `ItemContent::summary` and `ItemContent::thumbnail`.
  * The plane is driven by a caller clock, and its arithmetic is deterministic.
  * **The plane has one flat camera and no nested or recursive world support.**
* **Session data** (Bcode at `168e6f30d`):
  * Children are ordinary sessions linked by `parent_id`. Child enumeration (`query_child_sessions`) is paged, covers direct children only, and is non-recursive by design.
  * Spawns appear live on the parent's event stream: `ChildSessionCreated`, `SessionChildLinked` and `SessionChildPublished`.
  * The catalog is cursor-paged. Catalog invalidation carries only a revision number.
  * Activity watches cover up to 16 targets and 8 direct-child windows each, with up to 64 watches per client. They push bounded `Initial`/`Changed`/`Reset` replacements.
  * Projection-window follows exist (`watch_session_projection_window` reduced into `SessionView`). Each one opens an IPC connection. Server-projected observations are capped at 8 per client and 64 per daemon.
  * Low-detail content already exists:
    * `SessionSummary.title()`
    * `SessionActivityEvidence.current_operation`
    * `SessionRuntimeViewState` (model, tokens, cost, outcome)
    * `NativeChildSummary.latest_result`
    * session milestones (header, description, anchor sequence)
  * Input goes through the renderer-neutral `SessionViewAction`.
* **Invariants that shape the design:**
  * Shared layers stay renderer-neutral.
  * The TUI owns terminal behaviour.
  * Interactive presentation choices (pins, view settings) persist to user state, never to declarative configuration.
  * Normal interactive paths stay bounded, but bounded access must not impose a fixed limit on graph size or recursion depth.
  * Renderers consume `SessionView` semantics and never raw event logs.

So "everything is live" has to be implemented as **tiered liveness**. Only what
is legible on screen gets full live data, and everything else gets live
summaries.

## Architecture overview

```
daemon ──(catalog pages, activity watches, glance batches, projection windows)──▶
  atlas (renderer-neutral)
    world graph ─ frames ─ layout policy ─ residency planner ─ view settings
  atlas-tui (BMUX boundary)
    frame-stack camera ─ plane adapter ─ band renderers ─ input router ─ runtime loop
```

### Crates

The crates land only when each milestone needs them.

* `packages/atlas/models/`: portable leaf types.
  * `NodeId`: a session, a zone, or a plugin-contributed node.
  * `FrameId` and `FrameTransform`: a scale plus a translation.
  * `DetailBand`.
  * `ViewSettings`: grouping, child placement policy, filters, band thresholds, snap behaviour.
  * `PinnedPlacement`.
  * `AtlasViewState`: the persisted per-view state.
  * No BMUX or terminal types.
* `packages/atlas/`: renderer-neutral logic.
  * The world graph, built from catalog, child and activity data.
  * Grouping strategies.
  * Layout policy: a stable auto-arrangement plus pins.
  * The residency planner.
  * The data-source coordinator, which talks to `bcode_client` behind a trait so tests can use fakes.
  * Pure and deterministic. It works in abstract world units, so `tui-web` or another frontend could reuse it later.
* `packages/atlas-tui/`: the BMUX boundary and the `bcode-atlas` binary.
  * Frame-stack camera and plane adapter.
  * Band renderers and the composer.
  * Input routing and keymap.
  * Runtime loop and timers.

Child sessions, groupers and extra node kinds are exposed through plugin
extension points (milestone M6). Atlas itself owns only the plumbing and the
session panel.

## Core design

### 1. Recursive worlds through a frame stack

A single global coordinate space cannot support unbounded recursion.
Suppose each nesting level shrinks by 4–8×. Ten levels deep, positions need
around 1e-9 relative precision, and `ZoomLimits` would have to span absurd
ranges. Atlas instead uses **relative frames**, the classic zoomable-UI
technique.

* Each session panel owns a **local frame**: panel-local cells, where 1 unit is 1 cell at zoom 1.
* A nested child's frame is placed inside its parent's frame by a `FrameTransform`: the child's slot rect in parent cells, divided by the child's natural size.
* The camera is always expressed in one **anchor frame**. The plane being painted is a **window of frames**: the anchor, up to *k* ancestors above it (flattened through their transforms), and descendants below it down to the depth where they become sub-cell `Point`s. Everything is flattened into one `PlaneIndex` per frame of the render loop. The window is bounded, so paint and index work stay bounded at any depth.
* **Re-rooting.**
  * Inward: once the camera's on-screen scale of a child frame passes a threshold (for example, the child is wider than the viewport), the anchor moves into the child. The camera and its animation *target* are both mapped through the inverse transform, so nothing visibly changes.
  * Outward: the reverse happens when the anchor frame shrinks below a threshold.
  * Hysteresis prevents thrashing at the boundary.
* **BMUX work (upstream).** This is generic, so it belongs in BMUX, not Bcode:
  * A `rebase(transform)` on `PlaneState` that maps the drawn camera, the target and any in-flight drag or zoom anchor together.
  * A test that the log-zoom easing path is equivariant under uniform scale plus translation, so a rebase mid-animation leaves the motion unchanged.
  * An optional `FrameStack` helper that owns anchor selection and hysteresis over caller-supplied frame transforms.

  Bcode supplies the frames and BMUX supplies the mechanics.

### 2. Snap: fly, morph, lock

Selecting a panel (click, Enter, or keyboard navigation followed by Enter) runs one interpolated motion with three parts.

1. **Lift.** The panel's drawn rect detaches from the flow as an overlay, so its parent's transcript does not reflow during the animation. Its slot keeps reserving the original size.
2. **Morph and fly together.** The overlay's world rect eases from the slot rect toward a viewport-aspect rect centred on the slot. At the same time, the camera eases toward the zoom at which that rect maps exactly onto the viewport in the panel's own frame. Re-rooting happens mid-flight as needed. Both motions are driven by the same caller clock (`ItemTransitions` handles the rect, `PlaneState::focus` the camera), so they arrive together.
3. **Lock.** Once the camera arrives, the plane enters a **snapped** state on that panel.
   * The panel's content is painted at `Live`, at true 1:1 cells, and its composer has focus.
   * On terminal resize, the locked rect is re-derived from the new viewport size, and the camera is re-placed exactly. Because the lock is exact, no animation runs.
   * Any manual pan or zoom releases the lock smoothly: the overlay eases back into its slot as you zoom out.
   * Manual zoom-in on a panel can *magnetically* snap when it gets within a threshold of the fill zoom. This is a view setting and can be disabled.

Manual zoom is always available and goes through exactly the same path, so a
click is just an animated version of what you could do by hand.

Zooming out of a snapped child naturally reveals its parent's transcript
around it. **Esc / zoom-to-parent** snaps the parent, recursively.

### 3. Child placement policies

The placement policy decides where each child's frame sits inside its parent.

* **Inline at spawn** (default). The parent's transcript layout reserves a slot for each child card at the transcript item that spawned it.
  * The slot's height is the card's resizable size.
  * The slot's position comes from the transcript layout's source mapping, the same measured rows used for painting and hits.
  * A camera flight targets a slot's current rect. During the flight, the parent's scroll is anchored so the target does not move.
* **Side gallery.** Children are arranged in a region of the parent panel, independent of transcript scroll. The transcript shows a chip that links to each child.
* **External graph.** Children are sibling nodes outside the parent, laid out with `ArrangedPlane` and connected by connectors. Nesting turns into a graph, and recursion still works because each node is still a frame.

Pins and resizes are stored per view, keyed by `NodeId` and the placement
policy. Under the default policy, resizing a nested child changes the height of
its reserved slot in the parent.

### 4. Detail bands

Generic nodes use the plane's own ladder. Session panels use bands chosen from
the panel's on-screen size in cells. The thresholds are configurable and have
hysteresis.

| Band | Shown | Data required |
| --- | --- | --- |
| `Point` | a sub-cell dot coloured by activity state | catalog row |
| `Label` | title plus a status glyph or spinner | catalog row plus activity |
| `Card` | title, status, current operation, model, tokens and cost, child count, last result | glance (activity evidence plus runtime state) |
| `Outline` | the card plus milestones and the last 1–3 message previews | milestones page plus a tiny tail window |
| `Condensed` | a readable transcript: collapsed tool calls, truncated messages, nested child cards at `Card` or below | projection-window follow |
| `Live` | the full transcript and composer, interactive | projection-window follow plus composer state |

Each band is a dedicated renderer, implemented as the panel's `ItemContent`
body or summary painter. While zooming, every band is drawn reflowed at the size
it is drawn, and a panel steps between the purpose-built bands with a crossfade.
Session text is never drawn as a resampled picture: cell resampling drops columns
and rows, so a shrunken transcript cannot be read. Bands never re-measure text
independently; they compose BMUX text and layout primitives according to
`docs/tui-rendering.md`.

### 5. Residency planner: load on demand that feels preloaded

The planner is pure: it takes inputs and produces a plan. Its inputs are:

* the camera's drawn **and target** state
* the camera's velocity
* the flattened index
* the budgets

Its output is a desired data tier for each node: `catalog`, `activity`,
`glance`, `outline`, `window`, or `live`.

* **Target-aware prefetch.** When a flight starts, the planner computes the set of nodes visible from the *target* camera, along with their bands, and starts loading their tiers immediately. A flight lasts a few hundred milliseconds, which is usually enough for the data to arrive before the panel becomes legible. Wheel zoom uses a predicted target the same way.
* **Hysteresis and LRU.** Tiers are downgraded lazily. A recently viewed panel keeps its window warm, within budget.
* **Budgets.** Explicit caps keep interactive paths bounded:
  * concurrent windows (≤ the daemon budget)
  * activity targets
  * glance batch size
  * resident transcript items
  * picture cache bytes

  When the planner is over budget, the nearest and largest nodes win, and the rest fall back to their best cached tier. Nothing flickers to empty.
* **Placeholders.** A panel that has not loaded draws its best cached lower tier, scaled, never a blank. Data arriving mid-zoom crossfades in through `ItemTransitions`.
* **Children are loaded lazily, page by page.** A panel's children are queried only when its band can show them. Deep trees are discovered one level at a time as you zoom.

### 6. Live updates

* **Catalog:** a watch keyed on its revision triggers a re-query of only the visible group pages.
* **Activity:** activity watches are sharded across the visible and near-visible sessions.
* **Windows:** projection-window follows run for `Condensed`/`Live` panels.
* **Spawns:** the parent's event stream reports child spawns, which insert a new slot that eases in with `ItemTransitions`. `PlaneAnchor` keeps the selected panel steady on screen.

### 7. Input

* Typing, editing and Enter go to the **selected** panel's composer at any zoom. At bands where the composer is not drawn, a floating composer strip anchored to the selection appears.
* Plane navigation uses modifier chords, all rebindable through `keymap`:
  * Alt+arrows: spatially navigate the selection (`PlaneState::neighbor`)
  * Alt+Enter: snap
  * Esc: zoom to parent
  * Alt+-/=: zoom
  * Alt+0: fit all
  * `/`: jump to a session by search
* Mouse:
  * Click selects. Double-click (or a single click, as a view setting) snaps.
  * Wheel over a `Live`/`Condensed` panel scrolls its transcript, and the wheel zooms everywhere else.
  * Ctrl+wheel always zooms.
  * Dragging a title bar moves a panel. Dragging an edge resizes it.
  * Dragging the background pans.
  * Live panels get input through `LiveInput`. The plane controller handles everything else.
* Actions go through `SessionViewAction`, so permissions and questions are answerable from any panel that shows them. This includes a `Card`-band badge for a pending permission request.

### 8. View settings and persistence

`ViewSettings` covers:

* grouping and zone nesting
* child placement policy
* filters (finished, failed, origin, age)
* band thresholds
* snap magnetism
* overview and zoom-slider visibility
* theme

Named views ("All projects", "This project tree", "Failures") hold a
`ViewSettings` plus their pins and sizes. All of this is user state written
through the existing state-location mechanisms, never to declarative
configuration (per the invariant). Defaults may come from declarative
configuration.

The view state is stored in the interactive state file (`tui.toml` in the state
directory, or `$BCODE_TUI_STATE`) under `[apps.atlas.view_state]`, beside the
appearance choices other frontends keep under `[apps.<app>.theme]`. It carries a
`version`: a version this build does not know is surfaced and never overwritten,
and keys a newer build added within the same version are preserved on save at the
state, view and settings levels.

## Renderer-neutral core

`bcode_atlas_models` holds portable leaf types: `NodeId` (session, zone path or
plugin key), `FrameId` (root, or the frame a node's panel owns), `FrameTransform`
(uniform scale plus translation, with exact composition and inversion), `Rect`,
`DetailBand` with `BandThresholds` (on-screen width and height per band, a native
scale for `Live`, and fractional hysteresis), `DataTier`, `ViewSettings`,
`NamedView`, `PinnedPlacement`, `NodeSizeOverride` and the versioned
`AtlasViewState`. It depends only on `bcode_session_models` and `serde`.

`bcode_atlas` holds the behaviour. Everything in it is deterministic and works in
world units; the camera and its re-rooting stay in the renderer and BMUX.

* **World graph** (`graph`). Built from catalog pages, direct-child pages, spawn
  notifications (`ChildSpawned`, with the spawning event sequence as the inline
  anchor), activity observations, glances, subtree probes and milestone pages.
  Children are discovered one level and one page at a time. Memory is bounded by
  `GraphLimits::max_sessions`: least recently touched sessions that are neither
  protected (visible, pinned, selected and their ancestors) nor parents of
  resident children are evicted. Node identities derive from session IDs and
  grouping paths, so eviction never changes them.
* **Grouping** (`grouping`). Project (a `.bcode/worktrees/<name>` checkout folds
  into its repository), working directory, worktree (`main` for the primary
  checkout), UTC day, week or month, and plugin strategies through a
  `PluginGrouper` trait. Levels nest outermost first. Filters never hide a
  session for a fact that has not been observed.
* **Layout** (`layout`). Produces a `Frame` per coordinate frame (root plus one
  per session panel, each with its transform into its parent frame) and a
  `NodePlacement` per node in its containing frame. Zones sit side by side and
  remember each member's grid slot, so later data never moves placed nodes; a
  pin or size override in the active view wins, and `LayoutEngine::reset`
  compacts. Child policies:
  * Inline at spawn: the renderer implements `ChildSlotProvider` from its
    measured transcript rows and reserves `LayoutEngine::inline_slot_height`
    for each child. Unmeasured children use a deterministic grid in the lower
    part of the panel body.
  * Side gallery: a grid in the right part of the panel body.
  * External graph: children are root-frame siblings arranged per zone with
    `bmux_arrange` (pure and terminal-independent), with parent-to-child
    connections and pins passed as arrangement hints.

  Nested panels fit their slot uniformly (`FrameTransform::fit`). Twenty nested
  levels round-trip through composed transforms in the tests.
* **Residency planner** (`planner::plan`). Pure. Inputs: drawn camera, optional
  target camera, velocity (predicted ahead by `lookahead_s`), nodes with their
  rects in the camera's frame and their resident tier, the selection, budgets,
  and the previous plan. Bands map to tiers (`Point → catalog`, `Label →
  activity`, `Card → glance`, `Outline → outline`, `Condensed → window`,
  `Live → live`); only the selected node may be live. Grants go in priority
  order (drawn, target, predicted; then larger on-screen area; then nearer the
  camera centre; then node ID), stepping down when a budget is spent. Earlier
  grants stay warm, most recently wanted first, within the remaining budget and
  `warm_retention_ms`. Every drawn node gets a `draw` tier from resident data,
  never less than the catalog row. Property tests cover budgets, drawability,
  determinism and size priority.
* **Data source** (`source::AtlasDataSource`). One async method per daemon
  operation, plus optional methods with fallbacks for the M5 contracts. The
  `client` feature adds `ClientDataSource` over `BcodeClient`; `fake` provides
  an in-memory source that enforces the same limits and records high-water
  marks.
* **Coordinator** (`coordinator`). A synchronous state machine: `reconcile`
  turns a plan into `Command`s and `complete` turns a `Completion` into
  `WorldUpdate`s and follow-ups. `driver::AtlasDriver` runs commands
  concurrently and owns the resources they create (catalog subscription,
  activity watch handles, window follows that the renderer pumps through
  `window_mut`). Failures back off by `retry_after_ms`.
* **Persistence** (`persistence`). Loads and saves `AtlasViewState` as
  described in section 8.

### Tier sources with today's daemon

| Tier | Source today | Source with the M5 contracts |
| --- | --- | --- |
| catalog | catalog pages; the first page is re-read on each catalog revision | catalog deltas mark changed sessions stale |
| activity | activity watches, sharded at 16 targets and 8 child windows per watch, at most 64 watches | multiplexed subscriptions |
| glance | activity-watch evidence (state, current operation); runtime fields unknown | glance batches, refreshed per `glance_refresh_ms` |
| outline | one newest-first milestone page per refresh (`newest_first`), keeping the newest entries | unchanged |
| window, live | projection-window follows, at most 8 per client, tail-anchored | negotiated window budgets |
| child counts | direct-child pages | subtree probes per child page |

An outline reads the latest milestones in one bounded newest-first page per refresh
(`outline_milestones` entries), however many were published since the last read. Message
previews for the `Outline` band come
from a window follow when one is resident; the outline tier itself does not open
one, so it does not spend the scarce window budget.

### Daemon contract slots

`SourceCapabilities` reports limits and optional contracts, and
`AtlasDataSource::negotiate` lets a source grant budgets. When the daemon work
lands, a source sets:

* `glance_batch: Some(n)` and implements `glance_batch`: the coordinator stops
  using activity watches for glance-tier nodes and batches them instead.
* `catalog_deltas: true` and returns `CatalogChange::changed`/`removed`: changed
  sessions are marked stale and removed ones leave the graph.
* `subtree_probe: Some(n)` and implements `probe_subtrees`: each child page is
  followed by a probe of the children it returned.
* Larger `max_windows`, `max_activity_watches` and per-watch limits from
  negotiation: the coordinator clamps to whatever the source reports.

### Driving the core from a render loop

1. Await driver completions with the renderer's other events; pass each to
   `Coordinator::complete` and apply its updates to the graph.
2. When the graph revision or the view changes, run `LayoutEngine::layout`.
3. Flatten the frames around the camera's anchor frame (BMUX's frame stack) into
   `PlanNode`s and run `plan` with the drawn and target cameras.
4. Run `Coordinator::reconcile` and submit its commands to the driver.
5. Draw each node at its band from its `draw` tier.

## Daemon and IPC work

Every new contract is bounded, paged and non-mutating, as the
session-persistence invariants require. The implemented contracts, their client APIs,
limits and delivery semantics are specified in
[`atlas-daemon-contracts.md`](atlas-daemon-contracts.md).

1. **Multiplexed session subscriptions.** One connection carries many
   subscriptions: window follows, activity and child events. This replaces
   the current connection per watched session. Budgets are negotiated per
   client and are separate for `live`, `window` and `activity`. Limits are
   reported by capability, not hard-coded in Atlas.
2. **Glance batch.** One bounded request returns card-band data for up to N
   sessions:
   * title and activity state
   * current operation
   * model, tokens and cost
   * last-result preview
   * child count
   * pending-interaction count

   A matching watch variant pushes changes.
3. **Catalog deltas.** Catalog watch events carry changed ids alongside the
   revision, so Atlas refreshes only affected nodes. The revision-only fallback
   stays.
4. **Bounded subtree probe.** Child counts, aggregate status and
   "has-descendants" are returned per child page, so a collapsed panel can show
   rolled-up state without recursion. Recursion remains client-driven, one
   level at a time.

Atlas runs against the current APIs first (milestones M1–M4) and switches to
these contracts as they land in M5.

## BMUX upstream work

All of this is generic and is developed with `scripts/bmux-dev.sh`. It has landed in
`bmux_tui_components::plane` (`FrameStack`, `PlaneState::{rebase, lock, set_lock_rect,
fill_camera, visible_from}`, `ItemLift`, `PlaneEditor` resize handles):

* `PlaneState::rebase`, plus a motion-equivariance test, and an optional `FrameStack`. See core design §1.
* A camera **lock**: follow a world rect exactly across viewport resizes.
* A **visible-from-camera** query against an arbitrary camera (for example, the target) without mutating state, for prefetch.
* **Item lift and morph.** Check whether `ItemTransitions` plus paint order already covers an overlay rect that does not affect arrangement. If not, add it.
* Per-item resize handles in `PlaneEditor`. It currently supports move and connect.

## Plugin extension points (M6)

Plugins contribute display data only (per the invariants). The session panel
itself stays in Atlas. The contracts live in `bcode_atlas_models::plugin` and the
host plumbing in `bcode_atlas::plugins`; see [Atlas contributions](plugins.md#atlas-contributions)
for the plugin side.

* **Declaration.** A plugin declares the `bcode.atlas/v1` service in its manifest.
  Its `describe` operation returns the typed `AtlasContributions`: node kinds,
  groupers, view presets and whether it decorates panels. Every request and
  response carries `contract_version` (currently 2; version 1 providers are still
  accepted); responses outside the supported range are rejected and the provider
  backs off.
* **Node providers.** `list_nodes` returns bounded pages (at most 64 nodes, an
  opaque cursor and the revision they were read at) for a `NodeScope` listing the
  working directories of top-level sessions and the visible sessions. Pages are
  re-read only when the provider pushes a change or the scope changes. A node's parent is a zone (grouped like a session with the
  same working directory and creation time), a session panel, or another node of
  the same plugin. Its presentation reuses the serialized visual vocabulary:
  a title, a status badge whose semantic role colours the node, badges, and a
  `SerializedTuiToolPresentation` body (summary, target, named sections of styled
  rows). An optional activation names a session to fly to, or one of the plugin's
  own commands or TUI surfaces.
* **Groupers.** A view selects `GroupingStrategy::Plugin("<plugin>/<grouper>")`.
  `group` assigns batches of up to 128 sessions to zone segments; `AtlasPlugins`
  caches them behind `PluginGrouper`, so layout stays synchronous. A session whose
  segment is not known yet stays ungrouped at that level.
* **Panel decorations.** `decorate` returns badges and a status line for visible
  sessions, read once per session and again only after the provider pushes a
  `decorations` change; the number of sessions kept is bounded.
* **Change notifications.** Nothing is polled. A provider pushes changes through
  the generic plugin notification channel
  ([Plugin change notifications](plugins.md#plugin-change-notifications)), naming
  the scopes that changed: `contributions` (describe again), `nodes`, `groups` or
  `decorations`. Unknown scopes and unscoped notifications re-read everything of
  that provider. A provider that cannot push is read once, and again only on a
  resynchronization.
* **View presets.** Named `ViewSettings` a renderer can offer when creating a view.

### Host plumbing

`AtlasPlugins` is a synchronous state machine like the coordinator. The driver
keeps one notification subscription open (`AtlasPluginHost::subscribe`) and passes
every snapshot to `apply_notifications`: the snapshot lists every enabled provider,
so additions and removals are pushed too, and each provider entry says exactly
what changed since the previous one. `tasks` returns at most one call in flight per
provider and kind, `run_task` performs it through an `AtlasPluginHost`
(`ClientPluginHost` subscribes on a multiplexed subscription connection and invokes
providers with `invoke_plugin_service`; `FakePluginHost` serves tests), and
`complete` applies the answer. When the subscription ends (a gap, a daemon restart
or a lost connection) the driver calls `notifications_lost` and subscribes again
after `PluginLimits::retry_after_ms`; contributions stay in place meanwhile, and the
first new snapshot re-reads each provider exactly once. A provider whose stream
restarted is re-read the same way. Within one daemon the plugin set is fixed, so
enabling, disabling or upgrading a plugin arrives as a daemon replacement and its
resynchronization re-describes every provider. Nodes are normalized and
validated against the provider's declared kinds, de-duplicated and capped
(`PluginLimits::max_nodes_per_plugin`, 256 by default), then replace that
plugin's nodes in `WorldGraph`. Layout places zone-parented nodes among the
zone's members (at `LayoutConfig::plugin_node_size`), and nests session- and
node-parented ones in the parent panel's child region. The planner gives plugin
nodes bands and draws them from the catalog tier without spending data budgets.
When a plugin is no longer listed in a snapshot, its nodes, zone assignments and
decorations are removed at once; failures keep the last good data and back off
(doubling from `retry_after_ms` up to `max_retry_after_ms`).

### Rendering plugin contributions

* **Generic fallback (every renderer).** Draw a plugin node from
  `NodePresentation::at_band(band)`: `Point` is a dot coloured by the status role;
  `Label` adds the title and status; `Card` adds badges, summary and target;
  `Outline` adds each section's label and first three rows (with a count of hidden
  rows); `Condensed` and `Live` show every section. Roles resolve through the
  renderer's theme. Session panels draw `PanelDecoration::at_band(band)` from
  `AtlasPlugins::decorations`: the first badge at `Label`, every badge at `Card`,
  and the status line from `Outline` up.
* **Rich adapter hook (optional).** When the node's kind declares a
  `NodeVisualDeclaration { schema, schema_version, adapter }`, a terminal renderer may
  render `PluginNode::visual` through the plugin's own `[[visual_adapters]]` entry
  `adapter` with the existing `bcode.tui-visual-adapter/v1` `render` operation at
  `Condensed` and `Live`. If the declaration names no adapter, or the adapter is missing
  or fails, it falls back to the generic presentation.
* **Activation.** On snap or Enter, after flying to the node, the renderer acts on
  `PluginNode::activation`, resolving commands and surfaces only against the
  contributing plugin's own declarations.

The bundled worktree plugin is the first provider. It contributes a node for
each Git worktree of the repositories on the plane, a "Worktrees" preset
(project, then worktree grouping), and a badge on sessions running inside a
Bcode-managed worktree.

## Milestones

* **M0: BMUX spikes.**
  * Build a throwaway example in a BMUX checkout: nested frames 12 levels deep, with re-rooting during flights, snap and morph, and lock across resizes.
  * Land `rebase`, lock and visible-from-camera upstream.
  * Exit: the example zooms through 12 levels without jitter or precision drift, and frame-snapshot tests pass.
* **M1: `atlas` models and core with fakes.**
  * The world graph, frames, the inline and gallery placement policies, and the residency planner, built against a fake data source.
  * Exit: deterministic tests for planner budgets, hysteresis, target-aware prefetch and re-root math.
* **M2: `bcode-atlas` with one snapped session.**
  * The binary attaches to the daemon and shows the `Live` band (transcript renderer and composer) of one session, fully usable for chat, permissions and questions.
  * Exit: daily-driveable for a single session.
* **M3: zoom and recursion.**
  * All six bands, inline child slots, click-to-fly, snap, morph, lock, Esc to the parent, and lazy child loading.
  * Exit: a parent with nested grandchildren can be navigated live while agents run.
  * Implemented in `packages/atlas-tui` (see [Terminal frontend](#terminal-frontend)); the bands below `Live` use placeholder renderers until their purpose-built ones land.
* **M4: whole catalog.**
  * Zones and grouping, named views, pins and resizes persisted to user state, the overview, and search-to-fly.
  * Implemented in `packages/atlas-tui`.
* **M5: daemon contracts.**
  * Multiplexed subscriptions, glance batches, catalog deltas and the subtree probe. Atlas switches over to them, and its budgets are raised.
* **M6: plugin extension points**, plus the side-gallery and external-graph placement policies.
  * Done in the core: contracts, host plumbing and the worktree provider. Rendering of plugin nodes and decorations is the renderer's part.
* **M7: hardening.**
  * Performance budgets for paint, index and picture cache with many sessions (see
    [Scale budgets](#scale-budgets)), robustness against deleted, damaged and restarting
    sources, and a cheap first attach.
  * The full rendering test matrix from `AGENTS.md`: zero and tiny widths, CJK, emoji, combining marks, resize during a flight, and agreement between clipping, hits and selection at every band.
  * Decide whether Atlas becomes the default.

## Testing strategy

* Everything is driven by a caller clock, so flights, re-roots, morphs and data arrival can be replayed deterministically in frame-snapshot tests.
* The planner and layout are pure functions with property tests: budgets are never exceeded, every visible node always has a drawable tier, and pins survive relayout.
* Precision tests: round-trip 20 nested levels through re-root, and check that the camera stays steady to the cell.
* Integration tests against the fake provider plugin and a real daemon: spawn children while a flight is in progress, resize while snapped, and simulate a daemon restart mid-follow.

## Terminal frontend

`packages/atlas-tui` (crate `bcode_atlas_tui`) drives the renderer-neutral core from the
BMUX runtime.

### World, frames and items

* `world::World` owns the `WorldGraph`, the `LayoutEngine` and its layout, the persisted
  `AtlasViewState`, `AtlasPlugins`, the `Coordinator` and the last `TierPlan`.
* Every node gets a small stable number (`world::Ids`). It is the node's plane `ItemId`, its
  `FrameId` in the BMUX `FrameStack` and, for sessions, its `PanelId`. The root frame (zones
  and top-level panels) is number 0.
* After each relayout, `World::sync_frames` mirrors the layout's frames into the stack,
  parents first. A panel's frame has the natural extent `(0, 0, natural)` in its own cells and
  its layout transform as placement. Frames that left the layout are removed; when the anchor
  was among them, the camera is rebased into the nearest surviving ancestor.
* Each frame the stack's window (anchor plus two ancestors, descendants down to one cell) is
  flattened into one `PlaneIndex`. The snapped panel's subtree is indexed last, so it paints
  on top of its neighbours while it morphs.
* Zones are drawn as plane `Zone`s from the layout's zone rectangles in the root frame;
  external-graph connections are drawn as plane connectors.

### Render loop

`Atlas::render` runs, in order:

1. relayout when the graph revision or the view changed, and sync frames;
2. `Snap::follow`, which moves the lock to the snapped panel's morphing rectangle;
3. `FrameStack::update` (re-root, rebasing the controller and any drag preview);
4. `FrameStack::window` for the drawn camera, and again for `PlaneState::target()` while a
   flight runs, so the planner sees what the flight lands on (target-aware prefetch);
5. `planner::plan` and `Coordinator::reconcile`. `OpenWindow` and `CloseWindow` become panel
   feeds (`Host::follow` and `Host::unfollow`); every other command goes to the
   `AtlasDriver`, which runs on the client runtime, and its completions come back as
   `AppMessage::Completion`. A feed's first snapshot completes the coordinator's window; a
   failed attachment completes it with an error so it backs off;
6. paint every node at its band, then the editor's handles, the floating composer strip and
   the popups;
7. measure inline child slots from the transcript rows just painted.

### Bands

The band renderers live in `bands/` and are reached through one dispatch point,
`bands::band_content(band, &BandData) -> ItemContent`:

* `BandData` is built per node from the world graph's cached tiers:
  `SessionData::from_node(node, wanted)` with the followed window's snapshot
  (`with_view`), plugin decorations (`with_decorations`) and the children drawn inline
  (`with_children`), each tier `Cached` as absent, pending, ready or stale; plugin nodes use
  `BandData::plugin`. `wanted` is the tier the plan wants for the node.
* The planner chooses each node's band from its on-screen size, with hysteresis. `Live`
  draws the interactive `bands::live::LiveBand` (transcript and composer) once the window is
  resident, and `Condensed` until then. Every other band draws whatever is resident and marks
  pending tiers, so nothing draws blank. `Point` is the plane's dot in `point_tone`.
* Band content declares a revision, so the plane records each band's picture once per
  revision and replays it while panning, and is repainted at its on-screen size.
* **Seamless zoom.** While the camera moves, a panel is drawn at the band the planner picks
  for its on-screen size (with the thresholds' hysteresis), reflowed at that size: a panel
  shrinking in a flight steps down `Condensed → Outline → Card → Label`, and one growing
  steps up, each step crossfading. A panel that is neither snapped nor nested in the
  snapped panel draws `Condensed` instead of `Live` while the camera moves. No band is drawn
  as a resampled picture of a more detailed one.
* **Crossfade.** A panel whose band, loaded tier or window changes (data arriving, a band
  settling, the snapped panel going live) fades in over 220 ms: a BMUX `CellBlend` moves its
  painted foregrounds toward the background after it paints (`widgets::Faded`), so
  symbols, geometry, hit regions and selection stay the content's own.
* **Plugin visuals.** A plugin node drawn at `Condensed` or `Live` whose kind names a visual
  adapter is rendered by the producing plugin's `bcode.tui-visual-adapter/v1` service off the
  render path (`visuals::Visuals`, `Host::render_visual`). The answer is validated and
  cached per node and revision (payload, adapter, width and theme); a stale answer stays
  drawn while the next renders, a failure falls back to the generic presentation until the
  payload changes, and at most 4 renders run and 256 nodes stay cached. The producing
  plugin serves that interface as an ordinary daemon service (a `[[services]]` entry). The
  worktree plugin's worktree nodes are the bundled example: their `worktree-node-card`
  adapter shows the branch and commit, the worktree's role and where it lives.

### Inline child slots

* At `Condensed`, `bands::condensed_child_slots` reports where each child's card sits in
  the band's own layout at the content size it was painted at; the slots are mapped through
  the camera and the parent frame's inverse transform into parent cells.
* A parent's feed reports the children its event stream links (`SessionChildLinked` and
  `SessionChildPublished`), with the link event's sequence. These become
  `WorldUpdate::ChildSpawned` anchors.
* When the parent draws its `Live` transcript, the item at or before the anchor reserves rows for the
  child's card: `LayoutEngine::inline_slot_height` cells, times the panel's on-screen scale,
  and at least `width / INLINE_SLOT_ASPECT` rows. `TranscriptUi::set_reserved` invalidates
  only the items whose reservation changed.
* **Slot shape.** A child in a measured or pinned slot takes the slot's shape at the panel
  width (its natural height is the slot's aspect, kept between `width / INLINE_SLOT_ASPECT`
  and four panel heights), so it fills the slot exactly and the parent's placeholder never
  shows beside it. Condensed slots are at least `width / INLINE_SLOT_ASPECT` rows; one that
  does not fit the band's remaining rows narrows to keep that shape rather than flattening.
* While a parent morphs to or from the viewport, its nested children are carried along
  (moved with its drawn origin and shrunk when it narrows) until their slots are measured
  again at rest.
* After the paint, `TranscriptUi::item_rows` gives the spawning item's measured rows in the
  same virtual-list index that painted it. The reserved rows are mapped through the camera and
  the parent frame's inverse transform into parent cells, and become the `ChildSlotProvider`
  slot the next layout uses. A slot scrolled out of the transcript's view sticks to the edge
  it left by.
* Children without a measured slot (the parent draws no transcript, or the spawning item is
  not resident) use the layout's deterministic fallback.

### Snap

`snap::Snap` follows the BMUX `plane_nested` pattern.

* Snapping a panel morphs its drawn rectangle, in its own cells, from where it is drawn to the
  viewport-sized rectangle centred on its natural extent, over 280 ms.
* Flights converge exponentially (rate 11) with the camera's log-zoom speed capped at 10 per
  second (`PlaneMotion::max_log_zoom_speed`): short moves are unchanged, and a dive through
  fourteen nested levels glides for about two seconds instead of jumping most of the way in
  its first frame.
* A morphing panel is planned at the larger of its natural extent and the rectangle it is
  drawn at (and, for the flight's target, lands at), so a flat nested child goes live and
  prefetches its window when snapped.
* `FrameStack::lock` flies the camera there. Every frame `FrameStack::set_lock_rect` moves the
  lock to the morph's current rectangle, so the camera and the morph arrive together and the
  flight re-roots through every frame it passes.
* Once arrived, the panel fills the viewport at one cell per cell and draws `Live`, and its
  composer takes the keyboard. A terminal resize re-derives the rectangle and re-places the
  camera exactly, without animation; a resize mid-flight re-aims it.
* Any manual pan or zoom releases the lock. The panel then eases back to its natural extent.
* Magnetic snap: after a manual zoom in, the panel under the pointer snaps when the target
  zoom is within `SnapSettings::magnet_threshold` (log distance) of its fill zoom.
* Esc snaps the parent of the snapped (else selected) panel, recursively. At the top it
  frames the panel's innermost zone, then the whole world. The framing is re-derived every
  frame from the current layout, frames and viewport, so relayouts, re-roots and resizes
  during or after the flight keep it exact, until a manual camera change ends it.

### Input

* Keys first match the `atlas.plane` scope; everything else goes to the selected session's
  composer (or its dock), at any zoom. Plane chords bound to unmodified characters (`/`) only
  fire while the composer is empty; Esc stays with a focused dock.
* Default chords:
  * Alt+arrows select the spatial neighbour (snapped, they fly to it).
  * Alt+= and Alt+- zoom.
  * Alt+0 fits everything.
  * Alt+Enter flies to the selection and snaps it.
  * Esc zooms to the parent.
  * `/` or Alt+/ searches. Search matches loaded sessions at once and asks the daemon's
    catalog (`SessionCatalogQuery::text`, title or working directory, one bounded page per
    query, stale answers dropped) for any other session. Each hit shows its ancestry. Flying
    to an unloaded hit looks its ancestors up one `session_summary` at a time along
    `parent_id` (at most 16 levels, 8 lookups in flight, 512 kept), stopping at the first
    loaded one. It then adds them and the hit as directly read summaries
    (`WorldUpdate::Known`, outermost first), which leaves catalog and child paging alone,
    and flies there once the hit is laid out. Nothing in the daemon changes.
  * Alt+V opens the view settings.
  * Alt+C copies the selected transcript text, else the composer's selection.
  * Alt+Y copies the whole message or tool output the selection ends in, else the last one
    shown in the selected panel.
  * Ctrl+D quits.
* When the selected session's band draws no composer, a floating composer strip (status, dock
  and composer) is drawn at the bottom of the viewport.
* Mouse:
  * A click selects. A second click on the selection (or a single click, as a view setting)
    snaps.
  * Over a `Live` or `Condensed` panel the wheel scrolls its transcript; elsewhere it zooms.
    Ctrl+wheel always zooms.
  * Dragging a panel's title row moves it and pins it. Dragging a corner or edge of the
    hovered panel resizes it. Pins and sizes are stored per view and per placement policy
    (`PinnedPlacement` in the containing frame's cells) and saved at once. An inline child's
    resize only changes its slot height.
  * Dragging the background pans.
  * Clicks inside a `Live` panel reach its components through `LiveInput`.
  * The dock's lines, choices and buttons are press regions laid out with it: a click
    focuses the dock, selects a choice, or approves, denies, sends or dismisses; a click on
    the composer gives it the keyboard. The floating composer strip routes clicks through
    the layout it is painted from. The dock takes the keyboard only for a new request.
  * **Selection.** A `Live` transcript is one BMUX selection scope; message rows register
    their painted graphemes. A drag selects (highlighted from the frame's own selection
    scene, so highlight, hit regions and text agree), and the release copies it to the
    clipboard with OSC 52 (`bmux_tui::clipboard`). A press that stays a click acts as one. A
    drag in the composer selects with its own editing state and the release copies too.
    Selection covers the rows on screen.

### Catalog, views and settings

* The coordinator reads every catalog page (bounded pages, bounded by the graph's session
  limit) and groups the sessions into zones.
* The view settings popup (Alt+V) switches the named view (built-in "All sessions",
  "Worktrees", "By day" and "Failures", saved views, and plugin presets), the grouping
  (including plugin groupers), the child placement policy, the idle and failure filters,
  magnetism, click-to-snap, the overview and the zoom slider, and resets the view's pins and
  sizes. Changes are saved to the view state file.
* The overview (minimap) and the zoom slider are BMUX plane options, hidden while snapped.

### Connections and budgets

* At startup Atlas negotiates the data source (`AtlasDataSource::negotiate`): activity
  watches, glances and child windows share one multiplexed subscription connection, and the
  coordinator uses the limits it reports (glance batches, catalog deltas, subtree probes).
* Panels follow their windows two ways. The selected panel uses the pageable live follow
  (older pages, trimming, composer draft, child link events). Every other followed panel is a
  condensed window on a second multiplexed connection (`follow_session_view_subscribed`,
  `SessionSubscriptionTier::Window`): daemon-projected snapshots within the window class's
  budget. Selecting a panel moves its follow between the two.
* The residency budgets follow what the daemon granted: one live follow plus up to 24
  condensed windows, 256 activity targets and 128 glances.
* Inline child slots hold still while the camera moves, so a flight's target does not move
  as its parent reflows at the sizes the flight passes through; they are measured again once
  the camera rests.

### Scale budgets

Per-frame work follows what the viewport shows legibly, not the catalog's size. The scale tests
(`scale_tests.rs`: about 2,000 sessions in 40 zones, a 12-level child chain and a 150-child
fan-out, flown through, zoomed and resized from 1x1 to 1000x300 cells) bound work counters
(`Atlas::work`), never wall-clock time:

* **Layout.** One layout per change of the graph's *structure revision* (sessions, summaries,
  parent links, spawn anchors, plugin nodes, the activity states filters read) or of the view.
  Glances, probes, outlines and activity that leaves the states unchanged never lay out. Camera
  motion, flights, zoom sweeps and resizes lay out zero times. A change of measured inline
  slots places only that parent's children (`LayoutEngine::place_children`), and slot
  measurements within half a screen cell of the previous one are ignored.
* **Planning.** Nodes too small for any band above `Point` are not planned (they draw from
  catalog data): at most 1,024 planned nodes per frame, drawn and flight target together, in
  the scale world (1 at fit-all, about 530 at worst mid-flight, about
  150 over the wide parent).
* **Plugin planning.** At most one whole-graph scan per structure revision; a grouper's root
  scan is skipped once every root is grouped.
* **Paint.** A panel drawn larger than 2,048 cells on a side draws its frame without laying
  out content, and oversized item and zone rectangles are cut to the viewport plus 8 cells
  before painting, so magnification costs what the viewport shows. A locked camera anchors at
  the locked frame.
* **Follows.** Open window follows never exceed the residency budget (one live follow plus
  the granted condensed windows); zoom sweeps over the wide parent stay within it.
* **Memory.** The graph keeps at most 4,096 sessions (LRU, never evicting what is shown or
  its ancestors); outlines keep 8 milestones per session; the picture cache is the BMUX
  terminal's (32 MiB by default).
* **Diagnostics.** `BCODE_ATLAS_LOG=<file>` records launch, attach and slow-frame timings
  (frames over 50 ms report where their time went).

### Robustness

* A session that leaves the catalog while shown (deleted, or reported absent by a glance) is
  removed; a snapped or flown-to panel that goes away lands the camera in a surviving
  ancestor.
* A session whose state cannot be read (a glance failure, or a window that fails to attach)
  shows the reason in its status row instead of loading forever.
* A catalog change without a delta re-reads the catalog's first page and glances every planned
  session again (visible or granted more than the catalog, whatever its band, at most 512, in
  glance-batch-sized requests), so one deleted from a later page is removed at once; the daemon
  going away mid-flight or while snapped leaves feeds dormant and the flight lands.
* The selected panel shows a non-owning window first: attaching its live feed activates the
  session in the daemon, which can take seconds for a large or cold session, and the live
  feed's first snapshot replaces the preview.

### Sending and dormancy

* A send first runs `PrepareComposerSubmission`. A managed (external-harness) session answers
  with its envelope, which is sent with `SubmitManagedMessage`; any other session runs the
  ordinary `SubmitMessage` with the same submission id. Steering a running managed turn
  passes the active turn as the expected native turn.
* When the daemon stops while idle, feeds (and condensed window follows, whose connection
  ends) report `Dormant` and wait on
  `BcodeClient::daemon_live` without reconnecting. The panel's status says "daemon asleep",
  not "reconnecting". The data driver holds its commands and plugin tasks wait while the
  client is dormant. A send revives the daemon (the launch's `server start`), and everything
  resumes on its own: windows and the plugin notification feed subscribe again, and the data
  driver negotiates its multiplexed activity connection again. None of these subscriptions
  keeps the daemon from stopping. The launch's `server start` runs without the endpoint and
  daemon-log variables Atlas may inherit from a Bcode shell, so it starts exactly the daemon
  the executable starts for its state (and never truncates another daemon's log).

## Running Atlas

Milestones M2 to M4 ship the `bcode-atlas` executable (crate `bcode_atlas_tui`,
`packages/atlas-tui`). It is a separate binary that attaches to the daemon of
the `bcode` built or installed beside it, and starts that daemon when none runs.

```sh
cargo build -p bcode --features distribution -p bcode_atlas_tui  # target/debug/{bcode,bcode-atlas}
bcode-atlas                               # new session in the current directory
bcode-atlas <SESSION_ID>                  # open an existing session
bcode-atlas --state-root /abs/state       # same state options as bcode
bcode-atlas --state-profile work
bcode-atlas --bcode /path/to/bcode        # pick the Bcode whose daemon to use
```

* **Daemon targeting.** Atlas's own artifact identity names no daemon. It
  targets the Bcode executable from `--bcode`, else `BCODE_BIN`, else the
  `bcode` in the same directory as `bcode-atlas` (a build or install puts both
  there, so they speak one protocol), else `bcode` on `PATH`. The client's installed-Bcode targeting verifies that executable
  and its running daemon for the state location and configuration directory
  Atlas resolved. When no daemon runs, Atlas starts one with that executable's
  `server start`, passing the same `--state-root`. It then connects only to a
  daemon serving that location.
* **Keys.** Enter sends. Shift+Enter (where the terminal reports it) or
  Ctrl+J adds a line. A message sent while a turn runs steers it. Ctrl+C clears
  the composer, or cancels the running turn when the composer is empty.
  Ctrl+D quits. PageUp/PageDown scroll, and Ctrl+Home/Ctrl+End jump to the top
  or to the followed tail. Ctrl+O expands or collapses tool calls, and a click
  on one toggles it. Drag over transcript text (or in the composer) to select
  it; releasing copies it to the clipboard, and Alt+C copies again. Dragging to
  the transcript's top or bottom edge scrolls it while the pointer stays there,
  and the selection extends through rows scrolled out of view. Alt+Y copies a
  whole message or tool output.
* **Clipboard.** Copies go to the terminal's clipboard (OSC 52, up to about 74
  KB) and, when Atlas runs on your own desktop rather than over SSH, to the
  desktop clipboard too, which takes any size and works in terminals without
  OSC 52. Text neither can take is saved to a private file in the temporary
  directory, and Atlas shows its path.
* **Requests.** A pending permission or question appears in the dock above the
  composer and takes the keyboard when it arrives while the composer is empty.
  Tab (or Esc) moves between the dock and the composer, and a click on either
  takes the keyboard. A request from a nested session can be answered from that
  session's panel.
  * Permissions: `y` approves once, `a` approves and remembers, `n` denies;
    the buttons in the dock do the same on a click.
  * Questions: `1`–`9`, Space or a click select a choice, and Enter sends. `c`
    types an answer in the composer, and `d` dismisses.
* **Plane.** Atlas opens the session snapped. Esc zooms out to its parent, its
  zone and then every session; Alt+arrows, Alt+=/Alt+-, Alt+0, `/` and Alt+V
  navigate (see [Input](#input)).
* **Rebinding.** Every key is rebindable under
  `[tui.keybindings.scopes."atlas.plane"]`, `[...."atlas.panel"]` and
  `[...."atlas.dock"]`, using the same action ids as the defaults (for example
  `atlas.quit` or `atlas.plane.fit`).
* **Another protocol.** When the targeted Bcode speaks another IPC protocol
  version than Atlas, Atlas names both versions and starts nothing; update Bcode
  or pass `--bcode` to a matching build.
* **History.** Atlas attaches to a bounded window and loads older pages as you
  scroll toward its top. While you follow the tail, it trims the oldest turns
  again.

## Open risks

* **Inline slots inside a scrolling transcript.** A child's position depends on the parent's scroll and width. Mitigations: anchor the scroll during flights, lift on snap, and use the gallery policy as a fallback.
* **Wheel conflict.** Over live panels the wheel can mean either scroll or zoom. The planned split (wheel scrolls inside, Ctrl+wheel always zooms) needs real-use validation.
* **Terminal mouse fidelity.** Some terminals do not report modifiers on wheel events. Keyboard zoom chords must therefore be first-class.
* **Daemon budgets before M5.** Until the multiplexed contracts land, very large visible sets degrade to activity and glance tiers sooner.
