# Plugins

Bcode uses plugins for domain behavior rather than treating extensibility as a thin callback layer. Model providers, tools, authentication methods, commands, skills, session importers, visual adapters, and complete TUI surfaces can all be plugin-owned.

The initial plugin runtime loads native Rust dynamic libraries. Plugins are trusted native code, not sandboxed extensions. How a call ends, and what a plugin can still reach then, is described in [Plugin invocation safety](native-plugin-invocation-safety.md).

## Tool catalog freshness

`list_tools` may return `cache_policy: {"version": 1, "runtime_stable": true}`.
This is a plugin-owned promise that tool definitions **and discovery policy** remain
immutable for the loaded runtime, including configuration and credentials. Omitted,
false, or unknown-version policies are volatile. Plugins whose definitions depend on
mutable credentials, configuration, environment, or service state must not opt in.
Invocation authorization is always separate from discovery and is never cached here.

The server coalesces discovery for concurrent callers and reuses explicitly stable
provider lists across turns. Volatile providers refresh at turn preparation. Each turn
pins an immutable snapshot for model definitions, streamed producer routing, and tool
batch routing; another session's discovery cannot change that mapping. Ordinary warm
dispatch and streamed presentation do not initiate full-plugin catalog sweeps. Replacing
the loaded runtime invalidates its snapshots, including when IDs/manifests are unchanged;
a snapshot from a disabled/replaced runtime cannot authorize routing.

Failed providers are recorded separately and their stale lists are excluded. Successful
stable provider lists remain reusable; a partial snapshot is not a complete catalog.
Discovery uses `tools.execution.preparation_timeout_ms` for each provider, including
admission waiting. The cancellable whole sweep has no competing deadline, so later
provider waves cannot be starved by earlier timeouts. Concurrent refresh failures are
shared only for matching deadline policies.
Malformed response/host contract failures are permanent; unknown infrastructure and
service failures remain retryable. Mixed failures still allow recoverable providers
to recover. Before dispatching any sibling call, an unresolved requested name in a
partial snapshot triggers recovery; known pinned names retain their original producer.
Only complete discovery can establish that a requested name does not exist.
Tools-disabled turns skip discovery, and invalid model targets fail before catalog retries.
Cold unavailable discovery retries with cancellable host-preparation backoff before
model startup. Partial discovery can expose healthy providers; unavailable requested
names remain distinguishable from a complete-catalog tool-not-found result. A failed
refresh does not mutate snapshots already pinned by earlier turns.

## Bundled and discovered plugins

Release builds can statically bundle plugins into the Bcode executable. Bundling makes a plugin available; activation policy determines whether it is loaded. Bundled defaults can be disabled, and available plugins can be enabled explicitly.

Bcode also discovers manifest-driven native plugins from:

```text
<current-directory>/.bcode/plugins
$XDG_CONFIG_HOME/bcode/plugins
<directory-containing-bcode>/plugins
```

