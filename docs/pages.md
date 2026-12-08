# Pages

Agents can show HTML pages (HTML, CSS, inline SVG and images) in the transcript, in a panel, in a
browser or as a self-contained file. In the terminal, text, boxes, tables and colors render as
native cells and images render as terminal images; the browser view has full fidelity. The design
and its phases are in [HTML rendering architecture](html-rendering-architecture.md).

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
| `page_create` | Creates a page: `html`, optional `page_id`, `title`, `assets` (relative path → base64 and media type), `policy` (`js`, `network_hosts`, `open`). |
| `page_update` | Publishes a new version: replace `html`, or `patch` one element by its `id` attribute (the element and its content are replaced). Open browser views update live. |
| `page_open` | Shows a page `inline`, in a `panel`, in the `browser`, or as an exported `file`. Browser and file ask for permission first. |

Tool results carry a `bcode.page` artifact whose metadata is the renderable page reference
(sanitized, assets inlined) and a short, bounded model-visible confirmation with the page's
fallback text. Creating and updating pages writes only the session's page store and needs no
permission.

## Reading pages in the terminal

* A page block reserves rows from its last laid-out height (or three rows before the first
  layout) and is laid out off the draw path; the transcript re-anchors when its height changes.
* Click a page (or press `tab` on a transcript-focused unit that holds one) to focus it. While
  focused: `tab` / `shift+tab` move through links, `enter` follows the focused link, `o` opens the
  page in a browser, `p` opens the panel, `esc` returns. Transcript scroll keys keep scrolling.
* The panel shows the page over the transcript; arrow, page and home/end keys scroll it.
* Links: `http(s)` links open through the same safe opener as Markdown links.
  `bcode://open?file=<path>` opens a file under the working directory. Everything else is inert.
* The page follows the active theme's light or dark color scheme (`prefers-color-scheme`).
* Without page rendering (`[page] inline = false`, a build without the `html-pages` feature, or a
  page too large to carry inline) a page shows its title and fallback text.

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
memory_mb = 256
cpu_ms_per_tick = 50
island_max_px = 4194304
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
* The terminal engine never runs scripts yet and installs no network resolver, so pages cannot
  reach the network from the terminal. Presentation never authorizes anything.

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
* The TUI page block lives in `bcode_tui_transcript::layout::producers::page`; host layout
  workers, focus and the panel live in `bcode_tui::transcript_v2_host::pages`. Tests run against
  the `bmux_html` simulator backend; the `html-pages` feature enables the Blitz engine.
