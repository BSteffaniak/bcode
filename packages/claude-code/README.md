# bcode_claude_code

Independent Rust-native Claude Code CLI library. No Python/Node bridge, Bcode
session dependency, credential-store scraping, recovery journal, native
installation, or automatic mutation retry.

## Integration API

* `LaunchOptions`: explicit absolute executable/cwd/config-directory, configured
  expected `--version`, complete environment (child uses `env_clear`), billing route,
  settings inheritance, exact resume identity, capability attestations and bounds.
  `append_system_prompt` (non-empty, at most 64 KiB) is passed as `--append-system-prompt`
  and must be given again on resume. The library sets `CLAUDE_CONFIG_DIR` from
  `config_directory`, except for the default `$HOME/.claude`, and rejects it or
  `CLAUDE_CODE_SDK_READS_SESSION_STATE` in the supplied environment.
* `ClaudeSession::spawn` verifies version and native local auth status before
  starting continuous stdout/stderr drainers. `spawn_with_sdk_servers` additionally
  registers bounded SDK MCP names and delivers `McpMessage` callbacks to the owner.
  The library itself answers MCP `initialize`, `ping`, `notifications/initialized`
  and, during control initialization, `tools/list` (with an empty list).
  To offer tools, call `ClaudeClient::refresh_sdk_catalogs` (or
  `refresh_sdk_catalogs_acknowledged`) after initialization so the native tool lists them
  again, and answer the resulting `tools/list` callbacks.
  No native-observed tool is dispatched by this library.
* `ClaudeSession::spawn_new(options, uuid)` creates with native `--session-id`;
  UUID syntax is validated and simultaneous resume is rejected before process creation.
  `spawn_new_with_sdk_servers` combines this with SDK MCP registration.
  `spawn_new_without_tools` creates with native tools, MCP, slash commands and session
  persistence disabled.
* `initialize()` negotiates control readiness only; it does not wait for identity.
  `is_control_ready()` distinguishes this from identity evidence. `identity_state()`
  returns `Unselected`, `Prepared { requested_session_id }`,
  `Confirmed { native_session_id }`, or `Uncertain` after a fault/disconnect.
  `reported_session_id()` still names the reported conversation after the process ended.
  The host must represent prepared open separately from native-confirmed binding.
* Submit the real authorized first task with the selected ID (or omit the frame ID
  and use the process launch selection). A later `system/init` confirms identity;
  byte-for-byte create/resume mismatch faults the process before exposing that init.
  Requested IDs are never returned as native confirmation. No dummy prompt is sent.
  `wait_session_identity()` observes confirmation without consuming the event queue;
  its bounded timeout faults the process. `initialize_session()` remains a strict
  initialize-and-wait convenience API, **not** the ordinary prepared-open path.
  Control initialization in the statically inspected 2.1.308 artifact lacks a session
  ID; its ordinary system init is constructed in the submission path. An explicit
  future initialize-response ID can also confirm identity, but is not assumed.
* `client()` returns a cloneable process-scoped `ClaudeClient`. Call
  `initialize()` once before `submit`, `request`, or `interrupt`. Initialization
  with hooks uses `request(ControlRequest::Initialize { ... }).await?.wait().await`.
* `request` returns an independently awaitable `ControlTicket`. `cancel`/drop
  abandons the local waiter, **not** native execution. Incoming native
  `control_cancel_request` invalidates callbacks and suppresses queued responses
  not yet admitted by the writer. Cancellation racing an already-started write
  cannot guarantee no effects. `respond` correlates callback identity and kind.
* `submit` acknowledges only bytes written. Active-turn steering is rejected;
  subsequent submission requires the previous foreground result with no queued sends
  and no unanswered callback (other than MCP `tools/list`). Verified mode also waits
  for idle; unknown mode cannot claim settlement. Background work need not be settled.
* `submit_with_uuid` adds a `SubmissionUuid` that native frames are correlated with
  (`Event::Attribution`). Do not mix it with `submit` on one process. At most 256
  UUIDs are retained; release them with `retire_acknowledged_submission`.
* `next_event` delivers bounded ephemeral native events. Callback handling never
  blocks the reader. A consumer that exceeds `Limits::queued_event_bytes` or a native
  session identity mismatch faults/kills the transport. Oversized or unreadable frames
  are skipped with an `ADAPTER_NOTICE_TYPE` notice; unsupported or excess callbacks
  are also refused. Exceeding the task bound disables authoritative settlement.
* `settlement()` is a current observation, not durable Bcode assignment completion.
  Result alone, idle alone, task completion, exit(0), interruption ack, and elapsed
  quiet time are never settlement. Verified mode requires a current-activity result
  and idle in either order, no active tracked tasks and no unanswered callback.
  Submission/new main-thread assistant activity invalidates prior result/idle.
  Task lifecycle changes invalidate prior idle, but task completion does not invent
  a mandatory extra result: a fresh authoritative idle and the current run result
  can settle. Unknown task classes disable
  authoritative settlement. Once a background shell is observed, that process never
  reports `Settled`. Native process loss is uncertain.
