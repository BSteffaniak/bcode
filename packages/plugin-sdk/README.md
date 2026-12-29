# Bcode plugins on the shared plugin runtime

A Bcode plugin is a BMUX plugin: it implements `bmux_plugin_sdk::author::Plugin` and the
service traits generated from its BPDL contracts, and BMUX loads, admits and runs it. This
crate adds what is Bcode's: the product manifest, the frontend registries, and the host
services of a tool or model invocation. It has no loader, ABI or executor of its own.

## Author declaration

```rust,ignore
impl Plugin for MyPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::MyService>();
    }
}

bcode_plugin_sdk::declared_plugin!(
    MyPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)],
);
```

`examples/hello-plugin` is a complete example. The macro emits `PLUGIN_MANIFEST` and
`plugin_definition()`, whose identity, version and service contracts come from the manifest,
and the library entry symbol when the packager builds the crate. The definition is inert:
each host creates its own instances from it. To be packaged as a dynamic library, the plugin
crate also declares the `dynamic-backend` and `dynamic-frontend` features; see
[dynamic plugin packaging](../../docs/dynamic-plugin-packaging.md).

The manifest's `concurrency` decides how calls are admitted, for bundled and dynamic plugins
alike.

## Host binding

Configuration, credentials, workspace grants and the host's callbacks are **not** accepted
from a request's payload. `definition::product_invocation(&Call)` asks the host that made
the call for them through the invocation's own host port, and answers with the
`ProductInvocationContext` that the table calls `context`. A call without a host fails
closed. Every service is declared in `bpdl/invocation-host.bpdl`
(`definition::invocation_host`), and none of them takes an invocation id: the host answers
for the invocation the call arrived through.

| Interface | Author's side | Answered |
| --- | --- | --- |
| `invocation-settings/v1` | `context.config` | at once, from memory; it holds no secret |
| `invocation-credential/v1` | `context.host.credential`, `.configured_credentials` | asynchronously; at most four reads an invocation |
| `invocation-artifacts/v1` | `context.host.write_artifact` | asynchronously; at most 6 MiB, sent in pieces |
| `invocation-input/v1` | `context.host.receive_input` | asynchronously |
| `invocation-exchange/v1` | `context.host.exchange` | asynchronously |
| `nested-services/v1` | `context.host.invoke::<Endpoint>` | asynchronously, by the services the host admits this kind of invocation to |

A host implements `InvocationHost`; an operation it leaves out has the answer of a host
without that service (no artifact store, closed input, no compatible consumer, no nested
service). Awaiting an
answer never blocks the thread that polls the plugin. Cancellation ends a wait with the
outcome `cancelled`; whether an artifact was stored or a question shown by then is not known.
A cancelled credential read instead fails with `PluginCredentialError::Unavailable`, as a refused
one does.

One call of any service carries at most 1 MiB each way. No call is repeated by the SDK: one
whose answer is lost, too large or malformed fails, and may have had effects.

An operation that streams gets its contract's typed event sink; a tool's is `ToolEventSink`,
which the presentation and progress publishers use. `emit` waits for the consumer's credit
and reports a rejected event, and the publishers do not advance past one. Code on a thread
of its own drives such a future with `on_this_thread`.

`ServiceCancellation::from_shared` retains the invocation's live cancellation. Its blocking
waiters poll the shared state at bounded intervals, because that state exposes no wake
subscription; a local cancellation notifies its waiters at once.

## Activation and events

Commands and authentication providers are contributed through the BPDL extension
point `bcode.activation.activation-contributions/v1` (`bcode_plugin_models::activation`).
A plugin extends it (`d.extend::<activation::point::Point>()` and
`activation::point::Behavior`). The host reads the contributions once, from the backend of
each plugin whose declaration lists the point, and publishes them only for the actual
successful activation. On partial failure, shared host cleanup must deactivate the
instance; errors do not authorize unloading. Successful deactivation clears the snapshot; failed cleanup retains it.

Shared host events use kind `bcode.product-event/v1` and a serialized Bcode
`PluginEvent` as the JSON value. This retains the original topic and arbitrary byte
payload; it never guesses whether original bytes are JSON.

Definitions project Bcode manifests additively into the generic declaration fields:
service `capability = "bcode.product"` / `kind = "command"`, compatible concurrency
spelling, and the product event envelope subscription. Original Bcode fields remain
present for product discovery and embedded identity checks; only shared fields are
added. Corrupt/unsupported projection blocks factory creation rather than silently
creating an empty declaration. This projection does not grant host capability access.

## Component registrations

A plugin with a frontend names its registrations in the same declaration:

