# Vox CLI

The executable calls `bcode_vox::cli::run() -> bcode_vox::Result<()>`.
`cli::diagnostic(&Error) -> Cow<'static, str>` supplies secret-safe public messages.
Only configuration errors tell their details: settings and allowed values.
The CLI uses public library APIs only and never launches another process.

## Commands

```sh
vox config example
vox model list
vox model install tiny.en       # explicit public model download
vox model verify tiny.en       # hash the installed catalog artifact
vox --config /absolute/config.toml doctor --json
vox --config /absolute/config.toml serve
vox start
vox stop
vox toggle
vox cancel
vox retry
vox status --watch --json
vox --config /absolute/config.toml transcribe input.wav
vox transcribe input.wav --model /absolute/model.gguf --json
vox shortcuts hyprland
vox shortcuts sway
vox model remove tiny.en
```

`serve` is foreground-only. Start it separately before sending actions; action
clients never start a service implicitly. A service reads its configuration
at startup, and again for the first start after a failed one;
client `--config` does not reconfigure an existing service. Stop means stop the
recording and process/deliver it, not terminate the service. Cancel discards the
active operation. Retry delivers a text once more of which nothing was delivered;
the status and stderr name the command while there is one. Each action is
submitted once, never automatically retried after an ambiguous transport error. Service shutdown remains available to embedding
callers through the public service API; there is no CLI command for it.

An explicit config must exist. Otherwise the CLI reads
`$XDG_CONFIG_HOME/vox/config.toml`, falling back to
`$HOME/.config/vox/config.toml` for missing/relative/empty XDG config roots.
An absent default config uses built-in defaults; malformed/unreadable config
fails. `vox config example` generates TOML from the Config schema without
writing files or credentials. Set a local model path explicitly before serving.
The model library owns XDG/HOME model storage; there is no CLI-only directory
policy or environment mutation. Listing is metadata-only, never proof of integrity.

File transcription uses configured recognition, speech gating and text processing,
with delivery forced to stdout: it never acquires a desktop sink or microphone.
`--model` is a local path and conflicts with cloud recognition; `--backend cloud`
is explicit and requires cloud settings in config. There is no fallback. The gate
runs before recognizer construction; silence produces empty final text. JSON is a
single final `{ "text": ... }` record. Plain output is final text plus a newline.
WAV loading has the audio module's bounded allocation policy, followed by the
configured recording-duration limit. Ctrl-C cancels file recognition and model
install/verification cooperatively; blocking backend calls may take time to return.
Cancellation/error never emits a partial transcript. A successful model publication
is a commit point; a subsequent interrupt does not undo it. Ctrl-C handling uses a
scoped helper thread; Tokio's underlying OS signal registration remains global.
An embedding host must account for that process-level behavior when calling run().

`--json` is global (accepted before or after a command). Status watch emits one
JSON line per changed state, polling every 250 ms; service failures terminate the
watch, with no reconnect or action retry. A `failed` state carries the reason.
Errors go to stderr and are redacted. `serve` also writes each failed dictation to
stderr, and once that the model does not support `vocabulary`; with `--json` as
`{ "notice": ... }`.
Exit codes: 0 success, 2 invalid input/config, 130 cancellation, 1 other failure.
Doctor fails for unknown settings and values and names the allowed values. Unknown
values of settings that the backend or delivery does not use are warnings
(`warnings` with `--json`); the other commands ignore them. Doctor
reports build flags, configured policy and model metadata only. It does not
open a microphone, connect to a desktop, type, read/write the clipboard, run
inference, verify a model hash, contact cloud endpoints, or test the service.

## Shortcuts

`shortcuts::Bindings::from_config(&Config) -> Result<Bindings>` maps opaque key
identifiers to hold/toggle policies. `insert(String, BindingMode) -> Result<()>`
adds an independent identifier; duplicates/blank keys fail without replacement.
`event(&str, KeyEvent) -> Option<Action>` suppresses repeats, duplicate presses,
unmatched releases and unknown identifiers. Hold emits Start then Stop; toggle
emits Toggle once per press and rearms on release. `reset() -> Option<Action>`
clears key state and requests Cancel if a hold binding was pressed (lost input
ownership must not commit a recording). Callers send returned actions themselves;
this module does not acquire global keyboard resources or invoke the service.

`snippet(Compositor) -> &'static str` supplies Hyprland/Sway example bindings:
press starts, release stops, separate toggle/cancel. No repeat-enabled binding is
used. These examples use fixed illustrative keys and `vox` on PATH. Adjust them
and start the service explicitly. Vox config shortcut strings alone do not install
compositor bindings. Portal global-shortcut support is **not implemented**.
