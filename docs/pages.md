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
* Only complete fences at the top level of a message are pages. A fence inside a list, quote or
  footnote, or one still streaming without its closing fence, stays ordinary Markdown.
* A plain ```` ```html ```` block is always a code sample.
* When the message completes, its pages are promoted into the session's page store. A later fence
  with the same `id=` and different content becomes the next version; `page_update` can update it
  too.

### Page tools (`bcode.page` plugin)

| Tool | Does |
|---|---|
| `page_create` | Creates a page: `html`, optional `page_id`, `title`, `assets` (relative path → base64 and media type), `policy` (`js`, `network_hosts`, `storage`, `open`). |
| `page_update` | Publishes a new version: replace `html`, or `patch` one element by its `id` attribute (the element and its content are replaced). Open browser views update live. |
| `page_open` | Shows a page `inline`, in a `panel`, in the `browser`, or as an exported `file`. Browser and file ask for permission first. |

Tool results carry a `bcode.page` artifact whose metadata is the renderable page reference
(sanitized, assets inlined) and a short, bounded model-visible confirmation with the page's
fallback text. Creating and updating pages writes only the session's page store and needs no
permission.

## Scripts and the `bcode` bridge

Pages run JavaScript in the terminal and in the browser unless their policy (`js: off`) or the
configuration (`[page] js = "off"`) turns scripts off; every page also renders without them.
In the terminal the QuickJS engine runs DOM, events, timers, `requestAnimationFrame`, Canvas 2D
(drawn as a terminal image), `localStorage` and the `bcode` object, within `[page.limits]`.

* **External scripts.** The terminal never fetches: `<script src="https://…">` does not load
  there (the console logs the refusal). Inline the scripts a page needs; the browser view loads
  hosts the page's network policy allows.
* **`window.bcode.send(value)`** hands a value back to the conversation: it arrives as a user
  message of the session, labelled `[page <id> sent]`, through the normal submission path (it
  queues behind a running turn). A submitted `<form>` that no script handles arrives the same way
  as `[page <id> form submitted]` with its field names and values. Only calls made by the user's
  own input (a click, a key, a submit) are delivered; messages scripts send on their own (timers,
  on load) and script navigation are dropped with a notice. Messages are bounded (16 KiB each, a
  few per interaction). Presentation never authorizes anything.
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
* **Interactive pages** (pages with scripts, buttons or form fields) take their input: clicks go
  to the clicked element, `tab` / `shift+tab` move the page's focus through links, buttons and
  fields, and every other key (letters, `enter`, `backspace`, arrows) and paste go to the page.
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
* The page follows the active theme's light or dark color scheme (`prefers-color-scheme`).
* Without page rendering (`[page] inline = false`, a build without the `html-pages` feature, or a
  page too large to carry inline) a page shows its title and fallback text.

## Guide sections

HTML sections of a guided review ([Guided Review](code-review-guide.md#html-sections)) run on the
same page engine as transcript pages, in the review app's guide panel:

* Scripts run under `[page] js` and `[page.limits]`, like transcript pages. A section with
  scripts, buttons or form fields takes its input once clicked: clicks, keys, `tab` /
  `shift+tab` focus moves and paste go to it, `esc` gives the keys back to the guide, and the
  section's scroll keys keep scrolling unless a text field has focus. Visible scripted sections
  tick on their own timers.
* Images, SVG and canvases draw as terminal images where the terminal shows them (the review app
  presents with the image presenter there); elsewhere they show their alt text or caption.
* What the reviewer's input activates acts like the panel: a citation shows its lines in the
  diff, a file link goes to the file, web links open in the browser, and `bcode.send` or a
  submitted form becomes a message to the review assistant. Activations a script requests on its
  own are dropped with a notice.
* `Guide: Open in browser` serves the whole guide with its scripts allowed as `[page] js` says.

## `bcode web`

`bcode web` has no terminal page engine. A page block reserves rows in the transcript and the
browser places a sandboxed `<iframe>` (scripts only as the page policy allows, no same-origin
access, no network beyond the policy) exactly over those rows, from the presented frame's
geometry, clipped to the transcript viewport. The frame reports its document height (a reporter
script admitted by its hash) and the block reserves that many rows (at most 400), re-anchoring
like any other visual. `bcode.send` in a frame needs the user's activation; its message fills the
empty composer and is submitted through the normal path (a draft in the composer is never
replaced).

## Browser view

`o` (and `page_open` with `browser`) serves the page from the page plugin inside the daemon:

* Each page gets its own loopback listener, so its own origin.
* The URL carries a 256-bit capability token (`/t/<token>/pages/<id>/<version>/`); requests
  without it, or with a `Host` other than the listener's loopback address, are refused.
* Responses carry a strict Content Security Policy derived from the page policy: nothing loads
  except from the page origin and `data:` URLs, scripts run only when the page allows them,
  network access is denied unless allowed, no frames, plugins, `<base>` or form submission. The
  host's live-update script is admitted by its hash, so pages update in place over Server-Sent
  Events when a new version is published.
* Pages that may run scripts get the same `window.bcode.send(value)`: a shim (admitted by its
  hash) posts to `…/<version>/bridge` on the page's own origin. Posts need the capability token,
  the loopback `Host`, a matching `Origin` and a bounded JSON body; they queue (at most 32 per
  page) until the terminal that served the page collects them (once a second) and delivers them
  like messages from pages in the terminal.

With `[page] browser = "file"`, or when the page plugin is unavailable, `o` writes a
self-contained export to the temporary directory and opens it.

## Export

```sh
bcode page export <page-id> --session <session-id> [--output report.html]
```

Writes the newest rendering of the page found in the session's recent history as one
self-contained `.html` file with a Content Security Policy `<meta>` matching its policy.

## Configuration

```toml
[page]
inline = true            # render pages in the terminal; false shows fallback text
js = "on"                # on | off: off forbids page scripts everywhere
network = "deny"         # deny | allow
network_hosts = []       # with network = "allow": allowed hosts (empty allows every host)
browser = "server"       # server | file
open_default = "inline"  # inline | panel | browser | file