Without `XDG_CONFIG_HOME`, the second is `~/.config/bcode/plugins`. The first belongs to whoever wrote
the repository, so its plugins load only as [you decide](#plugins-of-a-repository).

A discovery root holds plugins as BMUX's packager installs them (`package-plugin.py --install-root`, `scripts/install-bundled-plugins.py` or `scripts/stage-plugin.py`): `<plugin id>/backend/<library digest>-<declaration digest>/` with the library, the `plugin.toml` declaration it embeds, and the `artifact.json` receipt naming the library. Bcode reads it with BMUX's `bmux_plugin::discover_installed_components`, which also checks the receipt's recorded descriptor against the declaration and refuses a missing or linked library. One plugin id resolves to exactly one implementation: a statically bundled registration takes precedence over an installed artifact of the same id; one artifact reached through several roots (a linked plugin directory) is registered once; two of the user's roots installing different artifacts of one plugin are refused, naming both, rather than guessed between. A plugin of a repository gives way to any of yours with its id, and a damaged one is left out alone. A plugin crate's `bcode-plugin.toml` is its source declaration, not an installed plugin.

Inspect available plugins and services with:

```sh
bcode plugin list
bcode plugin services
bcode plugin check
```

`bcode plugin check` loads, activates and stops each selected plugin. It also loads the frontends installed in the plugin roots (`<plugin id>/frontend/`) and reports for each whether this Bcode could run it. One that does not load, or was built for another version of the `tui-frontend` contract, is named with the reason and what to do. A plugin or a frontend that fails does not end the check of the others: the command prints all results and then exits with status 1. This also holds for an installed plugin that cannot be read (a damaged receipt or declaration, a missing library) or is installed in different builds. It is one failed result, also when the plugin is not selected, and neither its backend nor its frontend is checked. Repair or remove it: only the check goes on beside it, while loading plugins refuses a damaged plugin and two builds of a backend as a whole.

The TUI takes a plugin's frontend from where its backend comes from: a bundled plugin has the one linked into `bcode`, an installed plugin the one installed beside its backend, in the same plugin directory. A frontend without its backend there never runs, and neither kind stands in for the other. An installed frontend serves surfaces, also those that present a durable interaction such as a question, frontend commands, key bindings, composer contributors, tool cards and the [status reporter](#reporting-the-session-status). The TUI never waits for an installed frontend: what it asks for shows when the answer arrives. A tool card keeps its last content meanwhile, and a card that the frontend cannot render shows as it would without the plugin ([Plugin visual adapters](tui-rendering.md#plugin-visual-adapters)). When the frontend of an open question stops, the question stays unanswered and says so.

A frontend that does not load or does not fit is never run. The TUI leaves out only that frontend, while the plugin's backend and all other frontends work on, and the TUI says once which one it is and why.

A frontend that panics, in an operation or in a task that it gave the host, runs no more. Its screens
close, its cards and status show as they would without the plugin, and a notice names the plugin and
the reason. The chat and all other frontends go on. The frontend is loaded again when Bcode starts
again.

## Live terminal viewport control

Native TUI visual adapters may propose invocation input through `viewport_input`.
The TUI calls this outside painting for active artifact-backed invocations, using
transcript geometry rather than output length. The shell adapter subtracts its
four-column inset and proposes a typed PTY resize. Recorded dimensions acknowledge
the change; unchanged dimensions and terminal invocations produce no proposal.
The host bounds batches to 64 inputs and retries at most every 250 ms during runtime
updates. An installed frontend is asked for a viewport once, and again after the
invocation showed more (`visual-viewport`). Adapters without this optional native capability retain presentation-only reflow.

Viewport control uses a persistent application client connection. The first
successfully queued input claims an invocation for that connection; competing
connections receive `invocation_input_not_controller`. Disconnect or detach releases
control. Queue acceptance does not mean execution completed, and input IDs do not
provide generic deduplication. Shell resize is convergent: repeated current dimensions
produce neither PTY mutation nor recording frames. Other input protocols must define
their own retry safety.

The shell plugin owns PTY resizing and ordered recording frames. Terminal replay is
initialized from recording dimensions, never viewport defaults. Completed output
continues to reflow through BMUX content projections without execution input.

## Selection

Plugin loading and model-callable tool exposure are separate choices:

```toml
[plugins]
default = "bundled" # bundled | none | all
enabled = ["bcode.vim-edit"]
disabled = ["bcode.blims"]

[tools]
default = "agent" # agent | none | all
enabled = []
disabled = ["vim_edit.apply"]
```

A plugin may provide commands or UI without exposing a model-callable tool. Agent profiles apply an additional tool policy after plugin selection.

## Manifest and service boundaries

A plugin manifest declares stable identity, runtime ABI information, concurrency policy, and versioned contributions. Depending on its domain, it may declare:

* typed service interfaces and operations;
* model-callable tools;
* authentication providers and enrollment methods;
* command-palette and slash-command contributions;
* event subscriptions;
* structured visual adapters;
* `[[interaction_adapters]]`: exchanges of the plugin (`exchange_schema`, with its versions) that its
  frontends on the named `platforms` let the user answer. In a terminal, the `tui_surface_kind` opens.
  Without one, a tool that has to ask is told that nobody can answer;
* renderer-native TUI surfaces, which may mount an HTML page the host renders in their region
  (see [Pages](pages.md#pages-in-plugin-surfaces));
* `[[cli_commands]]`: the commands of the `bcode` command line that the frontend has (see
  [Command line](#command-line));
* `tui_frontend = true`, for a terminal frontend that contributes nothing a manifest lists, such as
  a [status reporter](#reporting-the-session-status).

Cross-boundary requests and responses use Bcode-owned serializable contracts. Product hosts own discovery, loading, routing, lifecycle, and contract enforcement; the plugin retains its domain rules.

## Plugins of a repository

A plugin is native code that runs with your rights, and the `bcode.toml` of a repository can enable the
plugins in its `.bcode/plugins`. Your own configuration says what happens with them:

```toml
[plugins]
repository = "ask"   # ask | allow | never
```

* `ask`, the default: Bcode asks for each repository, before any of its plugins load.
* `allow`: they load from every repository without a question.
* `never`: they load from none, and nothing is said about them.

`bcode --repository-plugins <policy>` sets it for one launch and for the daemon that it starts. The files of
a repository cannot set it, nor choose one of your composition profiles that does: such a setting is
ignored with a warning.

The question names the repository and the id, name and version of each plugin. There are three answers:

* `approve` loads exactly the files that are there. Bcode copies them into your state directory and loads
  the copies, so nothing that changes in the repository afterwards runs. When a file is changed, added or
  removed, you are asked again. Links count as the files they lead to.
* `never` holds for this repository, whatever its plugins become, and also under `allow`.
* Enter means not now: Bcode starts without them, and asks the next time.

Bcode asks only in a terminal. A script, a pipe, `bcode run` and the daemon load nothing that is not
approved; the command writes one line that says how to approve it, and the daemon writes it to its log.
`bcode run` always has a new state directory without answers, so it needs `--repository-plugins allow` or
that setting in its `--config-only` file.
Nothing is asked or said when no plugin of the repository would be used, because none is enabled or you
have your own with its id.

```sh
bcode plugin approve [DIR]   # approve what is in DIR/.bcode/plugins, by default here
bcode plugin revoke [DIR]    # forget the answer, also one of never
bcode plugin approvals       # list the answers, and the approvals that no longer fit
```

An answer belongs to the canonical path of the plugin directory, so a clone that moved is asked about again.
A program that runs keeps the plugins it has. The next one started in the repository
[replaces an idle daemon](daemon-lifecycle-architecture.md#changed-plugin-settings) that has others, or
says which work keeps it.

`--root` of `bcode plugin list`, `check`, `services` and `invoke` names directories that you choose, so there
is no question about them. `bcode_plugin_config::discover_plugins` is what every program asks for the plugins
that may load; none looks into the current directory itself.

## Command line

A plugin's frontend may have commands of the `bcode` command line, such as `bcode usage`. Its
definition registers each one with its clap command (`ProductRegistrations::with_cli`), and its
manifest names them:

```toml
[[cli_commands]]
about = "Greet from the terminal"
name  = "hello"
# aliases = ["hi"]
# hidden  = true
```

`bcode --help`, the search for a command and conflicts between plugins use only the manifest. Bcode
loads the library of an installed plugin when its command runs, or when its own help is asked for.
Plugins of a repository have commands once they [may load](#plugins-of-a-repository), but only new ones:
they never replace a command of Bcode or of one of your plugins.

* A plugin that is bundled runs its bundled command, and an installed one the command of the frontend
  that was installed with its backend. Neither stands in for the other.
* The command runs in the `bcode` process. It reads standard input and writes standard output, standard
  error and the terminal itself, and ends with an error, an exit status or an action for Bcode, such as
  opening a screen. The options of `bcode`, such as `--profile` and `--state-root`, apply before and
  after the command's name.
* In a library, the command's future runs on a Tokio runtime that lives only while the command does.
  Nothing is started when the library loads or for help. A terminal frontend has such a runtime from
  its first use until it ends. Both can open connections, in their tasks too.
* A library has its own copy of every process-wide static. What Bcode sets for its whole process, such as
  the state directory and the options given on the command line, is in `bcode_process_state`, and
  crosses with the invocation; a terminal frontend gets it before its first use and after each
  change. `cargo xtask architecture` lists the statics that may stay separate.
* A plugin's command replaces a command of Bcode with the same name, except `artifact-id`, `help`,
  `plugin`, `server` and `update`. An alias takes no word from Bcode. A command of two enabled plugins
  does not run, and the message names both.
* A damaged plugin, or one built for another version of the command line contracts, fails only its own
  commands. The message says what is wrong and what to do; `bcode plugin check` finds it before.

`scripts/plugin-commands-acceptance.py` compares every command of the official plugins between a
program that bundles them and one that loads them.

## Build the example plugin

The [`hello-plugin`](../examples/hello-plugin) example is a native dynamic library with a manifest, service, event subscriptions, authentication contribution, and TUI frontend with a visual adapter. It is primarily a smoke-test fixture, but it demonstrates the complete loading boundary.

```sh
python3 scripts/stage-plugin.py examples/hello-plugin <discovery-root>
```

This packages the crate's backend through BMUX's packager; see [Dynamic plugin packaging](dynamic-plugin-packaging.md). It then installs it as BMUX publishes plugins: `<discovery-root>/<plugin id>/backend/<library digest>-<declaration digest>/` holds the library, the declaration it embeds (`plugin.toml`) and the receipt (`artifact.json`) naming the library. Bcode discovers only this layout, and refuses a root holding two backends of one plugin. Run `bcode plugin check` before enabling it. The repository's [`smoke-native-plugin.sh`](../scripts/smoke-native-plugin.sh) demonstrates discovery, loading, service invocation, daemon routing, and event delivery.

## Serialized visual presentation roles

Serialized visuals (`tui-visual-adapter/v1`) are what the backend of a plugin renders of its Atlas nodes. Tool cards in the transcript come from the plugin's TUI frontend instead. Their responses are versioned independently from tool/artifact schemas. Contract version 1 remains readable and supports concrete terminal foreground colors. Contract version 2 adds renderer-neutral `role` values for text, muted, accent, info, success, warning, error, and diff states. Contract version 6 adds an optional `page` (a page reference with self-contained HTML) that the host renders after the rows with its native page renderer; the rows stay the renderer-neutral fallback, and older versions may not carry a page.

When both `role` and `foreground` are present, the active renderer theme resolves the semantic role and takes precedence. The concrete color remains a compatibility fallback when no renderer theme is available. Unknown future response versions fail closed and fall through to the generic presentation path rather than being guessed. A response declaring semantic roles with version 1 is rejected.

The host includes the resolved theme fingerprint in the serialized visual context. This metadata may invalidate derived presentation only; plugins must not use it for routing, authorization, dispatch, or persisted outcomes.

## Plugin-owned authentication

Plugins declare provider-owned authentication methods during activation. Bcode owns enrollment,
vault custody, profile ownership checks, and invocation-time delivery.

Plugin implementations consume semantic credentials through the invocation context rather than
constructing host secret keys or opening the vault:

```rust
let credentials = context
    .host
    .configured_credentials([("example-provider", "api_key")])
    .await?;
let api_key = credentials.get("example-provider", "api_key");
```

The provider and credential IDs come from the plugin's registered auth contribution. The host binds
plugin ownership from the loaded plugin identity, so plugin code never supplies an owner ID, vault
path, storage profile, or backend key. A credential that is not configured is absent; errors are
intentionally secret-safe.

Native plugins remain trusted in-process code; this API enforces Bcode's supported ownership and
custody architecture rather than claiming adversarial sandbox isolation.

Enabled plugins register their authentication providers and methods. The host owns hidden prompting, secure credential custody, ownership checks, and invocation-scoped delivery; plugins own provider identity, credential declarations, OAuth/device protocols, refresh, verification, and revocation.

```sh
bcode auth providers
bcode auth login <provider> [--method <method>]
bcode auth status <provider>
bcode auth logout <provider>
```

See [Dynamic plugin authentication](dynamic-plugin-authentication.md).

## Plugin-owned session fork and clone

Executable plugin command contributions require exactly one `commands/v1` service
with an explicit invocation declaration:

```toml
[[services]]
interface_id = "commands/v1"
invocation_operations = ["invoke"]
```

The host checks this contract before publishing registered commands. Missing, ambiguous,
or malformed declarations reject plugin activation rather than exposing commands that cannot
execute. Discovery-only services without executable contributions need not declare `invoke`.
Declarations grant routing eligibility only: caller attachment, canonical workspace, agent
policy, cancellation, and invocation identity checks still apply. Only an admitted top-level
command receives the existing session-target-checked derivation and milestone application
bridge; nested plugin providers and composer requests do not inherit it. The bridge accepts
the bound invocation identity or the admitted command identity used by bundled command
clients, never an unrelated identity or an explicit alternate route. A runtime
`plugin_command_route_unavailable` error identifies a command-service declaration problem;
`plugin_context_denied` remains a privacy-safe context or authorization rejection. Neither
error should be worked around by broadening filesystem permissions.

### Command arguments

A command declares its arguments in order in `CommandContribution::arguments`. Bcode matches
what a user types to that declaration, by the same rule for every plugin:

```text
/recap-create lesson "my talk.mp4" focus="the second half"
```

* **By position.** Values are separated by whitespace and fill the declared arguments in order,
  leaving out those given by name.
* **By name.** `name=value` gives the argument `name`. When the text before the `=` is not a plain
  name (a letter, then letters, digits, `_`, `-` or `.`), as in a URL, the whole is a value.
* **With quotes.** A value that starts with `"` or `'` ends at the matching quote and may contain
  spaces, as may the value of `name="..."`. In double quotes `\"` and `\\` stand for `"` and `\`;
  other backslashes are literal. Quotes around the whole also make text such as `"a=b"` a value.

When a required argument is missing, a name is unknown or given twice, a value is left over, or a
quote is not closed, the command does not run. The answer (`invalid_command_arguments`) names
the problem and the usage, such as `/recap-export <id>`. The plugin still checks the values
themselves, including their declared kind.

A command that declares no arguments, or one named `arguments`, splits its text itself: it receives
the whole text, unquoted and unmatched, as the argument `arguments`. `/loop`, `/goal`,
`/milestones`, `/fork` and `/clone` do this. If it declares `arguments` as required, it does not run
without text.
Such a command must not declare other required arguments, because typed text only fills `arguments`.

The daemon applies the rule, so it holds for every client. `args` of an invocation, such as the
request of `bcode plugin command`, holds either the arguments by name or the typed text as
`arguments`.

**Migration.** Earlier versions passed the typed text as `arguments` whatever a command declared. A
plugin that declares other arguments and still reads `arguments` now finds nothing there: read the
declared names instead. To keep splitting the text yourself, declare one argument named `arguments`,
or none.

### Command working directory

A command runs in the invoking session's working directory, or without a session in the
client's working directory. An invocation without a session can name its directory, in
`launch_root` or in its context's `working_directory`. It must be the client's own: otherwise the
command is refused with the reason (`command_requested_directory_not_allowed`,
`command_requested_directory_missing`, `command_requested_directory_unavailable`), and never runs
in another directory instead. `bcode plugin command` first goes to the `working_directory` of its
request, so it runs there with that workspace's configuration, as if started there. A relative
`--config-only` or `BCODE_CONFIG` still names the file where the command was typed. When that
configuration selects other plugins than the daemon runs, see
[Changed plugin settings](daemon-lifecycle-architecture.md#changed-plugin-settings).

By default a contribution requires that directory to resolve: when
it is missing the host refuses the invocation before dispatch with an error that names the
directory (`command_working_directory_missing`, `command_working_directory_unavailable`,
`command_launch_directory_missing`, `command_launch_directory_unavailable`), and reports
`command_session_not_found`, `command_session_unavailable`, or
`command_client_directory_unavailable` when there is no directory to check. A contribution
that never touches the workspace, such as one that only opens a surface, declares
`workspace = "none"` (`CommandWorkspaceRequirement::None`) and still runs, for the same
session, when the directory is gone. Its context then carries the client's launch directory
when that resolves, otherwise the recorded directory unresolved, so filesystem use fails
instead of acting somewhere unrelated. Either way the substitute is not a workspace: the host
grants that invocation no workspace, resource, or external resource access. Contributions
from builds that predate the declaration require the workspace.

### Fork and clone

The bundled `bcode.session-derivation` plugin exclusively contributes `/copy-session-id`,
`/fork`, `/clone`, and their
palette entries. It owns prompt selection, default names, cutoffs, user-facing status, and
post-success navigation. The host exposes only versioned generic command context, the
`session-derivation/v1` application contract (declared in
`packages/plugin-sdk/bpdl/session-derivation.bpdl`), generic plugin surfaces, and portable command
effects.

Fork prompt discovery is generation-pinned and bounded. Renderer-neutral Markdown presentation is
always returned as a fallback; the native TUI adapter adds direct selection. A `name` given with
`/fork` runs to the next argument, may contain spaces, and stays with the selection. After selection,
the plugin separately retrieves the complete canonical prompt so truncated preview text never
becomes authoritative draft state. `prompt-position` returns that text together with the cutoff right
before the prompt: a submission counts where it was delivered, so a queued prompt follows the answer
it waited for, and one that was never delivered counts where it was accepted. Every prompt that
`prompts` lists has a position. A fork needs only an unchanged prefix, so it also works while a turn
runs in the source. Disabling the plugin removes these commands without
affecting session storage or normal session use.

## Atlas contributions

Plugins can contribute to Atlas, the zoomable session plane
([design](atlas-tui-plan.md#plugin-extension-points-m6)), by declaring the
`atlas/v1` service:

```toml
[[services]]
description  = "Worktree nodes, a Worktrees view preset and worktree badges for the Atlas plane"
interface_id = "atlas/v1"
name         = "Worktree Atlas Contributions"
```

The contract is declared in `packages/atlas/models/bpdl/atlas.bpdl` and generated
into `bcode_atlas_models::plugin::contract`; the domain types the host validates
(and their conversions) are in `bcode_atlas_models::plugin`. Its queries, answered
with the generated frames:

* `describe` returns `AtlasContributions`: node kinds, groupers, view presets,
  and whether the plugin decorates session panels.
* `list-nodes` pages the plugin's nodes for a scope (the working directories and
  sessions on the plane), with the revision each page was read at.
* `group` assigns sessions to zone segments for a declared grouper.
* `decorate` returns badges and a status line for session panels.
* A `plugin-notification/v1` watch of the Atlas interface (optional, a second
  declared service) pushes changes through the
  [notification channel](#plugin-change-notifications) with the scopes
  `contributions`, `nodes`, `groups` and `decorations`. Atlas never polls: a
  provider without it is read once per resynchronization.

Contributions are display data only, bounded by the limits in the contract, and
validated by the host; invalid entries are dropped and counted. Node presentation
reuses the serialized visual vocabulary (semantic roles, summary, target,
sections), so every renderer has a generic fallback; a node kind may name one of
the plugin's visual adapters for a richer terminal body. Disabling a plugin
removes all of its contributions; Atlas needs none of them to work. The worktree
plugin is the bundled example: it watches the listed repositories' Git metadata
(`HEAD`, `packed-refs`, `refs/heads/` and `worktrees/`, at most 16 repositories and
256 paths) and pushes a `nodes` change when a worktree is added, removed or moves.

## Plugin change notifications

Any plugin service interface can push "my data changed" events instead of being
polled. The contract is `plugin-notification/v1`, declared in
`packages/plugin/models/bpdl/plugin-notification.bpdl` and generated into
`bcode_plugin_models::notification`; the plugin side is
`bcode_plugin_sdk::notifications::NotificationFeed`. A notifying plugin declares
`plugin-notification/v1` beside the watched interface in its manifest and provides
the generated `PluginNotificationProvider`.

* **Plugin to daemon.** The daemon opens one long-lived `watch` invocation
  (naming the watched interface) on each provider of an interface that a client
  or the daemon itself subscribes to; the daemon does so for `background-job/v1`
  while it follows jobs ([Background commands](background-commands.md)). The
  provider emits `plugin-notification { revision, scopes }` events: one when the
  watch starts, then one per change. `revision` is the provider's opaque data
  revision; `scopes` names what changed in the interface's own vocabulary (at
  most 64), and `None` means anything. A plugin keeps a `NotificationFeed`,
  calls `notify(scopes)` from wherever it learns of a change, and answers the
  watch of that interface (`request.interface_id`) with `feed.serve(&events,
  &cancellation)`, which coalesces bursts and waits on the invocation's event
  credit, so a slow consumer never makes it queue. An open watch still wakes its
  thread every 250 ms to look whether the daemon cancelled it, without asking
  the plugin anything. Serving plugins must declare concurrency in their
  manifest: the watch holds one of the plugin's declared concurrency slots for
  its lifetime. Streams use their own runtime lane (at most 32 across plugins),
  so they never take capacity from tool, model or query work, and deactivating
  the runtime cancels them before plugins deactivate. A provider that does not
  declare `plugin-notification/v1`, answers the watch with an unsupported
  interface or operation, or runs exclusively is reported as unsupported and is
  not retried.
* **Daemon to client.** A multiplexed subscription connection subscribes with
  `SessionSubscriptionTarget::PluginNotifications { interface_id }` under the
  `plugins` budget (see [Atlas daemon contracts](atlas-daemon-contracts.md#plugin-notifications)).
  Each delivery is a complete `PluginNotificationSnapshot` listing every loaded
  provider of the interface with its stream status, a host-assigned stream
  identity and a contiguous notification sequence. The last subscriber leaving
  stops the providers' streams.
* **Consumers.** `PluginNotificationProvider::change_since` turns an entry into
  what to re-read: nothing, the named scopes, or everything (a new provider, a
  restarted stream, a skipped delivery, or unscoped changes). After a lost
  connection, subscribe again and resynchronize once from the first snapshot;
  snapshots are state transfer, not a durable resume protocol.

## Reporting the session status

A plugin can tell the terminal that Bcode runs in what the session on screen is doing. Its terminal
frontend registers a `bcode_plugin_sdk::tui::PluginTuiStatusReporter`, which turns the title and the
state (idle, working, waiting for an answer, failed) into bytes for the terminal. The TUI asks for
them when the status changes, not for each frame, and once more when it leaves the terminal, and
writes them between two frames. A reporter runs on the UI thread, so it must not block, and its
answer depends only on the status it is given.

The reporter of a frontend that is installed as a library runs beside the UI thread instead. The TUI
goes on and writes the report when it arrives; if the status changed several times meanwhile, only
the latest one is asked for. What takes the report back comes with it, so leaving does not wait. A
report is at most 64 KiB; the TUI stops asking a frontend that fails.

The [BMUX integration](../plugins/bmux-plugin/README.md) is such a plugin.

## One structured answer from a model

A plugin's terminal frontend can ask the host for one answer that follows a JSON schema, without
tools and without a turn of its own: `PluginTuiHost::generate_structured_output`. Such a request may
name its model with `PluginStructuredGenerationRequest::model`, written as anywhere else: a model
profile, an alias, `provider/model`, or a model of the configured provider. It may also set
`max_output_tokens`, and `timeout_ms` as before. Without a model it takes the configured one.

* **The host decides.** Policy, permissions and sign-ins are those of any other use of that model.
  The plugin never sees a credential.
* **Nothing falls back.** When the named model cannot answer, the request fails with
  `PluginTuiHostError::Generation`, whose `kind` says why: for example `model_unavailable`,
  `not_signed_in`, `out_of_usage` or `timed_out`. No other model is asked.
* **The answer tells its use**: the model that answered, its tokens, and, for a request that names a
  model or sets an output limit, the cost when the model's price is known. A request without either
  never tells a cost.
* **A failed request may have cost something too**, for example when the answer does not fit the
  schema or the time ran out. The failure does not tell it; only the session that the request leaves
  behind records the use, as it does for every request.
* **An output limit** is refused with `invalid_request` where the provider takes none, as with a
  ChatGPT sign-in. In an auth pool that has both API keys and ChatGPT sign-ins, this goes by the
  account that is chosen first: when that one fails and a ChatGPT sign-in takes over, the limit does
  not apply to its answer.
* **An older host** cannot do it, and says so with `PluginTuiHostError::Unsupported` before
  anything is started. Requests without a model or an output limit work with every host.

## Presentation

Plugins can publish structured presentation payloads with renderer-specific adapters and a generic fallback.

See:

* [Plugin presentation updates](plugin-live-progress.md)
* [Tool runtime ownership](tool-runtime-contract-ownership.md)
