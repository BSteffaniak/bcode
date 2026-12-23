# Model provider contract

This document is the normative behavioral contract for the `model-provider/v1` plugin service.
The contract itself (operations, payload types, turn events and requirement levels) is declared in
BPDL at `packages/model/bpdl/model-provider.bpdl` and generated into `bcode_model::contract`; the
types the session also records (reasoning activity, original usage) are declared in
`packages/session/models/bpdl/provider-output.bpdl`. Providers implement the
generated `bcode_model::contract::v1::ModelProvider` trait; the reusable deterministic harness lives in
`bcode_model_provider_runtime`.

A provider serves each turn as one push-streamed `run_turn` call. Semantic provider-round output
uses `ProviderTurnEvent::Output` with stable `TurnOutputPosition` values across assistant text,
structured reasoning, and tool calls. Positions are scoped to one provider round; hosts that compose
multiple provider rounds into one application turn must rebase them into a non-overlapping turn-wide
ordering domain before publishing or persisting shared transcript state.

The contract applies equally to bundled providers, third-party native plugins, in-process test
adapters, and proxies that expose the same typed operations. A provider must not advertise a
capability that it cannot satisfy through this contract.

## Normalized request-context observation artifacts

`bcode_model::lineage::ContextRepresentationObservation` version 1 is a content-free
artifact containing canonical session UUID, canonical turn ID, exact provider-round request ID,
originating `ModelRequestBuilt` sequence, host request ordinal, normalized lineage and conversion
receipt. It contains no provider-native metadata, credentials or contribution content. Its
`new`, `validate`, `encode` and `parse` APIs require the exact originating `ModelTurnRequest`;
validation also requires independently verified canonical turn and producer sequence. Matching
an ordinal alone does not establish provenance. Parsing is bounded to 131072 bytes before JSON
allocation. Unknown versions/fields, truncated JSON, invalid references and foreign identities
fail closed. Missing or conflicting evidence remains unavailable, never inferred from selection.

The session-owned reference envelope uses only the reserved `request_context_observation`
provider-event type. Persistence requires explicit observability opt-in; these contracts perform
no writes and do not enable capture. Export requires the authorized bounded trace operation,
canonical event correlation and complete integrity-verified artifacts. Conversion observations
are not delivery, remote acceptance, mandatory-source compliance or quality evidence.

## Version and compatibility

`model-provider/v1` (`bcode_model::contract::INTERFACE_ID`) is identified by its generated contract
identity: requests, responses and `run_turn` events cross as the generated checked typed-stable
frames, and a peer built from another contract is refused before dispatch. Records and variants are
`@strict`, so an unknown field or a missing required field is refused rather than ignored. Each
operation's documentation in the BPDL states whether it is required, capability-gated or optional.

Sets (capabilities, auth schemes, cache TTLs) cross as lists that must be sorted and unique, and
request lineage and representation observations are bounded to `MAX_CONTEXT_LINEAGE_ENTRIES`
entries. Decoding cannot express either, so both sides check decoded values with
`bcode_model::ValidateContract` and refuse violations. A provider's model list leaves every model's
`visibility` as `visible`: visibility is assigned by the host.

Within the version:

* hosts must tolerate unknown provider metadata keys and provider extension content;
* a semantic or wire change that invalidates an existing conforming implementation requires a new
  interface version;
* an unknown interface returns `unsupported_interface` and an unknown operation returns
  `unsupported_operation` as a plugin service error;
* optional operations may return `unsupported_operation`; required operations may not.

A plugin service error means the operation could not enter its typed protocol, such as a malformed
frame, unavailable routing, or an unsupported operation. A model/provider failure after
`run_turn` starts is represented by normalized `ProviderTurnEvent::Error` followed by
`TurnFinished(Error)`, not by failing the call with an opaque service error.

## Optional remote history retrieval

Imported history snapshots may include `message_metadata`, keyed by external event
node identity, preserving source message ID, model, role, author, recipient and
content-type labels. These are historical untrusted data, never local routing or
instruction authority. Missing metadata defaults to an empty map for older v1
payloads. Canonical publication must preserve these labels rather than infer them
from rendered text.

