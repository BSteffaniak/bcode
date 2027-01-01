# Opening HTML in the Terminal

`bcode open` renders HTML files and web pages with Bcode's terminal page engine, the way
[`bcode read`](read.md) renders Markdown. The command is provided by the default-enabled
`bcode.open` bundled plugin and does not require the Bcode daemon.

```bash
bcode open report.html
bcode open https://example.com/
curl -s https://example.com/ | bcode open -
bcode open -i docs/index.html
```

## Input

Pass one HTML file, an `http(s)` URL, or `-` for stdin; omitting the target reads stdin when it
is redirected. Documents are bounded to 16 MiB. A URL that answers with plain text or JSON shows
as preformatted text.

## Print mode

By default the page is laid out once at the terminal width (80 columns when stdout is not a
terminal; `--width` overrides) and printed to stdout. Scripts run before the page is printed
(under `[page] js`), so pages that build themselves on load print what they built.

`--color always|auto|never` and `NO_COLOR` behave exactly as in `bcode read`: the default is
`always`, `auto` styles only terminal output, `never` keeps the layout without page colors or
text attributes, and `NO_COLOR` selects `never` unless `--color` is given.

Print mode draws no terminal images: images, SVG and canvases show their alt text, caption or a
labelled box. Use `-i` to see graphics.

## Interactive viewer

`-i` / `--interactive` opens a full-screen viewer:

* Scripts run under `[page] js` and `[page.limits]`, with their timers and animation frames.
* `tab` / `shift+tab` move focus through links, buttons and fields; `enter` activates the
  focused element. While a field has focus, typing and paste go to it (`q`, `o`, `j` and `k`
  type too); `esc` always exits.
* Following a link opens its page; `alt+←` / `alt+→` (or `backspace` outside a field) go back
  and forward. Links to fragments of the same page scroll to them. Forms that submit with
  `GET` navigate to their action with the fields as the query; other methods are not
  submitted.
* `j`/`k`/arrows, `space`, page up/down, `g`/`G` and the mouse wheel scroll (wheel notches also
  reach the page); mouse presses, drags and releases go to the page, so clicks activate what was
  pressed and range inputs follow a drag.
* `o` opens the current page in the real browser. A page from stdin is first written to a new
  temporary file that only you can read; it is removed when the viewer exits. `q` or `esc` exits.
* Images, SVG and canvases show as terminal images where the terminal supports them (Kitty,
  iTerm2, Sixel), else their alt text.

## Network

* The page you name is always loaded, plain `http` included.
* **Subresources** (scripts, stylesheets, images, media) on the page's own origin are fetched
  with it. Others follow [`[page.sources]`](pages.md#external-resources): allowed hosts are
  fetched, denied ones never. The rest are asked about: the interactive viewer lists them
  before the page shows (`y` fetches them, `n` skips them); print mode fetches only allowed
  ones and reports every skipped resource on stderr (`bcode open: skipped <url>: <reason>`).
  Fetching uses the page resource fetcher of agent pages: `https` only (plus the opened page's
  own plain-`http` origin), size and time bounds, Subresource Integrity, and stylesheets'
  own-origin `url()` / `@import` inlined.
* **Runtime requests.** A page opened from a URL may `fetch()` / `XMLHttpRequest` its own origin
  (`GET` only). This is on by default; `[page] open_origin_fetch = false` turns it off. It never
  applies to pages agents write. Cross-origin runtime requests are refused.
* **Files.** A page opened from a file reads files it references relatively from its own
  directory, never outside it, and requests nothing at runtime.
* No cookies are sent or kept; every request is a plain `GET`.

## Known limits

* **Heavy single-page applications** may render partially or not at all: the engine runs
  classic scripts on `bmux_js` with a DOM subset, not ES modules (`<script type=module>`), and
  has no service workers, WebSockets, WebGL or web workers.
* **Logins and sessions** do not work: there are no cookies, no `POST` forms and no
  authentication prompts.
* **Cross-origin APIs** are refused at runtime; only the page's own origin is reachable.
* **WebP** (and AVIF) images are not decoded; they show their alt text. PNG, JPEG, GIF (first
  frame), BMP and SVG are drawn.
* Layout is on a cell grid: fonts, sub-cell spacing and some CSS (floats around images,
  transforms, animations) are approximated.
* Builds without page rendering (no `html-pages` feature) print the page's text only and have
  no interactive viewer.

## Configuration

```toml
[page]
js = "on"                  # off: no page scripts in `bcode open` either
open_origin_fetch = true   # pages opened from a URL may fetch() their own origin

[page.limits]
library_mb = 12            # largest fetched script or stylesheet (at most 16)

[page.sources]             # subresources on other hosts
allow = ["cdn.jsdelivr.net"]
deny = []
```

A configuration that cannot be read stops the command with its error, and nothing is opened:
these settings may turn scripts off or deny sources.

## Plugin delivery

The command comes with the open plugin, bundled or [installed](plugins.md#command-line). Disable it with `[plugins] disabled = ["bcode.open"]` or build without the
`static-bundled-open-plugin` feature; nothing else depends on it.
