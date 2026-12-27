# Application operation parity

This inventory records how user-visible Bcode actions cross the application boundary. It is coverage and architecture documentation, not a runtime registry or source of product semantics.

The canonical implementation path is:

See [`application-operation-boundary.md`](application-operation-boundary.md) for the implemented ownership split between focused operations and transport adapters.

```text
CLI, TUI, HyperChad, or SDK caller
→ typed client or shared renderer action
→ local IPC adapter
→ exhaustive server request routing
→ owning session, runtime, permission, plugin, or configuration domain
→ typed result or bounded ordered event stream
```

## CLI error exit status

`CliError::exit_code` maps returned failures to process status: 1 for runtime/I/O failures, 2 for invalid arguments, JSON, or malformed/unsupported exchange resolutions, 3 for execution-policy turn rejection and recognized authorization denial, and 4 for recognized cancellation. Turn rejection because the session is unavailable is a runtime failure (1). Server-code classification uses exact codes, not substrings: `invalid_exchange_resolution` maps to 2; `authorization_denied` maps to 3; `cancelled` and `worktree_create_cancelled` map to 4. Unknown server codes remain runtime failures (1). These statuses do not imply rollback or safe retries of committed operations.

Provider authentication's typed `Cancelled` terminal outcome also maps to status 4; generic login failures remain status 1 regardless of their message text. Credential handling is unchanged.

This describes returned-error classification, not complete command parity: signal handling, successful responses containing failed terminal outcomes, and end-to-end authorization/cancellation verification remain separate work.

## Local plugin CLI behavior and evidence

`plugin list` and local `plugin services` inspect selected manifests without loading native libraries. `plugin check` loads selected native plugins and executes activation/deactivation callbacks; it is not a read-only manifest validator. After the backends it does the same with each installed frontend, prints one result for each, and exits with status 1 if a backend fails, or a frontend does not load or its contracts do not fit; a problem of one plugin never hides the result of another. Local `invoke`, `call`, and `publish` use a local plugin host. With `--daemon`, services/invoke/call/publish instead target the running host; combining `--daemon` with local `--root` is rejected rather than silently ignoring the roots.

Explicitly disabled plugins are excluded even when also listed as enabled. Current process tests verify that a disabled plugin with a missing library does not break list/services/check/publish, and that direct invocation by ID or interface fails without a success receipt. A selected plugin with a missing library remains discoverable, but invoke/call/publish fail with a native-library-load diagnostic and empty stdout. `check` reports the diagnostic on stdout, in the result of that plugin, goes on with the others and then fails. An installed plugin that is damaged or installed in different builds is one failed result, also when it is not selected, and the backends and frontends of the others are still checked.

CLI-owned plugin output uses fallible writes; output failures return runtime exit status 1 rather than panicking. A plugin service response containing an error also returns runtime exit status 1 in both local and daemon modes, after writing its human or JSON response envelope; successful responses return 0. Plugin-owned error codes are not interpreted as host authorization or cancellation codes. This does not roll back plugin actions: publication, invocation, or lifecycle callbacks may already have completed before a receipt write fails. Callers must not infer retry safety from an output failure. Plugin-generated output is outside these CLI-writer guarantees.

Evidence lives in `packages/bcode/tests/cli_process.rs` and the plugin-output writer tests in `packages/cli/src/lib.rs`. Run `bash scripts/test-cli-plugin-process.sh` to build the existing metrics plugin and run the process suite including opt-in native-plugin tests. The runner obtains the library path from Cargo artifact output, including custom target directories. Native tests cover successful and failed local invoke/call responses in human and JSON modes; they do not establish daemon service behavior, permission equivalence, or semantic-controller completion. Manifest-only and absent-library fixtures separately establish discovery, selection, output, and loading-failure behavior.

## Classifications

* **Shared application** — daemon-backed product behavior that needs a typed API and, where useful non-interactively, a CLI path.
* **Frontend user state** — a persisted preference owned by one frontend. It is not canonical session state and does not mutate declarative configuration.
* **Frontend local** — presentation, focus, draft editing, navigation, or other behavior that does not cross the application boundary.
* **Offline/lifecycle** — explicit maintenance, local artifact validation, credential custody, plugin development, or daemon lifecycle behavior whose owner is intentionally outside routine daemon operations.

## Shared operation inventory

`Client/API` names the existing typed path where one is known. `Gap` is deliberately explicit: an underlying request or client method does not count as complete CLI parity.