[page.limits]            # resource bounds, not content caps
memory_mb = 256          # script heap of one page
cpu_ms_per_tick = 10000  # CPU time of one script turn (a script, timer, frame or event)
island_max_px = 4194304  # pixels one image, SVG or canvas island is drawn with
```

Configuration only narrows what a page asks for: a page that allows scripts still runs none when
`js = "off"`, and network hosts are intersected with `network_hosts`.

## Storage and safety

* Pages are explicit durable content of their session, written only by page tools and by fence
  promotion, under the session's artifact directory:
  `pages/p/<page-id>/v<N>.json` (one record per version, never rewritten) and
  `pages/assets/<sha256>` (content-addressed assets). Reads are bounded.
* Stored HTML is sanitized: `<base>` and refresh `<meta>` elements are removed, URL attributes
  with schemes other than `http`, `https`, `mailto`, `tel` and `bcode` (navigation) or `http`,
  `https`, `data` and `blob` (embedding) are dropped, and page-relative URLs are normalized under
  the page origin.
* The terminal engine installs no network resolver, so pages cannot reach the network from the
  terminal; scripts run in a sandboxed engine with no filesystem or process access, within the
  configured memory and CPU bounds. Presentation never authorizes anything.

## Pages in plugin surfaces

A plugin surface can mount a page in its region (a panel, dock, overlay or full-screen surface)
by returning it from `PluginTuiSurface::page_surface` (`bcode.tui.frontend` v5 carries it on the
projection for dynamic plugins). The host lays the page out at the region's width, paints it
with `bmux_html_view`, routes clicks, keys and paste to it (`esc` still reaches the surface), and
ticks it while it has timers. What the page sends with `bcode.send` (or a submitted form) made by
the user's input goes to the surface's `page_message`, which decides what it means. The
surface's own rendering stays the renderer-neutral fallback: it shows where the host has no page
rendering or the page carries no renderable HTML. Plugin visual adapters embed pages after their
rows the same way, natively (`PluginTuiVisualAdapter::page`) or serialized (`page` on the visual
response, contract version 6).

## Disabling

Disable the plugin with `[plugins] disabled = ["bcode.page"]`. The page tools and the browser
view go away and page tool results show their generic fallback (title and fallback text).
Inline `page` fences are Markdown content and keep rendering unless `[page] inline = false`.

## For developers

* `bcode_page_models` (leaf): `PageId`, `PageVersion`, `PageSource`, `PagePolicy`, `PageOwner`,
  `PageRef`, the `bcode.page` artifact schema and the `bcode.page/v1` service contract.
* `bcode_page`: fence parsing, sanitization (html5ever tokenizer), CSP, export, the store.
* `bcode_session_view::pages::message_segments`: the portable split of a message into Markdown
  and page segments that renderers adapt.
* `plugins/page-plugin`: tools, the local page server and the TUI adapter. A visual adapter
  embeds a page by returning it from `PluginTuiVisualAdapter::page`; the host lays it out and
  paints it with `bmux_html_view`.
* `bcode_page_engine`: how pages run in terminal hosts, shared by the transcript, guide
  sections and plugin page surfaces. `PageLayoutWorker` loads, lays out and rasterizes pages;
  its `live` module holds the engine hooks (bridge, console, storage), live jobs and the
  `LiveScheduler` that runs one bounded job at a time for a host, keyed by the host's own names
  for its pages.
* The TUI page block lives in `bcode_tui_transcript::layout::producers::page`; focus and the
  panel live in `bcode_tui::transcript_v2_host::pages`, its live state in the `live` module, and
  page surfaces in `bcode_tui::plugin_page_surface`. Guide sections run in
  `bcode_code_review_ui::guide::html_body`; `bcode web` frames in `bcode_tui_web::pages`. Tests run against the `bmux_html` simulator backend with
  QuickJS; the `html-pages` feature enables the Blitz engine and canvases (`vello`).
