# TUI rendering configuration

The terminal transcript engine (`bcode_tui_transcript`, hosted by `bcode_tui::transcript_v2_host`) is specified in [`tui-v2-architecture.md`](tui-v2-architecture.md); that specification is normative for transcript layout, navigation, the latest bar, focus and selection. This document describes configuration and host-side behavior.

## Optional executable allocator

The normal build uses Rust's system allocator. To opt the `bcode` executable into
mimalloc, build with `cargo build -p bcode --bin bcode --features app,allocator-mimalloc` (combine
with `distribution` for bundled plugins). Neither defaults nor distribution enable
this feature. Only `packages/bcode/src/main.rs` declares the global allocator;
SDK consumers, worker binaries, and plugin libraries do not inherit that declaration.
Switchy/Turso remain allocator-neutral. Do not enable `turso/mimalloc` transitively.

Validate native-plugin coexistence with
`BCODE_SMOKE_EXTRA_FEATURES=allocator-mimalloc bash scripts/smoke-native-plugin.sh`
and `python3 scripts/check-plugin-allocator.py --features bcode/allocator-mimalloc`.
The guard permits the optional dependency but rejects library-owned global allocation
and Turso's allocator feature. Multiple independently linked mimalloc instances have
colliding fixed TLS slots on macOS; external plugins selecting their own allocator
are not made safe by the executable opt-in. No performance benefit is assumed without
representative workload benchmarks.

## Component ownership and direct primitive boundary

Bcode's normal terminal shell composes generic controls from `bmux_tui_components` and coding-agent
recipes from `bcode_tui_components`. Production consumers request the component features they use
rather than the `all` convenience bundle; compilation checks that the selected APIs are available.

Terminal painting uses the root `PaintCx` supplied by BMUX and scoped child contexts. Cells,
images, cursor, selection and hits pass through that boundary; application code does not regain
mutable frame buffers. Measured `Surface`, `PickerFrameComponent`, `ModalFrameComponent`,
`TextInputComponent`, lists, tables and charts replace removed area-assigned widgets. Native plugin
surface painting uses `PaintCx`.
The composer recipe owns its editor child, and interactive surface clipping uses child-context
translation rather than copying scratch-buffer cells.

Picker filtering and command activation remain Bcode-owned. Generic selectable-list and scroll-view
state provide viewport mechanics.
Component-owned optional dependencies remain feature-gated; consumers select the controls they use,
including `scroll-view`, `selectable-list`, and `text-input`.

BMUX dependencies continue to follow `branch = "master"`. Cargo.lock records the resolved published
commit; no local path override or fixed `rev` dependency is required.

## Transcript selection copying

Releasing a mouse drag in the transcript now copies valid, nonempty selected source text by
default. After a successful copy, the selection highlight clears after 1000 milliseconds.
Source text comes from BMUX selection/export APIs, not reconstructed painted rows. Composer
editing and interactive controls keep their existing mouse and copy behavior.

Code selections resolve logical source intervals against canonical Markdown code-body and fence
ranges. Copying preserves original line endings, blank lines, and indentation; soft wraps do not
introduce line breaks. BMUX supplies mouse endpoints and highlight geometry, while Bcode resolves
source content. Fence geometry comes from the accepted render pass, not body-adjacent guesses.
Export and provenance-coverage checks use the same resolved intervals, rejecting stale or
unavailable source mappings rather than reconstructing text from painted rows. Body drags do not
implicitly select fences through the gutter. Precise endpoints on empty rows still follow BMUX's
nearest-fragment behavior; intervening blank lines are preserved by source intervals.

```toml
[tui.selection]
auto_copy_on_mouse_release = true
clear_after_copy = true
clear_delay_ms = 1000
```

* `auto_copy_on_mouse_release = false` opts out of automatic copying: select with the mouse,
  then copy explicitly with the keyboard.
* `clear_after_copy = false` retains the selection after successful copies, ignoring the delay.
* `clear_delay_ms` customizes the delay in milliseconds; `0` clears immediately after success.

Manual copying uses the same success-only clear policy. A failed copy retains the selection;
invalid or empty selections are not copied. The existing `tui.transcript.copySelection` action
remains bound to **Ctrl+Shift+C**. The bindable `tui.transcript.clearSelection` action has no
default binding and clears both selected text and transcript selection pinning. For example:

```toml
[tui.keybindings.chat]
"ctrl+shift+x" = "tui.transcript.clearSelection"
```

To retain the previous explicit-copy and persistent-highlight behavior, set both
`auto_copy_on_mouse_release = false` and `clear_after_copy = false` under `[tui.selection]`.
A pending clear belongs to the copied selection, never a newer selection: starting a new
selection gesture, invalidating selection, or switching sessions cancels it. Automatic clearing
also releases transcript selection pinning and selected text. These are ephemeral TUI policies;
they do not change canonical session state or write declarative configuration interactively.

The generated configuration reference derives these settings and defaults from the Rust
`ConfigDoc` schema; this guide documents the interaction policy rather than duplicating a
generated reference.

## Markdown text layout

The terminal Markdown adapter collects styled logical lines and contribution byte ranges.
BMUX `TextBlock::projection` supplies both wrapped visual rows and their source ranges;
inline contribution rectangles are derived from that same projection after the whole
logical line is known. Bcode retains Markdown interpretation and source provenance, not
word-breaking or character-wrapping mechanics. Reserved image/diagram rows remain
explicit presentation reservations.

Transcript producers resolve their content width before layout. Container decoration
preserves content row count and clips residual overflow rather than reflowing measured
rows and invalidating selection, link, or anchor geometry. Source previews and compact
chrome likewise delegate cell-aware clipping to BMUX, retaining Bcode's preview limits
and prefix/suffix presentation choices.