| Stable ID | Source actions | Classification and owner | Client/API and server path | CLI and machine output | Authorization, cancellation, and current gap |
| --- | --- | --- | --- | --- | --- |
| `session.create` | new session, first message without a session | Shared application; session | `BcodeClient::create_session_in_working_directory`; session lifecycle routing | `session create [NAME] [--json]` | Path confinement and applicable policy precede creation. Spawn-safe idempotency remains a gap. |
| `session.catalog` | session picker, `/sessions` | Shared application; session catalog | session list/catalog client methods; session lifecycle routing | `session list --json` | Reads remain bounded, best-effort, and non-mutating. |
| `session.open` | picker selection, HyperChad session navigation | Shared application; session/session view | attach/open and projection APIs | `attach`, `tui`; no canonical one-result JSON contract | Attachment state is explicit and artifact-isolated. |
| `session.rename` | rename effect | Shared application; session | `SessionViewAction::RenameSession`, `BcodeClient` rename | `session rename SESSION_ID NAME [--json]` | Canonical event history remains authoritative. |
| `session.delete` | delete effect | Shared application; session | `SessionViewAction::DeleteSession`, `BcodeClient` delete | `session delete SESSION_ID --yes [--json]` | Explicit non-interactive confirmation precedes deletion; authorization remains canonical. |
| `session.working_directory` | `/cwd`, worktree attach | Shared application; session/worktree | `SessionViewAction::ChangeWorkingDirectory`, typed client method | `session set-working-directory SESSION_ID PATH [--json]` | Paths are canonicalized and confined before mutation. |
| `session.history` | older/newer transcript, timeline, context inspection | Shared application; session/session view | bounded history, around, inspection, and projection APIs | `session history`, `around`, `inspect`, `timeline`, `export` | Routine paths are bounded and non-mutating; export is explicit. JSON coverage varies. |
| `session.search` | `/search`, session picker search | Shared application; session search | typed search/status/explain APIs | `session search` family | Normal search is bounded; purge/rebuild/backfill are explicit maintenance. |
| `session.import` | rescan/import effects | Shared application with plugin-owned source behavior | plugin import service and canonical import API | `session import` family | Import paths are confined; imported history becomes canonical only through the import owner. |
| `session.submit_turn` | composer submit, `send` | Shared application; session/runtime | `SessionViewAction::SubmitMessage`; `BcodeClient::send_user_message_with_execution`; `submit_turn` for durable admission | `send SESSION_ID [MESSAGE\|--file FILE\|--stdin] [--idempotency-key KEY] [--background] [--json]`; `--follow-up` selects explicit queued placement | Input is bounded UTF-8 and exactly one source. Default automation returns exact canonical `TurnAdmission`; follow-up returns queue/disposition facts; immutable exceptional execution options remain explicit. |
| `session.invoke_skill` | `/skill`, skill picker | Shared application; skill/runtime | `SessionViewAction::InvokeSkill`; typed client invocation | `session invoke-skill SESSION_ID SKILL_ID [ARGUMENTS] [--json]` | Skill context remains daemon-owned; finite output reports canonical message acceptance. |
| `session.cancel_turn` | stop/cancel action | Shared application; runtime | `SessionViewAction::CancelTurn`; typed client cancellation | `cancel SESSION_ID [--clear-queue] [--json]` | Reports only cancellation request acceptance; authoritative terminal outcome remains observable through watch/history. |
| `runtime.inspect` | `/runtime`, runtime panel | Shared application; runtime work | typed list/history/watch methods | `runtime-work list/history/watch`, all with `--json` | List/history are bounded structured results; watch is JSON Lines with canonical events. |
| `runtime.cancel_work` | runtime cancel action | Shared application; runtime work | `SessionViewAction::CancelRuntimeWork`; typed client cancellation | `runtime-work cancel SESSION_ID WORK_ID [--json]` | Reports request acceptance while durable execution authority and terminal outcome remain runtime-owned. |
| `runtime.background_jobs` | `/jobs`, jobs view, status text; web job list | Shared application; owning tool plugin | `BackgroundJobApplication`: `list_background_jobs`, `read_background_job`, `stop_background_job`, `leave_background_job_running`; `SessionViewAction::StopBackgroundJob`, `LeaveBackgroundJobRunning` | `jobs list/follow/stop/leave-running`, each with `--json` | Lists and reads are bounded and never count as seen by the agent. The TUI and web ask before stopping. `follow --json` is JSON Lines. The web shows no logs. |
| `session.compact` | `/compact` | Shared application; session/runtime | `SessionViewAction::CompactContext`; typed client method | `session compact SESSION_ID [--json]` | Explicit operation; normal reads never compact implicitly. |
| `session.select_model` | model picker and `/model` | Shared application; model catalog/session | `SessionViewAction::SetModel`; typed client method | `session set-model SESSION_ID MODEL_ID [--provider ID] [--json]` | Resolution uses the centralized model catalog. |
| `session.select_reasoning` | thinking/reasoning dialog | Shared application; session/model semantics | `SessionViewAction::SetReasoning`; typed client method | `session set-reasoning SESSION_ID [--effort VALUE] [--summary VALUE] [--json]` | Uses provider-neutral reasoning semantics. |
| `permission.status` | effective agent-policy inspection | Shared application; agent-profile policy provider | `BcodeClient::agent_policy_status`; `session_operations::agent_policy_status` | `permission status [--json]` | Preserves provider source, fallback indicator, enabled-tool summaries, and degradation diagnostics. This is not authorization for a proposed operation; canonical policy still evaluates operation facts before effects. |
| `session.discover_agents` | agent picker | Shared application; agent-profile | `BcodeClient::list_agents`; server agent listing operation | `session agents [--json]` | Daemon-resolved profiles, not a CLI registry; no session ID required. |
| `session.discover_skills` | skills picker and skill inspection | Shared application; skill | `BcodeClient::list_skills`, `describe_skill`; server skill operations | `session skills [--json]`, `session describe-skill SKILL_ID [--json]` | List JSON preserves discovery diagnostics; manifest JSON preserves the typed skill contract. Human discovery diagnostics go to stderr. |
| `session.select_agent` | `/agent`, plan/build aliases | Shared application; agent profile/session | `SessionViewAction::SetAgent`; typed client method | `session set-agent SESSION_ID AGENT_ID [--json]` | Agent policy and permissions remain authoritative. |
| `session.auth_pool` | auth-pool picker | Shared application; auth/session | typed client preference method | `session set-auth-pool POOL (--profile PROFILE\|--clear) [--json]` | Secret custody remains provider/plugin-owned. |
| `session.skills` | skills palette, activate/deactivate | Shared application; skill/session | `ActivateSkill`, `DeactivateSkill`, typed client methods | `session active-skills`, `activate-skill`, and `deactivate-skill`, each with `--json` | Skill identity is typed and plugin/domain-owned. |
| `permission.inspect` | permission list/surface | Shared application; permission | typed list method | `permission list [--session-id SESSION_ID] [--json]` | Canonical normalized operation facts are exposed without secrets; filtering is over the bounded pending set. |
| `permission.resolve` | permission surface | Shared application; permission | `ResolvePermission`, `ResolvePermissionBatch`; typed client methods | `permission approve ID [--remember] [--json]`, `permission deny ID [--json]`, `permission resolve-batch BATCH_ID (--approve\|--deny) [--json]` | Authorization decision precedes the blocked side effect; batch resolution is canonical and duplicate terminal resolution is safe. |
| `interaction.inspect` | interactive tool surface | Shared application; plugin/tool exchange | `BcodeClient::list_pending_tool_exchanges`; `interaction_operations::list_pending_tool_exchanges` | `interaction list [--session-id ID] [--json]`; `interaction inspect EXCHANGE_ID` emits finite JSON | Request includes producer, schema, version, response policy, and bounded opaque payload. Inspection selects from the pending list; it neither reserves the exchange nor opens a semantic controller. |
| `interaction.invocation_input` | active plugin invocation input | Shared application; invocation/tool owner | `BcodeClient::send_invocation_input`; canonical invocation-input routing | `interaction input SESSION_ID --payload FILE [--json]` | Accepts a complete producer-schema `ToolInvocationInput` envelope; `-` reads stdin. CLI input is bounded to 256 KiB and the daemon enforces a 64-KiB encoded envelope limit. The receipt acknowledges enqueueing, not execution, controller state, or retry safety. |
| `interaction.drive` | rich TUI/HyperChad interaction | Shared application with plugin-owned semantics | `InteractionApplication`; daemon-hosted dynamic controller discovery, JSON snapshots and `InteractionOutput`; HyperChad also adapts plugin-owned `InteractionInput` locally | `interaction controller-drive --request FILE` emits finite JSONL snapshots on one authenticated connection; `controller-open` is a point-in-time diagnostic | Generic semantic controller access is implemented in `interaction_application.rs` and `interaction_automation.rs`. Controller state is ephemeral and caller-bound; unknown schemas are surfaced rather than guessed. Final integrated runtime acceptance remains pending. |
| `interaction.resolve_raw` | generic exchange fallback | Shared application; plugin/tool exchange | typed `ToolExchangeResolution` client path | `interaction respond EXCHANGE_ID --payload FILE [--json]` and `interaction cancel EXCHANGE_ID [--json]` | Schema-aware fallback. The CLI reads at most 256 KiB of input JSON; the daemon separately limits the complete encoded resolution to 64 KiB, including envelope overhead and escaping. `-` reads stdin. Unknown versions remain producer-owned, and authorization/compatible-adapter checks precede resumption. |
| `worktree.list_create_remove` | `/worktree`, create/attach effects | Shared application; worktree | typed start/status/wait/create/remove methods | `worktree list`, `create`, and confirmed `remove`, with `--json` | Paths are confined; branch modes conflict explicitly; creation is addressable/idempotent; optional canonical session attachment/creation is domain-owned. |
| `plugin.service` | plugin commands and surfaces | Shared application when targeting the running host; plugin | typed discover/call/invoke/publish methods | `plugin ... --daemon` | Schemas are versioned and plugin-owned. Local mode is explicitly development/diagnostic. |
| `model.catalog_diagnostics` | model catalog diagnostics | Shared application; model catalog | `BcodeClient::model_catalog_diagnostics`; normalized server operation | `model diagnostics [--json]` | Bounded normalized diagnostics; provider-private data and secrets remain excluded. |
| `agent.spawn` | delegated Bcode agent | Shared convenience operation composed from session/worktree/selection/turn owners | planned result: canonical session plus `TurnAdmission` | CLI gap; final naming follows CLI inventory | Must authorize before effects and define retry safety across session creation and turn admission. No subprocess or child-run store. |
| `session.watch` | live TUI/HyperChad observation | Shared application; session view/frontend contracts | normalized snapshot/live event APIs | `session watch --json` and `runtime-work watch --json` emit JSON Lines | Initial state is bounded; envelopes distinguish snapshot, durable, live, runtime-work, and resync-required records. Resync ends the stream for explicit reconnect/replacement; no durable resume is claimed. |

