# TUI keybindings

## Contributor registry

The `bcode_keymap` crate owns `KeymapRegistry`; the terminal SDK re-exports it as
`tui::keymap::KeymapRegistry`, and standalone tools such as `bcode-git` use the crate directly
without the plugin SDK. Contributors register stable
namespaced action IDs, input scopes, descriptions, and default strokes through
`PluginTuiRegistry::register_keymap_action`. The frontend incorporates enabled
static TUI contributors and manifest-declared native dynamic plugin actions into
one effective registry. Dynamic manifests declare actions with `[[keymap_actions]]`
entries containing `id`, `scope`, `description`, and optional `defaults`.
Plugin surfaces query `PluginTuiHost::keymap_action` for dispatch and `keymap_keys`
for shortcut hints.
Libraries can use the same registry API directly. This is frontend-owned state,
not a process-wide singleton or a prerequisite for non-terminal operation.

```toml
[tui.keybindings.skill_picker]
"ctrl+i" = "tui.skill.invoke"

[tui.keybindings.scopes."metrics-dashboard"]
"ctrl+x" = "bcode.metrics.close"
"q" = ""
"escape" = ""
```

Binding an action replaces all its default keys within that scope. An empty action
ID unbinds a key. Configuration for unregistered actions is retained for subsequent
registration but cannot dispatch; `unresolved_actions()` exposes these references.
Malformed strokes and conflicting registrations return errors rather than silently
falling back. The TUI help command lists registered actions and their effective
bindings, including unbound actions.

Generic terminal controls receive BMUX adapter events only after a registered
semantic action resolves; unresolved keys never fall back to component defaults.
Literal text insertion is separate from shortcut dispatch. Explicitly overridden
or unbound keys are not reinterpreted as text by the shared control adapter.

Host-aware surface rendering and keymap preparation keep initial hints, measured
geometry, and dispatch aligned. Configuration/runtime replacement refreshes the
effective contributor snapshot; disabled plugins do not retain registered actions.
Standalone readers resolve the same configuration before entering terminal mode.
ASCII uppercase terminal events normalize to explicit `shift+letter` bindings;
use `shift+a`, not bare `A`, in configuration. Unicode literal input remains unchanged.

Bindings may be key sequences: whitespace-separated strokes such as `"g g"`.
`KeymapRegistry::resolve_sequence` reports a complete match, a pending prefix or no match, and
`continuations` lists the bindings that extend a pending prefix for "which key" hints.
`KeySequence` tracks pending input for one handler; a stroke that breaks a sequence is retried on
its own. A key cannot be both a binding and the prefix of another binding in the same scope:
conflicting defaults are rejected, and a configured key displaces prefix-related defaults.

