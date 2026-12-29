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
In the registry, malformed strokes and conflicting registrations return errors rather
than silently falling back. The TUI leaves out the configured bindings that cannot work
and [names them when it starts](#bindings-without-effect). Its help command lists registered actions and their effective
bindings, including unbound actions.

A plugin surface handles the actions of its own scopes. An action that a plugin declares in
one of these scopes of the host runs the plugin's command with the same ID, as the command
palette does:

* `chat`, `transcript_focus`, `monitor`, `slash_palette`, and `visual` for a focused tool display;
* `permission`, `session_picker`, `session_rename`, `session_delete`, `session_search`,
  `skill_picker`, `model_switcher`, `auth_pool_picker`, `appearance_picker`, `command_palette`,
  `timeline`, `jobs`, `thinking_dialog`, `streaming_configurator`, `child_follow_up`,
  `working_directory` and `worktree_create`, while that dialog is open.

A narrower scope and focused content come first: a chat key goes to a running command that you
type into, and not to the plugin. Other scopes of the host, such as those of the setup, run no
plugin commands. For example, the [Vox plugin](../plugins/vox-plugin/README.md) declares its
dictation commands in `chat` without default keys:

```toml
[tui.keybindings.chat]
"ctrl+r" = "vox.toggle"
```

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

The [conversation workspace](#conversation-workspace) quick switcher defaults to `Ctrl+G` in chat.
The inbox (`tui.inbox.open`) defaults to `Alt+I` in chat; see [the inbox](inbox.md#notifications).
Global session search (`tui.session.search`) is unbound by default, remains configurable, and
appears in effective action discovery.


Bcode's terminal keybindings are scoped and configurable in `bcode.toml`. Each table maps a key to an action ID. Set a key to `""`, `"none"`, or `"unbind"` to remove its default binding.

### Bindings without effect

When the TUI starts, one message in the transcript names each configured binding that
cannot work. The TUI leaves such a binding out, so default keys and typed text stay as they are
without it. A binding cannot work if:

* its action is unknown, in which case the message suggests the nearest name in that scope;
  the actions of a disabled plugin are unknown too;
* its action belongs to another scope, or is a plugin's in a host scope that runs no plugin
  commands;
* its key is malformed, or repeats or shadows another configured key of the scope;
* it is a key sequence in a scope of the host, whose screens take single keys;
* it uses the former `"app.exit" = ["ctrl+q"]` form.

Other programs, such as `bcode git`, read their own scopes from the same configuration, so an
unknown scope is only named if it looks like a mistake.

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
| `Esc` twice | Interrupt active work |
| `Ctrl+D` | Exit |
| `Ctrl+C` | Clear |
| `Ctrl+P` | Open the command palette |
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
"ctrl+p" = "app.command_palette"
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

`transcript` and `retain` are the defaults. `placement = "pinned"` fixes the active interaction above the composer. `offscreen_focus = "suspend"` returns ordinary input to the composer while an inline interaction is fully hidden; use `tui.interaction.focusActive` (`ctrl+i` or `alt+q`) to restore it. The same action turns to a question left open in the background, and `escape` returns to the composer without dismissing it.

A question takes keys and clicks only after it has been on the screen for half a second without input, so what you are typing when it opens stays in the composer.

## Permission dialogs

Permission prompts are modal: permission actions apply only while the dialog is active, and visible hints follow the configured permission keymap.

```toml
[tui.keybindings.permission]
"y" = "app.permission.approve"
"n" = "app.permission.deny"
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
| `Tab` | Show all projects, or only this one |
| `Alt+C` | Copy the selected session into a new one |
| `Alt+P` | Show older sessions |
| `Alt+R` | Read the list again |

[Go on with a session](sessions.md) describes the list.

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

## Conversation workspace

| Chat default | Action | Binding ID |
| --- | --- | --- |
| `Ctrl+G` | Toggle the quick switcher, even with a pinned sidebar | `tui.monitor.toggle` |
| `Ctrl+Shift+G` | Show or hide the passive sidebar | `tui.monitor.toggleSidebar` |
| `Alt+G` | Focus the pinned sidebar | `tui.monitor.focusSidebar` |
| `Alt+O` | Switch to the previous session, if available | `tui.session.previous` |

The activity strip doesn't take keyboard focus. With the sidebar passive, the wheel
over it moves the selection while typing still goes to chat. Drag the sidebar's border
to resize it, or its title to dock it elsewhere; its title row has window controls.
See the [session monitor](child-sessions.md#session-monitor)
for preview limits, unread counts and child permissions.

| Monitor default | Action with list focus (`monitor` scope) |
| --- | --- |
| `Up` / `Down` | Select a row |
| `Space` | Preview recent output without switching (`tui.monitor.peek`) |
| `Enter` / `Left` | Open the selection / the attached session's parent, if available |
| `e` | Switch between expanded management and the quick switcher (`tui.monitor.expand`) |
| `p` / `Esc` | Toggle pinning and return to chat / return without changing pinning |
| `n` | Jump to the next session needing attention |
| `a` | Review an available inline approval (`tui.monitor.review`); responding requires authority |
| `f` | Compose a child follow-up (`tui.monitor.followUp`); review before confirming |
| `/` / `c` | Edit the text filter / cycle quick filters (`tui.monitor.filter`) |
| `t` / `Right` | Switch Activity/Tree views / toggle a tree branch |
| `r` / `Alt+N` | Refresh / load the next child page when available |

While editing the filter, `Enter` returns to the list rather than opening a session.

## Command palette and slash commands

`Ctrl+P` opens the command palette in the normal chat scope. Type to filter and press `Enter` to run a command. Plugins can contribute commands and complete TUI surfaces to the same palette.

`/monitor` opens or refocuses the [quick switcher](#conversation-workspace).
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
bounded prompt selector on the newest prompt, which scrolls with the selection and the mouse wheel;
`/fork name=<name>` keeps the name for the chosen prompt. `/clone` derives the current stable session snapshot.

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