## Source reconciliation checkpoint

Source inspection at `ebf6f738` distinguishes implemented access from remaining parity work:

* **TUI and HyperChad:** the guarded `SessionViewAction`, `SessionViewActionOutcome`, `BuiltinCommandId`, and `PresentationAction` inventories below classify their declared actions. HyperChad's `LocalInteractionControllers` in `packages/hyperchad/src/lib.rs` owns ephemeral local controllers and cleanup, not a daemon controller service. CLI invocation input and raw exchange inspection do not close `interaction.drive`.
* **Artifacts:** `session artifact-range` calls `BcodeClient::session_artifact_range` through `read_artifact_range_to` in `packages/cli/src/lib.rs`. The result is the session-owned `SessionArtifactRange`; JSON is the default and `--raw` writes bytes. TUI's `artifact_stream.rs` and HyperChad use the same client read. Artifact access is implemented, not a missing CLI operation.
* **Session import:** `handle_session_import_command` routes source discovery through the daemon plugin service and `open` through `BcodeClient::import_external_session`. Sources/discovery support JSON. `open` currently prints the session ID and warnings to stdout without a JSON option; machine-output parity remains missing. Routine import is not a local persistence bypass.
* **Session derivation:** typed client methods exist for snapshot, prompts, start, status, and cancellation. `SessionCommand` has no corresponding derivation subcommands. The top-level classification below describes domain ownership, not evidence of CLI derivation coverage.
* **Plugin operations:** explicit-ID invocation, interface calls, discovery, and publication have typed client paths and daemon CLI adaptation. Local native-plugin process tests prove local behavior only. Neither these paths nor the statically registered HyperChad controllers establish versioned dynamic daemon controller discovery/open/input/close.
* **Public adapter boundary:** focused server operation modules remain private and accept server-owned context. Typed client access exists; direct-operation tests do not establish an independently usable public in-process adapter contract.