## Theme ownership

Terminal presentation is derived from the active versioned theme definition described in
[`tui-themes.md`](tui-themes.md). Bcode owns coding-agent semantic roles and resolves them into
renderer styles; BMUX owns terminal primitives and generic component style structures. Portable
frontend/session contracts do not contain terminal colors, viewport data, or theme selection.

Opaque themes apply their resolved `canvas` style to the complete normal terminal frame before
content, overlays, and rich presentations are drawn. Existing interactive depth is renderer-owned:
`surface.raised` covers palettes, pickers, and the composer; `surface.overlay` covers opaque modal
panels; and `control.focused` covers focused controls. These optional schema-v1 roles fall back to
canvas and `border.focused`, respectively, so existing external themes remain compatible.
`terminal-native` preserves `Color::Default`: its full-frame fill therefore means the terminal's
background, not black. Opaque themes opt into backgrounds through semantic canvas, surface,
container, source, and diff roles. Raw terminal/program output keeps its own ANSI colors and is not
reinterpreted as application chrome.

The `/theme` comparison pane follows the same renderer boundary. Its catalog metadata comes from the
canonical discovered theme catalog, while representative transcript, tool, source, selection, and
focus examples are bounded semantic fixtures rendered through existing presentation adapters. The
picker never reads raw session events, reinterprets tool state, appends preview rows to live history,
or mutates canonical session state. Responsive layout only chooses between a list and a list-plus-
preview arrangement; keyboard preview/apply/cancel and scrolling-aware mouse hit testing continue
through the existing picker state and user-state persistence effects.

Configuration startup and reload continue through `runtime.rs` and the app's existing config
application path. The app stores only fully resolved presentation. Markdown options include the
resolved Markdown and syntax palettes, transcript layout fingerprints include the resolved theme
fingerprint, and native plugin visual contexts carry renderer-owned source/diff/syntax presentation
plus that fingerprint. Theme changes therefore invalidate retained styled rows without replaying or
mutating canonical session history.

Validate theme behavior through rendered output and theme lifecycle tests, not source-color scans.
Declarative theme definitions/resolution, raw ANSI conversion, compatibility defaults, and
focused tests may contain concrete colors; migrated application chrome must consume semantic styles.

## BMUX runtime ownership

Bcode's normal terminal entry point in `packages/tui/src/runtime.rs` constructs one
`bmux_tui_runtime` owner for terminal input, bounded application admission, commands,
subscriptions, timers, redraw coalescing, and presentation cadence. Bcode continues to own
`ActiveChat`, session-view adaptation, permissions, client effects, transcript layout, image
composition, navigation, and all other product semantics. BMUX runtime types do not enter portable
frontend or plugin contracts.

Chat, pickers, dialogs, palettes, and plugin surfaces are serialized by that root
program. `TerminalShell` retains one terminal guard across onboarding, local initialization,
review surfaces, and chat transitions; standalone wrappers enter their own shell only at an
independent product entry point. Plugin CLI contributions classify daemon requirements from
parsed command arguments, so a surface-only command can defer initialization until the shell
owns the terminal. Local preparation displays progress while terminal/app construction remains
foreground. An exit requested during an already admitted initialization waits for settlement;
ambiguous failures offer navigation/close, never automatic mutation replay.

Mounted plugin surfaces drain async effects through the generic host, with exclusive access to
surface state until completion. Completion restores foreground polling and navigation; borrowed
chat returns to its retained surface only on explicit navigation or attach failure, not merely on
successful attachment. Plugin-owned surfaces retain generic structured fallbacks when rich
adapters are unavailable or disabled.

Reliable session and terminal updates use bounded admission. Request-draft paint handoff, hit maps,
cursor state, and image-scene ordering remain Bcode-owned and are acknowledged only after successful
presentation. Bcode resolves the BMUX TUI crates from `master` with no local path override, so the
exact revision is whatever `Cargo.lock` records rather than a value duplicated here. Render cadence
limits presentation only and never delays semantic updates, authorization, cancellation dispatch, or
canonical execution.

## Startup discovery and execution selection

Optional native-account discovery does not gate ordinary provider startup. A usable provider
selection continues directly; a broken explicit provider selection stays on its own recovery path
instead of being replaced by an installed native account. Missing native instance configuration
is not evidence of missing provider credentials and does not open a native-observation welcome screen.

Model and execution choice uses one switcher everywhere: `/model` draws it over the
conversation, and startup and backend changes show it on its own screen. It opens before
inspection starts; discovery then reports each source (a native tool, an approved credential
connection, a provider, credentials that could be connected) as it is checked, and a source
that fails shows its reason under its own heading without affecting the others. Search, close,
and Setup stay available throughout. Discovery registers native tools that are already signed
in, so their models can be offered; it selects, launches, and persists nothing else.

The list groups choices under the current model, favorites, recent choices, and then each
source in a fixed order. Typing ranks matches across sources with the shared completion
matcher. The selected row's details, reasoning effort (for provider routes, where Bcode sets
it), and any fix it needs (connect, approve again, set up) appear beside the list, or as a
two-line summary beneath it when the modal is narrow. A comparison table lists each model once
with sortable columns. Keys belong to the `model_switcher` keymap scope; pointer input routes
through the layout the switcher last painted, so hover, wheel, scrollbar, row selection, and
button hits always match what is on screen.