`history_refresh_required` means credentials are expiring and a nonblank refresh
token is available. It is not a reconnect instruction or permission to retry the
same credentials. The caller must coordinate provider-owned refresh and durable
host custody before retrying. `history_auth_required` means credentials are
missing/invalid or reconnect is needed; an upstream unauthorized response does
not by itself prove that refresh can succeed. Neither error contains credentials
or remote response bodies. History retrieval itself does not rotate credentials.

`history_capabilities` accepts `HistoryCapabilitiesRequest` and returns
`HistoryCapabilities` (schema version 1). This optional operation requires no
credentials, credential resolution, or network access. It reports adapter auth
schemes and separate ordinary/archive/project scope coverage. Unsupported
operations and unknown versions must not be interpreted as support. Static
capabilities do not establish account authorization, verified identity, or sync
completion. The OpenAI adapter reports ordinary and archived coverage as
unverified and project coverage as unsupported until evidence supports stronger
claims.

`list_history_page` accepts `bcode_model::ListHistoryPageRequest` and
returns `ListHistoryPageResponse`. It applies the same version, explicit-profile,
and cancellation rules. Entries are metadata-only, not imported/searchable
content. Offsets require overlap and reconciliation; a short page does not prove
complete ordinary/archive/project coverage. No lifetime history limit is implied
by the per-request page budget.

`load_history_snapshot` accepts `bcode_model::LoadHistorySnapshotRequest`
and returns `bcode_session_import::ImportableHistorySnapshot`. This optional
operation is independent of generation turns and the one-shot import v1 interface.
Providers without history support return `unsupported_operation`.

Request schema version 1 accepts optional `selected_node` for an explicit source
graph leaf. Omission retains the upstream selection; missing requested nodes fail
without fallback. This is local branch selection, never an upstream mutation.

Request schema version 1 requires one explicitly resolved profile with no pool or
fallback candidates. Unsupported versions fail before network access. Retrieval
honors service cancellation and returns a complete bounded selected-branch
snapshot or an error, never a truncated successful snapshot. Source IDs remain
opaque; API and website identities must not be inferred from each other.
Credentials are request-only and must not accompany persisted imported content.
The response is not proof of verified remote scope or canonical publication;
callers must establish account identity and use the owning session boundary.

The current adapter returns safe `history_*` service errors for retrieval failures.
A `history_rate_limited` error may carry a JSON
`bcode_model::HistoryRateLimitDetails` payload (version 1), preserving
`retry_after_seconds` without parsing error messages. The service error remains
authoritative; its payload must never be interpreted as successful content.
Missing delay or unsupported metadata version requires normal scheduler backoff,
not an assumption of zero delay. Older consumers may ignore this additive payload.
Host coordination and automatic synchronization are not yet connected.

## Required operations

Every provider implements these operations:

* `capabilities: () -> ProviderCapabilities`
* `models: ModelListRequest -> ModelList`
* `validate_config: ValidateConfigRequest -> ValidateConfigResponse`
* `run_turn: ModelTurnRequest -> RunTurnResponse`, streaming `ProviderTurnEvent`s

Cancelling the `run_turn` call is the one cleanup path every host has: the provider stops its work
and releases the turn's state as the call unwinds, even when active transport cancellation is not
advertised. Advertising `Cancellation` additionally promises that active provider work observes
cancellation promptly and emits the cancellation terminal sequence when cancellation wins the
completion race.

Context compaction and native web search are required only when their corresponding provider
capability is advertised. Verification and provider-auth usage/reset operations are optional
extensions, as is remote history retrieval. The requirement level of every operation is stated
with it in `packages/model/bpdl/model-provider.bpdl`.

## Model request target resolution

Before any production `run_turn` invocation, the application host resolves one normalized request
target containing the effective model ID and provider API surface. Both values come from the same
resolved provider-model view, with the application model catalog supplying the surface while live
discovery is incomplete. If neither source knows a surface, an existing profile-resolved surface is
retained; model-name prefixes are never interpreted as transport policy.

