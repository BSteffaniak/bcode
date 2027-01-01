# HTML Pages: Agent-Authored HTML Everywhere

Status: phases 1 (guide fixes), 2 (`bmux_html` engine and view, in BMUX), 3 (Bcode pages), 4
(HTML guides), 5 (JavaScript: the engine in BMUX, its wiring in Bcode), 6 (plugin page
surfaces) and 7 (`bcode web` frames and guide parity) are implemented. See [Pages](pages.md) for the user and developer guide,
[Guided Review](code-review-guide.md#html-sections) for HTML guide sections, and the status
sections below for how the implementation differs from this plan.

Guided reviews have since moved to agent-authored pages: a guide is an ordinary agent task that
writes pages linking code with plain hyperlinks, which Bcode resolves against the review. See
[Agent-Authored Guides](agent-authored-guides.md); the HTML guide sections below remain the
`pipeline` mode.

Agents can produce HTML (structure, CSS, SVG, images, tables, and optionally JavaScript).
Bcode renders it in the transcript, in review guides, in arbitrary plugin UI regions, and in
a real browser. In the terminal, text and layout render as native cells: selectable,
theme-aware, and usable over SSH. Graphics render as terminal images. A browser view always
gives full fidelity.

The engine has changed since this plan: pages run on BMUX's owned `native` engine instead of the
Blitz pieces, and their scripts on its owned `bmux_js` engine instead of QuickJS. The decisions,
seams and spike results below describe the engines as first planned; the seams are what made both
replacements possible.

The first consumer is the guided review. It should teach what a PR or stack does (diagrams,
before/after, layer maps, tables), and it must never stop short because of an arbitrary limit.

## Decisions

| Topic | Decision |
|---|---|
| Terminal fidelity | Hybrid. Text, boxes, tables and colors render as native cells. Inline SVG, canvas and images are rasterized to kitty/sixel/iTerm images, with alt text where graphics are unavailable. |
| Engine | Blitz pieces (html5ever DOM, Stylo cascade, Taffy block/flex/grid layout) with our own JavaScript bindings (QuickJS via rquickjs). Canvas2D is drawn on a CPU rasterizer. Nothing needs to be installed in a browser. |
| Encapsulation | Switchy-style generic interface: a facade crate of engine-neutral traits and wrapper types, a `_models` leaf, and backends as feature-gated modules (`blitz`, `quickjs`, `simulator`, and later our own `native`). No Blitz, Stylo, Taffy or QuickJS type appears outside its backend module. Any seam (DOM+style as a pair, layout, script, raster) can be replaced later by our own implementation without touching consumers. |
| JavaScript | Supported in both the TUI and the browser, on by default. It can be turned off per page, per surface or globally. Every page also renders with no JavaScript. |
| Authoring | All four paths: a page artifact tool, inline in messages, HTML guide sections, and plugin UI components. |
| Browser view | A localhost sandboxed origin served by the bcode server, plus a standalone `.html` export. Both are configurable, and the agent may choose either per page. `bcode web` embeds the served page. |
| Guide shape | Two templates. The default is *explainer first, then walk*. The other is *free-form HTML*. Both keep citations structured and linked into the review. |
| Guide budget | No token cap by default; a cap can be configured. Reaching a cap pauses the run so it can be resumed. A guide with missing areas is never marked complete. |

## Why the current guide fails

Evidence comes from the SA-16364 stack guide (7 layers) in `state-affairs-bill-tracking-api`:

* **Arbitrary cap.** The default `budget_tokens = 600_000` (`packages/code-review/src/guide/config.rs`)
  cancelled the last three layers: the Datacore routes, admin GraphQL and the admin UI. Those
  are where the story pays off. The version was still marked `complete`.
* **Inflated accounting.** The budget sums `cumulative_metered_tokens`, which counts every
  round's full input including cached tokens. Four parallel children spent 1.5M against an
  estimate of 280k, and output was only about 9k per child.
* **Late check.** `max_parallel = 4` launched four children before the budget was checked, so
  the cap only cancelled queued areas.
* **Wrong goal in the prompts.** The recipe asks for "one step per stop in the diff" and
  "keep sections short". Nothing asks for an overview, a mental model, before/after behavior or
  visuals, so guides narrate the diff line by line.
* **Markdown-only bodies.** There is no diagram, table or visual section type. Mermaid already
  renders in markdown, but no prompt suggests using it.
* **Bug.** Step children are stored in reverse order (`put_section` without `after` appears to
  prepend).

## Architecture

```
                 ┌───────────────────────────── bcode (portable) ──────────────────────────┐
 agent ──tool──▶ │ page plugin ─▶ page store (versioned, session/review-owned)             │
 message fence ─▶│ PageRef in session-view models (source + policy + fallback text)        │
 guide section ─▶│                                                                         │
                 └───────┬───────────────────────────────┬───────────────────────────┬─────┘
                         │ TUI boundary                  │ server                    │ web
                         ▼                               ▼                           ▼
          bmux_html facade: Dom/Style/Layout/Script/  /pages/<id> sandboxed origin   iframe
            Rasterizer traits; backends by feature       + standalone export          overlay
            (blitz | quickjs | vello | simulator | native later)
          bmux_html_view (cells+images, hit regions)
```

### BMUX: engine and view (generic)

These go upstream into BMUX: the HTML engine is a generic terminal text-layout capability (AGENTS
"BMUX TUI Layout"). Bcode adds only semantics and policy.

The engine follows the switchy library pattern (`switchy_http`, `switchy_database`):

* **`bmux_html` (facade).** This is the only crate consumers depend on. It defines generic traits
  for each seam of a web engine and wraps backend values in its own types, so the backend never
  shows in a signature.
* **`bmux_html_models` (leaf).** Plain data: `Viewport`, `PagePolicy`, `InputEvent`,
  `LayoutSnapshot`, `ComputedStyle` subset, `NodeId`, errors.
* **Backends.** These are modules inside the facade crate, each behind a Cargo feature with
  optional dependencies, so a build pulls in only the backends it enables. Each seam can be
  replaced independently.

| Seam (trait) | Responsibility | Initial backend (feature) | Future |
|---|---|---|---|
| `Dom` + `StyleEngine` (paired) | Tree, mutation, attributes, event dispatch (capture and bubble), `MutationObserver` records; cascade, computed style per node, CSSOM queries | `blitz` (blitz-dom, html5ever, Stylo) | `native` (replaces both together) |
| `LayoutEngine` | Computed styles to boxes on the cell grid, hit testing, scroll geometry | `blitz` (Taffy plus the cell font) | `native` |
| `ScriptEngine` | Runs JS against **any** `Dom + StyleEngine + LayoutEngine` through the facade traits; timers; the `bcode` bridge | `quickjs` (rquickjs, quickjs-ng) | `native`, or another engine |
| `Rasterizer` | SVG, Canvas2D and image islands to pixels | `resvg` for SVG, `vello_cpu` for Canvas2D | — |
| all seams | Deterministic, in-memory backend: fixed-metric layout, recorded DOM operations, no JS | `simulator` | — |

* **The facade API composes the seams:**
  * `HtmlEngine::load(source, base, PagePolicy) -> Document`
  * `Document::layout(Viewport { cols, rows, cell_px }) -> LayoutSnapshot`
  * `Document::dispatch(InputEvent)` (input events are in document coordinates)
  * `Document::tick(now) -> Dirty`
  * `Document::hit_test`, `Document::find`, `Document::scroll_to_anchor`
* **`LayoutSnapshot` contains:**
  * boxes with cell rects, a computed style subset (colors, borders, weight, italic, underline,
    decoration, visibility, overflow, z-order), and text runs with source offsets;
  * *raster islands* (SVG, canvas, img, and anything that needs pixels), each with a pixel buffer
    or a lazy raster request;
  * link and action regions, and focusables.

  Inline SVG and canvas are always islands.
* **JS bindings are written once, against the traits.** The QuickJS backend implements
  `ScriptEngine` by calling `Dom`, `StyleEngine` and `LayoutEngine` through the facade. It never
  calls blitz-dom directly. Replacing Blitz with our own DOM or layout later leaves the script
  bindings unchanged, and replacing QuickJS leaves the DOM unchanged.
* **Seams the initial backend shares.** Blitz bundles DOM, Stylo and Taffy, so the `blitz`
  feature implements three seams in one module.
  * **Dom and StyleEngine are an inseparable pair.** Stylo's DOM traits are implemented on blitz's
    own node type, so Stylo cannot cascade over a generic `Dom`. The spike confirmed this.
  * **Layout and script stay independently swappable.** A `native` layout can replace Taffy while
    Blitz keeps the DOM and style, as long as the traits exchange only facade types (`NodeId`,
    `ComputedStyle`, models).
  * Adapters for Blitz internals live in the backend module, never in the traits.
* **The simulator is the test backend.** Consumers (`bmux_html_view`, bcode pages, guides) test
  against it, so their tests don't depend on Blitz behavior or build time. A shared conformance
  suite runs against every backend, which is how a future `native` backend proves parity.
* **Feature sets.** No-JS builds enable `blitz` plus the rasterizer feature. JS builds add
  `quickjs`. Consumers choose features. They never name a backend type.

Backend specifics (`blitz`, `quickjs`, rasterizers):

  * **Cell-grid layout.** Taffy lays out in pixel units on a virtual monospace grid (`cell_px`).
    Blitz has no measurement trait; text goes through parley via `DocumentConfig::font_ctx`.
    * **Cell font.** The backend generates a synthetic font at runtime from `bmux_cell_geometry`
      widths, so parley measures every grapheme in whole cells (0, 1 or 2) and never by byte or
      char count. A format-13 cmap gives each character its width. A format-14 table widens VS16
      sequences. GSUB ligatures fold emoji ZWJ sequences, skin tones and flags into one wide glyph.
    * **Forced metrics.** A user-agent stylesheet with `!important` forces font size, line height
      and border widths, which beats page `!important`. Every font size occupies one row, so
      headings and emphasis become styling, not glyph size. The spike measured 0 mismatches
      against BMUX `display_width` across CJK, emoji and combining marks.
    * **Snapping.** Author lengths that aren't whole cells are normalized (rounded per edge,
      consistently), which avoids ±1-cell jitter.
    * **Borders and markers.** Borders map to box-drawing characters. Collapsed table borders
      (which Blitz places in grid gaps) are painted from the gap geometry. List markers are
      painted by the view from the marker box.
    * **Radius and shadow** degrade explicitly: rounded corners where 1-cell borders exist.
    * **Complex scripts.** Enable Blitz's `complex-scripts` feature for dictionary segmentation
      (Thai and similar).
    * **Upstream.** Propose a text-measurer hook to Blitz so the cell font becomes an explicit
      API instead of a font trick.
  * **Threading.** Blitz's `BaseDocument` is not `Send`. Each worker thread creates its own
    document and JS runtime and is driven by messages.
  * **GC policy.** Blitz node ids are versioned, so stale handles never alias a new node.
    * JS wrappers live in a weak cache. A `FinalizationRegistry` calls `Dom::release`, which frees
      detached subtrees.
    * Listeners are stored on the wrapper, so node↔closure cycles stay inside QuickJS's cycle
      collector.
    * Only connected nodes with listeners are pinned. Pinning every listened node leaked in the
      spike.
  * **Truthful layout APIs.** `getBoundingClientRect`, `offsetWidth`, `getComputedStyle` and
    `ResizeObserver` report the cell-grid layout in pixels, so script-driven layout matches what
    is painted.
  * **JS bindings.** They cover:
    * the DOM tree, events (capture and bubble) and the CSSOM subset;
    * timers and `requestAnimationFrame` (driven by `tick`);
    * `MutationObserver` and `ResizeObserver`;
    * `fetch` (denied by default; policy-gated);
    * Canvas2D (drawn on `vello_cpu`, painted as an island);
    * `getBBox` and `getComputedTextLength` from real font metrics;
    * an `Intl` subset (quickjs-ng has none) and `structuredClone`;
    * `localStorage` (per page, in memory or persisted under the page store);
    * a `bcode` bridge object (see Bridge).
  * **Text agreement.** Canvas `measureText`, SVG metrics and the rasterizer share one font
    source. Otherwise labels clip, as Chart.js axes did in the spike. Fonts load lazily or are
    bundled: loading system fonts took about 1 s.
  * **Large libraries.** Compiled bytecode is cached per bundle hash (Mermaid takes about 3.6 s
    just to evaluate). The CPU interrupt budget applies per tick, not as a runtime-wide deadline.
  * **Mermaid** is not run as JavaScript: the page engine draws `<pre class="mermaid">` blocks,
    `<bc-diagram>` and markdown fences in guides and the transcript natively with
    `bmux_mermaid`, offline, before a page loads (`bcode_page_engine::diagrams`), as SVG with
    graphics and as box-drawing text without.
  * **Isolation.** Each document runs on its own worker thread. QuickJS has a memory limit and an
    interrupt handler for CPU time. A crash or panic is caught and reported as an error snapshot,
    with the static render as fallback. There is no filesystem or process access.
    The limits are configurable resource bounds (memory, CPU per tick, island pixels), not
    content caps.
