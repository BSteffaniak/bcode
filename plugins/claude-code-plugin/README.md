# Claude Code managed harness

`ClaudeCodePlugin` is a native Rust plugin (an `rlib` for static bundling; the packager builds
the dynamic library).
Its manifest declares `harness/v1`, `harness-candidates/v1`, `harness-models/v1`,
`harness-terminal-auth/v1`, `harness-recovery/v1` and the optional host-tool queue service
`harness-tool-queue/v1` with `[managed_tools]` metadata (`bridge_tool_prefix =
"mcp__bcode-tools__"` and `covered_tools` for Claude Code's native filesystem, shell, web, and
question tools). It never registers a model provider or executes an observed native tool through
Bcode's tool dispatcher; bridged Bcode tools are served in-band over the SDK MCP server
`bcode-tools` using reversible `ManagedToolNameMap` wire names and execute only through
host-admitted `harness-tool-queue/v1` completions.

## Integration

`bcode_claude_code_plugin`, `bcode_claude_code`, and `bcode_harness_models` are workspace
members, and the plugin is in the bundled inventory (feature
`static-bundled-claude-code-plugin`). Other dependencies are workspace
`bcode_model_provider_runtime`, `bcode_plugin_sdk`, `bcode_provider_auth_models`,
`bmux_plugin_sdk`, `serde`, `serde_json`, `tokio`, and `tracing`.
Entry type: `bcode_claude_code_plugin::ClaudeCodePlugin`, exposed through the shared
`plugin_definition()`. Dynamic packaging uses BMUX's shared packager around that same
definition; the implementation exports no ABI symbols.

