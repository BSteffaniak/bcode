# Session X-ray

X-ray is an opt-in, session-scoped live diagnostic channel. Attach to an idle or
active session, receive readiness, submit work through the ordinary application
API, and keep observing across turns and idle periods. Stopping observation does
not cancel session work. X-ray is neither canonical history nor a durable replay,
repair, steering, or cross-session aggregation facility. The optional
[web inspector](xray-web.md) adapts the same observation contracts into a local
browser UI; it does not change execution semantics.

Ordinary events and sensitive payload captures use separate bounded global channels,
so producers do not acquire observer consumer state. Transient lifecycle contention
and capacity exhaustion can still lose diagnostics; a passing run does not establish
lossless capture or complete provider coverage. See
[validation](#validation-requirements).

### Ordinary-event ingestion and cutoff

Producers capture exact observation-generation targets at admission and publish
without waiting for consumer state or channel capacity. Consumers assign sequences
in publication-processing order, not wall-clock or admission order. Later attaches
do not receive earlier queued commands. Events admitted before expiry remain
eligible for delivery after expiry; new event admission and sensitive-payload
commit enforce their respective scope/deadline checks.

Global ingress rejection occurs before sequence allocation. It contributes
conservative uncertainty to the legacy `hub_contention_drops` field, not an invented
sequence gap. Per-observation delivery-queue overflow remains sequenced and produces
exact gaps. Lifecycle-only registry access can still reject producers, including
payload commit, with truthful uncertainty accounting. Ordinary consumer reads do
not acquire producer admission locks. This is neither a durable channel nor a
guarantee of delivery under arbitrary load.

Engine Rust configuration adds global `ingress_capacity` (default 256),
`max_ingress_bytes` (default 16 MiB serialized content), and `max_inflight_operations`
(default 256). These are host settings, not wire fields. Memory ownership includes
ingress plus existing per-observation delivery queues, bounded admitted-publisher
inputs/target metadata, and retained payloads. Serialized byte limits are not exact
heap measurements.

### Bounded payload publication

Payload preparation reserves global pending count, byte credits, and channel capacity
before copying/hashing. Defaults are `max_pending_payloads = 64` (valid 2 through
1,048,576) and `max_pending_payload_bytes = 8 MiB` (at least `max_payload_bytes`).
Zero-byte captures still consume count. Checked payload ownership includes global
pending bytes plus each observation's retained-cache limit; concurrent authorized
range/export copies and metadata are separate bounded ownership.

Commit revalidates only the original observation generations, exact session/run,
deep scope, CLOSED state, and expiry after preparation. No reference is returned if
no original target remains eligible or publication fails. A successful reference
means bytes are owned by bounded host ingress or cache, not a promise to reconstruct
them later. Pending credits remain charged until cache transfer or rejection.
Payloads admitted before expiry can drain afterward; later attachments do not inherit
them. Lifetime progress exhaustion fails explicitly before successful publication.

Immediate payload reads pump a finite prior-publication prefix. If that prefix is
unresolved, the engine returns transient `Busy` rather than pretending bytes are
missing or empty. Asynchronous reads preserve their prefix across notifications;
applications impose bounded waiting and recheck authorization/expiry after awaits.
Both event and payload ingress participate in cutoff settlement.

Cutoff closes admission once, then completes only after admitted publications,
queued commands, and registered global uncertainty reporters settle. The Rust engine
can return `FinalizePending`; asynchronous completion resumes the same irreversible
cutoff without holding consumer locks across awaits. Unrelated hub reporters can
delay completion. Applications must enforce bounded waiting and preserve pending
rather than fabricate a receipt or cache pending as permanent failure. Finalized
receipts remain frozen; stopping observation never cancels execution.

See [protocol and browser example](xray-protocol.md),
[frontend contracts](frontend-contracts.md),
[pipeline observability](pipeline-observability.md), and the independent
[retained session trace export](session-trace-export.md) contract.

## Using the CLI

The session command has automatic matching-client bootstrap:

```text
bcode session xray <session-id>
bcode session xray <session-id> --deep --record /absolute/new-private-bundle
bcode session xray <session-id> --duration-seconds 60
```

Use the executable/configuration/state root that targets the subject session.
Bootstrap uses the normal application's artifact/build/state-location handshake and
selected session read boundary. It creates a revocable one-session loopback HTTP
endpoint and private credential file, rather than searching another daemon's private
state. The CLI retains the bootstrap connection and closes its endpoint on ordinary
exit. Server shutdown also releases credentials, as does the daemon when an endpoint
has had no observation for `UNUSED_TIMEOUT` (60 seconds). Bootstrap needs Unix:
private credential files are not available on other platforms.

For an already provisioned authorized endpoint, supply both `--endpoint` and
`--token-file`. The endpoint must be a literal loopback HTTP origin with no path,
query, credentials or fragment. A token file is sensitive, must be a stable private
regular file, and must not be printed or copied into a URL or command-line token
argument. Explicit endpoint mode does not bootstrap or revoke that listener.

A bootstrapped endpoint denies every browser Origin unless `--allow-origin` names one
exact HTTP loopback Origin. That option requires `--origin-lifetime-seconds`, which
expires the whole endpoint, including an active observation, at an absolute deadline.
`--browser-handoff` additionally prints one JSON object on stderr with the endpoint
and the credential-file path, never the bearer itself. Keep the command running: its
exit revokes the endpoint. None of these options can be combined with an explicit
endpoint.

Stdout contains flushed JSONL envelopes only. The initial `xray.ready` is written
before waiting for more events. Wait for it before submitting the workload through
your normal client. Ctrl-C or the duration option requests an observation cutoff; the
CLI drains through `xray.finalized` and finishes any recording. The drain timeout is
separately bounded by `--finalize-timeout-seconds` (default 15 seconds) and capped by
the exporter's 30-second shutdown deadline. Broken stdout, absent finalization,
payload export failure or sink failure is incomplete evidence, never a request to
cancel execution. A bootstrapped observation has no lifetime limit of its own and
stays open while idle, unless an Origin grant expires.

Referenced payloads are exported only with `--record`. Without it, stdout carries the
references but not their bytes.

### Sensitive capture

`--deep` is an explicit sensitive-data decision, not a synonym for attachment. Without
it, producers emit content-free diagnostic facts. Deep serialization is gated by
current observer activity; a stored context does not keep capture enabled after
detachment/cutoff. No observer means no deep retention. Context must be passed
explicitly across task and thread boundaries.

Deep content can contain prompts, reasoning, tool arguments/results, and provider
body projections. Treat stdout, bundles and eval artifacts as sensitive. Producers
exclude known credentials and private configuration, and some projections redact
credential-shaped fields, but this is not a general secret-removal guarantee.
Content can itself contain secrets. Captured projections identify exclusions or
lossy redaction and must not be described as exact raw wire exchanges.

## Architecture and trust boundaries

Portable versioned envelopes live in a lightweight model leaf. The engine owns
transient observation queues, retention bounds and sequence allocation. Domain
owners supply event meaning, explicit correlation and safe diagnostic projections.
The runtime does not gain execution authority from diagnostic data.

The server authorizes exact session scope and sensitive access, performs bounded
current session-health/read admission, then attaches to its existing instrumentation
hub. It does not replay canonical event history to fill a missing capture. HTTP is
a read-only adaptation of that application boundary. Session mutation
continues through normal application APIs, not X-ray routes.

Provider wire details stay provider-owned, separate from public frontend events. The
plugin host carries the caller's capture context across executor dispatch, so a plugin
linked into the Bcode executable records under the correlation that the host chose. No
plugin interface carries capture into a separately loaded native library: such a
library links its own copy of the engine and its diagnostics reach no observer. Its
turns still show the host's own runtime and session diagnostics.

The recording interface is a consumer-side sink, independent of daemon persistence; it
can be replaced without changing producers or the public stream. Its filesystem
implementation is described in the [protocol](xray-protocol.md#recording-bundles).
Synchronous file IO stays on the consumer side, never instrumentation producer paths.
The CLI exporter runs in a directly owned child of the current executable; its private
entry is handled before ordinary runtime/configuration/plugin startup. The parent owns
SSE intake, cutoff, and the endpoint lease; the child owns stdout, recording, and
bounded payload export. Initialization duplicates the endpoint bearer over framed
private stdin IPC after a version, embedded build-digest, and file-identity handshake,
never through argv or environment. The root private entry receives its embedded build
information before runtime construction; the parent checks the child's loaded build
digest before transferring the bearer. The child environment is cleared. Its client
does not share the parent's in-memory revocation flags: server scope/expiry/revocation
and owned-child termination remain the enforcement boundaries. Internal exporter
`Ready` means initialization and recorder creation succeeded; it is not the session's
`xray.ready` envelope, flushed stdout, or evidence completion.

The consumer queue defaults to 256 envelopes, configurable with
`--consumer-queue-capacity` from 1 through 4096. IPC has bounded frames and typed,
secret-free status messages. Slow output cannot block observed execution;
sustained consumer overflow interrupts capture and preserves incomplete evidence.
Exporter shutdown starts a nonrenewing 30-second drain deadline, followed by bounded
owned-child termination/reaping (up to two five-second wait windows). Startup has
a separate 30-second bound. Final recording success requires matching terminal
input, successful child processing, and successful process exit—not merely delivery
to IPC. Unconfirmed reap is an unresolved local failure and forbids recovery.

`--reconnect transport` opts into bounded fresh admission after transport loss
(automatic-bootstrap mode only, and not with `--browser-handoff`). Each segment gets
new readiness and an observation identity; recording preserves interrupted segments
and explicit gaps. The first segment is recorded at the `--record` path and later ones
next to it as `<name>.segment-<N>`. `--reconnect-retries` limits the additional
attempts of the whole command and `--reconnect-delay-ms` sets the delay between them.
This is gapful recovery, not replay, a durable resume cursor, or a guarantee that
missing events/payloads can be recovered.

## Source coverage and unsupported scope

This matrix describes contract boundaries rather than a second symbol inventory. Rows
describe implemented contracts, not a claim that every path is covered by a test.
First-call request/stream evidence is limited to the exercised model, provider,
transport, and fixture. Only explicitly declared typed references establish expected
payload exports; neither reference-shaped opaque JSON nor successful event counts
prove complete bytes, all stream variants, subsequent calls, or future providers.

| Area | Implemented source behavior | Limits / unsupported claims |
| --- | --- | --- |
| Observation lifecycle | Idle attach, ready barrier, multi-turn observation, explicit cutoff, gaps and final receipt | No replay, resume cursor or reconstruction; EOF alone is incomplete |
| Local access | Matching-client one-session bootstrap; bearer-authenticated loopback HTTP/SSE; bounded admission | No remote binding; browser Origins denied unless `--allow-origin` grants one for a limited time; no configuration-file setting; bootstrap is Unix only |
| Session/runtime | Live projected session and provider lifecycle/output, submission and turn correlation | Not a lossless event-log/frontend reducer; deep text projections may be lossy |
| Context/compaction | Final normalized assembly/content, selection/lineage and compaction observations; bounded inline/payload capture | Explicit exclusions include provider extensions and image source paths; not proof of raw provider delivery or quality |
| Providers | Provider-owned request/body/stream projections in bundled OpenAI-compatible, Bedrock, JEV, auth-broker and fake integrations; normalized runtime lifecycle/usage | Provider-specific limits/redaction apply; no headers/auth/config export, byte-exact HTTP transcript or complete adapter parity claim |
| Native plugins | Capture context follows a call into plugins linked into the executable | Separately loaded native libraries have no capture channel, so their own events and payloads are absent and not reported as loss |
| Tools/interactions | Dispatch, authorization/exchange waits, outcomes, cancellation and unfinished boundary observations | Cancellation request does not prove rollback or absence of effects; content remains explicitly deep |
| Payloads | Observation-owned bounded references, authorized ranged export, consumer full-length/digest verification | Eviction/unavailable bytes remain missing; no private storage path fallback; readable only while the observation retains them |
| Recording | Replaceable sink; JSONL + payload bundle; private files, integrity coordinates, atomic lifecycle manifest; library function and web inspector that read a bundle offline | Unix and Windows only; no database sink, automatic repair/resume or CLI command that verifies a bundle |
| Eval | Readiness before submission, segmented task capture and separate evidence receipts | Task outcome is independent; only the root session of a task is observed, not its child sessions; payload completeness fails closed on missing or interrupted evidence |

## Eval use

The eval run command accepts `--xray` for automatic exact-daemon bootstrap and
`--xray-deep` for sensitive capture. An explicit `--xray-endpoint` must be paired
with `--xray-token-file`; endpoint selection must target the actual subject daemon.
Programmatic eval capture is request-scoped rather than declarative configuration
or ambient global capture. No provider credential/config contents are stored in
capture configuration artifacts.

Each captured execution session gets an `xray` bundle and an `xray-evidence.json`
receipt under its eval output directory, plus `xray-segments.json` with the receipt of
every segment. Receipts distinguish readiness, delivery, payload retention, continuity
and aggregate evidence status from the ordinary task outcome. An attach/export/flush
failure must not become a passing evidence result, nor overwrite the task's score/exit
status. Eval observes the session it created for the task; child sessions would need
their own observations. Diagnostic approval is not permission to execute work.

A follow-up that restarts the daemon ends the first observation and starts a fresh
one, recorded in an `xray-segment-<number>` directory. The receipt then has the status
`daemon_restart_gap` and never claims complete evidence, even when the task passed.

Without an explicit endpoint, eval bootstraps through the same application client that
runs the task, and the server refuses a client that has not completed the matching
artifact/build/state-location handshake. An explicit endpoint remains the caller's
responsibility to bind to the intended subject; bearer access is not proof of model
selection, exact provider delivery, task success or whole-run coverage.

## Validation requirements

Required validation is not a list of completed checks. For a final source revision,
run workspace check, strict all-target Clippy, architecture validation and relevant
engine, client/controller, CLI, provider, server and eval tests under
[AGENTS.md](../AGENTS.md). Run the offline `scripts/check-xray-e2e.sh` with the
`bcode` executable, the `xray_end_to_end` test of the server and the fake-provider
library of the same revision, each followed by its SHA-256. Build `bcode` with the
features `app`, `static-bundled-fake-provider-plugin`,
`static-bundled-filesystem-plugin` and `static-bundled-default-agents-plugin`;
`scripts/package-plugin-fixtures.py --fixture fake-provider-backend` packages the
library. The script runs that test only, not the unit tests. Changes to host cache
planning or eval cache paths also require `scripts/check-prompt-cache-eval.sh`. Retain failures
and distinguish source, artifact identity, command success, task outcome and evidence
completeness. No live-provider quality or complete coverage follows from offline
fake-provider success.

## Known integration/security limits

* Browser access requires an exact Origin grant. Automatic bootstrap uses an empty
  Origin allowlist unless the caller passes `--allow-origin` with a lifetime.
* Finalization certifies an engine delivery cutoff, not transport delivery, disk flush,
  provider cleanup, canonical settlement or task success. Close all consumer layers.
* A plugin loaded from a separate native library records no diagnostics of its own,
  and nothing in the stream marks their absence. Conservative loss counters are not
  inventories of lost events, and absence of sequence gaps cannot certify plugin
  coverage.
* Capture declarations identify reference locations explicitly. Empty declarations
  mean inline/control data with no references; missing declarations remain legacy
  opaque data and cannot establish payload completeness. Arbitrary nested objects
  are not scanned or trusted merely because they look like references.
* Payload export and disk writes consume observer time. Fetch references while the
  observation retains them. After the cutoff they stay readable until no payload read
  succeeds for `FINALIZED_PAYLOAD_IDLE` (60 seconds), the client releases the
  observation, or the endpoint closes.
* Bundle digests are corruption coordinates, not signatures. `inspect_bundle` in
  `bcode_xray::recording` verifies a bundle offline: it rejects unknown versions,
  opens references confined and without following links, checks full length and
  digest, and returns unfinished states unchanged. It does not repair a bundle.

These are concrete scope limits, not reasons to read canonical/private storage,
implicitly enable deep capture or broaden authorization.