A choice that changes only the Bcode agent's model applies in place, with its effort applied
after the model change lands. A choice that needs a native tool or a new conversation, and
Setup, hand the terminal to the shell, which carries them out and returns to the conversation.
One Enter is the whole choice: the switcher says beforehand that it opens a new conversation.

The first frame is made of what is known locally: provider previews, which cannot be chosen yet,
and the models that each native tool listed last (`bcode_model_catalog::agent_models`), which can.
Discovery then asks each tool on its own, so that a slow one holds up no other, and replaces its
rows. An answer never moves the selection, because an Enter for the row on screen may be on its way:
if the answer lacks the selected row, that row stays as unavailable. Inside a conversation the
switcher selects nothing by itself but the conversation's own model. Elsewhere, until all sources were
asked, only a row that a tool listed itself or whose access is confirmed is selected without the user. The files are read off the UI
thread when a conversation opens, ahead of the first picker.

A native tool starts behind its conversation (`AgentStart`), which the same root shows with a
composer from the first frame. Messages wait there as pending rows. When the tool has its session,
the runner stops reading the terminal, the root handles every key that was read, and only then the
terminal goes over to the session's own root with the draft and the waiting messages. If one of those
keys opened something else, the runner reads the terminal again (`InputGate`) and the handover waits;
if it led to another conversation or closed Bcode, there is no handover. The session's root sends the
messages one after the other.

Keys and pasted text that no view has handled yet have one owner outside of all views
(`TypedAhead`). A view that ends for another one, after a choice in the model picker, to open
another session or to attach again, stops the reading in the same way, but handles no further key:
it keeps them there. So do the picker on its own screen, once a conversation follows it, and the
screens in between. A view that is open and asks the user nothing takes them, in order, before newer
ones. While a session still opens, the status says that typing is kept. While a view ends to attach
again, Ctrl-C and the exit key still close Bcode. Setup, the picker on its own screen, the session
list, a native login and a session in another place drop what was typed before them, because it was
not meant for those. If a choice fails, a session does not open, or the agent does not run, the text
goes into the composer and is not sent, because it was meant for somebody else. The same holds if
the agent asked something when the view ended: the text may be a part of the answer.

Views, the picker and the screens in between read the terminal through `run_with_input`, whose
reader finishes: it passes on all that it has read before the next screen reads (`TerminalWaitInput`
for the screens in between).

An agent that ended is resumed in the same way behind its open conversation: the request to resume
it does not end the view, which takes text until the agent is there. What the view leaves behind
then (`Carried`) includes a message on its way. Attaching again afterwards keeps the conversation on
the screen, and Ctrl-C closes Bcode meanwhile. The same holds while it is looked up whether the
session is free after a failure. If it is not, a view without a session follows and tells the text
in a notice, because its composer belongs to the draft of the launch directory. Each start has an
identity, so that an agent which is ready after the user left its conversation does not take over
another one that waits for its own. If the daemon refuses a message because the agent of the session
is starting, perhaps for another window, the message waits; if the agent is gone, the text comes
back and Bcode asks for a model.

Recent and favorite choices are runtime state (`model-choices.toml`), keyed by nonsecret route,
model, and connection identity. Remembered provider choices do not require optional catalog
discovery; remembered native choices inspect only their selected instance. Existing first-run
provider enrollment and selected-route recovery remain explicit pre-session journeys.

## Command completion presentation

Command completion preferences are renderer-neutral and configured separately from terminal
geometry and theme roles:

```toml
[presentation.completion]
match_mode = "fuzzy"               # fuzzy, prefix, substring
sort_order = "alphabetical"        # empty query
filtered_sort_order = "relevance"  # relevance, alphabetical, inherit
```

Relevance ranks command-name matches ahead of description-only matches. Within each field,
exact matches precede prefixes, boundary substrings, other substrings, and scored fuzzy matches.
Equal matches use deterministic command-name ordering rather than discovery source priority.
`inherit` uses the empty-query order. These preferences do not change command execution or
permission semantics.

## Session picker and search scope

The session picker defaults to **This directory** and offers a TUI control for switching to
**All directories**, both at startup and when opened during a session. Discovery scope is
process-local presentation state, not a change to declarative configuration or session cwd.
All-directory discovery covers native Bcode sessions in the selected state location and configured
readable locations; it does not search the filesystem for stores or enumerate external imports
across unknown directories. Foreign-location sessions remain discovery-only in this picker:
opening them requires connecting to their owning state location. Catalog pages and their
continuations keep global browsing bounded; global metadata filtering uses substring matches
against ID, title, and cwd rather than the local match-mode preference.

Opening a session preserves its canonical working directory, including tool execution and project
context, regardless of where the client was launched. A missing directory must not implicitly
be replaced with the launch directory. New-session creation still uses the launch directory.

The TUI keeps local canonical-summary filtering distinct from transcript search. Local filtering is
renderer-owned ephemeral state and may match title, session ID, working directory, import source,
and generic derivation metadata already present in portable summaries or plugin contributions. It does not invoke providers or imply
transcript coverage.

Ctrl-F explicitly starts bounded transcript search from the current picker query. The picker uses
the portable client contract through a 150 ms replaceable, generation-gated effect, so input and
catalog updates remain responsive and stale completions cannot replace newer results. A bounded
multi-result view exposes canonical summary title, canonical session/sequence, exact hydrated
timestamp when available, content kind, provider/rank, bounded preview/truncation, hydration state,
and separate query/corpus completeness plus provider/failure counts. Inline `deep:`, repeatable
`content:<kind>`, and repeatable `provider:<id>` controls map to typed portable policy and filters;
shell/tool output fails closed unless deep mode is explicit.

