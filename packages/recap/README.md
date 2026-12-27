# Recap

Create a visual, sound-off recap of a video as one self-contained HTML file. The default mode needs no conversation. Optional focus/refinement uses the same underlying document and source evidence.

## Build

```sh
cargo build -p bcode_recap_cli
```

The executable is `target/debug/recap`. The reusable `bcode_recap` library is in this package; the executable's package is `packages/recap/cli` to keep Bcode SDK dependencies out of the library and avoid a bundled-plugin dependency cycle.

Install `ffmpeg` and `ffprobe` for media processing. YouTube input additionally requires `yt-dlp` and a JavaScript runtime it can use (Deno, Node, Bun, or QuickJS). Dependencies are checked, never installed implicitly. Sources must be accessible and lawful to process; access restrictions fail explicitly.

## Terminal application

The TUI is enabled by default. Build normally for terminal support, or disable default features for a lightweight headless-only executable:

```sh
cargo build -p bcode_recap_cli
# Headless only, without terminal rendering/input dependencies:
cargo build -p bcode_recap_cli --no-default-features
# Likewise for installation:
cargo install --path packages/recap/cli --no-default-features
```

Without `tui`, bare `recap` prints help even in a terminal, and the `tui` subcommand is not present. All one-shot commands are available in either build.

```sh
recap
recap tui --model-config /absolute/path/provider.toml --profile my-profile
recap --store /absolute/path/recaps tui --id existing-recap
```

Bare `recap` opens the BMUX terminal application only with terminal stdin/stdout/stderr; otherwise it prints help. Explicit `recap tui` requires a terminal. Existing one-shot subcommands remain headless even in a terminal: no alternate screen, prompts or implicit browser opening.

The TUI has source/model fields, source/transcript options, a bounded local library, stage/elapsed-time progress, a chapter reader, optional focus refinement, HTML export and explicit browser opening. `F2` generates, `F3` toggles chapters/library, `F4` opens focus/source options, `F5` exports, `F6` opens exported HTML, `F7` opens connection/model Settings, `F8` cycles themes, `F9` shows failure details, `F11`/`F12` move between chapters in the reader, and `F10`, `Ctrl+C`, or `Ctrl+Q` quits. Tab and mouse navigate controls. While working, `F3` toggles live output and Escape requests cancellation. Themes are currently per-launch presentation choices; `NO_COLOR` starts monochrome. Native still previews depend on the terminal's advertised BMUX image capabilities; HTML remains the video-playback surface. A theme change does not rewrite model configuration. Unless you enter an export destination for `F5`, the TUI writes HTML into the store directory (`.recap` by default), not the current directory.

## Generate

```sh
recap doctor
recap create --source lesson.mp4 --transcript lesson.vtt \
  --model-config /absolute/path/provider.toml --profile my-profile \
  --id lesson --output lesson.html

recap create --source 'https://www.youtube.com/watch?v=VIDEO_ID_11' \
  --model-config /absolute/path/provider.toml --profile my-profile \
  --id lesson --output lesson.html
```

Inference uses the embedded SDK; no running Bcode daemon is required. Without `--model-config`, the existing Bcode model setup is discovered. The model must accept image input. Only the OpenAI-compatible provider is built into the executable; any other provider must be installed as a dynamic Bcode plugin. TUI Settings choices are saved to `recap/selection.json` in Bcode's state directory and also apply to later one-shot commands; explicit flags override them. Model/profile selection is resolved centrally. Provider credentials never enter the HTML. Inference may incur provider charges according to the selected account.

For local files, supply timestamped VTT/SRT captions or configure an explicit transcription command with the CLI's transcription options. `recap create --help` documents supported tool paths, limits, configuration, and output controls. A source without a supplied transcript, downloaded captions, or a transcription command is recapped from visual evidence only.

For a YouTube video with a description, creation also makes model requests to pick up to four supporting illustrations, searches Wikimedia Commons for their subjects, and embeds accepted images with attribution. The CLI has no option to turn this off.

## Refine and export

```sh
recap refine lesson --focus 'Focus on the technical details' \
  --model-config /absolute/path/provider.toml --profile my-profile \
  --output lesson-technical.html
recap inspect lesson
recap export lesson --output lesson-latest.html
```

The default document store is `.recap`; use global `--store /absolute/path` to choose another location. Refine creates a revision with optimistic concurrency checks. An export is a snapshot, not a live agent connection. Existing output files are not overwritten unless explicitly allowed by the CLI.

Refinement keeps the supporting illustrations that the new revision still shows, with their recorded source and license, and drops the others from the document. Their files stay in the store. When a picture file of the recap is missing, refinement stops before any model call and names the file to restore.

## Generation recovery

Creation and refinement retain private, versioned checkpoints under the selected
store's `generations/` directory. These contain source material, media, requests,
and completed model responses: treat the store as sensitive local data, not a
public diagnostic report. Do not delete it while recovery is needed.

