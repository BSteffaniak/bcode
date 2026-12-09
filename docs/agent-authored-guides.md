# Agent-Authored Guides

A guided review ("walk me through this review") is an ordinary agent task. The agent researches
the change however it sees fit, splits the work across sub-agents, and writes the result as one
or more HTML pages with the page tools. It links to code with plain hyperlinks. Bcode attaches
the pages to the review, finds those links, and turns them into diff jumps, gutter backlinks, an
outline, freshness marks and a trust summary.

This replaces the guide pipeline (`guide.plan`, `guide.start`, `guide.write`, `put_section`, the
fixed outline, the per-layer fan-out and synthesis) as the default. The pipeline stays available
behind configuration until the new mode has proven itself on a real stack (see
[Removing the pipeline](#removing-the-pipeline)). [Guided Review](code-review-guide.md) describes
the guide data model, panel and lifecycle both modes share; [Pages](pages.md) describes pages.

## Why

* **The pipeline is rigid.** Writers fill a fixed outline one `put_section` at a time, cite with
  `<bc-cite>` elements, and the app orchestrates the fan-out and synthesis in code. Time goes
  into satisfying the mechanism (citation rewrites, rejected batches, synthesis turns), and the
  result reads like a form even with styles, components and diagrams.
* **Agents are good at research and at HTML.** Given the review tools, the filesystem, a shell
  and sub-agents, an agent can decide what the change needs explained, split the research the
  way the change is shaped (per pull request, per subsystem), and write a rich page.
* **Links are already how people cite code.** `src/a.rs#L40-L58`, a GitHub permalink, `#69203`.
  Bcode can recognize them instead of asking the agent to call a mechanism.

## The flow

1. **Asking.** "Walk me through this review" (palette, AI menu, `enter` on the empty guide panel,
   or typed) is sent to the review assistant's conversation like any message. In `pages` mode the
   assistant's instructions describe the task below; no guide is created up front and no app code
   plans or fans out anything.
2. **Research.** The assistant works with its whole toolset: the `code_review.*` read tools,
   filesystem and search tools, the shell, and `harness.delegate` with its sibling tools
   (`harness.wait`, `harness.result`, `harness.continue`, `harness.context`). For a stack or
   a large review, the instructions tell it to delegate in parallel: start every sub-agent in one
   response (one per pull request or subsystem), then collect them. Sub-agents are child sessions
   with the conversation's model and reasoning effort; they read the review (passing the review id their
   brief names to `code_review.*` tools) and answer with findings and the links they found, not
   with pages. Starting and following up sub-agents does not ask: the default agents' policy
   preauthorizes `harness.delegate` and `harness.continue` for the review assistant's profile
   (see [Profile preauthorizations](permissions.md#profile-preauthorizations)), and the waiting
   and reading tools are read-only. Sub-agents' own tool calls keep their permission checks.
3. **Writing.** The assistant writes the guide with `page_create` (and `page_update` to revise),
   as one page or several linked pages, using the base stylesheet, the `bc-*` components and
   Mermaid (see [Writing guidance](#writing-guidance)). It links code with the
   [link grammar](#link-grammar).
4. **Attaching.** The review app sees each finished `page_create` / `page_update` of a session
   bound to the review and attaches the page to the review's pages guide
   ([Attachment](#attachment)). Attached pages appear in the guide panel as soon as they are
   written; the guide's version completes when the turn that wrote it ends.
5. **Reading.** The panel shows each page with an outline from its headings, links that move the
   diff, badges on the cited diff lines that point back to the page, "changed since" and "broken
   link" marks, and a trust summary. "Open in browser" and export keep working.

How long a guide takes depends on what the agent chooses to do: how many sub-agents, how deep it
reads, how large a page it writes. Speed comes from parallel sub-agents (child sessions start
without a limit and back off on rate limits, their completion is detected durably, providers
reuse cached prompt prefixes, and `code_review.*` calls of one response run concurrently), not
from a smaller model or lower effort: sub-agents keep the conversation's model and effort.

Two things serialized sub-agents and are fixed with this work:

* **The harness plugin ran one call at a time.** It was a serial plugin: every `harness.*`
  preparation and invocation queued on one lock, held across the host round trip, so parallel
  `harness.delegate` calls were admitted one after another and a pending `harness.wait` (up to
  ten minutes) blocked every other harness call of every session, including a sub-agent
  delegating further. The plugin is now concurrent (it holds no state), with more host slots.
* **Sub-agents did not inherit reasoning effort.** A delegated child took the parent's model
  but the configured default effort. It now starts with the parent session's effort unless the
  delegation names a model of its own.

## Link grammar

A link is an `<a href>` in an attached page. Bcode reads the `href`, the optional `title`, and an
optional excerpt. No custom element is required. Anything that does not resolve stays a normal
link; links that *look like* code links but do not resolve are marked broken.

### File and range links

```
path/to/file.rs                       a file in the review (no range)
path/to/file.rs#L40                   line 40
path/to/file.rs#L40-L58               lines 40 to 58 (also #L40-58, #L40:L58, GitHub's #L40C3-L58C9)
path/to/file.rs@<rev>#L40-L58         pinned to a revision
path/to/file.rs@base#L40-L58          the old side (before the change)
path/to/file.rs@head#L40-L58          the new side (explicitly)
path/to/file.rs#L40-L58?side=old      the old side
path/to/file.rs?layer=69203#L40       the file in one layer (also pr=69203, source=<source id>)
https://github.com/<owner>/<repo>/blob/<sha-or-ref>/<path>#L40-L58
```

* **Path.** Relative to the repository root. An `@` that starts a path segment
  (`node_modules/@types/x.d.ts`) is part of the path, not a revision. A leading `./` or `/` is
  dropped, `\` becomes `/`, percent-escapes are decoded, `.` segments are removed; a path with a `..` segment, a scheme
  other than the GitHub form, or an empty path is not a file link. Matching is exact and
  case-sensitive. When the exact path is not in the review or the repository, a path that is the
  unique suffix of a changed file of the review (`lib.rs` for `src/parse/lib.rs`) is used, and
  the link records that it was completed. Several candidates are ambiguous and the link is
  broken, listing them.
* **Not file links:** a fragment other than a line range (`guide.html#install`), any URL with a
  scheme other than the GitHub form, and protocol-relative URLs. `path:40` is not accepted: a
  path without a directory followed by `:` reads as a URL scheme and is dropped when the page is
  sanitized.
* **Query and fragment** may come in either order (`?side=old#L4` and `#L4?side=old`). Unknown
  query parameters are ignored.
* **Side.** The new side by default. `?side=old` or `@base` is the old side; `?side=new` or
  `@head` the new side.
* **Revision** (`@<rev>`, or the GitHub `<sha-or-ref>`): a hexadecimal prefix of at least 7
  characters matching a pinned head or base of the review's sources, a source's label or branch
  name (`@feature/retry`), `#69203` or a pull request number naming a layer's head, or `base` /
  `head`. A sha matching a source's head selects that source's new side; one matching only a base
  selects the old side of that source (when several sources share it, as a layer's base is the
  layer below's head, the head match wins unless `side=old` asks for a base). A revision the
  review does not know is broken (`unknown_revision`, listing the pinned heads).
* **GitHub permalinks** resolve when `<owner>/<repo>` (case-insensitive) is a repository of the
  review's pull request sources or the repository's `origin` remote. The ref may contain `/`
  (`blob/feature/retry/src/a.rs`): the longest prefix that names a known revision is the ref and
  the rest is the path. A permalink to another repository stays a normal link.
* **Layer.** `?layer=` / `?pr=` / `?source=` (or a revision naming a layer) choose the source.
  Otherwise the source is the one whose diff changes the path; when several layers change it the
  new side reads the topmost layer (the newest content) and the old side the bottom-most (the
  content before the stack). A path no source changes is read as repository context at the
  primary source's side, like [citation checks](code-review-guide.md#citation-checks).
* **Range.** Lines are 1-based and inclusive; a reversed range is broken (`invalid_range`) and a
  range past the end of the file is broken (`range_out_of_bounds`, with the line count). A file
  that does not exist on the chosen side is broken (`path_not_found` with suggestions, or
  `deleted_on_side` pointing at the other side).

### Excerpts

A link whose content is code, `<a href="…"><code>retry_after()</code></a>`, or which sits inside
code, `<pre><a href="…">fn parse(…)</a></pre>`, carries an excerpt: its text is checked against
the file at the resolved side and revision (when the code has at least 12 non-whitespace
characters; a shorter mention such as `<code>fetch</code>` names something rather than quoting
it, and the link is checked as a range) exactly as a citation quote is
([citation checks](code-review-guide.md#citation-checks)): found within the range it verifies the
link; found exactly once elsewhere it moves the range (reported as adjusted); close but different,
or not found, the link is shown with the problem. `data-quote="…"` gives an excerpt explicitly.
The optional `title` is kept as the link's tooltip.

### Layer and pull request links

```
#69203                       a layer (digits only; any other #fragment is an in-page anchor)
pr:69203
https://github.com/<owner>/<repo>/pull/69203         (also …/files, …/commits, #… suffixes)
```

They resolve to a layer when a source of the review is that pull request; selecting one shows
that layer in the review. A pull request the review does not have stays a normal link (a GitHub
URL opens in the browser).

### Page links

```
page:<page-id>               another page of the guide
page:<page-id>#<anchor>      an element (heading id) on it
#<anchor>                    an element of the same page
```

A page link to a page the guide does not have is broken (`unknown_page`). An anchor that names no
element is kept as a link to the page.

### Compatibility elements

`<bc-cite>`, `<bc-file>`, `<bc-section>` and the components keep working inside pages exactly as
in pipeline sections ([HTML sections](code-review-guide.md#html-sections)): a `<bc-cite file lines>`
is a citation, `<bc-file>` a file link, a `<bc-section>` a part. Nothing requires them.

## Resolution

`bcode_code_review::guide::links` holds the grammar and the resolver as pure code over the
existing `CitationReader` (sources with pinned heads, diff files, hunks, file lines, path
suggestions), so every rule is tested without a repository.

1. **Parse** each `href` into a `LinkTarget`: `File { path, range, side, revision, layer }`,
   `Layer { number }`, `Page { page_id, anchor }`, `Anchor`, or `External`. Parsing is total and
   allocation-bounded; an `href` over 2 KiB is external.
2. **Select the source and side** as above (revision, layer, side, then the path's diff).
3. **Check** the file target as a `CitationRequest` (`source`, `path`, `side`, `start_line`,
   `end_line`, the excerpt as `quote`) with `guide::cite::check_citation`. The result is a
   `Citation` with the revision and blob read, a quote hash and the excerpt of the file text at
   the range (so freshness can re-find it), its relation to the diff, and its verification: an
   excerpt that matched is *verified*, a range without an excerpt that resolved is *resolved*, and
   any problem is *broken*.
4. **Bounds.** At most 1,000 file links per guide version (the citation bound; later ones stay
   normal links and are counted as unchecked), each file read once per resolution through the
   reader's cache, files over 200,000 lines unreadable. Resolution runs on the app's blocking
   tasks when a page is attached, never while drawing.

### Building the guide section

`bcode_code_review::guide::pages` turns one attached page into one guide section
(`SectionKind::Topic { key: "page" }`, `body_format: html`):

* Each resolved file link becomes a stored citation, and its element a citation reference that
  renders as a link with its badge (`[3]◈`, `◇` resolved, `⚠` broken or changed). The original
  `href`, `title` and classes are kept, so exports and the browser view still have the link.
* Layer links become `bcode://layer?pr=<n>`, page links `bcode://guide?section=<id>&anchor=<a>`
  (in-page anchors likewise), with the original `href` kept as `data-href`.
* Unresolvable page links and file links whose source or revision is unknown get the
  `bc-broken` class and a visible `⚠` with the reason as their title.
* **Outline.** Every `h1`, `h2` and `h3` becomes a part of the section (an outline entry
  `s2#retry-policy`), titled by its text, with the citations up to the next such heading. A
  heading without an `id` gets one from its text (`retry-policy`, made unique). This replaces
  `<bc-section>`; a page that uses `<bc-section>` keeps those parts instead.
* The page's `<title>` (or first `h1`, else the page id) titles the section.

## Attachment

### Data model

* **`GuidePage`** (`bcode_code_review_models`), one row per guide version and page in the review
  store table `review_guide_pages` (key `guide_id`, `version`, `page_id`): the review key, the
  writing session, the page version, the guide section it became, the page's `PageRef` (title,
  policy, libraries and its self-contained sanitized HTML, as the tool result carried it), the
  heads the review's sources resolved to when it was attached, and timestamps. It is the durable
  record that a page belongs to a review and what it was written against; the page itself stays
  in its session's page store. Rows are written with typed Switchy statements; deleting a guide
  deletes its pages; saving an unsaved review re-keys them with its guides.
* **Pages guide.** A review's pages live in one `ReviewGuide` of scope `Review` whose versions
  record `origin.template = "pages"`. Each version is pinned (`heads`) to the review's heads when
  its first page was attached, and its outline is one page section per attached page, derived
  from the `GuidePage` rows by [Building the guide section](#building-the-guide-section). Because
  it is derived, the version can be rebuilt from its rows at any time; every other part of the
  guide (versions, freshness, reviewed marks, threads, export) is the existing guide machinery.
  The guide document schema is unchanged, so builds that predate pages read a pages guide as a
  guide of HTML page sections.

### Rules

* **What attaches.** A finished `page_create` or `page_update` of a session bound to the review
  (the review assistant's conversation, or another session bound to it), observed by the review
  app from the session's tool results (the `bcode.page` artifact's `PageRef`). Pages of other
  sessions, including sub-agents, are not attached; the instructions have sub-agents return
  findings instead. Attaching is idempotent per page version, so a session's history re-observed
  after the app restarts attaches nothing twice.
* **Which version.** The pages guide is created with the first attached page. A page attaches to
  the guide's current version while that version is being written by the same session
  (`generating`); otherwise it starts the next version: pinned to the heads now, `based_on` the
  previous one, and carrying the previous version's pages (re-resolved at the new heads), so a
  revision of one page keeps the others. `page_update` of an attached page replaces its section
  in place; a new page adds a section after the others.
* **Completion.** When the writing session's turn ends the version is `complete`; when the
  reviewer stops the turn it is `cancelled` with what was written kept (the existing stop rule).
  A version left `generating` by a session that is no longer working (the app was closed) is
  completed the next time the review's guides load.
* **Multiple pages** link to each other with `page:` links; the outline lists each page with its
  headings below it.

## Presentation

* **Choosing the guide.** In `pages` mode the review shows its pages guide when it has one, else
  the guide the existing rules choose; `V` lists its versions.
* **Panel.** Each page is a section rendered by the guide panel's page engine with the page's own
  policy and libraries. The outline shows the pages (`1`, `2`) and their headings (`1.1`, `1.2`);
  selecting an entry scrolls the page to the heading.
* **Click → diff jump.** A resolved file link moves the diff to the file, range, side and layer,
  exactly as a citation does (revealing a hidden range, waiting for a loading file, or opening a
  read-only peek for a file outside the review); `backspace` jumps back. Layer links show the
  layer; page links select the page and scroll to the anchor. The same holds for pages shown in
  the assistant's Guide tab.
* **Gutter backlinks.** Cited diff lines carry the guide's badges (`[3]◈`) and the current
  section's tint. Clicking a badge, or `'` on a cited line, shows the page at the heading
  enclosing that link ("referenced by"); when several pages cite the line the current one wins,
  then the first in reading order.
* **Freshness.** Freshness compares the version's pinned heads with the review's heads now, per
  citation, exactly as for pipeline guides: links whose code moved stay fresh with their new
  lines, links whose lines changed are *changed since* (`⚠`, and the page and heading are marked
  stale with the existing banner and refresh keys), links whose file or source is gone are
  broken. A link pinned with `@<sha>` is checked against that revision's content.
* **Broken links** are never dropped: a broken file link keeps its badge with `⚠` and the problem
  as its title, other broken links get the visible `⚠` mark.
* **Trust summary.** A row under the panel's banner for a pages guide reads
  `links 41 · 38 ok · 2 changed · 1 broken` (`ok` counts resolved and verified links; verified
  excerpts are also counted as `◈ 12`), replacing the citation counts of pipeline guides.
* **Browser view and export.** `Guide: Open in browser` and export serve the guide as one
  document: file links become links to the excerpt shown under the guide (and to the GitHub
  permalink when the review has a remote), layer links become the pull request's URL, and page
  links become in-document anchors.

## Writing guidance

The assistant's instructions (pages mode) and the page tool descriptions teach:

* **The task.** Research the review end to end, then write one or more pages that teach: what
  the change does, how it works, the order to read it in, and what to look at closely.
* **Parallel delegation.** For a stack or a review touching several subsystems, start one
  sub-agent per pull request or subsystem in the same response, each with the review id, its
  scope and what to report (behaviour, key code with links, risks); then collect them with
  `harness.wait` (`until: "all"`). Do not research a large stack alone.
* **Link patterns.** The grammar above, with examples of each shape, and that an excerpt in
  `<code>` makes a link checked.
* **Visuals.** The base stylesheet (no colors needed), the components (`<bc-flow>`,
  `<bc-before-after>`, `<bc-timeline>`, `<bc-stack-map>`, `<bc-callout>`, `<bc-impact>`,
  `<bc-diagram>`) and Mermaid (`<pre class="mermaid">`), with short examples.
* **Multiple pages.** Split very large guides into an overview page and one page per layer or
  subsystem, linked with `page:` links.

## Configuration

```toml
[plugins.config."bcode.code_review".guide]
mode = "pages"      # pages (default): agent-authored pages; pipeline: the structured guide tools
```

* `pages`: the assistant's guide instructions and tools are the ones above (`page_create`,
  `page_update`, `page_open`, the harness delegation tools, and the review and file reads); the
  pipeline's write tools and `guide_fan_out` are not offered.
* `pipeline`: today's behaviour (`guide.plan`, `guide.start`, `guide.write`, fan-out).
* In both modes existing guides keep rendering, page attachment stays on, and the read tools
  (`code_review.guide.get`, `export`) work on both kinds of guide.

## Trade-offs

* **Less guaranteed structure.** There is no required outline; the outline is whatever headings
  the agent writes. The instructions ask for an overview, how it works and a reading order, but
  nothing enforces them.
* **Range checks instead of quote checks.** A link without an excerpt is checked for existence
  (file, side, revision, range), not for meaning; only links with excerpts are verified. The
  instructions push excerpts for the claims that matter.
* **Time depends on the agent.** Parallel delegation is encouraged, not orchestrated, so a guide's
  wall time and cost follow the agent's choices.
* **Attachment happens in the app.** Pages are attached when the review app observes them (live,
  or from the session's history when it next opens); a page written by a session not bound to the
  review is not attached.
* **Bounds.** A page section holds at most 512 KiB of HTML and a version 1 MiB of document; a
  page over the bound is attached with a notice and stays readable in the browser view from its
  session.

## Phases

1. **Page ↔ review association**: `GuidePage`, the `review_guide_pages` table, store operations,
   re-keying and deletion.
2. **Link grammar and resolver**: `guide::links` and `guide::pages`, pure and tested.
3. **Panel**: attaching pages in the app, page sections with headings as the outline, click →
   diff jump, layer and page links, the trust summary.
4. **Backlinks and freshness**: badge and `'` navigation to the enclosing heading, changed-since
   and broken marks.
5. **Agent workflow and mode switch**: `guide.mode`, the pages-mode instructions, tools and tool
   descriptions; sub-agents not serialized.
6. **Browser view and export** link handling.
7. **Verification**: unit and behavioural tests, a PTY run of the real binary with the fake
   provider, and a real-model run where possible.

## Removing the pipeline

The pipeline (`guide.plan`, `guide.start`, `guide.write`, `area_result`, the fan-out and synthesis,
the writer and verifier profiles) is removed in a later change once:

1. a pages guide has been generated with a real model on a real multi-layer stack (at least five
   pull requests) and the reviewer judged it at least as useful as the pipeline's;
2. its links resolve well: at least 95% of file links resolve on the first write, with broken
   ones visible;
3. its wall time is no worse than the pipeline's fan-out for the same stack;
4. no open issue needs a pipeline-only capability (claim verification, since guides, refresh of
   individual sections) that pages mode lacks, or each such capability has a pages equivalent.

Stored pipeline guides keep rendering after the removal: the data model and panel are shared.

## Status

All phases are implemented:

* `GuidePage` and `review_guide_pages` (`bcode_code_review_models`, `store/guides.rs`);
  `ReviewTools::attach_page` / `complete_pages` (`assistant/guide_pages.rs`).
* `guide::links` (grammar and resolution) and `guide::pages` (sections, outline, browser links),
  tested against an in-memory two-layer stack.
* The review app attaches pages from the assistant's finished page tool calls
  (`surface/guide_pages.rs`), prefers the pages guide in pages mode, runs page sections under
  their own policy and libraries, routes layer and page links, picks the heading entry for
  backlinks, and shows the trust summary row.
* `guide.mode` with pages as the default, the pages-mode instructions and guide tools; the
  harness plugin runs concurrently and delegated children inherit the parent's effort.
* A PTY run of the real binary with the fake provider covers delegation to two sub-agents, two
  linked pages, the outline, click → diff jump, gutter backlinks, page links, broken links and
  "changed since" after an amended head.

Known limits:

* A heading entry scrolls the page only as far as the panel can scroll; in a panel taller than
  the page the heading is already visible and nothing moves.
* Pages written by sub-agents are not attached (the instructions have them report findings).