Enter navigates only an exact canonical hydration through the normal bounded `AroundSequence`
projection attach and canonical sequence anchor. Stale, deleted, damaged, unavailable, missing, or
mismatched hydration cannot navigate. Provider previews never become canonical history. Picker
input, result selection/viewport, key routing, rendering, and hit surfaces stay TUI-local, and search
state emits no canonical events or persistence writes. Provider deadlines and cancellation remain
application-owned; renderer task replacement is not reconnect-safe replay or durable transport
resume.

## Semantic transcript boundary

The transcript engine holds its own `SessionView` as the sole canonical transcript reducer. Durable
and live session events are applied to it once per residency (SD1); its window operations report
`TranscriptChanges`, which the engine applies to identity-keyed units by stable item ID and
revision. Terminal code owns wrapping, Markdown projection, plugin adapter instances, layout caches,
viewport anchors, scrolling, hit testing, and draw cadence; it does not infer canonical transcript
identity, ordering, lifecycle, fallback, or stream integrity from raw events. The host shell keeps
a separate bounded `SessionView` of the attached session for shell state (runtime, title, tools,
plugin status, submission queue) and never presents its transcript.

Ordinary item revisions invalidate only the changed unit. Viewport preservation uses stable unit
identity plus a position inside the unit. Automatic movement is reserved for accepted user
submissions and the first visible content of a new assistant segment; subsequent semantic updates
preserve the current anchor, and manual scrolling detaches following.

Incomplete Markdown is renderer-local. Streaming projections visibly preserve accepted source
content, redact unsafe unfinished destinations, and converge to the normal projection once syntax is
complete. Semantic text remains unchanged in `SessionView`.

## Viewport reconciliation

Virtual space below the transcript is an explicit `TailSpace` navigation state, not bottom-follow
with a mutable growth allowance. It is BMUX overscroll limited to `viewport_height − 1` rows, so at
least one content row stays visible (VP2). Scrolling down at the bottom enters it and the status row
shows "N rows below latest" (C2). New content fills that space regardless of the manual-input grace
timer; reaching the viewport boundary resumes bottom-follow. Alternating growth and shrinkage must
not accumulate scroll drift.

Rows of the last visible entry that continue below the viewport are not newer content: growth in
that hidden continuation does not activate the latest-content bar. The bar appears only for a
distinct newer entry entirely below the viewport, or when the resident window is detached from newer
history (C18). Width reflow establishes fresh geometry rather than reporting output activity.

Automatic navigation admits nonempty units once by stable identity. Reordering, revisions, or
removing the tail cannot re-admit older units. Under the default `follow = "latest"` chrome policy
a follower stays at the latest content: new units, including a reply after a tool call, extend the
bottom without a hold. Under `follow = "reply"` a new assistant unit smoothly reveals its top and
holds it while that unit grows; a new non-assistant unit releases the hold into overflow following
without moving fitting content. Only content extending past the viewport bottom triggers bottom
alignment. Manual navigation consumes arrivals without scheduling movement.

Latest-bar visibility is a pure function of the units, the measured index, navigation state,
latest activity and the full transcript-region height, evaluated once at the end of every update
(F6). It is measured against the full region, so reserving the bar row cannot cause its own
visibility (C19); frame preparation only copies the stored decision. Restored positions are confined
to the surviving unit, and manual input cancels deferred sequence jumps and acceptance reveals
belonging to already-pending submissions; a later submission retains its own reveal (C14, C23,
C24). Unmapped rows retain unit-row fallback instead of snapping to preceding source content.

History-boundary input first traverses available rows, then retains unfulfilled movement while a
bounded page is fetched; page requests are issued ahead of the boundary (W5). Direction reversal
cancels outstanding movement in the other direction. The resident window bottom is not the session
tail.

Laid-out rows retain optional source positions alongside their geometry. Filesystem diff bodies,
shell terminal bodies, accepted Markdown source ranges and plugin adapter source ranges provide
correspondence without host interpretation of tool payloads; positions are namespaced by producer
within the owning unit and cannot authorize navigation or execution. Correspondence is resolved
before tail-space exhaustion, so growth above a reading position does not consume virtual space.

`NavState` (`bcode_tui_transcript::navigation`) is the sole navigation authority for following,
holding, reading and tail space (N1); the viewport stores no policy and only resolves positions
(VP1). Frame preparation and painting never mutate navigation, the resident window or units (CK1),
so there is no checkpoint or restore: a prepared but unpresented frame has no navigation side
effect (CK2). A successful presentation records the committed frame, publishes interaction scenes
and acknowledges latest-bar activity (CK3). Animation targets retain unit identity and are
re-resolved at every sample; animation deadlines only request a frame (N7). Missing units fall back
to a surviving document position, and missing source positions fall back to a clamped unit row.
Activity spinner frames and elapsed labels advance on accepted activity frames rather than
sampling wall time during drawing; full and partial presentations of the same state therefore
agree (F7, D7).

Drafts, contributions, and results share the same tool-surface composition function. Filesystem
write/edit previews and results declare full-block ownership consistently in native adapters and
manifests, preventing completion from adding a second host header. Other adapters retain explicit
inline/transcript/full-block composition and generic fallbacks.

Detached Markdown anchors retain an exact source byte position from the accepted projection's
selection provenance. On width changes that position resolves against the new accepted projection,
so wrapped paragraphs do not rely on the old intra-item row. Each projected row that shows source
text maps to the first source byte it shows, read from the same projection's selection provenance
(C24); streaming revisions skip provenance and fall back to unit-row anchors until the unit
completes.