Resume with `recap --store /path/to/store resume GENERATION_ID`, the TUI Resume
control (to choose a generation, first enter `resume:GENERATION_ID` in the source field;
`Enter` there starts a new generation instead), or `recap.resume` in Bcode.
Saved model settings are restored; pass model options only to override them. Refinement generation IDs are
`DOCUMENT_ID-rNEXT_REVISION`. Refining again with the same focus and model settings continues the
newest interrupted attempt. With another focus, other settings (model, provider, endpoint, request
settings or account rules) or a changed `--model-config` file it starts a further attempt, whose ID ends
in `.2`, `.3` and so on; the interrupted one stays resumable until a refinement is committed.
A failed `recap refine` prints the ID to resume. If resuming cannot succeed, `recap refine --restart`
starts another attempt with the same focus and model, and pays for its calls again. Recovery rejects
another model, provider, model settings or account rules, and names what changed; other
configuration changes do not matter. Creating again with the ID of an interrupted generation follows
the same rule, and also rejects another timeout, output token limit or any edit of a `--model-config` file. A generation that an older version of the standalone `recap` saved can be resumed only
while its whole configuration is unchanged; one that the plugin of version 0.0.1-alpha.1 saved cannot
be resumed by a newer daemon. Recovery also rejects changed requests/policies,
damaged checkpoints and concurrent owners. Completed
exact requests are reused; unfinished requests are not assumed to have failed.
`--retry-uncertain` explicitly permits repeating such requests and may incur
additional provider usage. The TUI exposes a separate approval action.

Acquired sources, completed media preparation and accepted model responses survive
restart. A crash during an unfinished media stage can repeat that stage. Composition
reconstructs intermediate domain state from exact completed-response replay; it is
not an independently durable checkpoint for every accepted passage patch. Output
publication retains optimistic revision checks and no-clobber asset behavior.
Provider retries use Bcode's normalized retry categories and bounded delays, not
blanket retries of configuration failures or ambiguous execution.

## HTML

CSS, JavaScript, images, and selected silent clips are embedded. Reading works offline and core content remains present without JavaScript. Following source links requires network access. Media budgets can cause explicit degradation notices; no media silently becomes a remote dependency.

## Bcode integration

`plugins/recap-plugin` calls the Rust library directly and contributes create/refine/export/inspect/resume operations. Model execution requires explicit model-host admission under a configured profile; loading the plugin alone does not grant inference authority. Its tools remain subject to normal agent policy and permissions. See `docs/recap-architecture.md` and the plugin documentation for boundaries and configuration.

## Detailed readable editions

Choose **Detailed** with the TUI's **Depth** button or pass `--depth detailed` to `create`.
Brief and Standard remain selective recaps. Detailed writes passages directly from
timestamped source windows, reviews them against source evidence with bounded targeted
repair, and assembles them in source order. Chapter count follows
the material rather than an editorial cap. Optional focus changes emphasis, not coverage.

Detailed performs multiple model requests and can take substantially longer and consume
more usage than Standard. Resource allowances remain explicit: CLI callers can set
`--detailed-max-model-calls`, `--detailed-max-source-windows`, and
`--detailed-max-repair-rounds`, `--detailed-max-concurrent-requests`, and
`--detailed-max-in-flight-bytes`; library callers configure `EngineOptions::detailed`
and `EngineOptions::inspection`. Model calls and source windows are unlimited by default.
The model-call allowance does not count participant, chapter layout and external illustration
requests. Exhausted allowances fail rather than quietly producing
a shorter Standard document. Model adapters without typed analysis support fail explicitly.

Independent passage requests execute in bounded waves (default three),
with deterministic source-order assembly. In-flight byte reservations include request,
image and response allowances; they do not bound total process memory. Set concurrency to
one for serial execution. Final source and boundary reviews remain independent.
Unchanged or cyclic repair candidates fail early rather than spending every repair round.

Explicit `--diagnostic-report` export now uses report version 2, including fixed-size
aggregate measurements that survive bounded event-log eviction. Readers must dispatch on
the report version; version 1 has no measurement aggregate. Counts distinguish SDK
invocations from provider acceptance, and unavailable token usage remains unknown.
No raw source, prompts or credentials are included in these measurements. A report is never
overwritten: the TUI writes one for each operation and adds a number to the names after the first.

Adaptive scene/transcript sampling improves visual evidence, but sampled frames do not
prove complete visual coverage or motion understanding. The recap does not list inspection
limitations; a `--diagnostic-report` only counts them. Audits and evidence references are safeguards, not a guarantee of factual or
semantic completeness. Intermediate analysis is retained in explicit private generation
checkpoints for recovery; it is never included implicitly in public diagnostics.
Existing documents remain readable without conversion.

## Validation

```sh
cargo test -p bcode_recap
cargo test -p bcode_recap_cli # CLI, TUI, and embedded model adapter
scripts/check-recap.sh
```

The acceptance script uses local ffmpeg/ffprobe and deterministic model responses; it does not call a provider or download a source. Browser checks require Node, an existing Playwright module and an installed Google Chrome (or another Chromium with H.264 support, named by `RECAP_CHROMIUM_EXECUTABLE`), and exercise offline `file://` reading with JavaScript on/off; set `RECAP_SKIP_BROWSER=1` to skip them. Those tests prove mechanics, not live model factual quality. Real acquisition, model generation/refinement, and Bcode-hosted execution require separate acceptance runs.
