# Pages

Agents can show HTML pages (HTML, CSS, inline SVG, images and JavaScript) in the transcript, in a
panel, in a plugin surface, in a browser or as a self-contained file. In the terminal, text,
boxes, tables and colors render as native cells and images and canvases render as terminal
images; the browser view has full fidelity. Scripts run in both. The design and its phases are in
[HTML rendering architecture](html-rendering-architecture.md).

## Writing pages

### Inline in a message

A fenced block whose info string starts with `page` renders as a page:

````markdown
```page id=summary title="Release summary"
<h1>Release 1.4</h1>
<table border=1><tr><th>Area</th><th>Change</th></tr>…</table>
```
````

* `id=` gives the page a stable id (letters, digits, `-`, `_`); without it the id is derived from
  the content (`inline-<hash>`). `title=` names it.
* Only fences at the top level of a message are pages; a fence inside a list, quote or
  footnote stays ordinary Markdown.
* A fence still being written streams: once its info line is complete, the page builds up
  while the model writes it (see [Streaming pages](#streaming-pages)). The page shown once the
  fence closes is a fresh load of the complete page.
* A plain ```` ```html ```` block is always a code sample.
* When the message completes, the page plugin promotes its pages into the session's page store.
  A later fence with the same `id=` and different content becomes the next version;
  `page_update` can update it too.
* **External resources.** Fences get the same resource pipeline as `page_create`
  ([External resources](#external-resources)): when the message completes, URLs `[page.sources]`
  allows are fetched, denied ones are recorded as not fetched, and the rest wait for the
  user's approval. The page shows at once without the waiting resources; its card shows one
  line, `⧉ Wants 2 external resources (cdn.jsdelivr.net) · a approve`.
  * The approval is a real permission request owned by the fence (not a tool call): the
    authoring agent's policy and remembered `web` rules decide first, and otherwise it waits in
    the normal queue and dialog with the same choices (approve once, always allow these URLs or
    hosts, deny). It never blocks or reopens the turn and adds no model turn; it outlives the
    turn that wrote the message.
  * After approval the resources are fetched, the page is stored as a new version with them
    and the fence re-renders in place (a canonical `page_resources_resolved` event carries the
    new rendering to every frontend).
  * What was fetched, what waits and what was denied is stored with the page version, so
    reopening the session neither asks nor fetches again. A daemon restart raises nothing on
    its own: the card keeps its line, and activating it (a click, or `a` on the message) asks
    again.
  * Fence pages get resources exactly as `page_create` pages do: fetched scripts and
    stylesheets are libraries stored once by digest and shared with every other page of the
    session (a later fence or page using the same URL renders without fetching or asking),
    bounded by `[page.limits] library_mb`, and large ones such as Chart.js render inline.
  * A request a newer one replaces (the card asked again) reads `superseded`, and one whose
    resources were decided another way reads `no longer needed`, in every frontend and after
    reopening. Fence requests are worded for the page (`This page wants to load 1 external
    resource from cdn.jsdelivr.net`), not as a tool request.

### When agents use pages

The page plugin adds a short section to every turn's system prompt telling the model how to write
`page` fences and when a page explains better than Markdown: diagrams, flows, state machines,
comparisons, data and charts, timelines, and walkthroughs of complex changes. Short answers,
simple edits and anything meant to be copied as text stay Markdown. The plugin's `guidance`
setting chooses how strongly:

```toml
[plugins.config."bcode.page"]
guidance = "proactive"   # default: use a page whenever a visual view beats prose
# guidance = "on_request" # describe pages, use them only when the user asks for a visual
# guidance = "off"        # add no guidance
```

No guidance is added when `[page] inline = false`, the `bcode.page` plugin is disabled, or the
session is a delegated child, whose replies go to its parent agent and not to a person. Managed
harnesses (Claude Code, Codex, Antigravity, OpenCode) receive the same guidance through
[`[harness.context]`](managed-external-sessions.md#bcode-context-for-native-agents).

### Page tools (`bcode.page` plugin)

| Tool | Does |
|---|---|
| `page_create` | Creates a page: `html`, optional `page_id`, `title`, `assets` (relative path → base64 and media type), `policy` (`js`, `network_hosts`, `storage`, `open`). |
| `page_update` | Publishes a new version of a page this session wrote: replace `html`, or `patch` one element by its `id` attribute (the element and its content are replaced). Open browser views update live. Pages belong to the session that wrote them; for another session's page (a parent's or a sub-agent's) the error says so and suggests `page_create` with the same `page_id`. |
| `page_open` | Shows a page `inline`, in a `panel`, in the `browser`, or as an exported `file`; without a `target`, where the page's `open` policy says. The place is decided before the call runs: browser and file ask for permission first, whichever of the two named them, and the question says where the page opens. |

Tool results carry a `bcode.page` artifact whose metadata is the renderable page reference
(sanitized, assets inlined) and a short, bounded model-visible confirmation with the page's
fallback text. Creating and updating pages writes only the session's page store; it needs
permission only to fetch external resources (below).

## Streaming pages

Pages build up while they are written, the way Markdown does: an inline `page` fence while the
reply streams, and the `html` argument of `page_create` / `page_update` while the tool call's
arguments stream. `[presentation.streaming.pages] live` chooses what shows meanwhile (`render`,
the default: the live page; `source`: the HTML as a code block; `hidden`: one
`Writing page Title… size` line), and `interval_ms` (default 50) is the least time between two
layouts of one streaming page. See [`tui-rendering.md`](tui-rendering.md#live-modes).

* **Nothing runs or loads while streaming.** A page still being written never runs its scripts,
  never resolves or fetches external resources, and asks for no approval; Mermaid blocks show as
  placeholders. Every partial source is sanitized first (an incomplete trailing tag is dropped,
  never emitted).
* **Convergence.** When the fence closes or the tool call completes, the page is loaded afresh
  from its complete HTML, with the scripts, resources and approvals a complete page gets. The
  streamed document is discarded; the last streamed snapshot stays on screen until the complete
  page is laid out.
* **One identity.** A streaming page keeps one place in the transcript from its first bytes to
  its final render (the message and fence ordinal, or the tool call), so updates replace each
  other in place and the reading position is kept.
* **Cut off.** A reply that ends inside a fence shows the static partial page with the note
  "The reply ended before this page was finished."; its scripts never run.
* **Tool calls.** A `page_update` patch streams its replacement element under an
  "Updating #id on page" line. The page tools keep the start of long arguments (the draft
  preview holds the first 128 KB); past that the card says "still writing" until the result
  arrives.
* **Cost.** A streaming page is re-parsed on every update and reconciled with the shown
  document, so styling and layout only revisit what changed; updates coalesce (latest wins) and
  run off the draw path.
* **Browser.** In the browser host a streaming page keeps one sandboxed frame that admits only a
  fixed bootstrap script (by its hash): updates are posted to it about every 100 ms and swapped
  in, and no script or inline handler in the streamed markup runs. The complete page then gets
  its normal frame; the streamed one stays until the new frame reports its height.

## External resources

`page_create` and `page_update` make pages self-contained: scripts, stylesheets, images and
media the HTML references by absolute `https` URL are fetched once, when the page is written,
stored as page assets (`pages/assets/<sha256>`, so a library used by many pages or versions is
stored once) and the stored HTML points at them (`ext/<hash>-<name>`). The page then renders
the same in the terminal, the browser view and exported files, and keeps working offline.
`<script src="https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js">` just works
after approval.

* **What counts.** `<script src>`, `<link rel=stylesheet|icon href>`, `<img src|srcset>`,
  `<source src|srcset>`, `<video src|poster>`, `<audio src>`, `<track src>`, SVG
  `<image href>`, and `url()` / `@import` in `<style>` elements and `style` attributes. Links
  (`<a href>`) and forms are navigation, not resources.
* **Reuse.** A URL the session's pages fetched before is reused from the page store (the
  `sources/` index), unless the element's `integrity` does not match the stored copy: it is
  neither fetched nor stored again, and reaches no network, so it is not asked about.
* **Approval.** Preparation lists the URLs as web operations of the tool call, so the normal
  tool approval and agent `web` permission rules decide: the approval shows every URL it will
  fetch and offers *approve once*, *always allow these URLs*, *always allow these hosts* and
  *deny*, in the terminal, `bcode web`, the HyperChad UI and the review app alike. The two
  *always* choices add `web` allow rules for the agent to the permission state
  (`https://cdn.jsdelivr.net/*` for a host): the surface names the chosen scope and the
  permission owner stores the rules the policy proposed for it before approving. Later pages
  that use only those URLs or hosts are written without asking. Denying the approval denies the tool call; the agent can retry
  without the external URLs. Page writes without external resources never ask.
* **`[page] sources`.** `allow`, `ask` and `deny` list hosts (`cdn.jsdelivr.net`,
  `*.example.com` for subdomains, `host:port`) or exact URLs. Allowed URLs are fetched without
  asking, denied ones are never fetched, everything else is asked about (the default). An
  exact URL outranks a host; at the same rank `deny` outranks `ask`, which outranks `allow`.
  A denied source is not fetched after a redirect either.
* **Safety rails.** `https` only (redirects included). At most 24 resources, 6 MiB per
  image or media resource, `[page.limits] library_mb` (12 MiB, at most 16) per script or
  stylesheet, 32 MiB per page, 20 seconds per request. A `GET` without cookies or
  credentials. When an element has an `integrity` attribute, the fetched bytes must match it
  (the strongest listed algorithm decides); the rewritten element drops `integrity` and
  `crossorigin`, since its asset was verified when stored.
* **Stylesheets.** What a fetched stylesheet references with `url()` or `@import` is inlined
  into it as `data:` URLs when it is on the stylesheet's own origin and `[page] sources` does
  not deny it, following `@import` two levels deep. References to other hosts (a Google
  Fonts stylesheet's font files on `fonts.gstatic.com`) are not fetched and are reported.
* **Reporting.** The tool result lists what was fetched and every URL that was not, with the
  reason (denied by `[page] sources`, not `https`, a failed request or error status, too
  large, too many resources, an integrity mismatch), so the agent can inline the resource or
  drop it.
* **Libraries.** Fetched scripts and stylesheets are libraries: the page carries a reference
  (`ext/<hash>-<name>` and the asset's digest), not the bytes, so pages that use the same
  library share one stored copy. The page artifact serves each library as an artifact
  reference (`page-library/<sha256>`, stored at `pages/assets/<sha256>`). The terminal reads a
  library through the daemon's bounded artifact ranges, verifies it against its digest, keeps
  it in a process-wide cache (64 MiB, least recently used out) and compiles it once per
  process (the script engine's bytecode cache is keyed by the exact source). Libraries load on
  the layout worker, never the draw path. `bcode web` frames, the browser view and exports
  carry them inline.
* **Limits.** The 1 MiB inline bound applies to the page's own HTML with its other assets
  (images, media) inlined: pages larger than that show their fallback text in the transcript
  and render in the browser view and exports. A library over `[page.limits] library_mb` is
  not fetched. The terminal runs classic scripts, not `type=module` scripts; use UMD builds.
* **Mermaid.** A `<pre class="mermaid">` block (or a `<bc-diagram type="mermaid">`) is drawn
  natively by `bmux_mermaid` before the page loads, offline, with no fetch, approval, page
  script or JS engine, in the terminal theme's colors (see [Styles and
  components](#styles-and-components)). Pages need no Mermaid library of their own.
* **Testing.** Debug builds also admit plain `http` to loopback hosts when
  `BCODE_PAGE_LOOPBACK_HTTP=1`, so end-to-end tests can serve resources locally. Release
  builds ignore it.

## Styles and components

* **Base stylesheet.** A page that brings no styles of its own (no `<style>`, stylesheet link
  or `style` attribute) is laid out in the terminal with Bcode's base stylesheet in the
  transcript theme's markdown colors (`bcode_page::style`): bordered tables with a header band,
  striped rows and top-aligned cells, links in the theme's link color, code on the code-block
  surface, styled lists, definition lists, quotes and headings. Its rules have no specificity
  (`:where(...)`), so an author's rule always wins. Guide sections always get it.
* **Components.** `bc-*` components expand to plain HTML the base stylesheet draws, in pages
  and guide sections alike: `<bc-flow>` (boxes and arrows), `<bc-before-after>`,
  `<bc-timeline>`, `<bc-stack-map>`, `<bc-callout>`, `<bc-impact>` and `<bc-diagram>`
  (`bcode_page::components`; see [Guided Review](code-review-guide.md#html-sections) for their
  markup).
* **Diagrams.** `<pre class="mermaid">` and `<div class="mermaid">` blocks are drawn natively
  (`bmux_mermaid`) on the layout worker, cached by source, theme and form: with graphics as
  SVG, without as box-drawing text colored per diagram role. The page's palette is the
  diagram theme; a diagram's own front matter or `%%{init}%%` directive overrides it. A
  diagram that cannot be drawn keeps its source, captioned with the reason.

## Scripts and the `bcode` bridge

Pages run JavaScript in the terminal and in the browser unless their policy (`js: off`) or the
configuration (`[page] js = "off"`) turns scripts off; every page also renders without them.
In the terminal BMUX's own JavaScript engine (`bmux_js`) runs DOM, events, timers, `requestAnimationFrame`, Canvas 2D
(drawn as a terminal image), `localStorage` and the `bcode` object, within `[page.limits]`.

* **External scripts.** Scripts referenced by URL are fetched into the page when it is
  written ([External resources](#external-resources)); the terminal itself never fetches at
  runtime. `fetch()` and `XMLHttpRequest` from page scripts are off in the terminal and limited
  to the page's `network_hosts` in the browser view.
* **`window.bcode.send(value)`** proposes a message to the conversation. A page never sends one:
  the host shows the proposed text outside the page, labelled `[page <id> sent]`, and the reader
  sends, edits or discards it there.
  * In the terminal the text goes into the composer when that is empty and nobody has typed for a
    second. A draft is never touched; further messages wait until the composer is empty again.
  * `bcode web` shows it in a panel below the transcript, with *Put it into the composer* (only an
    empty one) and *Discard*.
  * A served page's message waits for a terminal that shows its session ([Browser view](#browser-view)).
  * A submitted `<form>` that no script handles proposes `[page <id> form submitted]` with its field
    names and values, in the terminal.
  * In a browser `send` answers a promise: `true` once the host took the proposal, `false` when it
    refused it. It does not tell whether the reader sent the message.
  * Calls without recent input of the user (timers, on load) are dropped, so that a page does not
    propose all the time. That limits noise; it is not what protects the session.
  * Messages are bounded (16 KiB each, a few per interaction), and characters a reader cannot see
    (control, bidirectional and tag characters) are left out.
* **Links and navigation** a user activates follow the link policy below; script navigation
  (`location.href = …`) is treated as a link only when the user's input caused it.
* **`localStorage`** lives as long as the page is shown, or, with `policy.storage = "persisted"`,
  under the session's page store (`pages/storage/<page-id>.json`, bounded by the storage limit).
* **Console output** goes to the debug log (`bcode_tui::page`), never to the terminal.
* **Time.** Visible scripted pages tick on their own timers and animation frames, at most about
  30 times a second; pages scrolled out of view are suspended.

## Reading pages in the terminal

* A page block reserves rows from its last laid-out height (or three rows before the first
  layout) and is laid out off the draw path; the transcript re-anchors when its height changes.
* Click a page (or press `tab` on a transcript-focused unit that holds one) to focus it. While
  focused: `tab` / `shift+tab` move through links, `enter` follows the focused link, `o` opens the
  page in a browser, `p` opens the panel, `esc` returns. Transcript scroll keys keep scrolling.
* **Interactive pages** (pages with scripts, buttons or form fields) take their input: mouse
  presses, drags and releases go to the element under the pointer (hit-tested on the painted
  layout; a press and release on the same element click it, and a pressed control takes focus),
  pointer moves hover and wheel notches reach the page (the wheel still scrolls the
  transcript), `tab` / `shift+tab` move the page's focus through links, buttons and fields, and
  every other key (letters, `enter`, `backspace`, arrows) and paste go to the page. A press on a
  control or link owns its gesture; a drag that starts on a page's plain text selects
  transcript text as usual.
* Range inputs paint as a track with a thumb; arrows, `home` and `end` step them, and a click or
  drag sets them, firing `input` and `change`.
  While a text field has focus, `o` and `p` type into it; `esc` always returns to the transcript,
  where `o` and `p` act on the focused unit again. Page up / page down keep scrolling.
* The panel takes the same input; its arrow and page keys scroll it.
* The panel shows the page over the transcript; arrow, page and home/end keys scroll it.
* Links: `http(s)` links open through the same safe opener as Markdown links.
  `bcode://open?file=<path>` opens a file under the working directory. A citation
  (`bcode://cite?…`, or a `<bc-cite file="…" lines="…">` element, which a page shown outside a
  review renders as that link) opens the cited file the same way; a citation that names only a
  guide citation id (`<bc-cite ref="c3">`) says it needs its review guide, since the transcript
  has no guide to resolve it against. `<bc-file path line>` elements are file links. Everything
  else is inert.
* The page follows the active theme's light or dark color scheme (`prefers-color-scheme`). A
  page that sets a background shows it; a page (or form control) that sets none is transparent
  and keeps the terminal theme's own colors.
* Without page rendering (`[page] inline = false`, a build without the `html-pages` feature, or a
  page too large to carry inline) a page shows its title and fallback text.

## What renders in the terminal

The terminal lays pages out on the cell grid (`bmux_html` with its owned `native` engine), so
every font is one row tall and every character one or two cells wide. A browser (`o`) shows a page
exactly; in the terminal each feature works, works degraded, or does not work, as listed
here. The entries are covered by behaviour tests in `bmux_html` (`tests/layout_policy.rs`,
`tests/conformance.rs`, `tests/scripts.rs`, `tests/libraries.rs`) and `bmux_html_view`.

**Works**

* Text: paragraphs, headings, `strong`/`b`, `em`/`i`, `u`, `s`/`del`, links, `br`,
  `text-transform`, `font-weight` (600 and up is bold), `font-style`, underline and
  line-through, `text-align`, colors (with `var()`, `calc()`, `clamp()`, `min()`),
  `white-space` (`pre`, `nowrap`, `pre-wrap`), `text-overflow: ellipsis` (`…` in the last
  cell), CJK and emoji at their terminal widths.
* Lists: `ul`/`ol` markers (disc, circle, square, string markers), nested lists, `start`,
  `reversed`, `value`, the `type` attribute, and the `decimal`, `decimal-leading-zero`,
  `lower`/`upper-alpha`, `lower`/`upper-roman` and `lower-greek` styles; `dl`.
* `<details>`/`<summary>`: the summary behind a `▸`/`▾` marker; a closed card shows only its
  summary; a click on the summary (or `enter` on a focused one) toggles `open` and fires
  `toggle`.
* Boxes: block, flex (`wrap`, `gap`, `justify-content`, `align-items`, `flex-direction`,
  `flex` ratios), grid (`repeat(auto-fit, minmax(…))`, fractions, spans, line placement,
  `grid-template-areas`), margins, padding and gaps rounded to whole cells, `position`
  relative and absolute.
* Borders: solid, dashed, dotted and double lines with per-edge colors. Edges 4px and thicker
  (`thick`, `.4em`) draw heavy lines (`━`, `┃`) that join thin edges with mixed corners (`┍`);
  corners with a radius are rounded (`╭`) where both edges are thin. A `fieldset` edge runs
  through its `legend`.
* Backgrounds: colors on boxes and inline text; translucent colors blend with the backgrounds
  beneath them, or with the terminal theme's background.
* Tables: header cells, `colspan`, `rowspan`, borders drawn as one joined grid, cell
  backgrounds and striping.
* `hr` as one line. A borderless filled box thinner than half a row (a `height: 1px` divider,
  a `6px` bar) takes a row and draws as a line in its color, heavy from 3px.
* Forms: text fields, placeholders, `textarea`, checkboxes and radios (`[x]`, `(•)`), range
  sliders, `select`, buttons. Labels toggle their control and `:checked` selectors follow, so
  CSS-only tabs and toggles work.
* `::before`/`::after` with string content and `attr()`.
* Images (PNG, JPEG, GIF first frame, SVG), inline `<svg>` and `<canvas>` (Canvas 2D) as
  terminal images; without graphics, alt text, the caption or a labelled box.
* Scripts: DOM changes, event handlers and listeners, timers, `requestAnimationFrame`,
  `localStorage`, Chart.js and D3. Mermaid diagrams (`<pre class="mermaid">`) are drawn
  natively, without scripts.
* `overflow: hidden`, `auto` and `scroll` clip a box's content, its own text included.
* `hidden`, `display: none` (form controls included) and `visibility: hidden`.

**Works degraded**

* Font sizes, `small`, `sub`/`sup`, `letter-spacing` and font families: one cell per
  character in the terminal's font; headings are styled, not larger.
* Gradient backgrounds: one color, the average of the stops.
* Faint translucent backgrounds (under half opacity) over an unknown terminal background are
  left out.
* A heavy edge's corners are square, even with a radius.
* Lengths round to whole cells, so nearby lengths (`.4em`, `.6em`) can land the same.
* Animations, transitions and `:hover`: the current state is painted.
* Scroll containers (`overflow: auto` with a height) clip without scrolling.
* `position: sticky` lays out in place; `fixed` is placed against the page's first screen and
  scrolls with it.
* `opacity` is ignored.

**Does not work**

* CSS counters (`counter()` in `content`), `quotes` (`open-quote`), and `::marker` content:
  generated text is limited to strings and `attr()`.
* Floats: floated boxes stack as blocks.
* Table `<caption>`.
* `<progress>` and `<meter>`.
* `outline`.
* Alt text of a broken image that has no size.
* Borders and padding on inline elements (a `span` badge): use `display: inline-block`.
* An element hidden with `display: none` between inline siblings, in a box that also holds
  blocks, breaks the line where it sits.

## Guide sections

HTML sections of a guided review ([Guided Review](code-review-guide.md#html-sections)) run on the
same page engine as transcript pages, in the review app's guide panel:

* Scripts run under `[page] js` and `[page.limits]`, like transcript pages. A section with
  scripts, buttons or form fields takes its input once clicked: presses, drags and releases,
  keys, `tab` /
  `shift+tab` focus moves and paste go to it, `esc` gives the keys back to the guide, and the
  section's scroll keys keep scrolling unless a text field has focus. Visible scripted sections
  tick on their own timers.
* Images, SVG and canvases draw as terminal images where the terminal shows them (the review app
  presents with the image presenter there); elsewhere they show their alt text or caption.
* What the reviewer's input activates acts like the panel: a citation shows its lines in the
  diff, a file link goes to the file, web links open in the browser, and `bcode.send` or a
  submitted form puts its message into the empty input of the review assistant, where the
  reviewer sends or deletes it. Activations a script requests on its own are dropped with a notice.
* `Guide: Open in browser` serves the whole guide with its scripts allowed as `[page] js` says.

## Pages attached to a review

A page the review assistant writes (or any session bound to a review) is attached to that
review as its guide ([Agent-Authored Guides](agent-authored-guides.md)): the review app records
the page with the heads it was written against, shows it in the guide panel with an outline from
its headings, and resolves its plain links (`src/a.rs#L40-L58`, `src/a.rs@<sha>#L40`,
`?side=old`, GitHub blob permalinks, `#69203`, `page:<id>#anchor`) into diff jumps, gutter
backlinks, freshness marks and a trust summary. Outside a review the same links stay ordinary
links.

## `bcode web`

`bcode web` has no terminal page engine. A page block reserves rows in the transcript and the
browser places a sandboxed `<iframe>` (scripts only as the page policy allows, no same-origin
access, no network beyond the policy) exactly over those rows, from the presented frame's
geometry, clipped to the transcript viewport. The frame reports its document height (a reporter
script of the host's) and the block reserves that many rows (at most 400), re-anchoring
like any other visual.

* What a page proposes with `bcode.send`, and the address of a web, `mailto:` or `tel:` link
  the reader clicks, appear in a panel outside the frame, one after the other
  ([above](#scripts-and-the-bcode-bridge)). A link there can be opened half a second after it appears.
* The client's own policy (`frame-src 'none'`) keeps a frame from navigating to an address, and a
  frame that loads a second time is removed.

## Browser view

`o` (and `page_open` with `browser`) serves the page from the page plugin inside the daemon:

* The browser opens a small host page, which shows the page in a sandboxed frame. Both have their own
  loopback listeners, so their own origins, and pages share no origin with each other. Pages belong
  to their session: two sessions' pages with the same id are two pages.
* The URLs carry 256-bit capability tokens (`/t/<token>/pages/<id>/<version>/`), one for the host page
  and another for the page, which never learns the first; requests without them, or with a `Host`
  other than the listener's loopback address, are refused.
* Responses carry a strict Content Security Policy derived from the page policy: the page's document
  loads only from the page origin, `data:` URLs and the allowed hosts, scripts run only when the page
  allows them, `fetch()`, `XMLHttpRequest` and the like reach only the page origin and the allowed
  hosts, and there are no frames, plugins, `<base>` or form submission. Pages update in place over
  Server-Sent Events when a new version is published. No page can register a service worker.
* The frame opens no windows and cannot navigate the tab, and the host page's `frame-src` keeps it on
  the page's origin. A page handles its forms with its own scripts; none is sent to an address. A web,
  `mailto:` or `tel:` link the reader clicks is shown by the host page, for the reader to open. What is
  shown stays until the reader closes it, and further links wait.
* `window.bcode.send(value)` asks the host page, which posts the message to its own
  `…/<version>/bridge`. Posts need the host page's token, the loopback `Host`, its `Origin` and a
  bounded JSON body.
* Messages queue (at most 32 per page) for the session that owns the page. A terminal showing
  that session collects them, once a second while one of its pages is served, and shows them to the
  reader like messages from pages in the terminal. Without such a terminal they wait until one opens
  the session, or the daemon stops. `bcode web` does not collect them. A page of no session (a review
  guide) cannot propose any.

What remains, here and in `bcode web`: a Content Security Policy does not cover every way to the
network. A page whose scripts run may still send data over WebRTC and in DNS lookups that browsers make ahead of time (the page
server asks them not to), and a link the reader opens carries whatever the page put into its address. Turn
scripts off (`[page] js = "off"`) for pages that must not reach the network at all.

With `[page] browser = "file"`, or when the page plugin is unavailable, `o` writes a
self-contained export to a private directory below the temporary one and opens it.

## Export

```sh
bcode page export <page-id> --session <session-id> [--output report.html]
```

Writes the newest rendering of the page found in the session's recent history as one
self-contained `.html` file with a Content Security Policy `<meta>` matching its policy. The file
holds the whole page: its head, its assets (also those in `srcset` and SVG images) as `data:`
URLs, and its `bc-*` components as plain HTML.

An exported file has no host around it. Its policy keeps it from loading or fetching from hosts
the policy does not allow, but with scripts on it does not keep a script from opening an address in the file's tab,
and so from sending what the page holds there; WebRTC and early DNS lookups are open as in the browser
view. With `js = "off"` only a link the reader clicks leaves the file. `bcode.send` does not exist in
exports.

## Configuration

```toml
[page]
inline = true            # render pages in the terminal; false shows fallback text
js = "on"                # on | off: off forbids page scripts everywhere
network = "deny"         # deny | allow
network_hosts = []       # with network = "allow": allowed hosts (empty allows every host)
browser = "server"       # server | file
open_default = "inline"  # inline | panel | browser | file

[page.sources]           # external resources fetched into pages when they are written
allow = []               # hosts or exact URLs fetched without asking
ask = []                 # asked about (also the default for unlisted URLs)
deny = []                # never fetched

[page.limits]            # resource bounds, not content caps
memory_mb = 256          # script heap of one page
cpu_ms_per_tick = 10000  # CPU time of one script turn (a script, timer, frame or event)
island_max_px = 4194304  # pixels one image, SVG or canvas island is drawn with
library_mb = 12          # largest fetched script or stylesheet (at most 16)
```

Configuration only narrows what a page asks for: a page that allows scripts still runs none when
`js = "off"`, and network hosts are intersected with `network_hosts`. `network` and
`network_hosts` govern runtime requests from the browser view; resources fetched into a page
when it is written follow `[page.sources]` and the tool approval.

## Storage and safety

* Pages are explicit durable content of their session, written only by page tools and by fence
  promotion, under the session's artifact directory:
  `pages/p/<page-id>/v<N>.json` (one record per version, never rewritten) and
  `pages/assets/<sha256>` (content-addressed assets), with `pages/sources/<sha256 of URL>.json`
  naming the asset an external resource was fetched into. Reads are bounded.
* Stored HTML is sanitized: `<base>` and refresh `<meta>` elements are removed, URL attributes
  with schemes other than `http`, `https`, `mailto`, `tel` and `bcode` (navigation) or `http`,
  `https`, `data` and `blob` (embedding) are dropped, and page-relative URLs are normalized under
  the page origin.
* The terminal engine installs no network resolver, so pages cannot reach the network from the
  terminal; scripts run in a sandboxed engine with no filesystem or process access, within the
  configured memory and CPU bounds. Presentation never authorizes anything.

## Pages in plugin surfaces

A plugin surface can mount a page in its region (a panel, dock, overlay or full-screen surface)
by returning it from `PluginTuiSurface::page_surface` (`tui-frontend/v10` carries it on the
projection for dynamic plugins). The host lays the page out at the region's width, paints it
with `bmux_html_view`, routes pointer presses, drags, releases and wheel notches, keys and
paste to it (`esc` still reaches the surface), and
ticks it while it has timers. What the page sends with `bcode.send` (or a submitted form) made by
the user's input goes to the surface's `page_message`, which decides what it means. The
surface's own rendering stays the renderer-neutral fallback: it shows where the host has no page
rendering or the page carries no renderable HTML. Plugin visual adapters embed pages after their
rows the same way (`PluginTuiVisualAdapter::page`).

## Disabling

Disable the plugin with `[plugins] disabled = ["bcode.page"]`. The page tools and the browser
view go away and page tool results show their generic fallback (title and fallback text).
Inline `page` fences are Markdown content and keep rendering unless `[page] inline = false`.

## For developers

* `bcode_page_models` (leaf): `PageId`, `PageVersion`, `PageSource`, `PagePolicy`, `PageOwner`,
  `PageRef`, the `bcode.page` artifact schema and the `page/v1` service contract (declared in `packages/page/models/bpdl/page.bpdl`, generated into `bcode_page_models::contract`; a page crosses it as its artifact metadata JSON).
* `bcode_page`: fence parsing, sanitization (html5ever tokenizer), CSP, export, the store, and
  `resources` (discovery, the source policy, bounded fetching, SRI, rewriting to assets; the
  HTTP fetcher is behind the `fetch` feature).
* `bcode_session_view::pages::message_segments`: the portable split of a message into Markdown
  and page segments that renderers adapt.
* `plugins/page-plugin`: tools, the local page server and the TUI adapter. A visual adapter
  embeds a page by returning it from `PluginTuiVisualAdapter::page`; the host lays it out and
  paints it with `bmux_html_view`.
* `bcode_page_engine`: how pages run in terminal hosts, shared by the transcript, guide
  sections and plugin page surfaces. `PageLayoutWorker` loads, lays out and rasterizes pages;
  `libraries` loads page libraries by digest (`LibraryReader`, with a daemon-client reader
  behind the `client` feature); its `live` module holds the engine hooks (bridge, console, storage), live jobs and the
  `LiveScheduler` that runs one bounded job at a time for a host, keyed by the host's own names
  for its pages.
* Pages in a session of another computer, which the machines panel shows, have stricter limits:
  what a script proposes, submits or navigates to is refused with a notice, `localStorage` ends with the
  document, stored libraries are not read, and nothing opens in the browser or is approved from
  there. A link that the reader activates is followed when it leads to the web.
* The TUI page block lives in `bcode_tui_transcript::layout::producers::page`; focus and the
  panel live in `bcode_tui::transcript_v2_host::pages`, its live state in the `live` module, and
  page surfaces in `bcode_tui::plugin_page_surface`. Guide sections run in
  `bcode_code_review_ui::guide::html_body`; `bcode web` frames in `bcode_tui_web::pages`. Tests run against the `bmux_html` simulator backend with
  `bmux_js`; the `html-pages` feature enables the native engine, `bmux_js` and canvases (`bmux_canvas`).
* **QuickJS as the fallback.** For one release `html-pages-quickjs` instead of `html-pages` builds
  pages with their scripts on QuickJS. `distribution` enables `html-pages`, and with both features
  `bmux_js` runs the scripts, so name the other features of `distribution` yourself:
  `cargo build --release -p bcode --features app,bundled-ocr-tesseract,config,git-ui,html-pages-quickjs,static-bundled-plugins,web-renderer`.