This checkpoint distinguishes the concrete surfaces above. The nested inventories and client-call-site classification below extend reconciliation across plugin commands and public async client methods. The enum guard checks classifications, not behavioral reachability, output contracts, authorization equivalence, or product closure.

## Nested plugin command inventory

These classifications follow the exhaustive CLI handlers in `packages/cli/src/lib.rs`. Finite results use `print_json`; parsing or a listed command does not prove successful execution, authorization equivalence, or end-to-end closure.

### `PluginCommand`

* `Command`: `plugin command PLUGIN_ID COMMAND_ID --request FILE|-` decodes a bounded typed `InvokeCommandRequest`, checks the selected command identity, then uses `CommandApplication` and CLI-native effect consumption. It prints the invocation identity, known/unknown outcome and ordered effect results as JSON. Failed/unknown commands and unsupported native surfaces exit nonzero. This is separate from opaque `Invoke`/`Call`; active caller-isolated cancellation is available on the Rust command client, not thereby a standalone CLI cancellation command.

* `Contributions`: daemon-only `BcodeClient::plugin_contributions` discovery, emitted as one JSON object containing `commands`, `command_contributions`, and `config_extensions`. No local-root option or command/effect execution is supported. The envelope is now owned by `bcode_plugin_sdk`, using command contracts and serde-only `bcode_plugin_models` manifest metadata. IPC and plugin-host re-exports preserve source and serialization compatibility; neither native loading nor host implementation types are needed to name the discovery metadata. The SDK envelope remains outside the models leaf because it composes the existing command contract dependency.
* `List`, `Check`: explicit local manifest discovery and native lifecycle checking, respectively.
* `Services`, `Invoke`, `Call`, `Publish`: local development mode or explicit `--daemon` routing to typed running-host operations. Generic payload semantics and command effects remain plugin-owned. `invoke_plugin_service`/`call_plugin_service` finish at `print_service_response` and `write_service_response` in the CLI: they write payload bytes (or the JSON byte envelope) and service errors, without decoding or executing `InvokeCommandResponse.effects`. Server `plugin_operations` likewise projects service results rather than executing frontend command effects. A successful mutation can occur through generic service invocation, but opening/operating a subsequent surface is not an automation fallback. No automatic effect execution is implied or added.

### Client methods without direct CLI call sites

A source scan of all public async methods in `packages/client/src/lib.rs`, compared with CLI call sites, identifies the following categories. Wrapper absence is not automatically a semantic gap:

* **Transport/renderer plumbing:** watcher `initial_snapshot`/`next_snapshot`, catalog/projection watchers, `ping`, metrics ingestion, runtime-context updates, subscriptions/catch-up, attach/open preparation variants, `recv_event`. Existing session/runtime watch and attach commands cover portions; catalog live watches are not thereby CLI-complete.
* **Equivalent/convenience paths:** `list_sessions` versus status-bearing lists; catalog refresh versus working-directory refresh; worktree start/status/wait versus `create_worktree`; `send_user_message`, `cancel_session_turn`, `resolve_permission`, `runtime_work_history`, and `invoke_skill_with_execution` versus selected option-bearing or paged paths. Do not invent duplicate commands solely for wrappers.
* **Explicit historical/maintenance distinctions:** full `session_history` is not required for normal reads; CLI export uses bounded pages. Older search index/backfill starts are not equivalent to the exposed complete-backfill path. Compatibility inventory retains maintenance ownership rather than routine frontend semantics.
* **Frontend state:** composer draft get now has `session composer-draft --session-id ID` or `--launch-working-directory PATH`, returning a JSON string or null through the typed client without submitting text. Exactly one scope is required. Composer draft replacement is available with `--set-file PATH` (UTF-8, at most 1 MiB); `--clear` clears it. These mutually exclusive mutations return JSON null only after daemon acknowledgment and never submit a prompt. A live-daemon process regression covers absent/read/set/clear for both launch-directory and persisted-session scopes, verifies scope isolation, and preserves Unicode and trailing newlines. Presentation-note append is available as `session append-presentation-note ID --source-id SOURCE --note-id NOTE --text-file FILE|- [--format plain-text|markdown|json]`. Input is bounded to 64 KiB UTF-8; the daemon retains field validation and canonical append ownership. JSON null means acknowledged append, not turn submission or an idempotency guarantee. A live-daemon test observes the presentation-only note in bounded history without a user message. Native edit mechanics remain frontend-local; shared persisted draft access is distinct from gestures.
* **Daemon discovery:** `auth_pool_list` now has `auth pool daemon-status`, returning the provider-auth-owned secret-free summaries as finite JSON. Local auth pool list/status remain unchanged and are not substitutes for running-host state. `plugin_contributions` now has daemon-only `plugin contributions` JSON access; plugin service listings remain a different response.
* **Derivation:** Derivation now exposes `session derivation-snapshot SESSION_ID`, `session derivation-status OPERATION_ID`, and `session cancel-derivation OPERATION_ID` through typed client calls with JSON output. Cancellation returns the daemon's acceptance boolean, not a terminal outcome. Prompt paging is available through `session derivation-prompts SESSION_ID --generation N [--before-sequence N] [--limit N]` (one bounded page). `session derive --request FILE` accepts a versioned domain request from a file or `-` stdin, capped at 1 MiB, and prints the terminal outcome; failed/cancelled outcomes exit nonzero after printing JSON. Live-daemon evidence covers snapshot, empty prompt page, successful derivation with destination draft, identical retry, status, and cancellation acknowledgment after termination. Derivation is not complete CLI parity merely because generic plugin invocation exists.

