# Managed harness integration

The disableable `bcode_harness_plugin` (`bcode.harness`) exports `plugin_definition()` and
five advanced tools/palette commands: `harness.start`, `inspect`, `followup`, `respond`, `interrupt`.
Each accepts `request_json`, a bounded `managed-session/v1` `ManagedSessionCall` containing the shared
`HarnessRequest`, optional `session_id` (instance inspection), optional creation-only
`parent_session_id`, and optional explicit `assistance_destination_session_id`.
Parentage and destination hints never grant response/approval/control authority; only the
active authenticated invocation of a child's canonical parent has delegated control.
Mutation correlation must equal the retained open/submission/response/control ID.
No auth secrets or native login inputs are accepted by these model-facing operations.
The bundled default agents do not offer `harness.start`, `inspect` or `followup` to models.

## External instance configuration

External agents are declared under `[plugins.config."bcode.harness"]` or registered through
Setup (see [`docs/managed-external-sessions.md`](../../docs/managed-external-sessions.md#declarative-configuration-and-local-native-registrations)).
`enabled` (default true) turns external agents off, `default_instance` is optional and must name an
enabled entry of `instances`, each key must equal its `instance_id`, and unknown fields are rejected:

```toml
[plugins.config."bcode.harness"]
enabled = true
default_instance = "claude"

[plugins.config."bcode.harness".instances.claude]
enabled = true

[plugins.config."bcode.harness".instances.claude.instance]
instance_id = "claude"
plugin_id = "bcode.claude-code"
executable = "/path/to/claude"
config_namespace = "/path/to/claude-config"
auth = { provider_id = "claude-code", profile = "native", credential_namespace = "/path/to/claude-config", custody = "native_managed" }
```

Setup also registers the adapter plugin's settings; a declared instance may need them declared
too. Claude Code refuses an instance without an entry of the same ID, and does not launch with its
own login unless native authentication is attested (see
[its settings](../claude-code-plugin/README.md#integration)):

```toml
[plugins.config."bcode.claude-code".instances.claude]
executable = "/path/to/claude"
config_directory = "/path/to/claude-config"
exact_version = "<claude --version output>"
verified_native_auth_status = true # only after testing `claude auth status` of this version
```

## Native Bcode children

`harness.delegate` with `instance_id: "bcode"` (or without `instance_id` when no default external
instance is configured) creates a native Bcode child of the calling session through the host's
`native-delegation/v1` interface instead of an external agent. `harness.wait`,
`harness.context`, the work queue tools (`harness.enqueue`, `queue`, `dequeue`, `dispatch`) and
`harness.ledger` are offered with it; `harness.continue`, `harness.result`, `harness.respond` and
`harness.interrupt` try the native interface first and fall back to the managed-session path for
external children. Native delegation is enabled by default and configured under
`[plugins.config."bcode.harness".native]` (`enabled`, `max_depth`, `max_active_children`,
`queue_concurrency`, `min_free_disk_bytes`). See
[`docs/native-delegation.md`](../../docs/native-delegation.md).

For native children:

* `worktree_name` asks the host to create a new Git worktree (repository `[worktree]`
  configuration, base `HEAD` unless `base_ref` there selects the default branch) and run the child there; the delegate result reports its path and
  branch. Worktrees are never removed automatically (`worktree.remove` after integration).
  Creation is refused (`native_delegation_disk_space_low`) while the worktree filesystem has less
  than `min_free_disk_bytes` free (default 4 GiB; 0 disables).
* Pending entries carry bounded previews of what is asked (tool, argument preview with
  secret-named fields withheld, policy reason, resources, question text). The user can always
  answer; the parent can too with `harness.respond`, but may approve only what it could run
  without asking the user, and can neither approve nor decline an `always_ask` child's permission
  requests.
* Refusals carry the host code as `reason` and, from the native delegation interface only, the
  host-authored one-line `detail`.
* `failed_transient` marks a turn that failed because its provider, account or credentials were
  unavailable; the hint is to `harness.continue` the same child.
* `harness.wait` fits every child into a 12 KiB output. With several children it always shortens
  long titles, failures and prompts and lists at most three prompts per child (`pending_omitted`
  counts the rest); latest results share the remaining space (`latest_result_truncated`).
  `harness.result` returns the longer text.
* `harness.context` reports `can_delegate`, `remaining_depth`, `active_children`,
  `active_children_headroom` and `disk` (free space for the workspace and new worktrees, the
  floor, and a `note` sizing worktree fan-out).

## Model-facing delegation shapes

When native delegation is enabled or the plugin configuration has at least one enabled instance,
three more tools are offered (`harness.delegate`, `harness.continue`, `harness.result`), and
`harness.respond` / `harness.interrupt` additionally accept a simple form. For external instances
these map onto the same managed-session application operations; commands keep the `request_json`
form only.

* `harness.delegate { instance_id?, prompt }` resolves the instance from this plugin's catalog
  (the configured default when omitted), opens an ordinary child of the calling session in its
  workspace and submits `prompt` as the first turn, then returns `{session_id, instance_id,
  status, submission_id}` without waiting for the native turn. Session titles are not part of
  the open contract.
* `harness.continue { session_id, prompt }` reads the child's retained target through the
  `delegated-binding` operation and submits the next turn.
* `harness.result { session_id, after? }` reads bounded canonical history (`delegated-history`
  operation, which first drains one bounded native page) and returns activity
  (`running`, `settled`, `needs_attention`, `interrupted`, `failed`, `idle`, `unknown`,
  `no_new_activity`), the
  latest result text preview, pending interactions (request ID, kind, prompt, tool and input
  previews, choices) and a cursor. Pending detection is advisory; responses are host-validated.
* `harness.respond { session_id, request_id, approve [, reason] | answer [, choice_id] }` and
  `harness.interrupt { session_id }` read the retained target and send a typed response or
  interruption.

Identities are derived (SHA-256, domain-separated) from the calling session, the host tool
invocation ID and the normalized input: child session (UUID v8), open, submission, attempt
(UUID v8), response and interrupt mutation IDs. Re-running the same invocation reuses the same
retained identities, so the host returns recorded evidence or reports uncertainty instead of
repeating a native mutation. A delegate retry first reads the derived child's binding: a
confirmed target means the first turn was delivered and is reported as `already_submitted`;
a prepared target resubmits the byte-identical retained submission. A different invocation never
re-sends an uncertain mutation; uncertain outcomes are reported with the child `session_id` and a
hint to poll `harness.result`. Preparation binds the normalized input, host workspace scope,
resolved instance and route in the descriptor; invocation rejects any change.

Delegated control (see `docs/managed-external-sessions.md`) is what allows the parent's
invocation to address the child: the host admits only the active invocation of the child's
immutable canonical parent. The default build agent enables these tools and receives short
guidance only when `harness.delegate` is offered; the plan agent cannot delegate, continue,
respond, interrupt, enqueue, dequeue, dispatch or use the ledger.

Submission retains `HarnessSessionTarget::Prepared` when native identity is not yet known.
The first user submission uses this durable prepared target without inventing a native session.
`BindingConfirmed` may promote observation/control routing only after the shared confirmation
validator agrees with the original open, instance, version, selection and generation. The
retained first submission stays byte-equivalent and is never rewritten/replayed. Confirmation
alone is not execution completion.

## Application callback

The plugin requests `managed-session/v1` (declared in
`packages/plugin-sdk/bpdl/managed-session.bpdl`), not the native `harness/v1` service.
Operations map to `Open`, `Inspect | Observe | Reconcile`, `Submit`, `Respond`, `Interrupt`.
The callback payload is the JSON form of the contract's `ManagedSessionCall`, validated with
the contract's own rules (`bcode_plugin_sdk::managed_session`) before it leaves the plugin.
The response is `ToolInvocationServiceResolution::Responded { payload }` containing a
serialized `HarnessServiceResponse`; the plugin checks the exact operation/correlation,
family, binding and generation using `validate_for`, bounds and reserializes it before
presentation. Public failures never contain raw native diagnostics. No failure retries
an ambiguous mutation.

Tool preparation requires exactly one host-issued invocation service route and binds
operation, exact payload and route. The host advertises it in service-routes context v1
and independently checks authenticated invocation/plugin/target authority on callback.
Commands have no tool route ID; their correlation is the retained harness request ID,
not authentication.
Each callback scope must be authenticated by its host bridge closure.
