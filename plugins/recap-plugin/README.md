# Recap plugin

`bcode.recap` contributes `recap.create`, `recap.refine`, `recap.export`, `recap.inspect`, and `recap.resume` tools and corresponding `recap-*` slash commands. All operations call `bcode_recap` directly; no standalone recap executable is launched.

Type the arguments after the command, by position or by name, with quotes around values that contain spaces ([the rule for all plugin commands](../../docs/plugins.md#command-arguments)):

```text
/recap-create <id> <source> [focus] [transcript]
/recap-refine <id> <focus> [restart]
/recap-export <id>
/recap-inspect <id>
/recap-resume <id> [retry_uncertain]

/recap-create lesson "my talk.mp4" transcript=talk.vtt
```

The TUI stops every command after 30 seconds, which is too short for most creations, refinements and resumptions. Run those with [`bcode plugin command`](#headless-commands) and a longer deadline, or use the tools.

## Model admission

Loading a plugin does not authorize provider spending. Creation/refinement/resume additionally require administrator-selected model-host admission in the Bcode configuration:

```toml
[plugins.config."bcode.recap".model_host]
allowed_plugin_id = "bcode.recap"
model_profile = "your-configured-profile"
supported_account_use = true
max_turns = 32
```

`model_profile` names a `[model.profiles.<name>]` entry that sets `model_id`; the model must support image input and strict JSON-schema output, which is only checked after the video has been downloaded and processed. Only set `supported_account_use` after verifying the selected account permits this usage. The current model-host admission boundary accepts one configured integration/profile at a time; multiple conflicting declarations fail closed. Do not copy this declaration alongside another integration's active model-host declaration without resolving that selection. Ordinary tool policy and user permissions still apply. The daemon reads this declaration at startup, so restart a running daemon after changing it.

## Operations

Operations are confined to the canonical workspace and use its `.recap` store. Each request includes a stable `id`; create additionally takes `source` and optionally a workspace-confined `transcript` VTT/SRT path, and refine takes `focus` (also optional on create) and optionally `restart` (`true`/`false`), which starts again instead of continuing the newest interrupted refinement with the same focus and pays for its model calls again. An `id` is 1–128 ASCII letters, digits, `_`, or `-`. Resume takes the generation's `id` (the recap `id` for a create, `<id>-r<next revision>` for a refinement, with `.2`, `.3` and so on for further attempts with another focus or model; a failed refinement names it. It may exceed 128 characters) and optionally `retry_uncertain` (`true`/`false`), which permits repeating unresolved provider calls and may incur additional usage. Resume fails if the daemon was restarted with a changed model profile since the generation started: another provider, model, request setting, provider plugin configuration, auth profile or auth pool (its members, their order and the preferred one), or a changed `[auth.openai]` account if the profile selects neither. The refusal names which of these changed, unless an older version saved the generation; those of version 0.0.1-alpha.1 cannot be resumed at all. Other configuration changes do not matter. See the discoverable tool/command schemas for exact arguments. Source files must be inside the authorized workspace; YouTube acquisition requires `yt-dlp` with a JavaScript runtime it can use (Deno, Node, Bun, or QuickJS), and media processing requires `ffmpeg` and `ffprobe`. Missing tools or unavailable inference fail explicitly. The plugin configures no speech transcription: without a supplied `transcript` or downloaded YouTube captions, the recap has only visual evidence.

Creating a recap from a YouTube video that has a description can also search Wikimedia Commons and add up to four supporting images. The tool needs web permission for this and omits the images if it is denied; the command does not ask.

Export writes `.recap/<id>.html`, a portable snapshot requiring no running Bcode session to read. Existing exports are protected against accidental overwrite; there is no overwrite option, so move or delete the old file before exporting again (for example after refining). The independently usable `recap` executable offers more explicit configuration/export controls.

Disabling the plugin removes its contributions without affecting the standalone library/executable. The default plan and build agents do not offer the recap tools; this is independent of the user commands. Enable the ones you want in the Bcode configuration, for example:

```toml
[agent.build.tools]
"recap.create" = true
"process.ffmpeg" = true
"process.ffprobe" = true
```

Model-callable creation (including resuming one) additionally requires explicit `process.ffmpeg` and `process.ffprobe` tool enablement and permission; YouTube acquisition also requires `process.yt-dlp`. Enabling `recap.create` alone does not authorize subprocesses. Per-spawn admission evaluates literal executable/argv and resource facts under the original authorized agent. Commands are explicit user operations; they still require model-host admission. Do not enable broad process policy merely to avoid a permission prompt.

### Headless commands

For headless user commands, use `bcode plugin command ... --deadline-ms 180000` when generation needs more than the default 30 seconds. Explicit deadlines are bounded to 900,000 ms. A reported unknown outcome is not permission to retry; inspect the stored recap and invocation settlement first.

```sh
bcode plugin command bcode.recap recap.create --request request.json --deadline-ms 180000
```

The command runs in `working_directory`, wherever it is started, with the Bcode configuration of that directory; if the directory cannot be used, the command is refused. Here `request.json` names the same command and passes every argument as a string:

```json
{
  "command_id": "recap.create",
  "args": { "id": "lesson", "source": "lesson.mp4", "transcript": "lesson.vtt" },
  "context": { "working_directory": "/absolute/path/to/workspace" }
}
```

## Building

```sh
cargo build -p bcode_recap_plugin
```

That command builds only a Rust library (`rlib`). To package the dynamic plugin and install it into `target/debug/plugins`, run (Python 3.11+):

```sh
python3 scripts/install-bundled-plugins.py --plugin bcode_recap_plugin
```

Static Bcode builds enable `static-bundled-recap-plugin`; aggregate bundled builds include it. Dynamic and static discovery remain subject to the configured plugin selection.

See `docs/recap-architecture.md` for document, persistence, export, and security boundaries.