* `interrupt` is cooperative control only. `terminate` and `close` kill/reap the
  owned process and invalidate callbacks; these never imply rollback. `terminate`
  returns before the process is gone: await `wait_reaped`, or use `close_reaped`, when
  its exit must be confirmed. The host
  still owns durable cancellation/reconciliation and generation fencing.
* `auth_status` returns sanitized **local** readiness and route, not remote
  verification. On the `NativeAccount` route it requires an exact-version attestation
  (`auth_support`) for status/login including
  `configDirectory` (official docs identify v2.1.268+). Unknown support fails closed,
  including at spawn. The `ApiKey` route checks only the version and key presence.
* `login_handoff` is explicitly authorized native `auth login` with inherited
  terminal stdio in the same namespace. It returns `NativeLoginHandoff` with
  `wait`/`cancel`; it does not invent JSON auth continuation or persist URL/code
  material. The caller must provide a dedicated trusted terminal, coordinate
  actual credential namespaces/shared waiters, and reinspect status afterwards.
  It requires `VerifiedStatusAndLogin` and the `NativeAccount` route.
* `installed_version` probes an executable's version without `LaunchOptions`;
  `parse_setup_token` checks that text is a whole `claude setup-token` token.

Native raw `Value` bodies may contain secrets and untrusted content. They must not
be traced, logged, persisted, or forwarded into model context directly. The plugin
must normalize/redact them, correlate them to its generation, and fence ownership.
`NativeEnvironment`/`LaunchOptions` intentionally do not implement `Debug`.

`CLAUDE_CONFIG_DIR` scopes native configuration but must not be treated as a proven
universal credential-isolation guarantee: current authentication documentation
also describes account/profile modes with storage outside that directory. `BillingRoute::NativeAccount` admits every sign-in the tool supports and leaves the
choice between them to it; `AuthStatus::sign_in` says which one it made. With
`BillingRoute::ApiKey` the delivered key (`ANTHROPIC_API_KEY` in the environment) is the only one, and variables that would
replace or redirect it are rejected. Managed policy is not bypassed. External changes after that check remain a native
namespace ownership concern for the embedding host.

`BillingRoute::SubscriptionToken` requires an explicit token, empty settings sources and a native status confirming OAuth token authentication. It rejects competing Anthropic and cloud-selection variables.

## Protocol references

Protocol source: Anthropic public Python SDK commit
`2d485201617258867dd0f74b9e7307056f5938fe`, especially
`_internal/query.py`, `_internal/transport/subprocess_cli.py`, and `types.py`.
It is a reference, **not a dependency**. Official CLI-reference/authentication docs
were consulted for auth commands/namespace/billing behavior. Session-state and
native-auth support require operator-tested exact-version attestation, not a
version-number guess. Hooks and SDK MCP callbacks are supported transport shapes;
the library does not supply a generic MCP tool implementation.

## Validation status

`tests/fake_process.rs` uses local shell fixtures, never an installed Claude
executable. The live tests in `tests/native_subscription.rs` are `#[ignore]`d: they
use a subscription and the hash-checked 2.1.308 CLI at the fixed Nix store path in that
file, not any other installed CLI, and need explicit authorization.

Dependencies use existing workspace entries: serde, serde_json, thiserror, tokio;
`tempfile` is test-only. Production exact-version compatibility, managed-policy
behavior, platform-specific login UI, real SDK MCP interoperability and native
background settlement remain unverified without authorized isolated testing.

## Versions and mid-session control

* `TESTED_VERSIONS` is the single list of behaviorally tested `--version` outputs;
  `is_tested_version` checks membership and `parse_version` accepts exactly
  `X.Y.Z (Claude Code)`.
* Launch verification (`ClaudeSession::spawn*`, `auth_status`, `login_handoff`,
  `inspect_installed_account`) accepts any well-formed native version, including drift
  from `LaunchOptions::expected_version`. Launch also accepts output exactly equal to
  `expected_version`; any other unparseable output, wrapper or extra line fails closed
  (`VersionMismatch`). `ClaudeClient::native_version()` reports
  the probed version of the running process. Any well-formed version, tested or not,
  uses the advertised alias-resolution model-selection contract; other accepted output
  keeps exact identity.
* `ClaudeClient::select_model(models, key)` switches the native model mid-session: only
  before the first prompt or while the next foreground turn is admissible, and only for
  a key in the init-advertised snapshot (`available_models`). It waits for the correlated
  native control response; a native rejection or mismatched effective model is an error
  that does not terminate the session and is never retried.
  `select_model_before_prompt` keeps its pre-prompt-only, terminate-on-failure contract.
* `ClaudeClient::set_permission_mode(mode)` sends native `set_permission_mode`
  (`default`, `plan`, `acceptEdits`) and returns after the native control response.
* The fake CLI fixture (`tests/fixtures/fake-claude.sh`) echoes control request IDs,
  reports `FAKE_VERSION` (default the tested version) and has a `configure` case that
  advertises models and answers `set_model`/`set_permission_mode`.