Filesystem diff correspondence is emitted by the BMUX diff layout pass for both unified and
side-by-side layouts. Keys identify old/new fragment-relative source lines, including while draft
line numbers are unknown; completion's absolute file line numbers do not change those keys.
Chrome, omission rows, and clipped lines do not receive source identity. Two sides may map to the
same rendered row. Native adapters return rows and correspondence together through `layout`.
Wrapped positions resolve to their owning
source line, not an invented byte-perfect position within the line.

Installed frontends answer with rows, correspondence and selection together under one revision, so
these never come from different states. The TUI scopes source identities to their producer and resolves retained positions by range containment, not physical
row offsets. Shell captures additionally scope identity by invocation and capture epoch; live
content changes, capture scope changes, and replay resets invalidate old correspondence.
Width-only changes reuse BMUX logical coordinates and may request an anchor-centered bounded
window. Bottom-follow clears that local request. Unavailable positions use item fallback.

Positioned shell output supports local horizontal wheel scrolling and right-click focus, then
Left/Right or Home; Escape releases focus. These events never become invocation input and do
not resize the PTY. The transcript routes them from the presented frame's content targets:
plugin shell screens receive them through the plugin's content events (`shell.terminal.*`
keys once focused), and canonical shell screens keep a host-local column offset per item,
eight columns per wheel tick or Left/Right key, clamped to the widest shown line. Focused `e` toggles an expanded inline screen window (up to 128 rows);
Up/Down and PageUp/PageDown navigate source screen rows. This is an inline expansion, not a
separate full-screen modal. Normal transcript scrolling exposes the expanded rows.

A running shell command can also be typed into, whether or not a full-screen program runs in it:
right-click its output to focus it, then `i` (`shell.terminal.input`) starts typing, after which every key, Escape included, and every paste become invocation input for that
command, encoded as a terminal keyboard sends them (with the program's cursor-key mode, and
bracketed pastes when the program asks for them). `ctrl+]` (`shell.terminal.input-exit`) stops
typing, and typing ends with the command. A row under the command says when keys go to it. The
adapter makes the input through `PluginTuiVisualAdapter::content_invocation_input`; the host
sends it in order on one connection.

An installed frontend decides about one key, paste or click at a time (`visual-event`). What comes
after it waits in the TUI, except for scrolling and pointer motion, and is routed again in its order
once the answer is there. So no key overtakes another, and keys that follow the end of the command
go to the composer as they do for a bundled frontend: the adapter gets the last bytes and payload of
its card before the key. Each event has an
id that its answer carries, so an answer is only ever for its own event, also when the user went on
to a dialog or another session and typed into the content of the same or another frontend there.
Input that was typed into an invocation goes to that invocation, whatever is shown by now, and what
waited behind it is offered to the same content in its order. What that content does not take reaches
nothing else: the TUI says that some input was not used. It says so too if a reloaded configuration
replaced the frontend, and if the frontend stops, that the last input was not sent.

Native shell selection uses BMUX cell geometry and UTF-8 source bytes, not painted-row offsets.
Soft wraps share one logical-line identity; hard-line transitions insert newlines. Clipped wide
screen fragments are not selectable. The host retains bounded source text with successful
presentation and rejects revision mismatches or unavailable ranges on copy. Cross-window
selection beyond retained visible source text is unavailable rather than guessed. An adapter of an
installed frontend selects the same way. This introduces no terminal types into public
frontend/session contracts.

### Published dependencies

BMUX and MoosicBox are resolved from their published `master` branches, with the
resolved commits recorded in `Cargo.lock`. No sibling checkout or local Cargo
patch is required. MoosicBox keeps Turso allocator-neutral unless its explicit
`turso-mimalloc` feature is selected; Bcode leaves that feature disabled.

## Accepted Markdown projection scheduling

Transcript Markdown has one accepted projection per resident unit. Rows, contribution geometry,
anchors, focus targets, hit testing, and rich-presentation slots all consume that same retained
result; consumers must not independently reparse transcript source. The item layout cache keys
each projection by unit, revision, a fingerprint of every Markdown option and the theme, and
width, and replaces it only with a projection for the exact new key (L7, D2); units leaving the
resident window drop theirs, so neither streaming revision count nor resize history grows retained
state.

Images and Mermaid diagrams reserve fixed placeholder rows (L8). Host-side workers (the bounded
image loader and native `bmux_mermaid` drawing) render the slots of visible units, then up to
two resident units on each side, outside drawing, with one active and one replaceable pending
request per kind. A result is installed only when its unit is still resident at the same layout
revision and the slot has the same contribution id and source key; installation is a revision of
that unit only. Accepted row-count changes keep the reading position through the unit's source
anchors.

## Plugin visual adapters

The TUI resolves plugin visuals by stable `<plugin-id>/<adapter-id>` references. Configure explicit
selection under `[tui.visual_adapters]`:

```toml
[tui.visual_adapters]
preferred = ["example.shell/shell-card", "bcode.shell/shell-run-terminal-card"]
disabled = ["example.experimental/unstable-card"]
```

`preferred` is descending user preference. Compatible entries listed there precede unlisted
candidates. Remaining order is manifest priority, producer-default preference, then deterministic
plugin and adapter IDs. `disabled` removes an adapter before availability checks. Missing,
malformed, failed, or timed-out adapters advance to the next compatible candidate; the bounded
canonical tool fallback remains last.

Reloading composed configuration rebuilds the TUI presentation host. Adapter order, disabled state,
and plugin enablement therefore apply at the supported config reload boundary, and old adapter
registries, caches, artifact state, and pending work are disposed together. Active
invocations render through the rebuilt candidate hierarchy, those of installed frontends with a
placeholder until the first answer. Replacing the bytes of an already loaded
native dynamic library is not hot-swapping: restart Bcode to load a new library artifact. This
reload behavior transfers current semantic state; it does not claim durable adapter replay or
resume semantics.