```rust,ignore
fn product_registrations() -> ProductRegistrations {
    let registrations = ProductRegistrations::default().with_cli(cli_registration());
    #[cfg(feature = "tui")]
    let registrations = registrations.with_frontend(tui_registry);
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    MyPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)],
    frontend = product_registrations(),
);
```

`with_frontend` and the `tui` module need this crate's `tui` feature, which is off by
default.

Only the `Frontend` component serves these: its command lines, and
its TUI factory as `BcodePluginService::frontend_registry_factory()`, under capability
`bcode.product`, kind `Command`, interface `bcode.product-plugin/v1`. A frontend component
never runs backend activation or service operations. TUI construction is a factory, not
one global registry shared by hosts. CLI/TUI features remain independent of packaging; an
rlib can supply either static or dynamic packaging.

Command lines are registered with `with_cli`, once for every command, and named in the manifest
(`[[cli_commands]]`). Both packagings use this one registration. Of a dynamic library, the host
invokes `cli-classify` (parse a command line; the library writes help and argument errors itself)
and `cli-invoke` (run it once). The command uses the process's own standard streams and
terminal, so its output does not cross the contract, only its exit status, a host action or an
error. The adapter in `src/cli_extension/library.rs` runs the author's future on runtimes
of the library that end with the command (`src/library_runtime.rs`), under the program's process state, which the
invocation carries.

Composer contributors are registered in the frontend's registry
(`PluginTuiRegistry::register_composer_contributor`), like its surfaces. A host runs those of
a frontend beside it through `tui-frontend`; composer search remains its own service.

A frontend instance installs its portable adapter (`ProductComponentExtension`) itself.
Its `close()` is invoked during deactivation, and a failure retains the cleanup-required
state for the shared lifecycle owner. The registration contracts advertise the attached CLI
and frontend of that component.

## Selected frontend and common extension port

`packages/plugin` binds `ProductExtensionPort` to the plugin's actual `SharedInstance` or
native execution: `ensure_active()` checks the current activation; `invoke(contract,
payload)` runs exactly once with normal shared admission, caller-bound ports, cancellation
and outcome acknowledgment. The port retains the owner/artifact for its lifetime.
`ProductExtensions::new(port, same_instance_provider)` is the common selected extension
registry for static and dynamic components. Descriptor discovery uses
`bcode.component-extensions/v1`; calls negotiate exact registered contracts.

