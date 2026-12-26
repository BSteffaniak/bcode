# Configurable Limit Inventory

This inventory classifies Bcode operational limits so hardcoded defaults do not silently become unchangeable policy.

## Conventions

* Trusted authoritative prompt inputs use optional positive limits; omission means unlimited.
* Generated or untrusted input, persisted previews, resource reads, protocol payloads, collection cardinality, and algorithmic work remain bounded by default.
* Bcode-chosen bounded defaults should be configurable in the domain that owns them.
* External format, platform, or protocol constraints may remain hard limits when configuration cannot change the underlying constraint.
* Truncation, rejection, eviction, or algorithm fallback should be visible or documented.

## Prompt and skill limits

| Limit | Owner | Default | Classification | Behavior |
| --- | --- | ---: | --- | --- |
| `system_prompt.repository_instructions_max_chars` | Prompt assembly | Unlimited | Optional prompt limit | Truncates `AGENTS.md` only when configured. |
| `system_prompt.repository_invariants_max_chars` | Prompt assembly | Unlimited | Optional prompt limit | Truncates `INVARIANTS.md` only when configured. |
| `system_prompt.user_instructions_max_chars` | Prompt assembly | Unlimited | Optional prompt limit | Truncates the user `AGENTS.md` in the Bcode configuration directory with a visible marker only when configured. |
| User instructions file size | Prompt assembly | 256 KiB | Hard read bound shared with repository instructions | Leaves an oversized user instructions file out rather than reading it, with a one-line session note. |
| Repository instructions file size | Prompt assembly | 256 KiB | Hard limit per file | Leaves an oversized `AGENTS.md` of the repository out, with a session note that names it; the others still apply. |
| `system_prompt.sections.user_instructions` | Prompt assembly | `true` | Feature control | Stops loading the user instructions file when false. |
| `system_prompt.git_status_max_chars` | Prompt assembly | 4,000 chars | Configurable bounded default | Truncates generated Git status with a visible marker. |
| `system_prompt.sections.model_profile` | Prompt profiles | `true` | Feature control | Disables model-scoped system-prompt and tool-description text when false. |
| `system_prompt.sections.plugin_contributions` | Prompt assembly | `true` | Feature control | Leaves out system-prompt sections contributed by enabled plugins when false; contributions are bounded to 4 sections of 2 KiB per plugin and 8 KiB in total. |
| `harness.context.max_chars` | Harness context | 16,000 chars | Configurable bounded default; also capped by the 64 KiB harness contract text bound | Shortens the user's instructions, with a visible marker, to the room the other sections leave; leaves out other sections whole when they would pass the limit; delivers nothing when no section fits. |
| Git hook disclosure | Git plugin | 1 section of 2 KiB | Contract bound (`prompt-contribution/v1`) | Lists hooks until the section bound, then states how many more were omitted; probes stop after 1 s. |
| `prompt_profile.*` | Prompt profiles | Bundled Claude family profile | Declarative text policy | Exact model layers compose bounded model-facing text; see `docs/model-prompt-profiles.md`. |
| `skills.max_context_bytes` | Skills | Unlimited | Optional prompt limit | Truncates model-visible skill context only when configured. |
| `skills.prompt.max_bytes` | Skills | Unlimited | Optional prompt limit | Truncates the available-skill catalog only when configured. |
| `skills.prompt.max_description_chars` | Skills | Unlimited | Optional prompt limit | Truncates catalog descriptions only when configured. |
| `skills.max_skill_file_bytes` | Skills | 256 KiB | Configurable bounded default | Rejects oversized skill definition files before reading them. |
| `skills.preview_max_chars` | Skills | 2,000 chars | Configurable bounded default | Truncates persisted transcript previews, not model context. |
| `model.tool_output.context_chars` | Model context | 16,000 chars | Configurable bounded default | Bounds each tool result in model context, keeping its beginning and end. The omission notice names a retained complete copy when the tool saved one (shell `full_output_path`), the exact `filesystem.read` line range or `artifact.read` byte range to re-read, or otherwise asks for a narrower call. The shell plugin fits its own result to this budget, keeping head and tail of command output. Fixed rather than model-derived so historical projections stay stable across model switches. Also bounds optional-context selection. |
| `model.tool_output.fallback_argument_chars` | Model context | 6,000 chars | Configurable bounded default | Bounds plain-text fallback for malformed or duplicate historical tool calls. |

## Provider streaming limits