Normal turns, compaction summaries, invariant selection, and future internal model calls use this
same target boundary. Request-purpose owners still construct their own prompts, tools, parameters,
and context-management behavior. Provider adapters consume the normalized surface and own its wire
transport mapping; request metadata such as `bcode_request_kind` must not affect routing.

## Discovery and capability truthfulness

`ProviderCapabilities` returns a stable, non-empty provider ID and display name. `ModelList`
returns non-empty, unique model IDs with non-empty display names. A selected model must advertise
`StreamingText` because the pushed event stream is the generation transport.

Provider and model declarations must agree:

* model `ToolCalls` requires provider `Tools`;
* parallel tool calls require ordinary tool calls at both levels;
* model JSON mode, prompt caching, native web search, and code search require their corresponding
  provider capability;
* capability absence means callers must reject or avoid that behavior before a turn;
* capability presence means the behavior is implemented, not merely accepted and ignored.

Advisory hints such as cache placement may be ignored only where their type documentation says so.
Correctness-sensitive controls such as `ToolChoice::None`, `ToolChoice::Required`, a named tool
choice, structured output, and cancellation cannot be silently ignored. A provider that cannot
honor one returns a normalized `UnsupportedFeature` or `InvalidRequest` error.

## Provider-neutral reasoning events

Provider-native reasoning parsing and classification belong in the provider plugin. Shared host and
runtime layers receive only `ProviderTurnEvent::ReasoningActivity` operations using the neutral
session-model vocabulary:

* `Started` records activity evidence and stable turn-local identity;
* `PartDelta` and `PartCompleted` classify readable content as summary, raw, or deliberate legacy
  compatibility content while preserving stable part identity and provider order;
* `OpaqueObserved` records only that non-readable continuation state exists; provider bytes,
  lengths, hashes, and prefixes must not enter this event;
* `Finished` records completed, interrupted, or failed lifecycle state.

Plugins derive deterministic activity and part IDs from provider IDs/indexes when available and
from stable turn-local ordering otherwise. Provider event names, model-name checks, encrypted
continuation state, and dialect-specific reconciliation remain inside the plugin. Streamed and
completed forms must reconcile by identity: completion may authoritatively replace a partial part,
but must not duplicate equal text or flatten distinct parts. Opaque continuation payloads may be
retained only in private provider metadata needed for replay.

`ReasoningDelta` remains a lossy compatibility event for providers or consumers that have not yet
migrated. New provider implementations should emit structured reasoning activities.

## Turn lifecycle

`run_turn` serves one turn inside a single streaming call (`emits provider-turn-event` in the
BPDL). The provider pushes each event as it produces it and returns `RunTurnResponse` when the turn
reaches its terminal state; the turn's state lives only as long as the call. Events flow at the
consumer's pace: emitting an event waits for the consumer's credit (a window of 256 events or
1 MiB), so a slow consumer suspends the provider instead of queueing without a bound, and no event
is dropped. An emit that fails means the stream ended (cancellation, or a consumer that went
away), so the provider stops the turn.

The event protocol is ordered:

1. `TurnStarted` is first and appears exactly once.
2. Zero or more content, tool, usage, warning, retry, projection, compaction, or metadata events
   follow.
3. Exactly one `TurnFinished` is the final event.
4. Each event is delivered once, in order; none is replayed.
5. No event may be emitted after `TurnFinished`.
6. Every assistant text segment, reasoning activity, and tool call has one monotonic
   `TurnOutputPosition`; every update for the same semantic unit reuses that position, and later
   events must not regress below the last emitted position.

Cancelling the call cancels the turn. Providers must handle the race between cancellation and
completion without panics, duplicate terminal events, or leaked work.

## Capability negotiation