A frontend host consumes `resolve_frontend(Some(portable_adapter)).await`, retaining the
returned `SelectedProductFrontend` alongside all surfaces/controllers. Native resolution
uses the selected provider's factory. Dynamic resolution requires the host's
`PortableFrontendAdapter` (the terminal's is in `packages/tui`), receiving the same retained
owner and actual contract descriptor; it builds embedded surface
resource/ack/input/full-replay/local-hit proxies, each retaining that owner. A missing
portable adapter fails explicitly rather than falling back to bundled discovery or silently
dropping rich resources. Reading `SelectedProductFrontend::registry()` checks owner
admission. This lease is not an execution fence by itself: the host uses owner admission for
subsequent native input and painting/resource operations as well. Owner drop alone never
authorizes unload.

A command line host invokes the `cli_extension` contracts on the same registry.

## Frontend wire compatibility

`with_frontend(factory)` automatically installs exactly one portable adapter
per selected frontend instance using that same factory and `PluginCreateContext`.
Backend components do not install or advertise it. The current contract is **`tui-frontend/v10`, version 10**,
declared in `bpdl/tui-frontend.bpdl` and generated into `tui::portable::contract`. A
component extension call carries the generated client's invocation of one operation
(`Request::call`); the answer is that operation's response frame (`Response::frame`).
BMUX terminal input and the resolved `Bindings` (BMUX key strokes and text edit commands)
cross as declared types, BMUX's terminal input contract (`bmux.tui_input`) imported into the
schema; each projected `EmbeddedSurface` crosses as its JSON, its cells as runs of one style. There is no fallback or
reinterpretation as an earlier version: a host leaves out a frontend of another version, and only
that one (`ProductExtensionDescriptor::left_out_frontend`). Registration and both shared invocation paths use
the `TUI_FRONTEND_CONTRACT` / `TUI_FRONTEND_VERSION` constants. The optional correlated
settlement contract, `tui-frontend-settlement/v1` (`bpdl/tui-frontend-settlement.bpdl`),
carries the unchanged frontend call it executes and the frontend response frame it
retains as base64.

An installed frontend also serves `process-state/v1` (`bpdl/cli-extension.bpdl`): the terminal
installs the state of its process ([`bcode_process_state`](../process-state)) before the first
operation and again after each change, because the library has its own copy of every static. While
the frontend is active, its library runs Tokio and the sockets of `switchy_async`, so author code,
tasks included, can connect to the daemon as it does in the program.

Plain input carries the revision the host displayed. Version 3 answers input that
names a superseded revision with `Response::Stale { revision }` (nothing applied)
instead of silently consuming it, and the host re-delivers the same input
against the current revision, in order with later input. Re-delivery is bounded;
exhaustion closes the surface with a typed `InputDeliveryFailure` outcome rather
than dropping the input. Fenced operations that reference a displayed snapshot,
such as focused text field edits, still reject as stale and are never re-delivered.

Version 7 drains messages for the user beside frontend text. Hosts never replay a failed
operation: they stop a frontend's commands at one. So a command that refuses
(`PluginFrontendCommand::invoke`) or work that fails later (`drain_message`) reaches the
host as a message, and the commands go on; an error of `drain_text` still means that
completions are uncertain.

Version 8 carries the registrations that worked only for a bundled frontend before.
`report-status` asks a status reporter for both the report of a status and the bytes that
take it back, so that a host which leaves the terminal has them at hand and never waits for
a plugin. `activate-composer` asks every composer contributor about one revision of the
composer's text at once, with the document and activation types of `composer/v1`.
`interactions` in the descriptor names the durable interactions that a surface presents.
`open-interaction` opens one from the snapshot of its controller, `take-interaction-input`
takes what the user did, one input at a time, and `show-interaction` shows the state that the
host recorded for it. The host alone decides whether an input counts; a frontend that stops
answers nothing.

Version 9 carries the visual adapters, which render tool calls and other payloads of the
transcript. `visuals` in the descriptor names them, each with the artifact references whose
bytes it takes (`PluginTuiVisualAdapter::artifact_references`), so a host knows both without
asking. `render-visual` answers everything an adapter shows for one payload at once: rows,
anchors, source selection, header, mode, summary, target, sections and page, under one
revision of the adapters' state. It neither needs nor waits for a surface. A visual is at most
one service response in size and `MAX_PLUGIN_TUI_VISUAL_ROWS` rows long. The other calls of an
adapter have operations as well: `visual-artifact` hands it bytes of an artifact in order and
says whether it took them, `visual-event` says what it makes of input for its content, which may
be input for the running invocation, and `visual-viewport` returns the input that tells an
invocation of its space. `render-visual` names where the reader is. A host calls these one after
the other, so an adapter sees them in the order in which a bundled one is called.

Version 4 carries each projection as a BMUX embedded plugin surface
(`bmux_plugin::surface::embedded::EmbeddedSurface`): a `PluginSurface` targeting the
host's box, plus the frame state beyond its cells, regions and selection. The paired
`bmux.surface.embedded.v1` advertisement identifies that schema, not a second product
RPC handler. The adapter captures projections through `EmbeddedSurface::from_prepared` and
validates them against the embedded surface limits. Native factory access and portable author dispatch
therefore start from the same declared factory; no `bcode_tui` dependency is required
in the producer. This source wiring is not proof of rich-resource parity: parent
serial validation still owns actual selection, cancellation, display commit,
selection/image replay, and artifact tests.

Version 5 adds page surfaces: a projection may carry the page its surface mounts
(`PluginTuiSurface::page_surface`), which the host renders natively with the projected
scene as the renderer-neutral fallback, and `Request::PageMessage` delivers what the page
sends (`PluginTuiSurface::page_message`). Every version 4 operation keeps its meaning.

Version 6 carries terminal input, the resolved bindings and an input's event outcome as
BMUX's terminal input contract types instead of JSON. Every version 5 operation keeps its
meaning; version 5 peers are not accepted.

## Retained product host sessions

`definition::host_session_models` owns the `product-host-session/v1` routing models and
closed diagnostic codes. `definition::host_session` owns the same typed author
client for static/native use. This is not another executor/ledger or ABI:
`ProductHostSessionPort` must be bound to the actual retained session owner
(`packages/plugin` does this); the native adapter uses BMUX's separate generic retained
async host port.
Invocation-local `host_services` cannot be used as a deferred session transport.

`ProductExtensionPort::product_host_session()` defaults to Unsupported;
`ProductExtensions::product_host_session()` forwards without requiring new-effect
admission, so an already-owned capability can still observe/join/ack after closure.
Neither call mints a session from serialized UUIDs. The capability itself is
Rust-local and nonserializable, while job/operation/request/receipt UUIDs are only
lookup keys within that bound port. There is no global resolver or fallback.

Begin/Start IDs are retained for idempotency and conflicting-duplicate checks;
acknowledgement reclaims outcome bytes but retains tombstones until session release.
The session's ledger in `packages/plugin` charges request retention, outcome reservation, identity metadata,
failure records and tombstones before effects. Capacity rejection precedes dispatch.
The client validates bounded fields/envelopes and response families, makes one call,
and never retries automatically. Unknown/oversized responses are Uncertain, not
verified rejection or rollback. Runtime/native decode must bound production and
allocation as well; post-allocation client checks do not establish that guarantee.

Close means AdmissionsClosed, not cancellation or settlement. Join may remain
Pending. Release requires actual joined producers/callbacks and acknowledged
outcomes. Observer/client drop does not cancel, join, acknowledge or authorize
unload; unresolved cleanup remains with the retained runtime owner. The contract has no
cancel request. `packages/plugin` creates and injects sessions and serves the generic
retained native port.

`definition::host_session::retained` adapts BMUX's generic retained port. `ProductAuthorContext::capture(scope, &call)` opens while the invocation is
live, retaining only the independent port and exact scope. Its cached
`retained_session(wait)` creates one transport namespace shared by context clones.
Every call is a Command on capability `bcode.product.host-session` and interface
`product-host-session/v1` (declared in `bpdl/product-host-session.bpdl`), whose operation
is the request's own (`negotiate`, `begin-job`, `start`, `observe`, ..., `list-operations`)
carrying that operation's checked request frame; the outcome is the operation's response
frame (`host_session::wire`). The `negotiate` operation answers the host's `SessionBudget`;
the adapter's `negotiate()` returns the bound `ProductHostSessionClient`. Product
payloads cross as base64. Request and outcome budgets bound these exact frames, plus the
16-byte record header for outcomes: a frame is encoded (its fields are already bounded by
validation or the producer's reservation) and measured before admission. Product UUIDs
are never truncated/hashed into transport IDs. Monotonic transport IDs and original
operation objects remain recorded through uncertain begin/read results.

Observe uses `RetainedSessionWait` supplied by the executor with capped 1–32 ms
async delays, not a blocking poll or busyloop. `recover(id)` never begins work;
`transport_ids`/`transport_request` expose bounded local recovery evidence.
`acknowledge_transport(id)` accepts only its retained transport receipt and never
sends product Acknowledge implicitly. Verified negotiation is the sole automatic
transport ack: after storing the verified budget, transport ID 1 is
acknowledged; failed ack is retained for exact retry. Its outcome reservation is
reclaimed but a 512-byte metadata tombstone and one slot remain until owner release.
Budgets with fewer than two slots fail closed rather than pretending to support
product requests. Other terminal replies stay cached and fully charged so explicit
transport ack cannot make a known response disappear from author recovery.

The exact length of the encoded request frame (including identifier escaping and
base64 expansion) is what counts against the request budget. Both retained
request copies, worst-case outcome/header and metadata are charged before
`begin`; exhaustion admits no host call. Original caller-owned input allocations
remain subject to caller input bounds, not magically bounded by this adapter.
The generic 16-byte header is included in outcome capacity. Conflicting known
BeginJob/Start request identities reject before a new transport admission; the
session ledger's identity/policy checks remain authoritative. A publishing record makes
concurrent readers sleep asynchronously rather than invent an unknown outcome.

Only typed missing `open_retained_host` capability maps to Unsupported. Typed
capability denial remains secret-safe PermissionDenied uncertainty; corrupt/untyped
opener failure remains Unavailable uncertainty with no fallback. Confirmed product
or transport Close fences new BeginJob/Start while observations, join and ack stay
available. Identity records/code ownership stay retained through unknown outcomes;
there is no Drop close/cancel/ack/release claim.

After an ambiguous generic `begin`, the adapter looks up the original operation with
the same transport ID, request and reservation; it never begins again or treats absence
as permission to replay. Lookup needs the recovery-V2 port
(`ProductAuthorContext::capture_recovery_v2` or `capture_native_v2`). If lookup is
unsupported or finds nothing, the outcome remains explicit uncertainty.

`ProductComponentExtension::invoke_scoped` supplies the exact host creation scope
to opt-in author extensions; existing synchronous extension behavior remains the
default. An extension can capture and store the independent context while that method's
call is live. `ProductExtensions::with_product_host_session(client)` attaches the same
negotiated author capability. Without it, `product_host_session()` returns the session
`packages/plugin` binds to the selected component. No automatic opener, global
resolver, pointer encoding, or expired-invocation fallback is installed.

Runtime reservation authority remains the ledger in `packages/plugin`, including conflicting
IDs, producer/image pins, wakeups and cleanup after observers disappear. An unrecovered
ambiguous begin is never a request to replay effects.

## Boundary

Clap commands/matches and native TUI/controller/paint traits remain Rust-local.
The command line contracts carry words, options and outcomes (`bpdl/cli-extension.bpdl`); parser
layouts do not enter the ABI. Existing product
contracts (providers, tools, auth, generation, interaction, composer and
workspace grants) retain their payloads and authorization semantics.
