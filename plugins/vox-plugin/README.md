# Vox plugin

`bcode_vox_plugin` (plugin ID `bcode.vox`) provides local voice dictation in the
Bcode TUI, using the [Vox library](../../packages/vox/README.md).

## Usage

The plugin is part of the `distribution` build, but microphone capture and local
recognition are not. Build them in with the `vox-native-dictation` feature:

```sh
cargo build -p bcode --features distribution,vox-native-dictation
```

This feature needs the [Vox build prerequisites](../../packages/vox/README.md#build),
including the ALSA development headers.

The embedded runtime is Linux-only. Set `VOX_CONFIG` in the TUI's environment to
a Vox configuration file before starting it; see the
[example configuration](../../packages/vox/examples/config.toml). Local
recognition needs an installed model
([Vox workflow](../../packages/vox/README.md#workflow)).

Run these from the slash prompt or command palette. They take no arguments:

* `/vox-start` starts recording.
* `/vox-stop` stops recording and transcribes.
* `/vox-toggle` starts or stops.
* `/vox-cancel` discards the current operation.
* `/vox-status` reports the reason if the runtime has failed.

In the chat, keys can run the same commands. None has a default key; bind them in
`bcode.toml` by command ID (`vox.start`, `vox.stop`, `vox.toggle`, `vox.cancel`,
`vox.status`):

```toml
[tui.keybindings.chat]
"ctrl+r" = "vox.toggle"
"ctrl+x" = "vox.cancel"
```

While you type into a running command, it receives these keys instead.

The first start or toggle loads the runtime and already records; the recording is
transcribed once the model has loaded. If loading fails, the status line shows the
reason, and the next start or toggle reads the configuration and loads again.
Until then another process can dictate. Recording also ends at
`max_recording_seconds` (default 120). The final text is inserted into the
composer and is not submitted. No text is refused on the way there, so there is no
command to retry: `vox retry` is for the typing of the standalone service.

## Host wiring

* The `static-bundled-vox-plugin` feature enables this crate's `tui` feature,
  which compiles `bcode_vox_plugin::tui_registry` (also available as
  `bcode_vox_plugin::tui::tui_registry`). `bcode_bundled_plugins` registers it.
* Keep one returned registry per local frontend lifetime. It registers exact
  command IDs `vox.start`, `vox.stop`, `vox.toggle`, `vox.cancel`, `vox.status`
  through `register_frontend_command`; all share one lazy runtime handle.
* Generic keymap declarations use the same IDs in the existing `chat` scope.
  All defaults are deliberately unbound; see [Usage](#usage) for binding a key.
* Invoke `PluginFrontendCommand::invoke()` only from explicit local user actions.
  Initialization reserves local ownership and starts model/adapters on the Vox
  workers on the first Start/Toggle; recognition and capture stay on them.
  Registration, status, stop, cancel, text
  polling, and shutdown never initialize the runtime or read configuration.
* Poll `drain_text()` on a bounded/coalesced completion cadence after Stop (and
  during operation, since maximum-duration capture can finish independently).
  Any registered command can drain the shared slot; only the first call returns
  the final string. Insert literal text once into the currently focused editor.
  Never submit, log, serialize, retry insertion, or send it through the daemon.
  Continue polling beyond initial action acceptance until final completion.
* Call `shutdown()` on frontend detach/exit; it is idempotent across all five
  command handles, closes admission permanently and requests runtime shutdown.
  Shutdown is cooperative, not a claim that backend worker threads have joined.

## Configuration and boundaries

`VOX_CONFIG` must contain an explicit nonempty configuration path. No guessed
file, default model, auto-download, or cloud/clipboard fallback is selected.
Relative paths are resolved by ordinary explicit file access in the client
process. The configured recognition backend remains unchanged: an explicitly
selected cloud backend is not silently rewritten to local, nor used as fallback.

The adapter forces `DeliveryMode::Host` on the loaded configuration. It never
selects external typing, stdout, or clipboard sinks. It consumes actual
`Handle::take_final_text()` values (moving the string, without cloning a per-command
result). Action errors are normalized, including backend failure text. The runtime's
own messages, about failures and settings without effect, arrive once through
`drain_message()` of any command, never as an error of `drain_text()`.
Status invocation checks availability/failure; today's `invoke() -> Result<(),
String>` contract cannot return a rich Recording/Transcribing state. The separate
typed status service remains available for consumers needing structured status,
but the plugin's daemon-side provider cannot see this runtime and always reports
`local_frontend: false`.

This is an explicit **in-process frontend opt-in**, not the standalone service
singleton. It does not acquire the standalone IPC socket, but it does take the
same per-user capture lock as the standalone service. While one Vox runtime holds
that lock (a running `vox serve`, another frontend, or another registry), starting
a second one reports `Vox is busy`. Within this one registry all commands
share one `Handle`, and that runtime enforces one active operation. The existing
`LocalService` adapter remains useful for explicit standalone service consumers;
the daemon native plugin still has no microphone binding and fails actions closed.