* **`bmux_html_view` (component in `tui-components`, or its own package if large).** Paints a
  `LayoutSnapshot` into a BMUX `PaintCx`.
  * **Geometry.** Painting, clipping, hit regions and scrolling all come from the same snapshot,
    so there is no independent geometry.
  * **Interaction.** Focus and tab order come from the snapshot's focusables.
  * **Images.** Islands are placed through `bmux_image`. Without graphics, an island shows alt
    text or `<figcaption>`, or a labelled box offering "open in browser".
  * **Virtualization.** Snapshots are row-banded, so a long page in the transcript paints only
    visible bands. Off-screen documents are suspended (`tick` is not driven).
  * Must meet AGENTS layout tests: zero and tiny widths, CJK, emoji, combining marks, resize,
    and agreement between clipping, selection and hit regions.

`hyperchad_renderer_bmux` is not used. Its parser drops unknown tags along with their subtrees and
panics on malformed attributes, and it has no CSS support. The existing `bmux_markdown` `html`
(GitHub subset) path stays for HTML embedded in markdown. A later phase may route block-level
HTML in markdown through `bmux_html` when a page policy allows it.

### Bcode: pages (portable domain)

* **`packages/page/models`** (leaf). Contains:
  * `PageId`, `PageVersion`, `PageSource { html, assets }` (assets are content-addressed blobs:
    images, fonts and data files referenced by relative URL);
  * `PagePolicy { js: On|Off, network: Deny|Allow(hosts), storage, open: Inline|Panel|Browser|File }`;
  * `PageOwner` (a session turn, a review guide section or a plugin surface);
  * `fallback_text` (the renderer-neutral fallback required by "plugin presentation retains a
    generic fallback").
  * No engine or BMUX types.
* **`packages/page`.** Contains the store (versioned, owned by its session or review, and
  persisted as explicit durable content, not implicitly), sanitization policy (strip `<base>` and
  disallowed URL schemes, rewrite asset URLs to the page origin), the asset size policy, and export
  (a single self-contained `.html` with inlined assets).
* **`plugins/page-plugin`** (bundled, disableable). Provides:
  * the tools `page_create`, `page_update` (full replace or patch by element id) and `page_open`
    (panel, browser or file, at the agent's discretion within config);
  * the TUI visual adapter that renders a `ToolArtifact` with schema `bcode.page` through
    `bmux_html_view`;
  * the portable adapter used by `bcode web`.

  Disabling the plugin removes the tools and leaves every page showing its fallback text.
* **Inline in messages.** A fenced block with the info string `page` (for example
  ```` ```page ````) renders as an inline page. Plain ```` ```html ```` stays a code sample, so
  existing behavior is unchanged. When the message finishes streaming, the block is promoted into
  a stored page, so it gets versions, export and "open in browser".
* **Session view.** `ToolResultView::Artifact` already carries the page through the existing
  artifact path. Inline message pages become a `PageRef` segment in the assistant message view
  model. Renderers adapt it: the TUI uses `bmux_html_view`, and web uses an iframe.
* **Transcript.** A page block reserves rows from its last snapshot height. It lays out
  asynchronously off the draw path (the same pattern as `VisualSlot` for images and Mermaid).
  Height changes re-anchor through stable content identity. A key or click focuses the page.
  Once focused, keys go to the document and `esc` returns. `o` opens it in the browser, `p` in a
  panel.
* **Plugin UI components.** Plugins mount a page into any plugin surface region through a new
  surface kind in the frontend contract (`tui-frontend`: `PluginTuiSurface::page_surface`),
  rendered by the host with `bmux_html_view`. Plugins can then build panels, docks and overlays in
  HTML without writing native TUI code.

### Bridge (`bcode` object and `bc-*` elements)

These are the same in the TUI engine and the browser. In the browser, a shim asks the host around the
page's frame.

* **Elements.** `bc-cite` (a review citation, with `ref` or `file`/`lines`/`side`), `bc-file`
  (a file and line link), `bc-diff` (a live diff excerpt rendered by the host), and `bc-thread`
  (a review comment thread). These resolve against the owning context, and unresolved ones render
  as their text.
* **Links.** `bcode://` link targets map to host actions such as opening a file, jumping to a diff
  line, focusing a guide section or starting a draft comment.
* **API.** `bcode.send(value)` proposes a message to the owning session (forms). Only the reader sends
  it. Through this, a page can ask the user questions with rich UI.
* **Authorization.** Bridge actions go through the same permission policy as the equivalent host
  action. Presentation never authorizes anything.

### Browser view

* **Served pages.** The bcode server serves `/<page-origin>/pages/<id>/<version>/` on localhost.
  Each page has its own origin (a per-page subdomain of `localhost`, or a separate port), with a
  strict CSP that matches the page's `PagePolicy`. JS runs only when the policy allows it, and
  loads and requests reach only the hosts the page's policy allows. A host page with its own origin and
  token holds the page in a sandboxed frame, which cannot leave the page. The URL carries a capability
  token. [Pages](pages.md#browser-view) says what a policy does not cover.
  Content updates live over SSE when the page changes.
* **Export.** `page export` writes a self-contained file.
* **Choosing the view.** Config sets defaults (`[page] browser = "server" | "file"` and
  `open_default`). `page_open` lets the agent choose per page within those settings.
* **`bcode web`.** A DOM iframe overlay is positioned over the canvas region the page occupies.

## Configuration

```toml
[page]
js = "on"                 # on | off: global default, opt-out
network = "deny"          # deny | allow, with an optional host allowlist
browser = "server"        # server | file
open_default = "inline"   # inline | panel | browser | file
[page.limits]             # resource bounds, not content caps
memory_mb = 256
cpu_ms_per_tick = 50
island_max_px = 4_194_304
```

## Guided review changes

1. **No default budget.** Change `budget_tokens` to `Option`, defaulting to none.
   * **Accounting.** Count uncached input, cached input and output separately, and show cost.
     If a cap is configured, check it in terms of uncached input plus output (or cost), before
     each child round rather than only between areas.
   * **Reaching a cap pauses.** The pause keeps queued areas and offers Resume. It never cancels
     areas and never marks the run `complete`.
   * **Status.** A version with missing areas is `incomplete`, and the UI says so on the card and
     panel.
   * **Estimates.** Calibrate the plan estimate from recorded runs: per-round input growth times
     the expected number of rounds. Show it before starting, as today's confirmation does.
2. **Explainer-first template (default).** These sections are required, each cited:
   * *What this does*: user-visible behavior, one paragraph;
   * *Before → after*: a diagram or table of behavior;
   * *How it works*: an architecture or data-flow diagram over the real components;
   * *Layer map*, for stacks: what each PR adds and how they depend on each other;
   * *Key concepts*: a glossary of new types and terms;
   * *Walkthrough*: the existing reading order (cited stops in the diff, in the correct order).
   * *Adaptive sections* stay as they are.

   The prompts are rewritten around teaching (a mental model first, then evidence). Every stack
   guide must cover every layer: synthesis may not proceed with layers missing unless the user
   chooses to.
3. **HTML section bodies.** Add a `body_format: markdown | html` to `Section`.
   * **Citations in HTML.** HTML bodies use `<bc-cite ref="c3">` (or inline `file`/`lines`). At write
     time they are extracted into the structured `citations` map and checked by the existing
     verifier, so badges, diff gutter marks, freshness and "verified" all keep working.
   * **Rendering.** The panel renders HTML bodies with `bmux_html_view`. Clicking a citation drives
     the diff exactly as markdown badges do.
4. **Free-form template.** The guide is one HTML page, stored as a single `page` section. The
   structure comes from `bc-section` elements, whose ids become outline entries for the panel
   outline and stepping. Citations work the same way as in item 3. Stale detection maps
   citations to sections through the enclosing `bc-section`.
5. **Fix the order in which `put_section` stores children.**
6. **Docs.** Update `docs/code-review-guide.md` ("Bounded" principle, Content, templates) when
   this lands.

## Phases

| # | Phase | Depends on | Outcome |
|---|---|---|---|
| 0 | **Engine spike** (throwaway branch) | — | Answers four questions with numbers: Can Blitz text measurement be replaced by cell widths? Can rquickjs bind to the Blitz DOM (ownership and GC)? What do Chart.js, D3 and Mermaid need? What are the build time and binary size deltas (feature-gated)? Go/no-go and rasterizer choice. |
| 1 | **Guide fixes, no HTML** | — | No default budget, pause and resume, honest status, split accounting, order bug fixed, explainer-first prompts that use Mermaid and tables, which already render. Ships immediately. |
| 2 | **`bmux_html` facade + `simulator` + `blitz` static** | 0 | Seam traits, models and a conformance suite run against every backend. HTML+CSS → cell snapshot, SVG/img islands, `bmux_html_view` with tests. No JS. |
| 3 | **Bcode pages** | 2 | Models, store, page plugin tools, transcript blocks, ```` ```page ```` fences, server origin, export, panel. |
| 4 | **HTML guides** | 1, 3 | `body_format`, `bc-cite` extraction, free-form template, panel rendering. |
| 5 | **JavaScript** | 2 | QuickJS bindings, events, timers, Canvas2D, input forwarding, bridge API, sandbox limits. Conformance corpus: Chart.js, D3, Mermaid, hand-written interactive pages. |
| 6 | **Plugin page surfaces** | 3 | Frontend contract v5 `PageSurface`. |
| 7 | **`bcode web` iframe overlay + polish** | 3 | Browser parity and an end-to-end PTY run against a real guide. |

Phases 1 and 0 can run in parallel. Phase 1 alone fixes the "incomplete" complaint.

## Phase 0 results (2026-12-07)

The throwaway spike lives in the session scratchpad, not the repository.

| Seam | Verdict | Evidence |
|---|---|---|
| Cell-grid layout (Blitz) | Go, no fork | Flex, grid, table, nested borders, CJK, emoji and combining marks laid out at 80 and 40 columns, with 0 width mismatches against BMUX. |
| JS over the generic DOM | Go | rquickjs bound only to `dyn` traits using `u32` ids. Capture, target and bubble phases dispatched correctly. `getBoundingClientRect` equals the painted rect. The GC policy freed all 4000 detached nodes. |
| Chart.js 4.4.1 | Works | Animated and responsive. Needed `Intl.NumberFormat`, `ResizeObserver`, `MutationObserver`, about 25 Canvas2D methods and 8 properties. |
| D3 7.9 | Works | Axes and transitions. Needed `compareDocumentPosition` and `getComputedTextLength`. |
| Mermaid 10.9.1 | Partial | Runs, but nodes are zero-size because `foreignObject` HTML layout is missing. |
| Rasterizer | resvg + vello_cpu | vello_cpu took 11.9 vs 15.3 ms per Chart.js frame, with native glyph runs and clip layers; output was identical to tiny-skia. |

* **Build cost**, measured on a heavily loaded machine (clean, release, stripped):
  * static engine: +12.7 MB binary and about 7 CPU-minutes;
  * adding QuickJS: +1.7 MB and about 11 CPU-seconds.
  * Stylo's `style` crate dominates.
* **Toolchain:** python3 (Stylo build script), a C compiler (quickjs-ng), MSRV 1.91.
* **Versions:** blitz 0.3.0-beta.6 pins stylo 0.24 and parley 0.13. Pin exact versions.
* **The engine stays feature-gated.** Builds that don't enable `page` rendering pay nothing.

## Phase 3 status

Implemented: `bcode_page_models`, `bcode_page` (fences, sanitization, CSP, export, store), the
bundled `bcode.page` plugin (`page_create`, `page_update`, `page_open`, the browser view and the
TUI adapter), message segments in session view, page blocks in the transcript, the page panel,
`bcode page export`, and `[page]` configuration. Deviations from the plan above:

* **Rich rendering of tool artifacts is host-painted.** Native plugin visual adapters return
  rows, which cannot carry a laid-out page or its images. The adapter contract gained
  `PluginTuiVisualAdapter::page`: the page plugin's adapter renders the header rows and returns
  the page, and the host lays it out and paints it with `bmux_html_view` (the same page block as
  inline fences). The rows stay the renderer-neutral fallback; disabling the plugin leaves the
  generic artifact fallback (title and fallback text). An adapter of an installed frontend
  embeds them the same way (`tui-frontend/v10`).
* **The browser view is served by the page plugin inside the daemon**, not by the server crate:
  one loopback listener per page (a per-port origin), a capability token in the path, `Host`
  checks against DNS rebinding, CSP from the page policy, SSE live update (admitted by script
  hash while page scripts are off). The TUI asks the plugin through the `page/v1` service and falls back to a file
  export when the plugin is disabled or `[page] browser = "file"`.
* **Fence promotion runs in the page plugin.** The server feeds each completed assistant message
  with fences to the plugin (`observe-message` on `page/v1`) off the publishing path; the
  plugin writes the session's page store (idempotent), fetches what `[page.sources]` allows and
  reports each fence's resource state. The server records it as a `page_resources_resolved`
  event (storage feature `page_resources_resolved`, `compat`) and routes waiting URLs through a
  permission request owned by the fence (`PermissionOwner::Page`, storage feature
  `permission_request_owner`, `write_incompat`; the tool call id is empty). The authoring
  agent's policy decides first; a decision goes back to the plugin
  (`resolve_fence_resources`), which stores a new version. Session-view projects the events
  into `SessionViewSnapshot::page_resources`, and fence segments show the fetched version.
  Fence pages reference their libraries by digest like `page_create` pages; with no tool
  artifact to serve them, their `library_artifact` is the session's page store
  (`bcode.page.store`), whose artifact range reads the server routes to the plugin
  (`read_library_range`). A newer request of the same fence settles older waiting ones as
  superseded, and a `page_resources_resolved` event with nothing waiting settles them as no
  longer needed (`PermissionView::settlement`), so replay alone gives every frontend the same
  truthful row. Promoted fence pages use the default policy; configuration narrows it where
  pages are rendered or served.
* **Artifacts carry the renderable page.** `PageRef.html` is the sanitized page with assets
  inlined, bounded at 1 MiB (a session-content resource bound; the store keeps everything).
  Larger pages show fallback text and open in the browser. Libraries (fetched scripts and
  stylesheets) are not inlined: `PageRef.libraries` names them by digest and the page
  artifact serves each one as an artifact reference (`page-library/<sha256>`) over the
  shared stored copy. Terminal hosts read them through the daemon's bounded artifact ranges
  (`bcode_page_engine::libraries`), verify them, cache them for the process within a memory
  budget and load them before the page, off the draw path; the browser view, `bcode web`
  frames and exports inline them.
* **`bcode page export`** reads the page from the session's recent history (tool artifacts and
  fences) through the bounded history API rather than from the store, so the CLI uses no
  private persistence paths.
* **Panel** shows the inline block's accepted layout (the same width) over the transcript; it
  does not lay the page out again at the panel width.
* **`bcode://` links**: `bcode://open?file=<path>` opens the file (confined to the working
  directory) through the platform opener; line targets and other host actions wait for the
  bridge (phase 4 and later). Other links are inert.
* **Not yet:** pages inside lists or quotes stay code blocks.

## Phase 5 and 6 status

Implemented in Bcode: scripts run in terminal pages (`bmux_html` `bmux_js` and `canvas`), mapped
from the page policy and `[page]` (`js`, network, `[page.limits]` memory, CPU per turn and island
pixels); focused pages (inline blocks and the panel) receive pointer input, keys, `tab` focus moves and
paste; visible scripted pages tick from their `next_wake`; changed documents are laid out again
and their canvas islands rasterized; the `bcode` bridge, form submissions, script navigation,
console and `localStorage` are wired; the browser view gets the same `window.bcode.send`; plugin
surfaces mount pages and visual adapters embed them, bundled and installed (`tui-frontend`). Deviations from the plan above:

* **One live job at a time.** Input and ticks for terminal pages run as one bounded job outside
  drawing (dispatch, tick, drain activations, lay out what changed); the next job starts when it
  finishes. Ticks are at most about 30 a second and only for visible scripted pages.
* **The bridge proposes; the reader sends.** `bcode.send(value)` and unhandled form submissions
  become the text of a user message (`[page <id> sent]` / `form submitted`) that the host shows outside
  the page. A page's content may come from anywhere and a message steers an agent with tools, so no
  page can submit one: the terminal fills an empty composer without submitting, `bcode web` shows a
  panel, and a draft is never replaced. Activations scripts request on their own are dropped with a
  notice, which only limits noise. A served page asks its host page, whose posts are token- and
  origin-checked, bounded and queued for the session that owns the page. A terminal showing that
  session polls them (`take-messages` on `page/v1`) and shows them the same way.
* **Persisted `localStorage`** is written by the terminal under the session's page store
  (`pages/storage/<page-id>.json`) for pages whose policy asks for it, like clipboard images
  pasted into a session; memory storage lives as long as the document.
* **No network from the terminal at runtime; resources are fetched at write time.** The
  terminal installs no network resolver for transcript pages, whatever the network policy.
  External scripts, stylesheets, images and media a page references by absolute `https` URL are
  fetched once when `page_create` / `page_update` writes it, after the `[page.sources]` policy
  and the tool approval allow them (preparation reports them as web operations), and stored as
  page assets, so the stored page is self-contained everywhere
  ([Pages](pages.md#external-resources)). `bcode open` ([Opening HTML](open.md)) reuses the same
  discovery, source policy and fetcher for the pages a user opens directly, and is the only
  host that lets a page reach its own origin at runtime.
* **CPU bound per script turn.** `[page.limits] cpu_ms_per_tick` bounds one script turn (one
  script element, timer, animation frame or event's listeners), and evaluating a library is one
  turn, so its default is 10 s (the engine default) rather than 50 ms: Chart.js and D3 take
  longer than 50 ms to evaluate the first time.
* **Input coverage.** Pointer presses, drags and releases (`bmux_html_view::pointer_input`), keys
  with DOM key values, `tab` focus moves and paste are forwarded; a press and release on the same
  element click it in the engine. Transcript pages also get hover moves and wheel notches (the
  wheel still scrolls the transcript); plugin surfaces and guide sections forward presses,
  drags, releases and (surfaces) the wheel. A press on a page's control or link owns its gesture;
  elsewhere a drag also selects transcript text.
* **Page surfaces lay out synchronously.** The surface wrapper lays the page out when the region's
  width or the page changes, during measurement, and dispatches input on the input path (each
  bounded by the script turn limit); transcript pages stay asynchronous.
* **Frontend contract v5 replaces v4.** Version 5 only adds the optional page on a projection and
  the `PageMessage` request; every version 4 operation keeps its meaning and a projection without
  a page is a version 4 projection. As with earlier versions, the contract identity names the
  version and peers of other versions are rejected explicitly rather than reinterpreted.

## Phase 4 status

Implemented: `Section.body_format` (markdown by default; unknown formats kept and shown as text),
`bc-cite` / `bc-file` / `bc-section` in HTML bodies, the `page` template, panel rendering, HTML
sections in markdown export, and "Guide: Open in browser". Deviations and notes:

* **Bridge elements are extracted with the page tokenizer.** `bcode_page::html::rewrite_bridge`
  is a visitor of the same tokenizer rewrite engine as the sanitizer; it closes every bridge
  element exactly once. `bcode_code_review::guide::html` resolves citations at write time
  (checked with the operation's other inline citations by the existing verifier) and renders
  stored bodies for the panel (`bcode://cite?id=` and `bcode://open?file=&line=` links) and for
  a whole-guide page (anchors to the citation list).
* **Parts are stored, not parsed on read.** `<bc-section>` elements become `Section.parts` (id,
  title, citations) at write time, so the outline, stale detection (`s1#part` entries),
  coverage and reviewed fingerprints never parse HTML.
* **The panel runs bodies on the shared page engine.** `bcode_page_engine` holds the page
  worker, the engine hooks and live scheduling that the transcript, guide sections and plugin
  page surfaces all use, so the review app shares them without depending on the TUI host
  crate. Layouts and live jobs run on the review host's blocking tasks and renderings are
  cached per section content, width and color scheme.
* **Engine selection.** The review app's `html-pages` feature enables the owned `native` engine
  with scripts on `bmux_js`; `bcode`'s `html-pages` feature turns it on through the bundled review
  plugin. `html-pages-quickjs` instead runs scripts on QuickJS, the fallback for one release
  ([Pages](pages.md)).
* **Not yet:** `bc-diff` / `bc-thread` elements (they render as their content).

## Phase 7 status

Implemented: guide sections with the transcript's page behavior (scripts under `[page]`,
input, ticks, terminal images where the terminal shows them, activations), citations in
transcript pages, the `bcode web` frames, and "Guide: Open in browser" honoring `[page] js`.
Deviations from the plan above:

* **One engine crate for every terminal host.** The page worker and live work moved from the
  TUI host into `bcode_page_engine`; hosts name their pages with their own keys (transcript
  unit and block, guide body layout, a plugin surface) instead of transcript units.
* **The review app presents images itself.** On terminals that show images it presents with
  BMUX's image presenter (directly to stdout, cells and images in one flush); elsewhere it keeps
  the asynchronous cell presenter and images show their alt text.
* **Guide activations.** A citation a section's script or link activates drives the diff, file
  and web links act like the panel's, and `bcode.send` / form submissions fill the empty
  input of the review assistant (the guide's writer), where the reviewer sends them.
* **Citations outside a review.** Pages shown outside a review render `bc-cite` and `bc-file`
  as `bcode://` links. In the transcript, a citation naming a file opens that file through the
  file-link opener; a citation naming only a guide citation id says it belongs to a review
  guide (the transcript holds no guide to resolve it against).
* **`bcode web` frames are measured by the browser.** A page block reserves the height its
  frame reports (at most 400 rows) and paints nothing under the frame; frames are sandboxed
  without same-origin access and their documents carry the page's Content Security Policy plus
  the height reporter and, with scripts on, the bridge. The client's `frame-src` and the removal of a
  frame that loads twice keep a frame on its page. What `bcode.send` proposes appears in a panel, from
  which the reader puts it into the empty composer; a draft is never replaced.

## Risks

* **Blitz is beta (0.3.0-beta).** The facade contains the risk, and any seam can move to a `native` backend. Pin the version, wrap
  only what is needed, and contribute fixes upstream.
* **DOM ↔ QuickJS binding is the largest new code.** Garbage-collection integration and the API
  surface are open-ended. Scope it with the conformance corpus, not the whole platform.
* **Cell-grid layout departs from browser layout.** Pages designed for pixels look different in
  the terminal. That is accepted, because the browser view is the fidelity path. The agent
  prompt guidance says "design for both" (prefer flex/grid and relative units).
* **Security.** JS on by default means agent-authored code runs locally. The mitigations are a
  sandboxed engine (no filesystem, network or process access), policy-gated bridge actions, and
  a per-page origin with CSP in the browser.