The inventory now classifies the inspected nested commands and absent direct client call sites. It deliberately retains missing semantic access and unproven generic-effect consumption as gaps; the next phase-1 item must establish per-operation contracts, authorization/cancellation behavior, and actual CLI execution rather than equating textual coverage with completion.

## Frontend user-state and local inventory

| Stable ID | Source | Classification | Required handling |
| --- | --- | --- | --- |
| `tui.theme.selection` | appearance picker, `/theme` | Frontend user state | Persist only through TUI state APIs in `tui.toml`; never mutate `bcode.toml`; no application/CLI parity requirement. |
| `tui.streaming.presentation` | streaming configurator, `/streaming` | Frontend user state | Persist only the TUI presentation override; no canonical session or cross-frontend meaning. |
| `frontend.draft.edit` | composer editing and `UpdateDraft` | Frontend local unless using the existing explicit draft persistence path | Renderer owns edit mechanics; explicit draft persistence remains a narrowly scoped session-view action. |
| `frontend.session.switch` | `SwitchSession`, picker/navigation | Frontend local navigation plus shared attach/open | The renderer chooses a session; canonical hydration uses shared attach/projection APIs. |
| `frontend.history.navigation` | `LoadOlderHistory`, `LoadNewerHistory`, HyperChad history window | Frontend local navigation over a shared bounded read | Renderer chooses anchors/direction; session view owns semantic projection. |
| `frontend.layout_input` | scrolling, cursor, focus, mouse, overlays, disclosure | Frontend local | TUI/renderer-owned; no CLI or application operation. |
| `frontend.palette` | slash, command, model, skill, session pickers | Frontend local discovery UI | Selection invokes the corresponding shared operation; palette layout/filter/focus remains local. |
| `frontend.presentation_note` | TUI presentation note | Shared persisted presentation only where already explicitly modeled | Must remain presentation-only and cannot affect execution semantics. |

## Offline, maintenance, and lifecycle inventory

| Stable ID | CLI families | Owner and reason for local execution | Safety boundary |
| --- | --- | --- | --- |
| `daemon.lifecycle` | `server start/run/status/probe/stop/cleanup/stop-all/retire-incompatible` | Daemon lifecycle coordinator | Exact artifact isolation and graceful/forced-stop policy remain authoritative. |
| `session.maintenance` | doctor, repair, reindex, migration, retired catalogs, owner release/stop/kill | Session repair, migration, and lease owners | Explicit command, confirmation where destructive, path confinement, compatible writer/lease checks, no invocation from normal reads. |
| `search.maintenance` | purge, rebuild, backfill | Daemon-backed session-search owner | Explicit derived-state operation; canonical history is never replaced by the index. |
| `theme.artifact` | `theme list/validate/copy` | Local source validation/copying | Operates on requested theme artifacts and does not change interactive selection or declarative config. |
| `model.ignore_state` | ignore/unignore/ignored | Local configuration state owner | Explicit user state; model resolution still uses the central catalog. |
| `auth.custody` | auth/login/logout/security/profile/pool credential operations | Config, provider auth, plugin auth, and vault owners | Secrets never enter public session/frontend contracts or diagnostics. |
| `plugin.development` | plugin list/check and non-daemon invoke/call/publish | Explicit local plugin discovery/diagnostics | Must not be represented as acting on the running daemon host. Paths are confined and output is untrusted. |

## Automation examples

### Local theme artifacts

`theme list --json`, `theme validate PATH --json`, and `theme copy BUILTIN PATH --json` emit finite JSON objects with `schema_version: 1`. List returns `themes` with `id`, `display_name`, `source`, `dark`, and `light`; successful validation returns `valid`, `id`, and `fingerprint`; successful copy returns `builtin` and `path`. Default human output remains available. Validation input is limited to 1 MiB. Copy requires `--force` to replace an existing destination; output failure does not roll back a completed copy. JSON copy rejects paths that cannot be serialized before filesystem mutation. These are local artifact operations, not interactive theme selection.

These examples use only supported typed CLI/application paths. Machine-readable one-result commands emit JSON; live watch commands emit one JSON object per line.

### Create and configure a session

```sh
session_id="$(bcode session create 'automation task')"

bcode session set-working-directory "$session_id" ./workspace --json
bcode session set-agent "$session_id" build --json
bcode session set-model "$session_id" model-id --provider provider-plugin-id --json
bcode session set-reasoning "$session_id" --effort high --summary detailed --json
bcode session activate-skill "$session_id" skill-id --json
```