Broad `ProviderCapability` and `ModelCapability` values remain compatibility/discovery summaries;
they are not sufficient evidence for correctness-sensitive request controls. Providers publish
`ModelFeatureSupport` at the active provider surface, and models publish an independent
`ModelFeatureSupport` only when model-specific evidence exists. Claims cover every neutral model
parameter, JSON-schema versus strict JSON-schema output, each tool-choice mode and parallelism,
automatic/explicit/TTL cache hints, and inline/reference/tool-result image input.

Every affirmative or negative claim includes `CapabilitySource` provenance. Missing claims are
`CapabilitySupport::Unknown`, which must never be presented as guaranteed behavior.
`ModelTurnRequest::requested_features` inventories the controls exercised by one turn, and
`ModelFeatureSupport::negotiate` returns `Guaranteed` only when provider and model both affirm the
feature. It otherwise identifies the provider/model scope that is unknown or explicitly
unsupported. Adapters remain authoritative and reject unsupported controls before network work;
negotiation metadata does not replace request validation.

## Generation and stream content

Text and reasoning deltas are non-empty UTF-8 strings and preserve provider order. Concatenating
text deltas yields the assistant text for that provider round. Providers may omit reasoning even
when the upstream service generated hidden reasoning.

Provider-specific state that must survive continuation uses typed provider-extension content or
`ProviderMetadata`; it must not be smuggled into user-visible text. Metadata keys are non-empty and
values are opaque strings. Hosts preserve unknown metadata but do not interpret it as trusted
application data.

Provider-native request controls that are not portable use `ProviderRequestExtension` payloads
owned and documented by the provider crate. `ProviderRequestContext::set_extension` serializes each
payload under a provider-scoped envelope; an adapter reads only its own extension and rejects
foreign owners, malformed payloads, and unsupported API surfaces before network work. Typed
extension fields are reserved from the untyped `ProviderRequestContext::request` escape hatch so a
caller cannot ambiguously supply both forms. The untyped map is for newly released provider fields
that do not yet have a typed extension, not a stability boundary.

`Warning` is optional, non-terminal, and contains a non-empty actionable message. Warnings report
degradation or fallback that did not invalidate the result. They must not replace a terminal error
when correctness was lost.

## Structured output

A provider/model advertising `JsonMode` accepts `StructuredOutputRequest` and returns one JSON value
as its text result. When `strict` is false, the result must still be syntactically valid JSON. When
`strict` is true, the provider must enforce the supplied JSON Schema or return a normalized
`UnsupportedFeature`/`InvalidRequest` error before claiming successful completion. It must not emit
ordinary prose, silently drop the schema, or report `EndTurn` for a value known not to satisfy the
schema.

The SDK independently parses and validates final structured output. Provider-native enforcement is
an additional guarantee, not a replacement for application-side validation. Capability declarations
also report whether a guarantee is native or adapter-mediated and whether its portable fidelity is
exact or reduced. Context-sensitive claims are resolved using `ProviderCapabilitiesRequest`, which
carries the active provider context and selected model; unknown claims fail closed.

Strict tool-schema enforcement is request-level policy (`ModelTurnRequest.tool_schema_mode`), not
metadata on portable tool definitions. Provider adapters may normalize schemas to their declared
JSON Schema dialect, but a dialect adaptation must be reversible: it must not change which values
the canonical schema accepts, and output produced against the adapted schema reaches the host in
its canonical representation. An adapter may emulate structured output only on a tool-free provider round;
its synthetic tool must be intercepted inside the adapter and must never enter host dispatch,
authorization, or canonical tool history. Negotiated fidelity is persisted as a versioned canonical
session event.

Canonical validation and bounded correction remain application behavior rather than provider
behavior. When an adapter-mediated or native candidate fails canonical validation, the host may run
bounded result-only provider rounds in the same authoritative turn. Those rounds retain the
structured-output request, disable every host tool, carry only bounded validation diagnostics, and
must not replay completed tool work. Providers receive ordinary normalized requests and must not
infer authorization or workflow semantics from correction metadata. Exhaustion terminates with one
normalized error; an invalid candidate is never reported as successful structured output.

## Canonical schema representation