`[model.streaming]` bounds each provider round on the host, for every provider:

| Limit | Owner | Default | Classification | Behavior |
| --- | --- | ---: | --- | --- |
| `no_progress_warning_secs` | Model turn runtime | 30 s | Configurable bounded default | Shows a live warning, naming any tool call being assembled, after this long without provider progress (text, reasoning, or tool-call events; usage and metadata do not count). |
| `no_progress_timeout_secs` | Model turn runtime | 300 s | Configurable bounded default | Cancels the provider request and retries it under the `[model.retry]` no-progress policy. |
| `tool_argument_repetition_window_bytes` | Model turn runtime | 8 KiB | Configurable bounded default (0 disables) | Cancels the provider request when the trailing window of one streamed tool call's arguments is a single fragment repeated at least 8 times back to back. Every delta counts as progress, so without this check a model stuck in a repetition loop holds the turn until its output-token ceiling. The partial tool call is discarded without running and the round is retried with a corrective instruction, up to three times; a fourth repetition before a successful round ends the turn with a visible error. |

A provider stream that closes without a terminal event is reported by the provider plugin as a retryable network error and retried under the host's transient policy.

## Native delegation limits

`[plugins.config."bcode.harness".native]` (see [native delegation](native-delegation.md)):

| Limit | Owner | Default | Classification | Behavior |
| --- | --- | ---: | --- | --- |
| `max_depth` | Harness plugin | Unlimited | Optional policy limit | Rejects delegation below the configured depth. |
| `max_active_children` | Harness plugin | 32 | Configurable bounded default | Rejects delegation while the parent has this many active children. |
| `min_free_disk_bytes` | Harness plugin | 4 GiB | Configurable bounded default (0 disables) | Refuses a new child worktree while its filesystem has less free space; queued tasks wait instead of blocking. |

## Filesystem edit limits

`[plugins.config."bcode.filesystem".multi_edit]` (see [filesystem multi-edit](filesystem-multi-edit.md)):

| Limit | Owner | Default | Classification | Behavior |
| --- | --- | ---: | --- | --- |
| `max_file_bytes` | Filesystem plugin | 16 MiB | Configurable bounded default | Rejects a `filesystem.edit` or `filesystem.multi_edit` target file, or its edited result, larger than the limit before writing anything. |
| `max_batch_bytes` | Filesystem plugin | 64 MiB | Configurable bounded default | Rejects a `filesystem.multi_edit` batch whose original plus edited file bytes exceed the limit before writing anything. |

## Tool host preparation retries

`[tools.execution]` controls retries of side-effect-free host preparation:

* `preparation_timeout_ms`: bounds each provider discovery attempt (including admission), not the entire multi-provider sweep. The sweep remains cancellable; different timeout policies do not coalesce failed refreshes.
* `host_retry_initial_delay_ms = 250`: initial exponential backoff ceiling.
* `host_retry_max_delay_ms = 30000`: maximum delay, including equal jitter (between half the exponential ceiling and the ceiling). Zero delays normalize to one millisecond.
* `host_max_retries`: omitted means unlimited; `0` disables retries.

Retries preserve the pending tool calls and IDs without rerunning the model. Each retry emits a visible diagnostic and delay telemetry; cancellation interrupts preparation and backoff. Ownership/contract failures fail closed. Tool invocation errors remain per-call model-visible results. Invocation effects and result-persistence failures never enter this retry loop.

## Follow-up audit groups

The following groups should be reviewed in focused domain changes rather than converted indiscriminately:

* **TUI presentation and algorithms:** dialog sizes, inline rows, diff LCS cells, intraline graphemes, preview lengths, and pending render buffers.
* **Server protocol and live state:** adapter counts, identifier lengths, artifact ranges, active contribution bytes/counts, tool request drafts, and per-client live buffers.
* **Session persistence:** durable event bytes, provenance identifier lengths, projection/history page limits, and artifact reads.
* **Plugins:** document/OCR/fetch bytes, shell terminal output and recording frames, repository file reads, Vim playback/diff limits, eval traversal limits, and plugin-specific AI context.
* **Compaction and model context:** summary/event content bounds and carried context limits.

For each candidate, record the owning domain, trust level, default, failure behavior, whether full source remains available, existing configuration, and whether the limit is externally imposed. Convert Bcode-chosen defaults to domain-owned configuration when changing the value is safe and meaningful; document genuine hard constraints next to their definitions.