An adapter is written once, as a `PluginTuiVisualAdapter` of the plugin's frontend. A browser shows
the same: it has no plugin code, so it sends a payload to `bcode web`, whose own plugin frontends
render it (`card-request` and `card-answer` of `tui-visual`). A bundled one
renders while the transcript is brought up to date. An installed one renders the same payload on a
thread of its own (`render-visual` of `tui-frontend/v11`), and neither layout nor a frame waits for it:

* Until the first answer a card is one row, always the same. After that it keeps its last answer,
  cut to a new width at once, until the next one. This spans a tool's draft, request and result.
* Input for a card goes first, then artifact bytes and cards in turn. The next bytes of an artifact are
  only fetched once the adapter took the last ones. After a reloaded configuration, adapters start
  without any bytes and get them all again.
* A newer payload of a card replaces one that still waits. Answers that are out of date by then are
  shown, so streaming output moves. Waiting cards take turns, newest and oldest first.
* A card may take 5 s. A frontend that takes longer, or fails four times in a row, renders no more
  cards; one that fails for a single card (a visual is at most 1 MiB) only gives up that card.
  These show through the next candidate, and the log says why once.
* At most 64 payloads wait for a frontend, the cards of more ask again when there is room. Answers of
  at most 1024 cards and 64 MiB are kept to go on from.

The TUI validates the answer and retains ownership of layout, lifecycle/timing chrome, viewport,
hit testing, and terminal paint. Interactive actions remain on the typed interaction/surface
contracts.

## Successful presentation ownership

The managed BMUX runtime treats a successful terminal presentation as a generic lifecycle boundary.
`BcodeRuntimePresenter` only draws and captures terminal-owned layout, hit-map, cursor, image, and
commit statistics. After that presenter succeeds, `BcodeRuntimeModel` receives the runtime's neutral
presentation-commit callback. Bcode may then release a TUI-owned paint barrier, apply one deferred
semantic update, and request another cadence-limited frame through the normal runtime invalidation
path. Failed presentations do not release paint barriers.

This boundary must remain terminal-local. Provider deltas, session events, and `SessionView` continue
to model renderer-neutral semantic revisions; they do not acquire frame, paint, damage, viewport, or
BMUX runtime concepts. Conversely, BMUX knows only that a presentation committed and never learns
Bcode session, tool, plugin, provider, or filesystem semantics.

## Smooth stream scheduling

Configured live text smoothing remains semantic state in `SessionView`, not terminal rendering logic.
The host applies the streaming policy to the transcript engine's `SessionView`, schedules its
presentation deadline on the transcript timer, advances the view when due, and the engine adapts
only changed `SessionView` items into transcript units (D13). It does not split provider chunks or
evaluate interpolation curves.

`[presentation.streaming]` is frontend-independent: `smooth = false` (`enabled` is accepted as an
alias), `graphemes_per_second = 0`, or `max_lag_ms = 0` restores immediate chunk presentation. The
`curve` selects `linear`, `ease_in`, `ease_out`, or `ease_in_out` for bounded catch-up. The default
`graphemes_per_second = 300` advances accepted text at a steady nominal rate across provider chunk
gaps. `max_lag_ms = 40` limits backlog age and is bounded to 1000 ms, increasing the effective rate
when necessary. Presentation advancement requests transcript-local damage and still respects
`[tui.render].max_fps`; cancellation, permissions, execution, canonical stream validation, and
model-turn terminal flushing do not wait for terminal cadence.

### Live modes

`live` chooses what content shows while it is still arriving, globally and for each kind:

```toml
[presentation.streaming]
live = "render"          # render | source | hidden
smooth = true

[presentation.streaming.markdown]       # assistant reply text
live = "inherit"         # inherit | render | source | hidden
smooth = "inherit"       # inherit | true | false

[presentation.streaming.reasoning]
live = "inherit"
smooth = "inherit"

[presentation.streaming.pages]          # page fences and page tool arguments
live = "inherit"
interval_ms = 50         # minimum time between streaming page layouts

[presentation.streaming.tool_previews]  # previews built from streaming tool arguments
live = "inherit"
```

| Kind | `render` | `source` | `hidden` |
|---|---|---|---|
| Markdown | Formatted progressively | Plain text as it arrives | One `writing… N words` line |
| Reasoning | Formatted progressively | Plain text | One `reasoning… size` line |
| Pages | The live page | The fence's HTML as a code block | One `Writing page Title… size` line |
| Tool previews | The plugin's draft visual | The raw partial arguments | The tool's header line only |

Completed content renders the same in every mode. A kind's own value wins over the global value,
and `inherit` takes the global one. Page fences take the Markdown kind's smoothing; tool
arguments are never smoothed. A page fence follows the pages kind's live mode even inside
Markdown streaming in another mode. Until the terminal can lay out a page that is still being
written, `render` shows a streaming page fence as its source.

The resolved policy is `StreamingPresentationPolicy` in the session-view models. The transcript
engine applies smoothing to its `SessionView` and the live modes to layout, and the browser host
uses the same engine. A request-draft visual adapter receives the tool previews' mode in its
visual context (context version 4) only for modes its tool presentation lists in
`request_draft_live_modes`; for any other `source` or `hidden` mode the host shows its own
default above.

### Streaming configurator