Strict dialects such as `OpenAI` strict mode and Bedrock's structured output close every object and
require every declared property. They cannot express "leave this property out", so
`bcode_model_schema::ObjectPropertyPolicy::RequireAllAndClose` lets each optional property that does
not already accept `null` also accept `null`, keeping its annotations visible to the model. A `null`
for such a property means the property was omitted, and
`bcode_model_schema::omit_null_optional_properties` restores the canonical value. Values the
canonical schema accepts are never changed by this restoration.

* **Structured output** is restored by the provider adapter. Adapters compile
  `bcode_model_provider_runtime::StructuredOutputWireEncoding` from the canonical schema (optional
  object-root envelope, dynamic maps as key/value records, nullable optional properties), request
  the wire schema when the encoding is adapted, and install it on the turn with
  `TurnState::capture_structured_output`. The turn state then holds streamed wire text and
  publishes only the decoded canonical text when the turn ends; a value that cannot be decoded ends
  the turn with an `invalid_structured_output` error. Synthetic-tool emulation removes optional
  `null`s in `SyntheticStructuredOutput::completed_text`.
* **Tool-call arguments** are restored by the host. The agent runtime removes optional `null`s
  against the tool's input schema before preparation, so permission checks, presentation and
  invocation see canonical arguments. Providers may report either form; the conversation history
  keeps the arguments as the model produced them.
* **Tool schemas with dynamic maps** are adapted per tool by the provider adapter. Adapters compile
  `bcode_model_provider_runtime::ToolWireSchemas` from the request's tools with their strict dialect
  normalization. A schema the dialect accepts is sent strict as normalized; a schema with dynamic
  maps is sent strict with each map encoded as key/value records; a schema the dialect cannot
  express even with map encoding is sent non-strict in its canonical form, so one tool cannot make
  every request fail. Adapters install the schemas on the turn (`TurnState::decode_tool_calls`, or
  a `ToolCallDecoder` in an adapter-owned turn state), which withholds wire-form argument deltas of
  map-encoded tools and publishes their finished calls with map arguments restored.

Empty strings are not normalized: `""` can be a real value. A tool that treats blank optional
strings as omitted opts in with `bcode_tool::arguments::without_blank_values`, naming any fields
whose blank string is meaningful.

The provider conformance suite (`run_provider_conformance_suite`) checks both directions:
`optional tool arguments` requires tool-call arguments that satisfy the canonical schema after
optional `null`s are removed, requesting strict tool schemas when they are guaranteed, and
`structured output optional fields` requires an omitted optional field to be absent rather than
`null` or a placeholder.

## Tool calls and continuation

Tool-call IDs and names are non-empty. IDs are unique within one provider round and correlate all
`ToolCallStarted`, optional non-empty `ToolCallDelta`, and exactly one `ToolCallFinished`. Finished
arguments are a JSON object. A tool call is complete before `TurnFinished(ToolCall)` and no call may
remain open at the terminal event.

The provider obeys `ToolCallRequestPolicy`:

* `None` emits no tool call;
* `Required` emits at least one registered tool call or a normalized error;
* `Tool { name }` emits that registered tool or a normalized error;
* `parallel: false` emits at most one call in a round;
* `parallel: true` permits, but does not require, multiple calls.

For continuation, the host appends assistant `ToolCall` blocks and matching tool-role `ToolResult`
blocks, preserving call IDs and provider order. The provider must accept successful and
model-visible error results and continue the conversation without inventing new IDs for those
results. With tool choice `None`, a valid continuation completes without another tool call.

## Original billing observations

Providers emit private `OriginalUsage` observations only when the host requests
`bcode_capture_original_usage=true` in request metadata. Hosts that do not opt in continue receiving
the existing normalized stream. Opted-in hosts retain
these billing-only reports with the request's canonical usage record; they never become agent events,
model context, frontend usage, or ordinary debug output. There is no nested evidence version. The
existing provider contract and session writer compatibility define the enclosing boundaries.

