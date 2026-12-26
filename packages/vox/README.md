# Vox

Vox is a standalone local-first Rust dictation library and utility. It does not require a Bcode daemon. The Bcode plugin is a separate frontend integration.

## Build

On Linux, `linux-desktop` needs CMake and a C/C++ compiler for local inference, plus `pkg-config` and the ALSA development headers for audio capture.

```sh
cargo build -p bcode_vox --features linux-desktop
cargo install --path packages/vox --features linux-desktop --bin vox
# Optional GPU build:
cargo build -p bcode_vox --features linux-desktop,vulkan
```

Default Cargo features are empty. `native-audio`, `local-inference`, `wayland`, and `x11` are independently selectable; unsupported capabilities return explicit errors. Vulkan requires its development toolchain and a real driver at runtime; CPU operation does not require Vulkan or a graphical toolkit.

## Workflow

```sh
vox model list
vox model install tiny.en
# Create ~/.config/vox/config.toml from examples/config.toml and set model_path
# to the path printed by the install command.
vox doctor
vox --config ~/.config/vox/config.toml serve
# Other terminal / compositor bindings:
vox start
vox stop
vox toggle
vox cancel
vox retry
vox status --json
```

Use `vox --help` for the exact installed command syntax and `vox model list` for model IDs. Model installation is explicit and verifies a catalogued SHA-256 before publication. Downloaded model weights have their own licenses, separate from Vox and the inference library. Nothing uploads to a cloud service unless cloud recognition is explicitly selected.

See `examples/config.toml` and `examples/hyprland.conf`; `vox shortcuts hyprland` and `vox shortcuts sway` print compositor bindings. `examples/vox.service` is a systemd user unit; set its binary path before use. `vox transcribe input.wav` prints a WAV file's transcript to stdout without a running service. The default microphone is used unless `audio_device` names another. Start the service inside the graphical session with its Wayland, DBus, and audio environment. Do not run it as root. A service started over SSH normally lacks the required local desktop environment.

Ctrl-C (SIGINT) and SIGTERM, which `systemctl --user stop` sends, end `serve` cleanly: it cancels current work, removes its socket and exits with status 0. If it was killed instead, the next `serve` replaces the socket it left behind. While a service runs, a second `serve` fails with `another Vox operation is active` and leaves the first untouched.

If `serve` cannot initialize the model, audio or delivery, it keeps running, writes the reason to stderr and reports it as `failed` in `vox status`. The next `vox start` or `vox toggle` reads the configuration again and makes a new attempt, so there is no need to restart the service.

While the model is loading, `vox start` already records; the recording is transcribed once the model has loaded. `vox cancel` discards what is recorded or transcribed at that moment, and the next start records at once, even if the cancelled transcription has not returned yet.

If the model does not support `vocabulary`, dictation works without it, and `serve` and `transcribe` say so once on stderr. The Whisper models of the catalog support it, the Parakeet model does not; `replacements` work with every model.

`vox doctor` rejects unknown settings and values and names the allowed values; `serve` and `transcribe` refuse them as well. An unknown value of a setting without use, such as `compute` with the cloud backend, is only a warning of `vox doctor`.

Recording stops and is transcribed automatically after `max_recording_seconds` (default 120, at most 600). `vox transcribe` rejects longer files.

A Vulkan build still uses the CPU unless the config sets `compute = "vulkan"` (or `"auto"`). Cloud recognition requires `backend = "cloud"`, `cloud_url` (the API base, such as `https://host/v1`), `cloud_model`, and an API key in the environment variable named by `cloud_key_env` (default `VOX_API_KEY`).

## Delivery policy

Typing targets whichever field is focused when recognition finishes. It never silently switches to clipboard delivery. Wayland support requires a compositor exposing virtual-keyboard-v1; GNOME/KDE coverage must not be assumed. X11 typing can only produce characters that a key of the current keymap has by itself or with Shift. Text with any other character, such as one that needs AltGr, is rejected without typing anything; so is all text while a key is held or while Caps Lock, a latched modifier or an alternate layout is active. Num Lock does not matter, unless the keymap has it share a modifier with other keys; the characters of keypad keys that depend on it are not used. Clipboard mode is an explicit alternative that changes clipboard contents and pastes with Ctrl+V; clipboard managers may retain them. It needs the `clipboard` Cargo feature, which `linux-desktop` does not include (build with `--features linux-desktop,clipboard`), plus `delivery = "clipboard"`, a Wayland session, and a compositor exposing both ext-data-control-v1 and virtual-keyboard-v1, so it does not help where Wayland typing lacks the latter.

No focus restoration or automatic Enter/submit. External typing defaults to single-line text; with `multiline = true` it rejects text containing line breaks instead of typing them. Bracketed paste is not a global desktop API: Bcode and cooperating terminal hosts should use semantic insertion instead. A failed delivery may have partially typed text and is never automatically replayed.

If delivery is refused, `vox status` and the stderr of `serve` tell the reason, and whether nothing or only a part was typed. The text itself never appears there.

If nothing was typed, `vox retry` types the text once more, into the field that is focused then. Remove the reason and run it from a shortcut while the target field is focused. In a terminal it would type into that terminal, so run `sleep 3; vox retry` there and focus the target meanwhile. For X11 with i3, for example:

```
bindsym --release Mod4+Shift+r exec --no-startup-id vox retry
```

X11 typing then waits up to two seconds until the keys of the shortcut are released. `vox shortcuts` offers no such binding for Wayland compositors: held modifiers can turn the typed characters into their shortcuts, and most refusals there are lasting ones.

If nothing is typed again, you can repeat it. The text stays in the memory of the service only. It is dropped once it was typed, also if only a part arrived, by the next start or cancel, and after five minutes, which include time in suspend on Linux; then `vox retry` fails with `no text to retry`. A text that can never be typed, such as one with line breaks and `multiline = true`, is not kept. An application that embeds the library can use `Action::Retry` or take the text with `Handle::take_final_text`.

## Privacy and lifetime

Microphone capture starts on explicit recording actions. A single operation owns capture/transcription. Cancellation prevents subsequent delivery, including late recognition results. Audio/transcripts are not intentionally logged or persisted by the normal workflow. Backend/OS logging and terminal stdout are separate disclosure surfaces; opt into stdout only deliberately. Optional cloud credentials are environment references, never emitted by doctor.

## Platform scope

Linux-first implementation; portable public contracts do not contain Wayland/X11, CPAL, or inference-library types. macOS/Windows adapters require their own implementation and hardware acceptance before support is claimed. Native injection cannot bypass compositor security or fix another compositor plugin's input handling.

## Validation

Run unit tests with default features and native feature configurations; run real microphone and current-desktop smoke tests only with explicit user opt-in. Fixture transcription, silence rejection, model integrity, control bounds, Unicode receipt, cancellation, and plugin disable behavior are acceptance requirements—not implied by compiling successfully.
