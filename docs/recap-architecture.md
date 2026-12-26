# Recap architecture

Recap turns source video into a source-grounded visual document. Default generation is the primary experience; conversational refinement is optional. Reading an exported recap requires neither Bcode nor a model connection.

## Ownership

* `packages/recap` owns portable document contracts, video acquisition, timestamped evidence, media extraction, composition, revision storage, and HTML export. Model execution is injected through a domain-owned interface. This library does not depend on the Bcode application facade.
* `packages/recap/cli` owns the independently usable `recap` executable and its configured embedded SDK model adapter. Keeping this executable in its own package avoids a dependency cycle through Bcode's bundled-plugin registry.
* `plugins/recap-plugin` adapts Bcode tools and commands to direct Rust library calls. It must not invoke the standalone executable. Inference uses the authorized normalized model-host boundary, not private provider or daemon internals.

The CLI's source files (`main.rs`, `cli.rs`, `application.rs`, `bcode_adapter.rs`, `connections.rs` and their submodules) live beside the library sources in `packages/recap/src` and are compiled only by the CLI package. Renderer-specific HTML policy stays in the exporter; portable contracts contain no browser, terminal, or HyperChad implementation types.

## Document and evidence

A versioned `RecapDocument` retains source identity, transcript segments, timestamped evidence, an owned asset registry, generation intent, and stable semantic sections/blocks. Unknown schema versions reject without guessing or rewriting. Document revisions are separate from schema versions. Optimistic revision preconditions prevent stale refinement from overwriting newer content.

Text remains untrusted plain text, including model output. References and source ranges are validated before publication. Structured model output is not sufficient evidence of factual accuracy: real source comparison remains necessary for product acceptance.

Acquisition size, duration, and subprocess deadlines are opt-in caller constraints; normal creation has no such cutoff. Subprocess log streams are drained with bounded retention, while structured parsing and media sampling remain bounded. External tools receive argument arrays, never interpolated shell scripts. Missing tools and inaccessible sources produce actionable failures, not synthetic successful recaps. Cancellation is propagated to subprocesses and model execution.

## Export

The first renderer emits one HTML snapshot with embedded CSS, JavaScript, raster images, and budgeted silent clips. It has no CDN, remote font, model credential, or live agent dependency. Core content exists as semantic HTML and remains readable without JavaScript. Source links require network only when followed.

HTML generation escapes source/model text and validates URLs. Asset reads are bounded and confined. Export reports media degradation explicitly; omission must not silently introduce remote dependencies. HTML is derived from the document, not authoritative editable session state. Refinement creates a document revision and a new export, rather than adding a server or agent connection to the page.

## Bcode capability integration

The normalized model-host service has a text-only start, a separate structured multimodal start, and read-only admission and recovery-identity operations, with an optional one that names the parts of that identity. The text-only start keeps its restrictions; callers must select the structured operation and unsupported hosts reject rather than treating it as text. Image payloads, metadata, message counts, schemas, and serialized request size are bounded and validated. The bridge does not accept filesystem image paths or provider-private metadata. Provider selection is fixed by administrator admission, not request payloads. Invocation ownership scopes cancellation and terminal cleanup.

Recap operations can involve multiple resources. The portable tool-policy contract represents these as a bounded non-nested compound of existing operation facts. Every child must authorize; a denial takes precedence over an ask/allow, and nested or empty compound operations fail closed. This does not enable a tool, weaken filesystem/web rules, or grant inference. Literal subprocesses use separate `Process` facts and per-spawn admission under the original authorized tool agent; parent-tool enablement does not confer `process.<executable>` authority. The plugin installs this per-spawn admission for tool calls only, not for commands that the user runs. Older consumers that do not recognize the added operations reject them through normal unsupported-variant handling.

Explicit command deadlines retain a 30-second client default and permit opt-in up to 900 seconds. The command client and contextual host enforce the same upper bound; neither reports a timeout as proof of rollback. Reading already-exported HTML has no execution deadline or runtime dependency.

## Acquisition and diagnostics

YouTube acquisition requires a current `yt-dlp` and a supported JavaScript runtime/challenge package. Recap enables installed Node, Bun and QuickJS in addition to yt-dlp's default Deno, but never installs tools, downloads remote challenge components, loads browser cookies, or updates package environments. `--ignore-config` keeps acquisition independent of global downloader configuration. Every format fallback retains the caller's size ceiling and 720p height bound; video-only formats are preferred because composition uses stills, silent clips, and captions. Sites may still reject access: HTTP 403 is evidence of rejection, not proof of a particular cause.

`recap doctor` checks tool availability and optional model readiness, not source reachability. `recap doctor --source URL` explicitly downloads the video (at most 720p) and captions of a YouTube URL without inference, then discards its temporary acquisition workspace. It sets no size, duration or time limit. It can be combined with `--yt-dlp PATH` to select a newer package-managed downloader. Updating an old Nix environment is a user/package-management action, not something Recap performs silently.

Creating a recap from a source with a description also plans up to four supporting illustrations and fetches them from Wikimedia Commons. This step is skipped when host admission denies web access; network and license failures only omit pictures.

