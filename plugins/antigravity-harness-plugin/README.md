# Antigravity managed harness plugin

Native `agy acp --stdio --disable-telemetry` backend for the shared `harness/v1`
contract, not a model provider. Verified against Antigravity CLI `1.5.15`.

## Integration and API

* Plugin ID `bcode.antigravity-harness`; auth provider `bcode.antigravity` (native Google OAuth
  custody only for v1). Setup discovery fails while `GEMINI_API_KEY` or `GOOGLE_API_KEY` is set;
  native processes never receive either.
* `plugin_definition()` is the plugin's single shared definition; bundled hosts register
  it directly and dynamic packaging wraps the same definition.
* Services declared in `bcode-plugin.toml`:
  * `harness/v1` — managed sessions;
  * `harness-candidates/v1` — setup discovery (`discover_candidates`, `prepare_candidate`);
  * `harness-models/v1` — `agy models` discovery and exact selected open;
  * `harness-recovery/v1` — exact resume preflight (`session/resume`) and physical process
    release evidence;
  * `harness-terminal-auth/v1` — client-terminal `agy acp --login` preparation;
  * `harness-tool-queue/v1` — host-issued ordinary-tool queue backed by a per-session
    ephemeral loopback (`127.0.0.1:0`) Bearer-authenticated Streamable HTTP MCP server
    (`bcode-tools` at `/mcp`, passed via ACP `mcpServers`). `[managed_tools]` declares
    `bridge_tool_prefix = "mcp__bcode-tools__"` and Antigravity's natively `covered_tools`.
* `invoke_subagent` calls also show a bounded launch status keyed by ACP `toolCallId`.
  Recognition requires an explicit tool name or, absent one, an exact `invoke_subagent`
  or `Invoke Subagent` title, which also starts the lookup of waiting subagent approvals. The
  CLI's launch parameters (`TypeName`, `Role`) or ACP title
  label the call; batches show the first label and remaining count. Launch completion is
  not child completion. Other titles without a name remain ordinary tools.
* Native tools (`run_command`, `read_file`, `write_file`, `edit_file`, `grep_search`,
  `find_by_name`, `list_dir`, `read_url_content`, `search_web`) are declared via `[[native_tools]]`
  and `[[presentation.tools]]`. Standard ACP tool calls carry only a coarse `kind`; when no
  explicit name is supplied (top-level `name` or `_meta` `toolName`), the ACP kind (`execute`,
  `read`, `search`, `edit`, `delete`, `move`, `fetch`) is the tool name and has its own rows.

## Native protocol behaviour

* Interrupt sends `session/cancel` and answers every pending `session/request_permission` with
  the `cancelled` outcome, as ACP requires. If the prompt remains unanswered after two
  seconds, the supervisor shuts down only that session's ACP child. Losing the transport
  reports a gap and disconnected/unknown activity, not a terminal prompt outcome.
* Approvals use only one-shot (`allow_once` / `reject_once`) options; `*_always` options are
  never selected on the user's behalf.
