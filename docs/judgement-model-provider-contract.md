# Judgement model provider contract

`judgement-model-provider/v1` is a non-conversational typed service, separate from
`model-provider/v1`. It evaluates bounded application state against caller-owned
question IDs. Advertising it does not grant chat, tool-call, turn-stream, permission, or
completion capabilities. The contract is declared in `packages/model/bpdl/judgement.bpdl` and
generated into `bcode_model::judgement` (`provider_contract`, `verification_contract`); providers
answer the generated client's checked frames. Vendor wire schemas are not this contract.

## Provider interface

* `models` receives the host-resolved `ProviderRequestContext` and returns provider/model
  question-kind capabilities. Absent support is not inferred. Both operations are commands.
* `judge` receives a typed `Request` plus transient host-resolved `ProviderRequestContext`.
  `Request` contains `model_id`, `State` (text or structured), and named `Question` values
  (Choice, Score, YesNo). `Response` contains typed answers and optional normalized usage.

Responses must have exactly the requested IDs, matching answer kinds, finite in-range values,
and consistent option IDs/cardinality. Unknown variants fail decoding; unsupported capabilities
fail before invocation. Encoded requests and responses are limited to 256 KiB, batches to 64
questions, and choice/rubric options to 128; providers may impose stricter limits. Unsupported
interfaces fail closed; additive non-semantic fields must not redefine semantic controls.
Public errors are normalized, bounded, and secret-safe. Credentials, vendor-private metadata,
and judgement input must not implicitly become conversational session content.

## Optional verification interface

Providers may additionally advertise `judgement-verification/v1`, operation `verify`.
`VerificationRequest` names the exact centrally resolved model and transient provider context.
`VerificationResult` independently reports authentication, model readiness, and verification
method. Unsupported verification is explicit, not inferred from a successful model listing.

Authenticated discovery and lightweight judgement are different methods. Model advertisement
is not inference-readiness proof; `not_checked` requires independent central capability checks
before use. Non-inference discovery is not guaranteed free. A hosted lightweight probe may
be billed; it uses fixed probe state, not consumer application state. Rejected authentication,
quota/rate limits, model unavailability, and temporary failure must remain distinct. The
[Jev provider](jev-provider.md) documents its separate official and hosted credential backends.

## Application access and optional consumers

The host application interface is `judgement-application/v1` (in the same BPDL file,
`bcode_model::judgement::application_contract`), not a provider interface. The host serves it
over the tool-invocation bridge, on the route of the same name, where it crosses as JSON:

* `optional-judge` accepts `OptionalRequest { feature, selection, route, request }`, where
  `selection` is an optional exact `SetupSelection`. It returns
  `OptionalResponse { response, observation }`; a missing response means retain ordinary caller
  behavior, never a negative answer or completion verdict. Callers and the host keep the domain
  types and convert through `bcode_model::judgement::wire` (`optional_judge_payload`,
  `read_optional_response_payload` and their counterparts).

`Feature` has six independently gated variants: `ToolResultTriage`, `ContextReranking`,
`ProgressMonitoring`, `Recommendations`, `SessionCategorization`, `EvalCategorization`.
Global/per-feature modes default to auto. Off performs zero optional provider discovery,
verification, or inference calls. Auto uses an eligible valid credential at meaningful bounded
consumer triggers. Missing/ambiguous credentials, unsupported capabilities, busy access,
verification failures, timeouts, or provider errors fall back without account guessing.
An exact selection is not silently replaced with another account.

Central application access owns model resolution, auth, verification/cache, timeout, backoff,
and cancellation; consumers must not duplicate HTTP/auth or feature-local retry machinery.
Feature prompts and semantic interpretation remain consumer-plugin/domain owned. The host
checks deterministic eligibility and constrained output before applying advice. Session-bound
consumers use resolved session policy/credentials; unscoped optional application calls use
daemon startup configuration. See [automatic judgement](automatic-judgement.md) for actual triggers, limits,
privacy, and persistence lifetimes.

## Consumer scope

`bcode.skills-selection/v1` prepares and applies bounded advisory ranking. Context mode ranks
actual optional skill metadata before the prompt catalog's existing byte budget; it is not a
general retrieval facility or chronological history reorder. The catalog chooses enabled context
ranking under genuine byte-budget pressure, otherwise enabled recommendations, not two
successive rankings that overwrite each other. Recommendations also order eligible tool
definitions without activation or execution authority. Protected entries keep their slots,
and a complete permutation preserves every candidate; uncertain/error results retain baseline.
Loop-owned triage adds fixed request-only next-model diagnostic context and a live Supplemental
Transient frontend contribution, not canonical history. Progress monitoring adds advisory
probabilities, never retry/cancel/completion commands. Session and evaluation labels stay
distinct from canonical events and measured oracle outcomes.

Application-route, IPC/client, plugin, and loopback tests exercise typed validation, owned auth,
failures, and cancellation. Opt-in historical live hosted verification is evidence of that
bounded call only—not a claim of current account readiness or official endpoint compatibility.
Snapshots or transient replies do not establish durable replay/resume semantics.
