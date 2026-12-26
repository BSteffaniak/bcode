# Vox: Bcode integration

How dictation reaches the Bcode TUI, and which boundaries it keeps. The
[plugin's README](../plugins/vox-plugin/README.md) explains how to build, configure and use it;
[Vox implementation boundaries](vox-architecture.md) covers the library.

## Plugin boundary

`plugins/vox-plugin` (`bcode.vox`) owns five user commands, a versioned control service and the
client-local frontend. It has **no tools**, model calls, transcript responses, clipboard effects,
process launches or implicit fallback paths. It is a bundled plugin: the `static-bundled-vox-plugin`
feature, part of `distribution`, registers it, and it can be disabled like any other. Microphone
capture and local recognition need the separate `vox-native-dictation` feature.

* `commands()` contributes `vox.start`, `vox.stop`, `vox.toggle`, `vox.cancel` and `vox.status` to
  the palette and to slash discovery (`/vox-start` and so on). They take no arguments: the daemon and
  `LocalFrontend` reject any, and the TUI ignores them. No active session is required.
* `VoxPlugin` contributes these commands and provides the control contract to the daemon, always
  without a local runtime. Daemon actions therefore fail with `local_frontend_required`, and daemon
  status says unavailable, never a synthetic Idle.
* The control contract is declared in BPDL (`plugins/vox-plugin/bpdl/vox-control.bpdl`) and
  generated into `service::contract`: `vox-actions/v1` `action(action)` returns
  `result<action-response { accepted }, vox-failure>`, and `vox-status/v1` `status()` returns
  `result<status-response { local_frontend, status: status? }, vox-failure>`. Acceptance does
  **not** mean successful transcription or delivery. Requests must be the generated clients' checked
  frames; unknown operations fail closed and input is bounded at 4096 bytes. Never retry mutations
  automatically. The action `retry` is for a runtime that types, such as the standalone service; it
  is no user command, because the TUI takes every text itself.

## Dictation in the TUI

Locality comes from where the code runs, never from payload fields, workspace hints or SSH presence.
The plugin's `tui_registry()` therefore registers its commands with the SDK's generic frontend
command registry (`PluginTuiRegistry::register_frontend_command`), and the TUI holds that registry:

1. The palette (`packages/tui/src/root_program.rs`) and slash commands
   (`packages/tui/src/chat_loop.rs`) first offer a plugin command to
   `PluginTuiPresentation::invoke_frontend_command`. Only a command that no enabled plugin registers
   there goes to the daemon. A registered command that fails reports its error and does not fall
   back.
2. The first Start or Toggle creates one embedded Vox runtime from `VOX_CONFIG`, shared by the five
   commands, with `DeliveryMode::Host` forced. Recognition and capture stay on the runtime's
   workers. After a failed load, the next Start or Toggle reads `VOX_CONFIG` and loads again.
3. On its ticks the TUI drains final text (`drain_frontend_text_completions`) and pastes it into the
   composer, unless a modal or child panel has the focus, in which case it waits. It never submits
   the text. Vox puts no transcript into status, command messages, logs or artifacts, and sends none
   to the daemon. Pasted text is ordinary composer text, though, so the TUI autosaves it through the
   daemon as part of the draft.
   On the same ticks it drains the runtime's messages about failures and settings without effect
   (`drain_frontend_messages`) and shows them in the status line.
4. When the TUI ends, `shutdown_frontend_commands` closes admission and shuts the runtime down.

A dynamically loaded frontend takes the same path through the `tui-frontend` contract. The reason of
a refused command arrives there as such a message as well, because the command runs on a worker.

## Other local consumers

These adapters serve clients other than the TUI, which does not use them:

* `service::LocalControl` has `action(&mut self, Action) -> bcode_vox::Result<()>` and
  `status(&self) -> bcode_vox::Result<Status>`. The service functions that call it normalize all
  failures rather than reflecting backend strings. A Failed status keeps its message, which the
  runtime writes for users.
* `frontend::LocalFrontend<C: LocalControl>::new(control)` binds an explicitly local resource
  without capture. `invoke(&mut self, &ServiceRequest)` dispatches either the control interface or
  `commands/v1:invoke` payloads. `shutdown()` sends Cancel, once, and reports failure. The adapter is
  neither `Send` nor `Sync`: create and use it on a dedicated **client-local** worker, not in the
  daemon or a UI event loop. Drop alone does not claim successful cancellation.
* `frontend::LocalService` connects to an explicitly started standalone Vox service through Vox's
  local owner-checked endpoint and never starts it. A transport error may follow an executed
  mutation; do not resubmit it. The standalone service's own configuration determines delivery.
* `LocalControl for bcode_vox::runtime::Handle` supports a deliberately client-owned embedded
  runtime, whose full shutdown remains the client's responsibility.

## Tests

`plugins/vox-plugin/tests/control.rs` covers the absent local host, adapter dispatch against a
side-effect-free fake, command mappings, shutdown cancellation, privacy redaction, payload bounds and
argument rejection. `plugins/vox-plugin/src/tui/tests.rs` covers the shared lazy runtime and the
draining of its text, and the tests in `packages/tui/src/plugin_tui.rs` the generic registry. None of
them opens a device or calls the real IPC service; microphone capture and live recognition need
explicit acceptance on the target machine.