JSON surfaces capture the usage subtree before typed deserialization, retaining unknown numeric
fields and original number spellings. Exact numbers stay in raw JSON strings; global JSON numeric
semantics are unchanged. Request billing settings and confirmed response labels are
separate. Only usage data (numbers, booleans, null, nested objects/arrays) and selected non-secret
billing labels are eligible; arbitrary response content and credentials are not retained. Capture
has a 64 KiB/64 report/depth-32 budget. Exceeding it or encountering unsafe data records an explicit
incomplete marker, never a silently truncated complete report. Bedrock Converse captures SDK-exposed
fields and marks `sdk_fields_only`: it does not claim to preserve unknown wire fields discarded by
AWS's SDK.

The capture is retained when the host commits the usage observation, including failed normalization.
It cannot recover reports lost with the daemon before that commit. Normalized-only SDK runs and
providers that do not emit original evidence remain supported; they cannot promise raw-field recovery.

The optional `normalize_usage` operation accepts `OriginalUsage` and returns `TokenUsage`, without
credentials, network access, provider startup, or new model invocation. OpenAI and Bedrock implement
it with their live usage parsing helpers. Unknown API shapes and unsafe/incomplete captures are
rejected rather than guessed. Older providers without this operation remain usable, but cannot
renormalize private evidence they do not understand.

### Capture implementation boundary

`bcode_model::UsageDecoder` describes protocol extraction paths, billing labels, and pure usage
interpretation. The provider runtime's request-scoped `UsageRecorder` owns bounded ordered capture,
capture opt-in, requested/confirmed separation, incomplete status, and original-before-normalized
publication. Transport scopes finalize on completion, errors, and cancellation; `ScopedUsageRecorder`
also flushes on future drop. Repeated finalization cannot publish duplicate usage.

Providers register decoders with `normalize_usage_service`; live observation and offline normalization
use those same decoders without initializing transport or auth. OpenAI Responses, Codex, Chat
Completions, and Bedrock Mantle share the Responses protocol module with explicit serving dialects.
Bedrock Messages folds partial reports in a pure usage accumulator, not its text/tool accumulator.
Converse contributes an SDK report and uses the same recorder lifecycle.

Capture policy and normalization are independent: accepted raw reports survive a later rejected
fragment, the capture remains explicitly incomplete, and independently valid normalized observations
can still be emitted. Offline replay rejects incomplete capture rather than claiming parity from
missing facts. Normal turn, interrupted-drain, and compaction receipt use the same provider attribution
validation boundary. No durable schema or provider service version changes are required.

## Usage and stop reasons

Every successfully completed generation or tool-call round emits one final cumulative `Usage`
event before `TurnFinished`. Provider adapters merge intermediate reports before normalized emission;
original reports retain their provider order separately. Known fields are non-negative. When input,
output, and total are all reported, total is not smaller than input plus output. Cache and reasoning
fields refine usage; cache read/write are subsets of complete input, not additional context.

Failed or cancelled rounds emit usage when the upstream provider made it available, but absence is
allowed because work may stop before metering exists. `ExactRequestInputTokens` is emitted only for
a provider-confirmed complete request count. `RequestProjection` describes the adapter's prepared
request projection, not intended configuration or proof of network delivery. Optional
`serialized_body_bytes` counts uncompressed serialized JSON body bytes; it excludes upload calls,
provider URL fetches, transport compression, and headers. Missing means unmeasured, not zero.
This additive optional observation is compatible with existing adapters that omit it; consumers
must not infer bandwidth savings from missing measurements. See
[image input transport and verification](image-input-architecture.md).

Terminal stop reasons have these meanings:

* `EndTurn`: a normal assistant result that needs no tool execution;
* `ToolCall`: one or more complete tool calls require host results;
* `MaxTokens`: generation reached the provider output limit;
* `StopSequence`: a configured/provider stop sequence ended generation;
* `Cancelled`: cancellation won the race and is preceded by one `Cancelled` event;
* `Error`: generation failed and is preceded by one normalized `Error` event.