* Native subagents' approval requests never arrive over ACP. The plugin reads them from `agy`'s
  local loopback language server and offers them as ordinary approvals. If that API cannot be
  reached, a diagnostic says so; a subagent needing approval then waits until the turn is
  interrupted. See
  [Antigravity-native subagents](../../docs/managed-external-sessions.md#antigravity-native-subagents).
* A question to the user (Bcode's `question` tool) waits as long as the turn runs, without the
  300-second limit of other bridged calls. The form closes when the call ends without an answer:
  the turn ends or is interrupted, or `agy` cancels the request or closes its connection.
* An explicit model is set again with `session/set_model` before each new prompt. A rejection
  or a conflicting current model stops the prompt. An empty successful reply acknowledges the
  choice without identifying the executing model. Only a model reported with prompt usage can
  change the usage attribution. Session configuration updates describe defaults.
* Permission modes are matched against the session's advertised `modes.availableModes`.
* `session/resume` and `session/close` are used only when advertised in `initialize`.
* Native process loss reports a completeness gap after every frame received before the loss is
  normalized; no terminal outcome is invented for an in-flight turn.
* An open that fails before any native session could exist (spawn, handshake, version or
  capability mismatch, `session/new` rejection, resume), or because `agy` rejects the selected
  model, can be retried; otherwise it stays uncertain until a later generation supersedes it.
  The native session that a refused model leaves behind is continued by the next new session in
  the same working directory, so repeated attempts do not add one each.
* `agy models` accepts no `--gemini-dir` and reads `.gemini` in the user's home directory. For an
  instance with another directory it runs with a temporary home directory whose `.gemini` links to
  that directory (Unix only; elsewhere the models of such an instance cannot be listed). On macOS
  `Library/Keychains` is linked too, so that `agy` finds a login it keeps in the keychain. The
  keychain belongs to the user, not to the directory, so it may decide the account.
* Native processes receive only a non-credential environment allowlist (locale, user
  directories, proxy and trust-store selection, session bus); API-key variables are dropped.
* `agy` 1.6.5 keeps its sign-in in the system's keyring, or in a file below the Gemini directory where it
  runs over SSH. It reads the file only while `SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` is set, whatever
  the value, and has no setting for that. Bcode does not forward these variables: a server that was started
  over SSH would lose a sign-in in the keyring. Where there is a file, the plugin runs `agy login --status`
  without them, and again with `SSH_CONNECTION=bcode` when that says signed out. What is signed in is used
  for everything that follows; the keyring wins when both are. The answer is remembered for 30 seconds and
  forgotten at a login or a failure. With that variable `agy` may not open a browser, and commands
  that it runs see the variable too.

## Configuration

Add an instance through the setup action in the TUI's `/model` picker, which looks for `agy` on
`PATH`, uses `~/.gemini` and offers sign-in. Or declare it in `bcode.toml` (see
[declarative configuration](../../docs/managed-external-sessions.md#declarative-configuration-and-local-native-registrations)),
with the Gemini directory as both namespaces:

```toml
[plugins.config."bcode.harness"]
enabled = true

[plugins.config."bcode.harness".instances.antigravity]
enabled = true

[plugins.config."bcode.harness".instances.antigravity.instance]
instance_id = "antigravity"
plugin_id = "bcode.antigravity-harness"
executable = "/etc/profiles/per-user/me/bin/agy"
config_namespace = "/home/me/.gemini"
auth = { provider_id = "bcode.antigravity", profile = "native", credential_namespace = "/home/me/.gemini", custody = "native_managed" }
```

`plugins.config."bcode.antigravity-harness"` decodes into `config::Config`:

```toml
[plugins.config."bcode.antigravity-harness".instances.antigravity]
executable    = "/etc/profiles/per-user/me/bin/agy"
gemini_dir    = "/home/me/.gemini"
exact_version = "1.5.15"
```

An `instances` entry is optional. If present, all three keys are required, both paths must be
absolute, and `executable` and `gemini_dir` must match the harness instance. The optional
top-level `auth_working_directory` (absolute; default: the instance's Gemini directory) is the
working directory for account inspection, login status checks and `agy models`.

Update `exact_version` after upgrading `agy`: a stale value blocks resuming sessions opened with
the new version. For an instance that Setup saved, run Setup again and select it. A session
can be resumed only with the `agy` version recorded in its binding.

## Tests

* `cargo test -p bcode_antigravity_harness_plugin` — unit tests and offline fake ACP server
  (`tests/fixtures/acp_server.py`) covering open, resume, turn submission, streaming chunks,
  permission callbacks, cancellation (the fixture only ends a cancelled turn once its pending
  permission is answered), mid-session mode switching, process loss mid-turn, output
  ordering at exit, and physical reap recovery.
* `tests/native_subscription.rs` (`#[ignore]`) — live opt-in turn against installed `agy`.
  Run with
  `cargo test -p bcode_antigravity_harness_plugin --test native_subscription -- --ignored --nocapture`;
  It uses the `agy` on `PATH`, or the one `BCODE_NATIVE_AGY_EXECUTABLE` names.
  `BCODE_NATIVE_AGY_GEMINI_DIR` overrides `~/.gemini`.
