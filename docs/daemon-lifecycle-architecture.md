# Daemon lifecycle architecture

## Scope and ownership

Bcode daemon availability is split across explicit owners:

* Artifact production embeds an explicit `ArtifactId` for packaged executables; raw Cargo builds resolve identity from final executable bytes.
* IPC owns the portable artifact identity contract, protocol version, `Hello`, status payloads, and endpoint derivation.
* Daemon lifecycle owns executable integrity evidence, image materialization, startup locking, spawning, readiness, records, stale endpoint handling, and conservative cleanup.
* The client owns connection, auto-start, and transparent replacement-daemon reconnection policy.
* The server owns application initialization and full readiness.
* Frontends observe client outcomes; normal TUI operation does not host a daemon.

The embedded plugin-surface server is a separate explicit integration mode. It does not publish a normal daemon record and is not an availability fallback.

## Agent runtime executable context

The server resolves the lifecycle-owned `PinnedBcodeExecutable` during state initialization.
Its immutable path, executable digest, artifact identity, and serving state root are included
in turn environment snapshots when the runtime-mode section is enabled. Prompt construction
uses the initialized context without rehashing or copying executable bytes per turn.
Paths are complete JSON strings rather than truncated display values; paths that cannot be
represented faithfully and failed image verification produce an explicit unavailable state,
never a PATH-resolved substitute.