The git client (`bcode git`) registers its actions in `git.*` scopes; see
[the git client documentation](git-ui.md#keybindings) for the scope order and default keys.

The session monitor toggle (`tui.monitor.toggle`) defaults to `Ctrl+G` in chat.
The inbox (`tui.inbox.open`) defaults to `Alt+I` in chat; see [the inbox](inbox.md#notifications).
Global session search (`tui.session.search`) is unbound by default, remains configurable, and
appears in effective action discovery.


Bcode's terminal keybindings are scoped and configurable in `bcode.toml`. Each table maps a key to an action ID. Set a key to `""`, `"none"`, or `"unbind"` to remove its default binding.

Key names use `modifier+key`, with `ctrl`, `alt`, and `shift` modifiers. Examples include `ctrl+d`, `alt+left`, `pageUp`, `escape`, and `enter`.

## Composer submission button

The native chat composer includes a unified Send control at its bottom-right.
Clicking the Send portion sends like Enter; only the arrow opens a menu with
**Send (steers a running turn)** and **Queue as follow-up**.
Choosing a menu item submits immediately and does not change the main button's mode.
The two pointer targets have independent hover/pressed feedback.

These controls add no keyboard bindings and do not change existing bindings. Keyboard
input dismisses the menu and continues through the normal keymap; clicking outside
dismisses it without activating content underneath. Empty drafts disable submission.
Resize and focus loss cancel pending pointer gestures. When the composer is too small
to display the complete control, it is hidden rather than leaving a partial send target.
Terminal mouse reporting is required for this fallback.

## Chat and transcript

Common defaults:

| Key | Action |
| --- | --- |
| `Enter` | Send: start a turn when idle, steer the running turn when it can take steering, otherwise queue a follow-up |
| `Ctrl+Shift+Enter` | Queue a follow-up |
| `Shift+Enter` | Insert a newline |
| `Esc` | Interrupt active work |
| `Ctrl+D` | Exit |
| `Ctrl+C` | Clear |
| `Ctrl+F` | Open search/command flow |
| `Page Up` / `Page Down` | Scroll the transcript |
| `Home` / `End` | Move to the start/end of the composer input |
| `Ctrl+Home` / `Ctrl+End` | Load the session start / latest content directly |
| `Ctrl+Up` / `Ctrl+Down` | Scroll the transcript one line |
| `Alt+U` | Focus transcript units (see [focus mode](tui-themes.md#focus-mode)) |
| `Alt+D` | Cycle every transcript unit collapsed, summary, expanded |
| `Up` / `Down` | Navigate composer history |
| `Ctrl+I` | Restore the active transcript interaction into view |
| `Ctrl+Shift+C` | Copy the current transcript selection |

With transcript focus, `Home`/`End` (`transcript_focus` scope) jump to the session start/latest
content and focus its first/last unit.

Transcript selection uses logical content rather than framebuffer text. Dragging from inside one
response constrains the gesture to that response; dragging from transcript-owned surrounding space
may span multiple items in transcript order. Selection follows scrolling, history loading, and
responsive reflow. Markdown responses copy canonical source where the rendered projection is
unambiguous, while unsupported transformed visuals use an explicit rendered-text fallback rather
than inventing source ranges. Copy success, absence of a selection, and clipboard failures are
reported in the normal status area. Clicking a disclosure header or section label (press and
release without dragging) toggles it; dragging selects. Neither moves keyboard focus.

By default, releasing the left mouse button after dragging a nonempty transcript selection copies
it automatically. Successful automatic or keyboard copying keeps the highlight for one second,
then clears the selection. Failed copying preserves the selection for retry. Configure this under
`[tui.selection]`; see [selection configuration](tui-rendering.md#transcript-selection-copying).

The copy binding is configurable, and clearing can be bound explicitly without changing the
existing Escape or Ctrl+C behavior:

```toml
[tui.keybindings.chat]
"ctrl+shift+c" = "tui.transcript.copySelection"
"alt+x" = "tui.transcript.clearSelection" # Optional; no default clear-selection binding.
```

For keyboard-only copying and persistent highlighting:

```toml
[tui.selection]
auto_copy_on_mouse_release = false
clear_after_copy = false
```

The composer is Unicode-aware. Arrow keys move by grapheme; `Alt+Left` / `Alt+Right` and `Ctrl+Left` / `Ctrl+Right` move by word. `Ctrl+A` / `Ctrl+E` move to the start or end, while standard character, word, and line deletion bindings are available. Active plugin text inputs consume these same configured edit, selection, newline, and submit actions.

Example overrides:

```toml
[tui.keybindings.chat]
"enter" = "tui.input.submitSteering"
"ctrl+shift+enter" = "tui.input.submitFollowUp"
"shift+enter" = "tui.input.newLine"
"escape" = "app.interrupt"
"ctrl+d" = "app.exit"
"ctrl+f" = "app.search"
"ctrl+i" = "tui.interaction.focusActive"
"pageUp" = "transcript.pageUp"
"pageDown" = "transcript.pageDown"
```

## Interactive tools

Terminal interaction placement and hidden-focus behavior are independently configurable:

```toml
[tui.interactions]
placement = "transcript"
offscreen_focus = "retain"
```

`transcript` and `retain` are the defaults. `placement = "pinned"` fixes the active interaction above the composer. `offscreen_focus = "suspend"` returns ordinary input to the composer while an inline interaction is fully hidden; use `tui.interaction.focusActive` to restore it.

## Permission dialogs

Permission prompts are modal: permission actions apply only while the dialog is active, and visible hints follow the configured permission keymap.

```toml
[tui.keybindings.permission]
"y" = "app.permission.approve"
"n" = "app.permission.deny"
"a" = "app.permission.alwaysAllow"
"d" = "app.permission.alwaysDeny"
"left" = "tui.select.previous"
"right" = "tui.select.next"
"enter" = "tui.select.confirm"
"escape" = "tui.select.cancel"
```

Depending on the request, the dialog can expose one-time, whole-batch, and remembered decisions.

## Session picker

```toml
[tui.keybindings.session_picker]
"up" = "tui.select.previous"
"down" = "tui.select.next"
"enter" = "tui.select.confirm"
"escape" = "tui.select.cancel"
```

The default session picker also uses:

| Key | Action |
| --- | --- |
| `Ctrl+F` | Search session transcripts |
| `Ctrl+N` | Create a session |
| `Ctrl+R` | Rename the selected session |
| `Ctrl+D` | Delete the selected session |

Transcript search uses discoverable keyboard controls: `Alt-M` cycles
terms/phrase/prefix/fuzzy/regex, `Alt-D` toggles ordinary versus explicit deep search, `Alt-S` cycles
sorting, `Alt-N` continues with the next provider cursor, and `Up`/`Down` update the bounded preview.
`Alt-I` inventories canonical compatibility, `Alt-G` uses two-step confirmation for canonical
migration, `Alt-B` starts the separate derived-provider backfill, and `Alt-X` cancels the latest
transient maintenance operation.

Optional textual controls include `mode:`, `deep:`, `content:`, `cwd:`, `after:`, `before:`,
`provider:`, `model:`, `agent:`, `tool:`, `status:`, `field:`, and `sort:`. Press `?` in search for
the accepted values. Deep mode may scan locally retained compressed shell/tool output; ordinary mode
excludes those scan providers. Search previews remain derived results; opening one hydrates the
corresponding canonical session location. Canonical migration and search indexing remain visibly
separate operations.

## Command palette and slash commands

`Ctrl+F` opens the command palette in the normal chat scope. Type to filter and press `Enter` to run a command. Plugins can contribute commands and complete TUI surfaces to the same palette.

`Ctrl+G` (`tui.monitor.toggle`) opens or refocuses the [session monitor](child-sessions.md#session-monitor)
from chat. `/monitor` also opens or refocuses it. The default view groups sessions by
activity. Press `t` to switch between Activity and Tree, `/` to filter, `f` to cycle
quick filters, `n` to jump to the next session needing attention, or `r` to refresh.
Press `p` to pin or unpin the monitor. `Esc` returns to the composer, hiding the
monitor unless it's pinned.

In the `monitor` keymap scope, `Up`/`Down` select a row, `Right` toggles a tree
branch, `Enter` opens the selected session, and `Left` opens the attached session's
parent when available. The footer shows effective bindings.

Global session search (`tui.session.search`) has no default shortcut;
open `/sessions`, then use the session picker's `Ctrl+F` search route.

Typing `/` in the composer exposes slash-command completion. Common commands include:

```text
/monitor
/sessions
/new
/plan
/build
/compact
/fork
/clone
/worktree
/skill
/thinking
```

Available plugin commands depend on the active plugin selection. `/fork` and `/clone` are supplied
by the bundled, disableable session-derivation plugin rather than by the TUI host. `/fork` opens a
bounded prompt selector; `/clone` derives the current stable session snapshot.

## Quick startup onboarding

The account chooser uses the `quick_onboarding` scope for navigation, confirmation,
close, connecting another account, and advanced setup. Its hints (including the
narrow-screen fallback) resolve the same effective bindings as dispatch. Advanced
setup remains available during enrollment through this scope; enrollment input
uses the existing `setup_connection` and authentication scopes.

```toml
[tui.keybindings.scopes.quick_onboarding]
"ctrl+j" = "tui.control.down"
"ctrl+y" = "tui.control.submit"
"ctrl+a" = "tui.quick.advanced"
"c" = "" # Disable the connect shortcut.
```