`/streaming` and the `Streaming: Configure` command-palette action open an opaque TUI-owned
comparison surface. A fixed, bounded source schedule constructs each typed stream event once and
feeds it to two isolated, disposable `SessionView` projections: an immediate raw projection and a
projection using the selected normalized policy. The surface never reads or mutates the active
session projection or canonical history.

The root runtime schedules only the earliest source-arrival, shared-presentation, or completed-hold
deadline under `bcode.streaming_configurator`. Closing, applying, cancelling, pausing, or replacing
the surface removes that deadline when no work remains. Normal widths use matched side-by-side
preview panes; widths below 86 columns stack the panes, and content areas below 54 by 24 render a
bounded resize explanation.

The provider simulation is also configurable while playback is running. Named Balanced, Choppy,
Bursty, and Sparse presets set bounded target chunk size, chunk-size variation, base interval, and
interval variation values; direct numeric edits switch the scenario to Custom. A fixed long Markdown
response and deterministic factor sequences keep runs reproducible while producing varying chunks
and gaps throughout. Source-policy changes re-plan only the undispatched suffix and replace the next
source deadline without retracting accepted text. Source simulation settings remain ephemeral and
are excluded from Apply and Reset persistence.

The previews bottom-follow long output by default. Shared Page Up/Page Down navigation suspends and
restores synchronized following, while End returns directly to latest output. Restart resets viewport
following and begins the same long response from byte zero using the current source policy.

A kind selector (Global, Markdown, Reasoning, Pages, Tool previews) picks what the live mode and
smoothing rows edit. A kind's row shows what an `inherit` value resolves to, and Pages and Tool
previews show the smoothing they follow instead of a choice. The sample streams a reasoning block,
a reply with a table and a small `page` fence, and the arguments of a write tool call. One preview
pane renders the sample immediately with every kind rendered; the other renders it with the
selected settings, through the transcript's own producers, so each mode can be seen before
saving. Plugin draft visuals are not routed in the sample, so tool previews show the host's
draft card there.

The configurator's controls are composed from BMUX `ActionRow` components with stable interaction
IDs. Rendering commits the component geometry used by subsequent mouse routing, so responsive
reflow cannot leave stale hit targets. Mouse events are captured by the opaque surface and
component-owned hover, press, and click policies drive the kind, live, smoothing, curve, numeric,
Reset kind, Reset all, Apply, and Cancel interactions.

Apply updates the active TUI policy immediately and asynchronously persists an override in
interactive `tui.toml` user state. The override is merged over declarative
`[presentation.streaming]` field by field during startup and configuration reload: the smoothing
switch, curve, rate and lag are always stored, while the global live mode and each kind's fields
are stored only when they differ from configuration. A kind set in configuration therefore keeps
its value when the global setting is changed at runtime, and a later configuration change to a
field the override does not store still applies. Reset kind returns the selected kind's settings
(the global settings for Global) to their declarative values before Apply; Reset all clears the
whole override and immediately applies the latest declarative settings. Cancel changes neither
active nor persisted policy. Keys of the stored override this build does not know are kept. Theme
and streaming updates use sibling-preserving read-modify-write state updates; none of these
interactions creates or modifies declarative configuration.

## Draw cadence
`[tui.render]` controls terminal draw cadence.

* `max_fps = 60` is the default.
* Values from 1 through 240 are used directly; larger values are clamped to 240.
* `max_fps = 0` disables cadence limiting.
* Reloaded TUI configuration applies the new cadence without changing semantic event processing.

Semantic events continue to update application state immediately. The cadence limits terminal draws only; it does not delay cancellation, permission handling, execution state, checkpoint validation, or artifact decoding.

BMUX `Terminal` retains the previous frame and reports `DrawStats` from its ANSI cell-diff flush.
Bcode records `tui.frame.changed_cells` and `tui.frame.full_repaint_total`; repeated same-size draws
therefore use BMUX's retained-buffer changed-cell transport. Stable timer and animation updates also
use bounded terminal-space damage so Bcode composes only the affected chrome or transcript viewport,
while resize, structural change, theme transition, or explicit backend reset may repaint fully.
Production telemetry remains the guard against changed-cell or regional-composition amplification.

## Projection and presentation boundedness

Each resident unit keeps exactly one accepted Markdown projection, keyed by identity, revision,
complete render options and width (L7); units leaving the resident window drop theirs.

Bcode owns semantic invalidation and maps stable temporal work to terminal-space damage. Cursor blink
repaints the composer and activity/spinner cadence repaints the status row. Transcript-only changes
(scrolling, motion frames, focus traversal, disclosure, selection, accepted spinner frames) repaint
the transcript region alone, and a frame that differs from the committed one only by scroll position
uses `Damage::Scroll` with terminal scroll-region acceleration (F5). BMUX coalesces those bounded
regions and retains cells plus cursor, focus, hit, and image metadata outside them. Structural
changes, theme transitions, resize,
reset, route changes, onboarding, overlays, and plugin surfaces still use full damage. Animation phase
is derived from monotonic elapsed time so delayed or coalesced frames catch up rather than slowing;
the final latest-bar deadline repaints its stable state before scheduling stops. This process-local
retained presentation does not define transport retention, acknowledgment, replay, conflict handling,
reconnect safety, or durable resume.

## Performance verification

Use `scripts/capture-tui-product-latency.sh` for the Bcode latency/RSS gate and
`bmux-perf-tools run-benchmark --manifest perf/tui-runtime-render.toml --profile normal` in BMUX for
the generic runtime/render gate. Both enforce the documented 100 ms p99 ceiling; the Bcode probe also
enforces its RSS budget. Generated artifacts contain workload, environment, revision, distribution,
and gate metadata.

## Filesystem multi-edit results