A daemon hosted inside another application's process (see
[In-process hosts](#in-process-hosts)) never pins or describes the application's executable;
its context names the hosting application, the state root, and the installed Bcode CLI that the
application provided. The server itself does not look for one, but an application may, as the session
bridge and the review app do. Without one, the context says that the application provided none.

Default coding guidance directs agents to use the pinned executable for Bcode CLI operations,
including sub-session control, while preserving state/configuration selection. A hosted daemon has
no such executable, so its agents do not get that guidance. When the executable of any other daemon
failed verification, the guidance is to report that and to use no substitute.

Shell commands learn the state root, the session store and the session either way
(`BCODE_STATE_DIR`, `BCODE_SESSION_STORE_DIR`, `BCODE_SESSION_ID`), so a `bcode` that commands of a
hosted daemon find on `PATH` uses the state of that daemon.

This is execution identity plumbing, not a collaboration strategy or a permission grant. Snapshot
retention follows the existing turn-context rules; replacing prompt text remains supported.

## Agent configuration selection context

Initiating clients carry non-secret config launch provenance through `ClientRuntimeContext`:
explicit file layers, whether inline overrides exist, and the user provider-config directory.
The execution host combines that provenance with the actual resolved turn provider/model
and named profiles. It never substitutes daemon environment for missing client provenance
or serializes provider settings, authentication material, or environment maps into this guidance.

This guidance is request-only and controlled by
`[system_prompt.sections] config_selection = false` (enabled by default). It advertises
`BCODE_CONFIG`, context/profile usage, bounded directory discovery, and centralized model
resolution. One file is a reproduction starting point, not proof that unchanged files,
project layers, credentials, or profile settings match: worker selection must be verified.
Multiple layers and inline overrides are explicitly distinguished from file-only reproduction.
No config contents are copied into orchestration documents or durable prompt snapshots.

## Client configuration admission

One daemon serves clients from any working directory. A client whose effective
configuration equals the daemon's startup configuration uses the loaded baseline. Otherwise
the daemon must reproduce the supplied configuration from the source provenance it captured
at startup, re-reading the files itself and comparing the execution fingerprint.

Workspace-discovery layers and explicit file layers may differ between the client and the
daemon's startup; the daemon derives a read target for each and confines it to a root it
owns. Workspace layers come from the client's working directory with the standard discovery
rules (`bcode.toml` and `.bcode/bcode.toml` under the nearest `.git` root). A substituted
workspace layer is read only when its canonical target stays inside that canonical workspace
root; symlinks leaving the root are rejected. Supplied paths are checked against the derived
set and never select files.

One daemon serves every client of the same artifact and state location, so clients launched
with different explicit files (for example another `BCODE_CONFIG`) share it. A substituted
explicit base/environment/CLI/exclusive file, and a shared pool first referenced by one, is
read only when its parent directory canonicalizes inside the daemon's own user
configuration directory. The file itself may be a symlink (generated configuration is
commonly linked from a read-only store), read exactly like the daemon's own selected
sources; traversal and directory symlinks leaving that directory are rejected. The user's
own file and explicit files of startup in that directory may be such links too, and so may
the directory itself. A new generation of Nix or Home Manager points them elsewhere, and the
daemon then reads them there, as it does shared pools in that directory. Everything else
stays pinned to startup: which user layers there are, the targets of project files and of
files outside that directory, the remaining shared-pool targets, and the plugin selection.
Inline overrides that change configuration have no verifiable source and are rejected.

What a command selects by name (`--context`, `--profile`, `--model`, `--account`) may differ
from startup, so one daemon serves such commands beside its other sessions. A name only picks
an entry of the files or a model: the daemon applies it itself while it reads the files, and
the result must equal the client's configuration. A selection therefore cannot bring in a file,
other permission rules or any other setting, and it holds for that client's work only; the
startup configuration and the sessions of others keep theirs. The checks of the loader hold for
the daemon too, such as that an account belongs to the selected provider.
An account that the user's saved startup choice pins counts as one of `--account`.

`bcode run` marks its launch as one-shot in the same way. The mark has no value: which retries it
turns off is defined once, beside the selection, for the client and the daemon, so a client cannot
send retry settings of its own.

`--model`, `--account` and the one-shot mark are not part of a recovery reference: a turn that was
started with them has none, as with inline overrides. A daemon that comes back therefore ends an
interrupted one-shot turn and never repeats it; whoever started the run decides about another one.

A program that stays open sends the settings that it read at its start. After its files changed
the daemon refuses them, because it cannot tell an old file from invented settings. The program
has to start again; its sessions stay.

Admission failures keep the stable `managed_configuration_unavailable` code, also when an
external agent is opened or resumed, and the message says what differs and which command
helps. Background daemons log each rejection at warn under
`bcode_server::config_admission` with a fixed reason identifier and the secret-free recovery
error, never configuration contents. Launch provenance records the raw process directory and
runtime contexts the canonical one; they correlate when both canonicalize to the same directory.
Typed context, profile, model and account selections are verifiable. Inline overrides confined to
sections excluded from the execution fingerprint (`tui`, `client`, `daemon`, `onboarding`,
`observability`, `metrics`), such as `--request-timeout-secs`, cannot change what replay must
reproduce and stay verifiable; any other inline layer is rejected as unverifiable. Retained configuration views are bounded; views no longer held by
any binding, reservation or in-flight caller are released before capacity is refused.

## Runtime-work observations

The server's runtime-work registry holds execution cancellation and session ownership.
Durable runtime-work rows retain historical observations; a `Running` row alone is not
proof of current execution. Runtime-work subscriptions intersect durable seed rows with
currently registered ownership and use the registry's cancellation status. Unowned rows
remain available through bounded history, but are not seeded as live work. This read
neither repairs history nor infers successful completion, absent effects, or safe replay.
Missing registry ownership is not proof that a foreign or unknown process has exited.

Tool result completion releases execution ownership and attempts a terminal runtime-work
observation even when result persistence fails. Result persistence errors still propagate;
no result or effects are replayed. If terminal persistence also fails, live subscription
seeding still cannot revive the historical row. Existing live subscriptions can miss that
terminal observation on persistence failure; explicit unknown-liveness observations need
an independently compatible public contract rather than fabricated terminal events.

## Session stream continuity and diagnostics

A client connection keeps what it has read of the next envelope, so a receive that a time
limit or `select!` abandons loses nothing: the next one continues with the remaining bytes.
Only `bcode_ipc::recv_envelope`, which reads a bare stream, is not cancellation-safe. The TUI
retains an in-flight receive across progress-flush timers all the same. It uses explicit receive
errors to display resynchronization before reconnecting and loading bounded state.

Failed event writes invalidate the connection, including writes interrupted by the
send deadline. Session forwarder exit or cancellation also invalidates its connection;
a live socket must not conceal a dead session subscription. Normal session execution
is independent of this client transport teardown.

Default background/client tracing enables `bcode_server::session_stream` and
`bcode_tui::session_stream` at info level in the namespace-specific daemon log.
Stream diagnostics include session/client identifiers, event category, retry delay,
and recovery transitions. The same log enables `bcode_tui::agent` and
`bcode_server::agent` at info level. The TUI records cycling, commands, restored
choices, session updates and the agent submitted with each Bcode message. The
server records the selecting client and the accepted agent, event sequence and
whether the submission supplied an explicit agent. These diagnostics omit prompt
text, event payloads and raw provider/tool errors. Explicit
`BCODE_LOG` or `RUST_LOG` filters override these defaults. These logs complement
`ipc.event_send.errors_total`; they do not constitute durable stream acknowledgments.

## Request-scoped provider execution

* **`bcode_model::ProviderRequestContext`** owns the complete per-turn provider profile. When that
  context is supplied, provider plugins treat it as authoritative and must not fall back to daemon
  process environment or startup model defaults. The context is snapshotted when work is queued and
  remains transient; credential values are never persisted to session history.
* **Model request-target resolution** owns exact model identity and catalog-resolved API surface.
  Bedrock Responses, Messages, and Converse requests may therefore execute concurrently in one
  daemon without deriving route semantics from endpoint hostnames or daemon startup environment.
* **Recovery** fails closed when abandoned historical work lacks a versioned, secret-free execution
  descriptor. It must not replay a turn using the replacement daemon's provider defaults.

## Identity model

The exact produced-artifact identity is distinct from:

* source/build fingerprint;
* IPC protocol version;
* session event schema version;
* storage writer epoch;
* durable runtime scope identity — the `(state root, config directory)` pair;
* executable SHA-256;
* daemon process instance identity.

Default namespaces derive from protocol version plus exact artifact ID. Default endpoints derive from
protocol version, exact artifact ID, and the identity of the resolved **runtime scope** — the pair
`(state root, config directory)` — so daemons serving different scopes coexist without sharing
endpoints, registries, or coordination state. Endpoint discovery is O(1) after process identity
initialization. Production builds embed an explicit unique identity; raw Cargo builds without an
explicit identity hash their final executable at most once per process and cache a `cargo-sha256-` identity;
the lifecycle digest cache lets later processes reuse a digest for exactly the same settled bytes
(see [Daemon startup performance](daemon-startup-performance.md#installed-bcode-client-launch)).
This avoids dependency build-script label reuse after final-target-only relinks; unreadable bytes
fail closed. Raw-build signing or stripping changes identity, whereas explicit production IDs
remain stable through those operations. `Hello` advertises the intended artifact ID and runtime scope identity, and both
peers reject a mismatch. Build fingerprints and compatibility epochs remain independently checked
rather than serving as artifact identity.

The Unix endpoint lives in a private `0700` Bcode directory under `/tmp`, with a
`0600` socket. Both directory and socket names retain the endpoint scope digest;
paths remain within the portable Unix socket limit and do not depend on `TMPDIR`.
Bcode explicitly selects the transport's strict policy: effective-user ownership,
protected ancestors, no immediate-parent symlinks, and same-user peers. Parent
preparation and validation precede stale-socket recovery; insecure existing
parents are rejected rather than repaired. The transport owns secure parent
creation, not an earlier generic `create_dir_all` call. Old flat `/tmp` sockets
are not adopted as a fallback; existing artifact identities remain independent.
Explicit endpoint overrides must meet the same security requirements.

Runtime scope identity is a digest of the canonicalized state root and config directory. Config
directory participates because it selects plugins, permissions, and model policy, so two config
directories must not share a daemon process. Verifying the identity on both sides is required rather
than redundant: endpoint scoping alone can be bypassed with an explicit `BCODE_IPC_ENDPOINT` or
`BCODE_SOCKET` override, and connecting across scopes would let a client mutate canonical session
storage it does not own or apply the wrong permission policy. A peer advertising no scope identity is
unverifiable and refused rather than assumed local. See [State Locations](state-locations.md).

Because a daemon owns exactly one runtime scope, it never opens a session belonging to another scope;
a session outside the current scope is served by starting a separate daemon that owns its own leases
and locks.

Daemon registry records live under the state location they describe and also carry that identity, so a
record copied or inherited from another scope is surfaced rather than silently treated as local.

A spawned daemon receives its state root, session root, and config directory explicitly rather than
inheriting them, so an explicit command-line selection is not lost across the process boundary.

Executable SHA-256 is additionally verified by the client against its retained process bootstrap. The `pinned_bcode_executable` capability owns the immutable launch path, artifact identity, and digest. Cache selection requires the retained executable's digest, not merely a matching artifact label. Subsequent access rejects a missing or modified pinned image.

## Connection policy

The canonical auto-start path is:

1. Attempt one local transport connection and verified `Hello` using the connection deadline.
2. Return immediately on success or on an incompatibility/application error, except the refusal of [changed plugin settings](#changed-plugin-settings).
3. If transport is unavailable and auto-start is enabled, invoke one lifecycle ensure operation using the startup deadline.
4. After lifecycle reports readiness, attempt one final verified connection.

Application requests are issued only after a connection exists. Initial connection or startup failure does not cause the client to replay an application request. `RequireRunning` and explicit endpoint clients do not implicitly start a daemon.

A daemon that stops on its own announces it first (`Event::DaemonShutdown`, with the reason). That is not loss: the client goes dormant, keeps its frontend state, sends nothing and starts nothing, and only real work (a request) starts a daemon of its build again. Its streams then resume and resynchronize. Idleness counts work, not connected clients. See [Disposable daemons and dormant clients](daemon-dormancy.md).

After a verified connection has been established, ordinary (unannounced) daemon loss is recoverable rather than a terminal frontend outcome. An auto-start client keeps its frontend state, coordinates a matching replacement for the same exact artifact and runtime scope, reconnects with bounded backoff, restores its runtime context, session attachment, and subscriptions, then refreshes from bounded authoritative snapshots. Replacement is bounded: a daemon that cannot be reached or started after a few attempts is reported, not retried forever. Recovery retries reads and mutations with defined duplicate-delivery semantics; it never blindly replays an operation whose side effects may already have occurred. `RequireRunning` clients report loss without starting a replacement, while explicit callers may reconnect to their configured endpoint without changing its authority.

Daemon replacement does not itself terminalize authoritative nonterminal work. The matching replacement daemon uses bounded current-format projections to classify unfinished work, resumes safe work, and converts unverifiable side-effecting operations into explicit interrupted results before continuing. Recovery remains ownership-fenced, preserves stable terminal outcomes, and never substitutes another artifact or state location.

### Changed plugin settings

A daemon loads its plugins once and refuses (`incompatible_config`) a client whose settings select
others, or that has other [plugins of a repository](plugins.md#plugins-of-a-repository) because they were
approved, revoked or changed since (`ClientRuntimeContext::repository_plugins`). An auto-start client then replaces it the way any daemon goes that nobody needs: it requests
the idle-only stop, waits for the release of that instance's execution authority, and starts a daemon
as usual. The daemon decides whether it is idle, so work is never cut off. If it has work, the client
returns the refusal with the sessions that have it (`ServerStatus::idle_shutdown_blocking_sessions`)
and what to do; the first connection after the work is done replaces the daemon.

* The client first offers its settings again on the connection that would stop the daemon, so a daemon
  that another client already replaced is kept.
* It stops nothing when a new daemon would refuse it as well: its settings come from options of its
  process alone, or the files changed after it read them. A program that was open during the change
  therefore cannot bring the old plugins back; it is told to start again.
* Settings differ between projects as well, because a repository's `bcode.toml` and variables such as
  `BCODE_CONFIG` count. Commands from two projects that select different plugins therefore take turns
  replacing the idle daemon. While one has work, the other is refused until it is done; the refusal
  says that the work may belong to another project. Selecting the same plugins in both avoids this.
* A daemon also refuses the idle-only stop while it answers another request. The client asks again
  until its startup deadline, and then says so with the code `daemon_answers_request`.
* `RequireRunning` clients, explicit targets, and in-process hosts replace nothing.
* Clients without a runtime context, such as `bcode server status`, `bcode server stop` and `bcode
  session list`, are never refused for their settings.

### Forced stop

`bcode server stop --force` and `bcode session kill-owner` bind a handle to the
recorded process (a pidfd on Linux, else the process number and its start time) and only then verify
that it is the recorded daemon. A process that cannot be verified is not signaled. The daemon gets
`SIGTERM` and, when it still runs after 20 seconds, `SIGKILL`, both through that handle. The
identity is not asked for again: a stopping daemon has closed its endpoint and cannot answer. A
process that ended counts as stopped whether or not it was reaped. When no process of the recorded
number is there to begin with, the daemon counts as stopped only if its endpoint accepts no
connections either.

`bcode session stop-owner` asks the daemon to stop, waits the same 20 seconds and signals nothing.

## Image materialization

Daemon images are stored under an artifact-scoped directory and a SHA-256 subdirectory. The executable is accompanied by versioned metadata containing the exact artifact ID and digest.

Bootstrap captures an open read handle before CLI setup. Cold copy and digest operations rewind and read that retained handle rather than reopening the diagnostic pathname. On Unix this keeps the original inode readable after rename or replacement; on Windows the open handle retains the exact opened file and replacement follows native sharing rules. The source pathname is never trusted as later artifact authority.

Materialization occurs only on the cold start path while lifecycle owns the artifact startup lock. On supported macOS and Linux filesystems, lifecycle first attempts a copy-on-write clone from the retained exact-artifact file descriptor; unsupported filesystems fall back to a plain copy. Both paths preserve executable permissions, synchronize the temporary image, atomically rename it, verify the SHA-256 of the published file against the executable digest (removing it on mismatch), and only then publish matching metadata. Hashing the published file leaves its digest reusable by the pin and by the spawned daemon's bootstrap. Existing images are reused only when both bytes and metadata validate. A corrupt image or metadata pair is removed and rebuilt once while the startup lock is held.

Digest and metadata are retained for diagnostics and conservative process verification. Cleanup retains images referenced by daemon records and the current image. Clients pin their exact executable after selecting the state location, including when connecting to an existing daemon; the pin holds a shared per-image file lock until process exit. Daemons use the same pin. Lease files live under `daemon-image-leases`, outside removable image directories. Each acquisition refreshes the lease's modification time, which records the image's last use. The kernel releases locks on normal exit or crash.

A state-root image lock coordinates publication and shared lease acquisition against cleanup. Cleanup skips rather than racing startup, and requires a nonblocking exclusive per-image lock through removal. Every process that holds the state-root lock shared (to publish an image or acquire a lease) runs cleanup after releasing it, so of any overlapping holders the last one cleans up: every new image is followed by a cleanup, without relying on timing. Routine cleanup keeps every live image and the `RETAINED_UNUSED_DAEMON_IMAGES` (3) most recently used unused images, and removes the rest along with their lease files (unlinking a lease is safe only there, while it and the state-root lock are held exclusively, since no process can open it then). The bound is a count: an image is one executable, so unused images take at most a few gigabytes however many builds run. Explicit offline pruning keeps no unused images. Both routine cleanup and explicit offline pruning respect those locks, so an idle daemon is not evidence that its clients no longer need the image. Unrelated unused lease-managed images remain reclaimable. Missing or unreadable lease evidence preserves images; existing unleased images are never automatically promoted to lease-managed images, because older processes cannot hold the new locks. Such legacy images remain conservatively retained. Older Bcode versions do not honor the new per-image locks and must not be used to prune images still needed by upgraded processes.

Malformed records, unreadable registry evidence, and unknown record schemas also make routine image cleanup fail closed so a newer or historical daemon image is never removed merely because the current build cannot interpret its evidence. This cache lifecycle does not change canonical session storage locations.

### Artifact resources

An artifact is its executable plus the resource trees beside it named by `bcode_plugin_sdk::artifact_resources::ARTIFACT_RESOURCE_TREES` (`bcode-runtimes/` for loadable native runtimes and `plugins/` for native plugins). Before spawning a daemon, lifecycle snapshots those trees from the spawning process's resource root into the image as `resources-<sha256>`, where the digest covers every file's relative path, length, SHA-256, and executable bit. Files are hashed, then copied with a second hash that must match, so a tree that changes mid-copy fails publication rather than being pinned. Snapshots publish atomically through a temporary directory under the image publication lock, and an artifact without resource trees still receives an empty snapshot. They live inside the image directory, so image retention and cleanup cover them.

The daemon receives the snapshot path in `BCODE_ARTIFACT_RESOURCES`. Every resource lookup goes through `artifact_resource_root`, which honors that variable only when the snapshot sits in the running executable's own image directory. Otherwise it uses the executable's directory. A daemon therefore never reads plugins or runtimes from a mutable installation, a Cargo build directory, or its own image directory, and an unrelated `bcode` started from a daemon child process resolves its own installation. Assets with a fixed build-time shape (OCR language data, the browser TUI, X-ray web assets, Mermaid) are embedded in the executable instead of shipped as resources.

## Startup coordination and readiness

The startup lock is artifact-scoped through the namespace. A lock holder rechecks readiness before spawn, owns stale endpoint recovery, materializes the image, spawns the child, and waits for readiness. Other processes wait for the lock and recheck rather than intentionally launching another child.

On Unix, spawn inherits a duplicate of the locked open file description as stdin.
The parent closes rather than explicitly unlocks its copy; the child retains the
lock for its lifetime. Thus launcher cancellation or death before endpoint bind
cannot release coordination while the child is alive. This relies on the daemon
retaining stdin; it must not close, replace, or expose it to plugins. Non-Unix
platforms retain the previous lock behavior and do not yet have this handoff.

Normal detached launch reserves stdout for the private `BCODE_READY_V1\n`
notification, opted into by `BCODE_DAEMON_READY_STDOUT=v1`. Logs remain on stderr.
The launcher reads exactly one bounded token, races child exit and a startup
deadline, then performs the existing verified handshake. Unknown tokens, EOF,
and failed verification fail closed. Notification is not identity evidence.
A departed launcher does not stop the daemon. Concurrent waiters and explicit
in-process startup still use bounded probing; this is not yet a fully event-driven
multi-client readiness protocol.

A successful verified `Hello` is full application readiness. Lifecycle readiness performs that exact handshake and validates artifact identity, protocol, build fingerprint, storage writer epoch, and session event schema without hashing executable bytes. The server initializes configuration, plugins, session services, application state, and ownership behavior before accepting that handshake. No partial-ready protocol is currently justified by measurements.

Lifecycle must preserve a responsive foreign endpoint and report incompatibility rather than deleting it. Endpoint and record cleanup is permitted only with positive stale evidence.

The startup lock coordinates automatic starts; `bcode server run` does not take it. What keeps two
daemons from serving one scope is the lock of the socket. On Unix, a daemon holds an advisory lock
on `<socket>.lock`, beside its socket, from before it binds until it stops listening, and the
kernel releases it with the process. Whoever replaces or deletes a daemon's socket takes that lock
first and then also finds that nobody answers. A refused connection alone proves nothing: macOS
refuses one when the queue of a living daemon is full. So of several daemons starting at once after
a crash one gets the endpoint and the others exit, and the socket of a suspended daemon stays. A
start waits for the lock for two seconds at most, no look at a socket blocks, and the sockets of
other builds are not affected. Daemons built before this lock are recognized only by their answer, and
so is one whose lock file was deleted, for example by a cleaner of temporary files.

### Daemon connection resilience

A daemon keeps its startup lock for its whole life, so a daemon that lives on without
serving blocks every client of its build: each waits out the startup budget and fails
with a coordination timeout. The daemon therefore never lingers on its clients:

* A connection whose client is gone does not outlive it in a handshake: `Hello` and
  `Ping`, like status reads and long polls, are cancelled when the client disconnects
  or the daemon stops. A daemon that stalls answering handshakes would otherwise keep one
  connection per client retry until it runs out of file descriptors.
* A failed `accept` that concerns one connection or a momentary shortage (descriptor or
  buffer exhaustion, an aborted connection) is retried with bounded backoff; it does not
  close the listener.
* Shutdown waits a bounded grace period for client connections to finish, then stops the
  rest and continues its cleanup, so the daemon exits and releases its startup lock.

When a client's startup coordination times out on a lock whose owner is a verified live
process, the error names that process, so a stuck daemon can be identified and stopped.

### In-process hosts

A process may register one in-process daemon host
(`register_in_process_daemon_host`). Every daemon start in that process, including a client's
automatic start, then runs the host's start callback under the same startup lock, stale
endpoint cleanup and verified readiness instead of materializing an image and spawning a child.
The callback serves the endpoint (`bcode_server::run_in_process`) and returns without waiting.
Such a daemon publishes no lifecycle record and advertises no process id, so record-driven stop
paths never signal the host process; it leaves termination signals to the host and stops on
host cancellation, an IPC stop request, or (when the host enables it) idleness.

## Timeouts and errors

Connection, startup, and application-request deadlines are separate client settings.
The startup allowance is one absolute caller budget: waiting for the client gate,
connection preflight, cross-process coordination, notification, and verified Hello
consume the same allowance. Phases do not renew it. Exhaustion ends the caller's
wait, not the independently owned child's execution; a later caller reconciles the
existing attempt under its inherited startup lock rather than replaying spawn.
Paused-clock and phase-gated tests establish those ordering and cancellation rules;
real-process watchdogs bound hangs rather than certify startup performance.
Startup errors preserve child exit, lifecycle, coordination timeout, log path, and
recent-log context. Frontends may present those errors differently but do not
replace them with alternate process ownership.

### Quiescence and idle-only stop

Versioned quiescence observations carry exact instance/artifact/state identity,
admission generation, and typed blocker counts. Observation does not reserve idle
state. The host subscribes before sampling, and idle-only stop reserves admission
before checking asynchronous blockers. New work is excluded until commit or rollback;
a failed acknowledgment drops the reservation. A successful acknowledgment is sent
before commit. Stale instance, generation, or unsupported observations fail closed.

Clients retain one verified, non-reconnecting control connection through observation
and stop. Eval restart requires a matching stop receipt and independently observed
release of that instance's durable execution-authority witness. Endpoint disappearance,
PID reuse, cancellation acknowledgment, and terminal turn delivery are not release
proof. Execution-authority release is explicitly not operating-system process-death
proof. Lifetime observation currently uses bounded nonblocking checks with a yielding
polling policy, not a gapless cross-process notification stream. Missing/unverifiable
witnesses remain unverified. Cleanup records primary failures and last observed
blockers separately; one absolute budget covers cancellation, quiescence, and stop.

## Session persistence boundary

Artifact-specific daemon routing does not create artifact-specific canonical session history. All artifacts use the canonical session root. Session leases include daemon compatibility and instance metadata and prevent conflicting runtime ownership across artifact versions. Historical daemon records remain conservative control evidence.

Snapshots, event envelopes, and bounded reconnect checkpoints are state transfer only. They are not described as durable resume unless retention, acknowledgement, replay, and conflict behavior are defined by the relevant transport contract.

## Transition behavior

Records without the process's exact artifact identity are never contacted, including for liveness probes. Process evidence may prove termination; otherwise foreign ownership remains unverifiable. Maintenance commands do not launch a historical executable to control its daemon. Use a separately started matching Bcode process for that operation. Identity-mismatched or unverifiable records are preserved and refused rather than guessed.

## Performance boundary

The first verified connection hashes the retained bootstrap executable unless the digest cache holds that digest for exactly these settled bytes; subsequent identity checks reuse that process-pinned digest. Explicit targets (`DaemonTarget`) probe an executable's identity once per process and digest; every use still verifies its bytes and the live handshake. Launches verify the immutable image, and foreign registry targets are rejected before transport access. Historical startup performance budgets must be remeasured for these stronger integrity checks.

## Packaged helpers

Mermaid rendering is pure Rust (`bmux_mermaid`), linked into the binary; there is no renderer executable, guest module or JavaScript bundle to discover, snapshot or initialize.