The portable library emits renderer-neutral diagnostic events through an optional observer attached to cancellation. Events distinguish metadata, download, probing, extraction, composition, output validation, storage, and export, with monotonic timings. An actual model executor invocation and a successful revision commit are separate facts; executor invocation does not prove provider acceptance or billing. Cancellation and process admission remain shared when an observer is attached. Subprocess execution remains domain-generic; acquisition classifies bounded failed stderr into allowlisted categories and discards raw output.

The standalone application retains a maximum of 128 events per operation, including explicit truncation and terminal status. Late updates cannot reopen a terminal report. `--diagnostic-report NEW_FILE.json` explicitly exports a versioned JSON report (see [report versions](#comprehensive-detailed-generation)) with an opaque operation ID, normalized selected provider/model/profile, tool versions, stage durations, safe acquisition HTTP/exit facts, and commit/inference observations. The destination is checked before work and written atomically without clobbering. Reports are private local files; no automatic logging, background upload, or source-content retention occurs. The CLI writes one report; the TUI writes one for each reportable operation and numbers the names after the first (`NEW_FILE-1.json` and so on), so that the reports of a long session accumulate until the user removes them. A report-write failure preserves the underlying operation failure and commit observation.

Reports exclude prompts, captions, source URLs, signed URLs, frames, credentials, raw executable output, and provider payloads. Failed operations show their phase, diagnostic ID and safe guidance in CLI/TUI; TUI failures have a scrollable details view retrievable with F9 after navigation. Plugin failures include phase and inference/commit observations without changing successful document response contracts. A successful save followed by failed HTML export remains a committed revision with an export failure, not a failed generation or a successful export.

## Comprehensive Detailed generation

`Detailed` is a source-information-preserving readable adaptation, while Brief and Standard retain selective recap behavior. The portable library owns two multi-stage pipelines behind an injected typed analysis executor. The default writes [source-aligned passages](#source-aligned-detailed-passages). The inventory pipeline, used only when `DetailedPolicy::source_passages` is false, runs window inventories, inspected visual observations, item-accounted chapter planning, chapter composition, source-based auditing, and bounded targeted repair. Statements below about information items, chapter calls and coverage audits describe the inventory pipeline. Final assembly does not summarize chapters again. Chapter count follows source content rather than a fixed editorial cap.

Source windows and information items carry host-validated evidence identities. Extraction and model-declared coverage are not proof of semantic completeness: audits compare drafts to source evidence, and operation diagnostics retain bounded acquisition/inspection facts separately from recap content. Sampled frames do not establish complete visual coverage. Focus changes emphasis rather than implicitly restricting Detailed's coverage.

Resource allowances are distinct from editorial coverage. Independent extraction and chapter calls execute in pre-reserved bounded waves, with deterministic result ordering. The pipeline itself never retries a call; the standalone CLI's model adapter lets the SDK retry normalized transient provider failures, such as rate limits and timeouts, a bounded number of times. Each standalone request uses its own SDK runtime turn owner; it retains the configured provider, authentication context, model selection and policy rather than sharing a superseding turn scope. In-flight byte reservations cover dispatched request/image payloads and allowed responses, not total process memory.

Source windows use the transcript planner's nearby sentence/pause boundaries, keep exactly one primary owner per cue, and label bounded preceding context separately. Temporal coverage includes visual-only gaps. Full source envelopes are budgeted, including escaped text and metadata.

Initial coverage audits inspect every source window. A repair-round audit may reuse a clean result only when its complete selected chapter input is unchanged; changed shared chapters invalidate every affected window. Final source, chapter and boundary checks remain independent passes. Findings have host-owned operation-local identity and source provenance. Repairs separate active corrections from historical preservation context, validate the whole replacement group before applying it, retain unrelated illustrations, and reject unchanged or cyclic candidates. These checks establish mechanics and provenance, not semantic truth.

Explicit diagnostic export uses report version 2 with a versioned count-only measurement aggregate. Version-1 consumers must not interpret missing measurements as zero usage or a successful outcome. Aggregate terminal/commit observations survive bounded event eviction. SDK invocation, provider acceptance and billing remain distinct; unavailable normalized token usage stays unknown. No request content is retained by these counters.

Exhausted allowances and unsupported analysis execution fail explicitly rather than silently falling back to Standard. Intermediate analysis belongs to its generation, whose private checkpoints under the store's `generations/` directory let it [resume](#resume-model-settings); nothing is reused across generations. The existing versioned document shape and unknown-version rejection remain authoritative. Prior revisions remain unchanged until a validated successor commits.

## Resume model settings

Standalone create/refine operations retain a versioned, checksum-protected `model.json`
under the generation lease before inference. It stores effective Recap selection
references, token limit and deadline—not configuration file contents, credentials,
or provider metadata. Config paths are made absolute. CLI and TUI resume restore
these references without merging today's Recap preferences. The SDK supplies an
identity of what the selection depends on: provider, model, model settings and
account rules, each with its own fingerprint. If one of them changed or the
configuration is missing, resume fails closed and names what changed; other
configuration changes do not matter. A repeated create under the same ID and a
repeated refine compare their own effective settings, including today's
preferences, with the saved ones: create refuses, and refine starts another
attempt. Generations of older versions hold a fingerprint of the whole effective
configuration instead and resume only while none of it changed.
Authentication remains provider-owned and must still be available.

Resume model flags are explicit-only overrides: omitted fields inherit saved values,
including when an explicit value equals a normal create default. Overrides affect
unfinished work; completed exact calls remain reusable and uncertain calls still
require separate approval. The original generation identity remains the checkpoint
binding, while the next lease owner saves the updated unfinished-work settings.
An explicit `--model-config` also acknowledges a replacement configuration. No
config files or global preferences are rewritten.

Older generations may contain only an executor hash. Resume adopts settings only
when current or explicitly supplied original options reproduce that hash exactly;
otherwise it reports that the original settings are needed once. Missing history
is not reconstructed by guessing, and existing checkpoints are preserved.

## Source-aligned Detailed passages

Detailed uses source-aligned passages by default in the library engine, and so in the
standalone CLI and TUI. No opt-in flag is required. The Bcode plugin's tools and commands
have no depth setting and always request Standard. Persisted documents and Standard
behavior remain unchanged. Library integrators may explicitly set
`DetailedPolicy::source_passages` to false to retain the legacy inventory pipeline.

The existing bounded source planner supplies immutable primary units and separately
labeled preceding context. Initial writers receive original source directly and run
through the shared reservation/cancellation executor. Host-assigned passage/block
identities and revisions support local two-way reviews and atomic targeted patches.
The host rejects stale revisions, foreign/gapped provenance, illegal/conflicting
operations, unchanged or repeated candidates, and unresolved review findings. Completed
patches rejected by semantic validation receive host-owned rejection feedback and a
distinct correction request against the unchanged base and findings. Additional
correction attempts per patch are bounded by `max_repair_rounds` and use the normal
call, byte, and cancellation admission. Exhaustion fails closed; corrections still
require ordinary re-review and final source/boundary review. Provider errors and
uncertain calls are not retried by this mechanism. The original patch request stays
unchanged for checkpoint compatibility: saved invalid responses remain preserved,
and deterministic correction requests reuse their own completed checkpoints on
resume without replaying prior calls. Patch
application retains untouched blocks exactly. Provenance validates references, not
whether a model's allegation is true.

Assembly preserves source order without another summarization pass. Independent final
reviews receive primary source, exact adjacent source units labeled context-only, and
adjacent prose. Final discrepancies use revision-checked local patches within the
same bounded allowance, followed by another complete boundary review sweep.
Unresolved or cyclic candidates fail closed. Review limitation counts and visual-sampling facts are emitted through operation diagnostics, never appended as source chapters or prose. Free-form reviewer notes are not copied into public diagnostics because they may contain source text. Clean reviews
and passing scripted tests are not proof of semantic completeness.

Refinement supplies existing supporting illustrations beside the source frames, marked as
external pictures. They never become evidence, need none, and are not inventoried as source.
They do not count towards the source-frame limit; one that does not fit the image byte
allowance stays selectable by its metadata. The successor registers only the illustrations
that it names, with their unchanged origin. Source frames and clips always stay registered.

An illustration's time range only locates its chapter. Detailed refinement therefore offers
it to every passage or chapter whose previous section shows it, and never plans source
windows around it. When several name it, it stays where the previous revision shows it, or
else in the first that names it.

Refinement accepts compatible legacy documents, reusing immutable grounding and
treating prior prose only as labeled context. It produces a new reviewed passage
revision rather than pretending to preserve legacy chapter identities. Like creation, it keeps
source-bearing checkpoints only in its private generation directory, never in diagnostics. The explicitly gated live integration harness requires caller-selected
configuration/profile and a new private output directory; it is not run by ordinary
Cargo tests. Source-bearing acceptance artifacts require explicit consent separately
from routine count-only diagnostics.

## Acceptance

Deterministic model adapters test pipeline mechanics, not live model quality. Local media tests must exercise actual extraction, composition, storage, and export. Browser acceptance opens `file://` output offline, with JavaScript enabled and disabled, verifies embedded media behavior, and inspects narrow and wide layouts. YouTube acquisition and live model quality require separate real-path evidence; a supplied transcript or precomposed JSON does not establish those capabilities.

### Detailed operation allowances

Normal Detailed generation has no fixed total model-call or source-window ceiling.
Writing, local review/repair and final boundary review proceed over the complete source;
the source determines the amount of work. `AnalysisAllowances.max_model_calls` and
`max_source_windows` use zero to mean no operation-wide ceiling (the defaults). Explicit
positive values, including existing serialized positive values, remain enforced. CLI
`--detailed-max-model-calls` and `--detailed-max-source-windows` expose those opt-in limits.

Per-request input/output/image constraints and bounded concurrent working sets remain
separate from total operation length. Local repair rounds and cycle detection remain
bounded to reject unresolved candidates, not to publish unreviewed output. Resource errors
in model dispatch identify the actual resource, required amount and configured allowance;
integer-overflow and invalid source-envelope failures remain fail-closed. Disabling an
operation ceiling does not disable provider context limits or authorize automatic retries.