New batch outcomes include an optional `edit_previews` envelope (version 1) per
committed or unchanged file. It contains verified replacement fragments in request
order with original and resulting line numbers. The TUI renders one card per edit,
matching the live proposal's grouping rather than combining distant edits into a
single region. Unknown preview versions or previews attached to unsuccessful
outcomes fail closed. Absent envelopes retain the historical batch presentation.

Preview text is bounded by the tool's existing 4 MiB aggregate request-text and
1,024-edit limits, not the legacy 16 KiB/file and 64 KiB/batch combined-diff limits.
Unchanged gaps are not included. Legacy change metadata and retained sources remain
available for compatibility; preview text is excluded from the compact model-facing
result. This does not change live draft limits or introduce artifact pagination.

## Embedded command formatting

The shell plugin extracts statically associated interpreter arguments and stdin heredocs before
language presentation. Python uses the published Ruff Rust formatter libraries (separate crate
versioning from the Ruff application), with explicit defaults and an 88-column language policy.
Formatting does not discover project configuration, execute Python, or change command bytes.
The Nix development environment requires Rust 1.97 or newer for these libraries.

Complete admitted Python programs receive syntax-aware indentation, spacing and line breaking.
Invalid or incomplete programs retain their input bytes with tolerant syntax highlighting; formatting
disabled bypasses Ruff entirely. JavaScript currently retains the conservative parser-backed adapter;
a full formatter replacement requires separate backend and correspondence validation.

Formatter output is a separate display source. Its input-region association supports stable anchors,
but is not exact scalar correspondence: rewritten Python has no fabricated source-selection cells.
Whole-command copy remains the original command, including removed punctuation and original quotes.
Repeated region associations use generated-row anchor fallbacks instead of overlapping source ranges.
Heredoc bodies reuse their existing line boundary rather than gaining a blank line during composition.

Admission bounds bytes, syntax depth and traversal before formatting; accepted output and fragments
are capped, and projections are cached independently of terminal width. Ruff has no cancellation
callback: these limits do not claim a hard deadline or interruptibility. Local budget failures retain
the enclosing source presentation and report a bounded limitation. BMUX owns terminal wrapping,
clipping and measurement; language line width does not derive from terminal geometry.

## Interactive tool presentation

`[tui.interactions]` controls terminal presentation for active plugin-owned interactions.

```toml
[tui.interactions]
placement = "transcript"
offscreen_focus = "retain"
```

* `placement = "transcript"` is the default. The active surface occupies its semantic interaction
  transcript item and scrolls with ordinary transcript content.
* `placement = "pinned"` pins the same surface above the composer. The overlay does not change
  transcript layout, and the host underpaints its complete rectangle before plugin rendering.
* `offscreen_focus = "retain"` is the default. Keyboard input continues to reach the active inline
  interaction while the user scrolls backward for context.
* `offscreen_focus = "suspend"` routes ordinary input back to the composer while the inline item is
  fully hidden. `tui.interaction.focusActive` restores the item into view; its default bindings are
  Ctrl-I and Alt-Q (many terminals send Ctrl-I as Tab) and it can be remapped under
  `[tui.keybindings.chat]`.
* A request the session does not wait for (a question left open in the background) leaves the keys
  with the composer. A click on it or `tui.interaction.focusActive` turns to it, and the same key
  again goes on to the next open one; Escape or a click elsewhere returns to the composer and
  leaves the question open. A host-owned row below the surface says so. One surface shows at a
  time: a newer request replaces an open question the user has not turned to, which comes back
  when the newer one ends.
* No key, paste or click answers a request the user could not read. Its focused control (for a
  click, any part of it) has to be on a presented frame with nothing over it, and then 500 ms have
  to pass without input; earlier input starts that time over. Until then the composer keeps the
  keys and a click on the request does nothing. A request that a dialog covered has to be read
  again. This holds for every surface kind; the browser surface follows the same rule
  (`bcode_tui_components::answer_guard`).
* The permission dialog comes up on its own too, so it follows the same rule for its keys, its
  digits and its clicks. It holds the keys from the start: what is typed before it could be read is
  dropped, not sent to the composer. Ctrl-C on a native agent's approval stops the turn at once.
* A surface that cannot open says why in the status row. Transient failures are retried with a
  growing pause; a permanent one (no renderer for it, an invalid request) is not, and neither holds
  up other requests.

Placement and off-screen focus are renderer-owned and apply on configuration reload without changing
controller or exchange state. Interaction values and validation remain plugin-owned. Host-configured
composer edit, selection, newline, and submit bindings are adapted through the terminal plugin host.

The transcript engine reserves an inline interaction's complete bounded logical extent in its
interaction unit, so the transcript scrolls and anchors around it like other content. After each
frame the host places the surface over the reserved unit's visible rows from the same prepared
snapshot; a reservation scrolled out of view, clipped away or not current has no placement and
registers no hit regions (B3, B7). Each frame renders only the visible logical slice. There is no interaction-owned whole-question viewport or full-height scratch
buffer. The host caps logical extent at 4,096 rows and visible work at 512 rows and 131,072 cells.
Committed geometry is shared by drawing, cursor projection, hit testing, and mouse translation.
Pinned mode uses a host-owned viewport keyed by interaction identity and the renderer's focused-row
hint. Only one queued interaction is active at a time; authoritative resolution removes active,
opening, or queued state without reopening later.
Question requests are bounded to 32 questions, 100 options per question, 16 KiB question text, 4 KiB
option labels, and 64 KiB custom answers; custom inputs display at most six content rows at once.
Unknown or disabled adapters remain bounded static transcript rows with required/optional status.