The current create command deliberately emits the canonical session ID as one plain line. Subsequent operation results use the structured machine contracts shown below.

### Submit a durable turn

Submit text directly and retain the exact canonical admission receipt:

```sh
bcode send "$session_id" 'Implement the requested change' \
  --producer my.automation \
  --idempotency-key task-42-attempt-1 \
  --json
```

Read a bounded UTF-8 prompt from a file or stdin:

```sh
bcode send "$session_id" --file prompt.md --json
printf '%s' 'Inspect current status' | bcode send "$session_id" --stdin --json
```

Start a session and submit its first message in one step, with Bcode's own agent or with the agent
of a harness:

```sh
session_id="$(bcode session start 'Implement the requested change' --model model-id)"
bcode session start --stdin --harness claude-code --model opus --cwd ./workspace --json <task.md
```

See [agents without a terminal](managed-external-sessions.md#agents-without-a-terminal) for what
`start`, `send` and `cancel` do with a harness.

Queue an explicit follow-up instead of requesting ordinary durable admission:

```sh
bcode send "$session_id" 'Then run focused tests' --follow-up --json
```

### Watch ordered session activity

```sh
bcode session watch "$session_id" --limit 100 --json
```

The first JSON Lines record is a bounded snapshot. Later records are durable or live events. A `resync_required` record ends the stream; reconnect to obtain a replacement bounded snapshot. This is state transfer, not a durable resume protocol.

Runtime-work activity has the same JSON Lines convention:

```sh
bcode runtime-work watch "$session_id" --json
```

### Resolve permissions and plugin interactions

```sh
bcode permission list --session-id "$session_id" --json
bcode permission approve PERMISSION_ID --json
bcode permission resolve-batch BATCH_ID --approve --json

bcode interaction list --session-id "$session_id" --json
bcode interaction respond EXCHANGE_ID --payload response.json --json
bcode interaction cancel EXCHANGE_ID --json
```

The interaction response payload follows the producer-owned schema and version returned by `interaction list`. Unknown schemas are not guessed. HyperChad drives a plugin-owned semantic controller with `InteractionInput`; daemon-hosted dynamic controllers are also exposed through `InteractionApplication` and CLI `controller-drive`. The latter keeps one authenticated connection for its bounded input sequence and emits finite JSONL snapshots; final integrated runtime acceptance remains pending.

### Inspect and cancel runtime work

```sh
bcode runtime-work list "$session_id" --json
bcode runtime-work history "$session_id" --limit 50 --json
bcode runtime-work cancel "$session_id" WORK_ID --json
bcode cancel "$session_id" --clear-queue --json
```

Cancellation output reports request acceptance. Observe watch/history for the authoritative terminal outcome.

### Worktree control

```sh
bcode worktree list --cwd ./workspace --json
bcode worktree create task-name \
  --cwd ./workspace \
  --new-branch feature/task-name \
  --attach-session-id "$session_id" \
  --json
bcode worktree remove ../task-name --yes --json
```

Removal is intentionally confirmation-gated. A session that uses the worktree blocks it, also with `--force`; the result lists the idle sessions that lost their directory in `idle_sessions`. Paths remain subject to daemon-owned canonicalization and confinement.

### Human-readable use

Search-backfill operation status output with `--json` uses compact JSON followed by a newline. Follow mode emits one flushed JSON Lines record per changed revision; one-shot status remains a single valid JSON value. Output write failures are returned as I/O errors rather than panics.

Omit `--json` for concise human summaries. Machine callers should use JSON/JSON Lines rather than parsing those summaries.

## Renderer coverage

HyperChad currently declares these shared application actions through `PresentationAction`: submit message, cancel turn, update draft, resolve one permission, resolve a permission batch, move a bounded history window, and resolve an interaction. Session navigation uses `PresentationContext::session_target`. The narrower mechanism inventory remains in [HyperChad Application Interaction Inventory](hyperchad-interaction-inventory.md).

The TUI uses `SessionViewAction` for renderer-neutral session mutations where appropriate and direct typed `BcodeClient` methods for other shared domains. `TuiEffect` also contains frontend-local orchestration and user-state effects; membership in that enum does not itself make an effect a shared application action.

## Portable domain access and remaining acceptance gaps

The implemented boundary includes `SessionApplication`, `RuntimeWorkApplication`,
`PluginApplication`,
`InteractionApplication`, `WorktreeApplication`, `ModelApplication`, `AgentApplication`,
`SkillApplication`, `UsageApplication`, `ImportApplication`, `SearchApplication`,
`AuthPoolApplication`, `SessionProgressApplication`, `SessionObservationApplication`,
`CommandApplication`, and `RuntimeApplication`.
Host-side lifecycle preparation additionally exposes `RuntimeShutdownPreparationApplication`
and its borrowed, single-use `RuntimeShutdownOperation`; it is not a remote prepare token.
Domain traits are not, by themselves, evidence of end-to-end parity. Acceptance requires
an implemented owner and caller adapter, authorization and failure behavior, cancellation
where applicable, and observable CLI/renderer results.

| Area | Implemented source evidence | Remaining qualification |
| --- | --- | --- |
| Independent Rust consumer | [`application_session.rs`](../packages/bcode/examples/application_session.rs) uses lifecycle-owned `DaemonTarget::verify` and `BcodeClient::for_daemon` for a SHA-verified explicit executable and resolved state/configuration scope. Typed create/configure/admit/observe/interact/cancel/spawn require no private hosting. Domain/client tests cover identity/hash compatibility, state/config separation and selected handshake propagation. | Explicit targets require an already-running matching daemon and never enter current-executable AutoStart. Independent-process runtime acceptance and full CLI/renderer parity still need validation; test definitions alone are not a passing result. Pin the final integrated source revision, not the pre-addition base. |
| Session observation | Both `SessionApplicationHandle` and `BcodeClient` implement `SessionObservationApplication`; `packages/client/src/session_observation.rs` supplies `ClientSessionObservation` using the server-owned semantic projection. `packages/bcode/tests/application_complete_path.rs` exercises persistent IPC initial snapshots, limits, close/drop, fresh resync and error paths. | This is a bounded, connection-scoped semantic stream, not durable replay or reconnect. Initial snapshot precedes ordered updates; gap, limit, invalid source or transport loss ends the stream explicitly. Open a fresh bounded observation to resync. Closing observation does not cancel a turn. These cases do not certify every CLI or renderer operation. |
| Atlas daemon contracts | `SessionApplication::session_glance` and `session_subtree_probe` have direct `SessionApplicationHandle` and `BcodeClient` implementations; glance watches extend `SessionActivityWatchScope`. `BcodeClient::open_session_subscriptions` multiplexes activity, glance, child-window, window-observation and plugin notification subscriptions on one connection, opening session sources through `SessionApplicationHandle` and plugin notification streams through the plugin runtime. Contracts are specified in [`atlas-daemon-contracts.md`](atlas-daemon-contracts.md); server tests cover derived-state reads, per-entry failures, watch deliveries, subscription budgets, and daemon loss and replacement over real IPC. | Glances and subtree probes are bounded non-owning reads of derived and in-memory state, not repair or replay; degraded fields and failures are reported per entry. No CLI command exposes them. |
| Interaction controllers | `BcodeClient::interaction_controller_consumer` creates one semantic-version-1 connection; `InteractionControllerConsumer` implements `InteractionApplication`. Server `interaction_application.rs` delegates to canonical controller operations. | Controller ownership lasts for the connection/pending exchange. Open/input cannot be modeled as unrelated one-shot connections; snapshots do not confer durable resume. |
| Plugin services and commands | `PluginApplication` has direct `ServicesApplicationHandle` and `BcodeClient` implementations for discovery, opaque service invocation, events and invocation input. Separately, `CommandApplication` exposes typed discovery, invocation and cancellation through `CommandApplicationHandle` and `BcodeClient`; CLI command automation and TUI invocation consume it. | `Completed` retains the command owner's `success` and effects; `Failed` is a known failure, while `Unknown` preserves transport/protocol uncertainty and possible committed effects. Neither unknown outcomes nor cancellation acknowledgements authorize automatic retry. Same-client command control retains the invocation socket; independent clients cannot cancel it by guessing an ID. Native effect presentation is frontend-owned: TUI explicitly persists `AppendText` through the canonical presentation-note operation, whereas CLI emits text without that mutation; clipboard/focus/surfaces remain native presentation. Active cancellation, cross-caller isolation and native-effect regressions require observed test results; source wiring alone is not certification. Local native plugin CLI execution remains distinct. |
| Usage | `UsageApplication::usage_report(UsageQuery)` delegates to the selected location's reporting owner through direct/client adapters. | Reporting is revision/cursor-fenced query access, not implicit usage collection or repair. Trait conformance does not establish every query/output parity case. |
| Import | `ImportApplication` supports sources, bounded discovery, material loading and explicit canonical import; direct delegation lives in `import_search_application.rs`. | Loading material does not import it. Canonical identity/collision checks, warnings, location authority and ambiguous mutation outcomes remain important acceptance cases. |
| Search | `SearchApplication` supports provider discovery, planning, bounded search/hydration, explicit purge/rebuild, backfill admission/status/wait/cancel and bounded synchronous pages. | Purge/rebuild retain required confirmation. Search must not repair implicitly; cancellation acknowledgement is not rollback or terminal completion. |
| Daemon shutdown | `RuntimeApplication` is implemented by `ServicesApplicationHandle` and `BcodeClient` for status and explicit force/if-idle shutdown. `RuntimeShutdownPreparationApplication` supplies a borrowed host operation; IPC sends its acknowledgement before consuming `commit`. | Preparation neither signals shutdown nor reserves idleness; dropping it has no shutdown effect. Admission is not proof of process exit or completed cancellation. This is separate from `RuntimeWorkApplication`; direct/IPC lifecycle regression results and cleanup evidence must be assessed separately. |
| Authentication | `AuthPoolApplication` has direct `ServicesApplicationHandle` and client implementations for pool summaries, preference inspection and mutation; credential custody remains provider-auth/vault/configuration-owned. | Credential custody is not an exemption for shared pool/status/usage behavior. Do not transport credentials to make an inventory row appear portable; per-operation and CLI validation remain separate evidence. |
| Session progress | `SessionProgressApplication` is implemented by `ServicesApplicationHandle` and `BcodeClient` over session-owned progress snapshots. | Current bounded state transfer is not durable replay or resume, nor proof of every renderer's progress behavior. |

Unknown versions and unsupported representations fail closed. Unknown failure codes
remain failures, never empty successful results. An outer successful service response
with `PluginServiceResponse::error` populated is still a service failure and requires a
nonzero CLI outcome. Partial or unknown effects must not be automatically retried.
This inventory records implemented surfaces and remaining qualifications, not a claim
that application-boundary work is complete.

## Mechanically checked source inventories

The architecture guard requires every current variant below to remain named in this document. That detects additions requiring classification without turning this document into runtime authority.

### `SessionViewAction`

`SubmitMessage`, `InvokeSkill`, `CancelTurn`, `ResolvePermission`, `ResolvePermissionBatch`, `ResolveExchange`, `SwitchSession`, `UpdateDraft`, `SetModel`, `SetReasoning`, `RenameSession`, `DeleteSession`, `ChangeWorkingDirectory`, `CancelRuntimeWork`, `CompactContext`, `SetAgent`, `ActivateSkill`, `DeactivateSkill`, `LoadOlderHistory`, `LoadNewerHistory`.

### `SessionViewActionOutcome`

`None`, `MessageAccepted`, `Cancelled`, `PermissionResolved`, `PermissionBatchResolved`, `InteractionResolved`, `SessionRenamed`, `SessionDeleted`, `WorkingDirectoryChanged`, `RuntimeWorkCancellationRequested`, `ContextCompacted`.

### `BuiltinCommandId`

`Version`, `Sessions`, `Search`, `Resync`, `RescanImports`, `New`, `Agent`, `Compact`, `Theme`, `Streaming`, `Model`, `AuthPool`, `Provider`, `Context`, `Cwd`, `Worktree`, `Skills`, `Skill`, `Thinking`, `Timeline`, `Stop`, `CancelRuntime`, `Runtime`.

### `PresentationAction`

`SubmitMessage`, `CancelTurn`, `UpdateDraft`, `ResolvePermission`, `ResolvePermissionBatch`, `MoveHistoryWindow`, `ResolveInteraction`.

### Top-level `Commands`

`Onboard`, `ArtifactId`, `Server`, `State`, `Session`, `Web`, `Plugin`, `Theme`, `Model`, `Auth`, `Login`, `Permission`, `Interaction`, `Worktree`, `RuntimeWork`, `Cancel`, `Attach`, `Tui`, `Send`.

### Top-level CLI ownership classification

Every current top-level command family has one explicit primary owner. Subcommands may refine the classification only where noted in the detailed inventory.

| Command | Primary classification | Owner and boundary |
| --- | --- | --- |
| `Onboard` | Frontend user state / credential custody | Local onboarding and settings orchestration; secure imports remain auth/vault-owned and do not mutate canonical sessions implicitly. |
| `ArtifactId` | Offline/lifecycle | Local produced-artifact identity diagnostic. |
| `Server` | Offline/lifecycle | Daemon lifecycle coordination; status and live control cross the typed daemon boundary, while startup/retirement owns local process coordination. |
| `State` | Offline/lifecycle | `state locations [--json]` resolves configured locations and probes availability without creating or repairing state. `state prune-staging [--root ROOT] [--apply] [--json]` delegates interrupted-relocation staging inventory/cleanup to the session-migration owner; mutation requires `--apply`, and live staging is retained. Neither command is routine canonical session access. |
| `Session` | Shared application, with explicit maintenance subcommands | Routine lifecycle, bounded reads, configuration, search, import, and derivation are daemon-backed; doctor/repair/reindex/migration/reset/release diagnostics remain explicitly named maintenance. |
| `Web` | Frontend local | HyperChad renderer startup and bind policy; it consumes shared semantics without owning product behavior. |
| `Plugin` | Plugin development or shared application | List/check and non-daemon service execution are explicit offline plugin development; `--daemon` services/invoke/call/publish use the live plugin-host application boundary. |
| `Theme` | Offline local artifact validation | Lists, validates, or copies declarative theme sources; interactive TUI theme selection remains frontend user state. |
| `Model` | Shared application, with local declarative ignores | Catalog/status operations are daemon-backed; ignore-file management is explicitly local declarative state. |
| `Auth` | Credential custody / shared application status | Login/profile/vault mutations remain auth-owned credential custody; daemon-backed pool/status/usage operations use typed application contracts. |
| `Login` | Credential custody | Deprecated local compatibility adapter to `Auth` login ownership. |
| `Permission` | Shared application | Pending inspection/resolution and policy-rule creation use typed daemon operations; configuration persistence remains policy-owner behavior behind the operation. |
| `Interaction` | Shared application | Pending exchange inspection and schema-aware resolution use typed daemon operations; semantic-controller automation remains tracked work. |
| `Worktree` | Shared application | Daemon-owned worktree operations and canonical session attachment. |
| `RuntimeWork` | Shared application | Bounded runtime-work inspection, watch, and cancellation through the daemon API. |
| `Cancel` | Shared application | Canonical turn cancellation through the daemon API. |
| `Attach` | Shared application / TUI adapter | Opens a canonical daemon session in the TUI without owning session semantics. |
| `Tui` | Frontend local adapter | Starts the terminal renderer over shared application semantics. |
| `Send` | Shared application | Canonical turn admission through the typed daemon client, including placement and idempotency metadata. |

* Add or update an inventory row whenever a shared semantic operation, renderer action, top-level CLI family, or ownership classification changes.
* An IPC request alone is not parity. Verify the typed client API, owner, authorization, cancellation, CLI behavior, output contract, and observable result.
* Do not classify presentation or maintenance as shared application behavior merely to claim parity.
* Do not expose raw IPC, persistence, TUI, terminal, provider-private, or plugin implementation types as application contracts.
* Test operation dispatch, authorization, and frontend outcomes directly; do not duplicate source inventories.