Resolved plugin configuration is a typed `instances` map. Setup supplies the entry of an
installation it registers. An instance configured by hand must also be declared, with the same ID
and paths, under
[`plugins.config."bcode.harness"`](../harness-plugin/README.md#external-instance-configuration):

```toml
[plugins.config."bcode.claude-code".instances.claude]
executable = "/path/to/claude"
config_directory = "/path/to/claude-config"
exact_version = "2.1.308 (Claude Code)"
verified_native_auth_status = true
```

Each instance has:

* `executable`: explicit absolute executable path.
* `config_directory`: explicit absolute `CLAUDE_CONFIG_DIR`; the incoming config
  namespace must equal this selected path. With native billing, so must the auth credential
  namespace; API-key billing uses the vault's namespace instead.
* `exact_version`: configured expected native `--version` output. Launch accepts any
  well-formed `X.Y.Z (Claude Code)` executable version (drift); bindings and model
  discovery report the actual probed version. See "Native parity" below.
* `verified_session_state`: defaults false; only enable after testing this exact
  executable's native session-state/background-task behavior. This mode declares
  authoritative settlement `Supported`: the SDK itself requires idle plus a
  result and completed tracked background tasks before emitting settlement, with
  fresh idle required after task completion. Unknown task classes disable that
  evidence; unverified mode reports unknown activity, never settlement. These
  enforced producer guarantees are not free-text host admission constraints.
* `verified_native_auth_status`: defaults false; only enable after testing the exact
  executable's local `auth status` contract, namespace output, and exit status.
  Allows status preflight and runtime launch
  for an already logged-in account, but never login handoff. With native billing, nothing
  launches unless this or `verified_native_auth` is true. Authentication capability
  is `Constrained` with an explicit status-only constraint; local status is
  available, not remote credential verification. This does not verify settlement.
* `verified_native_auth`: defaults false; only enable after testing the exact
  executable's `auth status` namespace output and supported native login handoff.
  Retains the combined status-and-login attestation for backward compatibility and
  takes precedence over `verified_native_auth_status` when both are true.
* `setting_sources`: absent preserves native settings inheritance; a list selects
  explicit native sources (`user`, `project`, `local`; an empty list excludes optional sources). Managed
  policy is never bypassed.
* `billing`: defaults to `route = "native"`, which also accepts `environment = false` to leave
  the sign-in variables out for this instance. `route = "api_key"` (with `provider_id`,
  `profile`, `credential_namespace`) uses a key Bcode keeps; see
  [Explicit Claude API-key custody](../../docs/managed-external-sessions.md#explicit-claude-api-key-custody).

For ordered native subscription tokens and optional paid fallback, see [Choosing Claude Code sign-ins](../../docs/claude-sign-ins.md).

Claude Code signs in the way it does in a terminal. With `billing.route = "native"`, the
default, it uses its own login, its settings, or the daemon's sign-in variables, in
[its own order](https://code.claude.com/docs/en/authentication): Bedrock, Vertex, Foundry and
other cloud providers, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `apiKeyHelper`,
`CLAUDE_CODE_OAUTH_TOKEN`, a profile, then a Claude account. The process receives those
variables, proxy and certificate settings and a few basic ones, and nothing else of the daemon's
environment. Bcode reads no native credential files, keychains, or token stores.

* An `ANTHROPIC_API_KEY` in the environment comes before a Claude subscription and is billed
  separately. Bcode shows a notice in each session that uses one.
* `environment_sign_in = false` in `[plugins.config."bcode.claude-code"]` leaves the sign-in
  variables out, for example when that key is meant for something else.
* The variables are those of the shell that started the daemon. After changing them, run
  `bcode server stop`.

The host must admit each operation under current canonical session ownership and
serialize mutations before dispatch. Plugin binding comparisons are additional
process-generation checks, not a replacement for canonical fencing. Normalized
observations must be persisted before the host advances the opaque page cursor.
Pages are bounded by item and wire size. Retained observation reads validate the
exact instance/target/generation independently of native process liveness: EOF
invalidates live callbacks but does not erase queued confirmation or interaction
evidence. Post-EOF pages report disconnected/unknown status and a gap; they do not
authorize responding, submitting, replaying, or reviving the transport. Native pipes are drained on a persistent
Tokio runtime independently of service polling. When the host falls too far behind,
observations are dropped and a gap is reported, but the process continues; only a backlog
in the transport's own event queue stops it. Unread history is never silently dropped.

`observe` honors `wait_millis`: when nothing is ready to offer, the plugin applies the
request's acknowledgement, absorbs native records that produce no observations, and holds
the page until evidence or a host request is ready, the wait elapses, or the invocation is
cancelled. The plugin is a concurrent native plugin: every operation still serializes on
retained state, but a held `observe` waits outside that lock, so submissions, responses,
interrupts and tool-queue drains are never queued behind it.

## Implemented semantics

* Typed routing for inspect/open/submit/observe/respond/interrupt/close/reconcile
  and all four auth operations.
* Exact session/instance/native binding checks and retained mutation correlations.
* Interrupt capability `Supported` means correlated native interrupt delivery on
  the exact host-owned, control-ready Prepared or Confirmed transport. It does not
  promise settlement, rollback, stopped background work, or absence of effects.
  The plugin returns `Acknowledged` only after the native control response; write
  completion, idle hints, and result observations cannot fabricate that response.
  Timeout/disconnect remains uncertain and cannot authorize replay. `Constrained`
  is reserved for actual capability prerequisites the host must explicitly verify,
  such as the parent-assistance grant—not generic limits on acknowledgement meaning.
* Native write completion remains `DeliveryAttempted`, not `NativeAccepted`.
  Missing state after restart reconciles as uncertain, never not-applied.
* Results remain nonterminal. Only verified native settlement is classified as
  settled. No quiet timeout becomes a successful execution result.
* Assistant text, reasoning, native tool/subagent observations with bounded inputs,
  native tool results, usage, clarification questions, native
  approval with a bounded input preview, callback cancellation and scoped MCP
  assistance normalization. Raw protocol frames remain transient; tool inputs and
  outputs leave only bounded, as untrusted display text (see "Native parity").
* Native MCP callbacks are never promoted into parent assistance from observed
  names alone. Until a verified host parent scope is available, discovery exposes
  no tools and requests receive explicit unsupported protocol responses.
* Local native auth status (not remote verification), explicit `NativeHandoff`
  interaction, status reinspection on continuation, local-flow cancellation
  without logout or credential deletion. Sensitive auth input is rejected rather
  than sent as ordinary stream text.
* A turn that ends with `usage_limit_reached` reports a [usage
  limit](../../docs/managed-external-sessions.md#usage-limits), with the reset and the kind of limit from
  the error itself or the last `rate_limit_event`. A rate limit or an overloaded server without such a
  limit stays an ordinary failure.

## Integration gaps and constraints

* Uses library control `initialize()` without waiting for identity. New sessions
  select the retained Bcode UUID via `spawn_new_with_sdk_servers`; exact resume
  selects only the host-provided native ID. A new-session Open returns `Prepared` while
  the selection is merely requested, and `Opened` only for library-confirmed identity;
  an exact resume Open answers `Opened` with the host-verified `open.resume` binding.
  The exact retained `HarnessSessionTarget::Prepared` permits one first submission
  on the same live transport. Native confirmation produces typed `BindingConfirmed`
  before normalized activity. Contradictory IDs terminate; process loss remains
  uncertain. No sentinel binding, dummy prompt, or automatic retry is used.
  Host must persist Prepared before submission and confirmation before target
  promotion. The opt-in tests in `packages/bcode/tests/harness_native_acceptance.rs` cover
  create and resume end to end.
* Public `native_login_handoff_data(instance, options)` returns a versioned,
  namespace-bound direct-execution plan (`HarnessLoginPlan`). The plugin serves it
  through `harness-terminal-auth/v1`, operation `prepare_login`, which launches only the
  version probe, never the login. The client runs this plan on a user-authorized
  terminal: it verifies the expected version, clears the ambient environment, uses the
  plan's complete allowlisted environment, then has native status reinspected.
  The shared `NativeHandoff` interaction still carries only a request ID; this
  extension supplies the concrete execution data. Never run it on daemon stdio.
  Native-auth provider contribution/registry routing remains coordinator-owned.
* Parent assistance has real SDK MCP protocol handling in `parent_bridge.rs`:
  initialize, tool discovery, exact `request_parent_assistance` calls, bounded
  single-question argument validation, and typed pending `Assistance` interactions.
  The normalizer retains the original MCP correlation, continues other observations
  while waiting, fences responses against the exact generation/current scope, and
  invalidates cancelled native callbacks. No arbitrary native tool dispatch exists.
  Open validates the shared `HarnessAssistanceGrant` against child identity and
  generation, retains the exact grant in the immutable open and every pending
  assistance call, and registers the SDK MCP server only when the admitted grant
  is present. Responses and cancellation require that exact retained grant,
  including admission ID and parent generation—not merely equal scope text.
  The host must issue/verify the grant against both current owners before open,
  reauthorize each response, and close the native process on grant revocation or
  owner change. The plugin cannot independently query canonical parent ownership.
  No plugin-config self-grant exists. No shared types were duplicated or edited.
  Source integration is implemented; native/end-to-end behavior is unvalidated.
* Active steering is unsupported: native stream input has no atomic expected-turn
  comparison. A next turn is admitted once the previous foreground result arrived
  with no queued native input and no pending callback; verified session-state mode
  additionally waits for the native idle marker. Foreground admission is not
  settlement: background work stays observed, and completion still
  requires authoritative settlement evidence.
* Each observation page cycle pumps staged native records until the page budget is
  used or execution evidence needs host acknowledgement or hydration. Records
  without execution evidence do not each cost a host round trip.
* Mutation caches hold at most 256 entries each per live process. Submissions leave once
  their acknowledged attempts are retired. For a new response or control, the oldest one
  whose outcome is known leaves; one whose outcome is unknown stays. Only when nothing may
  leave is a further one refused as `Unavailable`. Canonical host admission must deduplicate
  lifetime identities **before** dispatch, including after cache eviction/restart.
  A cache miss always reconciles uncertain, never not-applied. This integration
  requirement must be verified before enabling mutation routing.
* Session-state markers may lack a native turn identity. Such evidence is emitted
  as settled status plus a `Vendor` observation, never a fabricated turn ID.
* Inspection reports configured compatibility/provenance; spawning/auth status
  performs actual executable version verification. It is not a remote auth or
  executable digest verification.

## Submission attribution and remaining completion limits

The Rust transport retains a caller UUID for each exact submission attempt.
Verified native reply and result attribution produce `SubmissionConsumed` and
`SubmissionResultObserved` under the current session and ownership generation.
Merged native frames can name multiple retained attempts. These observations
prove attribution, not a native turn ID, settlement or replay safety. They do
not populate `SubmissionAccepted.native_turn_id`.

An authorized native Claude Code 2.1.308 test exercised the production Rust
library over two submissions on one live subscription-backed connection. Exact
UUID attribution, expected replies and native state observations were verified.
This is library acceptance, not full Bcode integration or interactive acceptance.

A separate native background-shell probe observed result and idle before shell
completion and an automatic follow-up. The library therefore fences unsupported
background activity rather than completing from idle or queue zero. General
completion still requires independently verified assignment-correlated
terminal and background-settlement evidence. No artificial identity prompt,
UUID-as-turn-ID substitution or automatic resend fills that gap.

The service boundary is `harness/v1`; older plugins are not admitted. See the session persistence architecture for durable
schema/writer migration.

## Native login evidence and client-terminal integration

The `prepare_login` extension returns a direct-execution plan with typed `method`
evidence: fixed `native-login`, `Supported`, `NativeManaged`, `ClientTerminal`, and
`native_inactivity: unknown`. Support is gated by exact-version
`VerifiedStatusAndLogin` configuration and namespace checks, not inferred from
readiness. The added method object is additive v1 response data; consumers of
older responses lacking it must not infer method support. No global inactivity
proof is available from the native CLI status API. The plugin never enumerates
processes or reads credentials to invent one.

Host/client integration must distinguish a **fresh reserved terminal handoff**
from recovery of an ambiguous prior login. Before fresh execution the canonical
host must authorize the caller and reserve the actual credential namespace,
exclude competing managed logins across instances, and retain the reservation
through terminal child exit/reap and subsequent read-only status inspection.
The client verifies the exact executable version, clears ambient environment,
executes the fixed argv directly in its explicit terminal, and owns cancellation
and reap of that child. Native URLs/codes stay in that terminal, never daemon
stdio, session history, or model context. Exit alone is not readiness.

A reservation covers cooperating host-managed flows only, not arbitrary external
native processes. It cannot be represented as positive native-wide inactivity.
A daemon restart, lost terminal connection, or unresolved prior flow must remain
uncertain until the actual owned child is reconciled; `Ready`, an empty registry,
and cancellation of the plugin's bookkeeping are not process-liveness evidence.
If host admission requires global native inactivity even for a fresh flow, that
API prerequisite is unsatisfiable with the currently supported CLI. A generic
typed host-reservation/client-owned execution contract is required instead;
this plugin cannot relax admission or silently substitute that contract.

Behavioral tests are in `src/`. The opt-in native CLI acceptance test is described in
[managed external sessions](../../docs/managed-external-sessions.md#opt-in-native-cli-acceptance).

## Native parity

This section describes how the plugin presents a managed Claude Code session like a
native Bcode session (shared contract: `docs/claude-code-native-parity-contract.md`).
Everything below is untrusted display content: observed native tools never dispatch Bcode
tools, and nothing here authorizes a native action.

* **Segment identities.** Native stream-json emits one `assistant` frame per API content
  block, all sharing `message.id`, but not every streamed block yields a durable frame (an
  empty thinking block may stream without one). Text and reasoning blocks are therefore
  numbered separately per message: `segment_id = "<message.id>:t<n>"` for the nth text block
  and `"<message.id>:r<n>"` for the nth reasoning block. Partial `stream_event` frames are
  numbered the same way, so a live stream is always finalized by its durable segment. Empty,
  non-redacted thinking blocks produce no observation. Frames without a usable message ID
  stay unsegmented.
* **Reasoning.** `thinking` blocks become `Reasoning { opaque: false }` (truncated to the
  text bound; the native `signature` is never copied). `redacted_thinking` becomes
  `Reasoning { opaque: true, text: "" }`.
* **Tools.** `tool_use` blocks carry `input_json`, the compact JSON input within
  `MAX_HARNESS_TOOL_INPUT_BYTES`. Oversized inputs become the valid JSON summary
  `{"truncated":true,"original_bytes":N,"preview":"<compact prefix>"}`.
* **Tool results.** `tool_result` blocks in `user` frames become `ToolResult` with text
  blocks joined by newlines, images summarized as `[image]`, other block types as
  `[unsupported content]`, the native `is_error`, and `truncated` when the output was cut
  to the text bound.
* **Usage.** Result frames with `usage` add `Usage` (input/output/cache token counters,
  `total_cost_usd` converted to micros when finite and plausible and reported as the increase
  since the process's previous result, `duration_ms`, and the
  latest native model from `system/init` or `assistant.message.model`).
* **Live sidecar.** Partial `stream_event` frames (`message_start`,
  `content_block_start`, `text_delta`, `thinking_delta`) produce `HarnessLiveUpdate`
  entries with the same segment IDs and running UTF-8 byte offsets. Updates are coalesced,
  bounded (128 updates, 256 KiB per page, 16 KiB per update), offered once in the next
  observe page's `live` field (including a repeated unacknowledged page), and never
  retained or digested. A page with nothing to transfer (no observations, pending page,
  gap or hydration request), such as a live-only or idle page, carries no retention page,
  so streaming does not force one canonical commit per coalesced window. Under pressure a segment's updates are dropped and later appends
  for that segment are suppressed instead of leaving an offset hole; durable text stays
  authoritative. Subagent streams, signatures and tool-input deltas are not presented. A
  waiting `observe` returns when live text is pending, after a 10 ms coalescing window.
* **Approvals.** `can_use_tool` approvals carry `tool_name` and a pretty-printed,
  8 KiB-bounded `input_preview`. Questions keep their shape and no tool metadata.
  The portable `Answer { choice_id, text }` response names a single choice, so several
  selections of a `multiSelect` question are typed as text. A form with several questions
  becomes one prompt without choices, and its one typed reply is sent as the answer to each.
* **Configure.** `HarnessRequestKind::Configure` is implemented and advertised as
  `Supported` (with constraints) for both `model_switch` and `permission_mode`.
  `Model` sends native `set_model` only between foreground turns (before the first prompt
  or while the next turn is admissible) and only for an init-advertised model key.
  A new conversation may also name a model that Claude Code does not advertise by its full
  ID, such as `claude-opus-5-6`: `harness-models/v1` lists it when it was asked for by name and
  native `set_model` confirms exactly that ID, before any prompt. Claude Code checks such an
  ID with a request of one token to the model. A rate limit, a server error or no answer is
  `unavailable`; only its word that there is no such model means no.
  `PermissionMode` sends native `set_permission_mode` (`default`, `plan`, `acceptEdits`).
  `Acknowledged` is returned only after the correlated native control response. Each
  mutation identity is retained; a repeat reports `Uncertain` and is never re-sent.
  Admission refusals map to `Conflict`/`InvalidRequest`; native errors or mismatched
  acknowledgements map to `Uncertain`.
* **Recovery.** `prepare_resume` validates the exact host-constructed N+1 resume
  selection (instance, generation, native session UUID, resumable native version, launch
  provenance) and no longer answers `Unsupported`. The resumed process uses
  `--resume=<native id>`, answers the Open with `Opened(open.resume)` (the recorded
  binding, including its native version; the probed version only gates verified features),
  sends nothing until the host submits, and starts execution tracking with `fresh = false`.
  A later native init naming another session fails closed. Prior unresolved work is never replayed or certified.
* **Versions.** `bcode_claude_code::TESTED_VERSIONS` is the single tested-version list.
  Exact execution tracking requires `verified_session_state` *and* a tested probed
  version; advertised alias resolution for model selection works with any well-formed
  version. Setup preparation sets `verified_native_auth` from verified native status and
  `verified_session_state` from tested-version membership. Output exactly equal to the
  configured `exact_version` is accepted (untested unless listed); other unparseable
  versions and wrappers still fail closed. The sign-in handoff names the version installed at
  that time. A process that runs already goes on, and can be closed and released, when the
  configured `exact_version` changes.
* **Executable path.** Discovery keeps the canonical file as the inspected identity but
  configures the search-path entry the user's shell resolves (for example a profile
  symlink) as the instance executable, so a package-manager update that replaces the
  canonical target keeps the instance working.
* **Display normalization.** Tool output tabs become a fixed indent (terminals have no
  portable tab rendering) and tool-search `tool_reference` blocks show the referenced tool.
  Uncorrelated settlement evidence is retained as `Vendor` (namespace
  `claude_code.settlement`), not a user-facing diagnostic.

## When an announced tool goes quiet

A streamed or complete assistant `tool_use` block announces intent. Claude Code owns the checks
before execution. Its registered `PreToolUse` hook waits for Bcode's deny rules
through the observation page. Claude Code then applies its own settings and may
send a separate `can_use_tool` permission or question. The reader handles these
callbacks independently of inventory hydration. It refuses unanswered hooks
after five minutes. Permissions, questions and parent assistance have the same
deadline only until the host acknowledges the exact page carrying the prompt.
If the observer leaves before delivery or the store cannot commit the page,
the reader still answers. A delivered prompt can wait for a slow or remote
user even after the original client leaves. A hook gets a denial because
a protocol error alone can let the tool run. A disconnected pipe cannot deliver
a reply. The deadline does not apply to a running bridged tool.

After three minutes without a hook, question, progress or output, the session
shows the tool name and elapsed time. `bcode machine status` shows the wait
under **WHAT** and the time since announcement under **FOR**. The fleet panel
and `bcode session status` also show the wait. Unrelated background task updates
and subagent output leave the foreground timer running. For a batch
it names the first tool. Progress clears the warning. Once a hook arrives the
tool could run silently after release, so a slow result alone never triggers
this warning. The ordinary 15-minute silence indicator still applies.

On a dedicated unattended instance, set `interrupt_unstarted_after_minutes = 10`
in its `[plugins.config."bcode.claude-code".instances.claude]` table. Zero
(the default) disables interruption. Positive values below three use three
minutes. This applies to every session using that instance, including attached
ones. Bcode sends one cooperative interrupt, records a note about the uncertain
outcome and lets queued work proceed after the turn ends or the acknowledged
stop remains quiet for the server's grace period. If the interrupt is unconfirmed,
the warning keeps its original time until progress or the end of the turn.
Bcode never resends the tool.
Check for effects before retrying.

The original simultaneous stalls have no correlated wire trace. The existing
inbox, delivery retry and bounded retry memory fixes cover requests the host
receives. They cannot explain a missing request. The server also counts an
observed tool as active until a result, so its normal idle-turn check cannot
detect this gap. Fake-process tests isolate a missing callback from an
unanswered one. They cannot distinguish a private Claude Code check from
a lost frame or establish the cause of the original incident.