An `Error` event must pair with `TurnFinished(Error)`. A `Cancelled` event must pair with
`TurnFinished(Cancelled)`. Normal completion that wins a cancellation race may retain its original
normal stop reason; cancellation must not append a second terminal sequence.

## Errors, retries, and rate limits

`ProviderError` always has a stable non-empty code, a non-empty safe message, and the closest
`ProviderErrorCategory`. Auth and configuration failures populate `failure` with a
`ProviderFailureContext`: the responsible provider ID, a typed non-secret source kind and source
identifier, the blocked capability/operation, and concrete remediation. Configuration validation
returns the same context in `ValidateConfigResponse.failures`; successful validation has no
failures. Source identifiers name environment variables, auth/model profiles, config keys,
credential stores, provider response statuses, or runtime chains—not credential values.
`provider_message` may preserve upstream diagnostic text but must not contain credentials or
secrets. `request_id` preserves an upstream request/correlation ID when one
is available. `diagnostic_context` contains only adapter-allowlisted non-secret fields such as HTTP
status and upstream error type; it must not copy arbitrary headers or bodies. Ordered `sources`
preserve safe source subsystem, code, and message information without requiring an opaque dynamic
error chain to cross the provider wire boundary. `retryable` describes whether repeating the
operation can reasonably succeed; it does not authorize the host to retry. Retry timing is
represented by `ProviderRetryHint` with provider timing preserved when known.

`provider_message`, source messages, and any normalized safe upstream message must pass through
`bcode_model_provider_runtime::sanitize_provider_diagnostic` before storage. The sanitizer redacts
common header, JSON, form, query, URL-userinfo, bearer/basic-token, and AWS access-key credential
shapes and bounds diagnostic length. Unstructured response bodies and opaque transport error strings
must not be copied into normalized errors.

Internal provider retries preserve event order and cancellation. `RetryScheduled` is optional but,
when emitted, has a non-empty message and an absolute Unix retry time. A human-facing `Warning` may
accompany it. A retry that eventually succeeds has one terminal success sequence. Exhausted retries
produce one normalized terminal error. Rate-limit failures use `RateLimit`, transient saturation
uses `Overloaded`, provider/network deadlines use `Timeout`, and host-requested cancellation uses
`Cancelled`.

## Timeouts and cancellation

The host owns the whole-turn timeout. On timeout it cancels the `run_turn` call and returns a host
timeout even if provider completion races with cleanup. Providers must end the call promptly once
cancelled and must not leave background work or active-turn state after it returns.

A provider-native request deadline is a normalized `Timeout` error followed by
`TurnFinished(Error)`. Active cancellation checks must cover network waits, retry sleeps, and stream
processing. Cancellation does not permit partial tool calls to be reported as complete.

## Conformance

Provider authors implement
`bcode_model_provider_runtime::BlockingModelProviderInvoker` over their adapter and call
`run_provider_conformance_suite`. The deterministic suite validates discovery, configuration,
ordered streamed events, successful generation, usage, cleanup on cancellation, and all advertised tool,
structured-output, and cancellation behavior. `ProviderEventValidator` can validate additional
provider-specific scenarios such as warnings, metadata, retry schedules, normalized errors, and
provider-native timeouts.

Skipped cases mean the provider and selected model did not advertise that optional capability;
they are not passes. Invocation failures distinguish routing/codec failures from behavioral
violations, and every failure identifies its conformance case.

Bundled providers must run this same public harness. Credential-gated network acceptance remains a
separate layer because deterministic conformance must not depend on an external service.

Prompt caching has a deeper, capability-derived suite in `bcode_prompt_cache::scenarios` (see
`docs/prompt-cache-architecture.md`). The conformance suite's `prompt caching` case checks that
cache hints and point accounting are honored on one request; the scenario suite checks that the
cache actually produces reads across repeated, growing, and tool-loop requests, honors advertised
TTLs, fails closed on unadvertised ones, and stays within its point budget. Providers advertising
`PromptCaching` should pass both against a deterministic test double.
