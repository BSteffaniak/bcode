# X-ray v1 protocol

This describes source contracts, not a release certification. Provider tests do not
establish broad model, stream, or provider coverage. See [Session X-ray](xray.md) for
current scope and validation requirements.

X-ray is live, session-scoped, read-only diagnostics. Dropping/finalizing an
observer closes capture, never cancels or mutates the observed execution. It is
separate from public frontend events and canonical session trace export.

## Compatibility and identities

The envelope/request boundary is `schema_version: 1`. Reject unknown versions and
unsupported representations instead of guessing an older shape. Unknown domain
names/event names within a supported bounded envelope are preservable diagnostic data,
not new execution instructions. Requests deny unknown fields. Independently versioned
provider projections and recording bundles must be checked at their own boundaries,
not inferred from the envelope version.

An envelope contains:

* `schema_version`, `observation_id`, `sequence`, `timestamp_unix_ms`.
* `event`: `domain`, `name`, `correlation`, `data`, `sensitive`, and optional
  versioned `capture` metadata declaring retained-reference locations (or explicitly
  none). Missing metadata remains legacy opaque data.
* Correlation contains exact `session_id` and optional `turn_id`, `request_id`,
  `tool_call_id`, `run_id`, `activation_id`, `attempt_id`.

Sequences belong to one observation, start at one, and are not canonical session
positions or durable cursors. Ordinary-event sequences are assigned while consuming
bounded global ingress, in processing order. Admission captures exact observation
generations; a later attach cannot receive an earlier queued command. Admission
before expiry permits later delivery, but does not permit new admission after expiry.
Correlation is supplied by owning domains; absence
means unknown, not permission to infer identity from text. Wall timestamps support
joins, not cross-process elapsed-duration arithmetic. Domain elapsed intervals use
monotonic clocks. Neither event content nor diagnostic correlation grants access.

## Bootstrap and authorization

A matching application client can open a temporary one-session endpoint after the
normal artifact/build/state-location handshake and bounded selected-session access
checks. The returned lease contains endpoint metadata and a private credential-file
locator, not a bearer inside a URL. Opening an endpoint is not the ready barrier.
It authorizes the requested session and explicit deep scope; HTTP observation still
performs session-health/read admission. Keep the lease connection for owner-scoped
revocation, and explicitly close it on ordinary exit. Shutdown/unused expiry is a
fallback, not proof that a lost caller already revoked its capability.

An external client may use an explicitly provisioned endpoint and bearer without
daemon IPC or private storage access. Such clients speak the same versioned HTTP
contract; they must not infer subject artifact/state identity from a port number.
The provisioner is responsible for selecting the intended subject. The ordinary
HTTP client accepts literal loopback HTTP origins only, disables redirects and
ambient proxies, and rejects URL credentials/query/fragment/non-root paths.

The HTTP host binds loopback only and requires an exact Host authority. It rejects
query strings, cookies, absolute-form request targets and `Last-Event-ID` rather
than accepting URL credentials or implying replay. Every non-preflight operation
requires one `Authorization: Bearer …` header. The bearer is an independent private
capability, not a provider API key. Public failures are fixed JSON error codes, not
raw provider/OS errors. Transport/listener capacity, body/header sizes and timeouts
are bounded separately from engine queues.

Browser Origins are exact allowlist entries, with no wildcard or `null` grant. Allowed
entries must be HTTP loopback origins; preflight permits only the supported
POST/header use. A bootstrapped endpoint has an empty allowlist unless the caller asks
for one Origin with a positive lifetime, as `bcode session xray --allow-origin
<origin> --origin-lifetime-seconds <seconds>` does. The lifetime is absolute and
expires the whole endpoint, not only browser access. `--browser-handoff` prints the
endpoint and the credential-file path so that the bearer can be provisioned out of
band. There is no configuration-file setting. Do not disable Origin checks or
repurpose provider credentials.

## HTTP operations

All routes below are POSTs with JSON request bodies and bearer authorization.
No query parameters, SSE replay IDs, cookie authentication or execution routes are
supported. Errors use non-success HTTP status and `{"code":"…"}`.

### `/v1/xray/observe`

```json
{"schema_version":1,"session_id":"<canonical-session-id>","deep_capture":false}
```

Successful response is `text/event-stream`. SSE frames use `event: xray` and JSON
envelope `data`; no `id` is emitted. Heartbeat comments are transport activity, not
session progress. A transport failure event is not an envelope/finalization receipt
and must fail evidence closed.

The first envelope is `xray.ready`, sequence 1. Its data advertises:
`schema_version`, effective `deep_capture`, queue capacity, event/payload/retention/
range bounds, and `durable_replay: false`. Verify session, version, observation
identity and effective deep mode before submitting work. Headers alone are not
readiness. Submission itself uses the ordinary application API.

Capture lasts across idle and multiple turns until cutoff/drop. Observations have no
lifetime limit by default. A host can set `max_observation_duration`, which requests a
cutoff when it elapses, and an Origin grant ends the endpoint at its expiry.
Nonblocking producers do not wait for queue capacity, disk, browser or network.
Explicitly propagate originating contexts across spawn/thread boundaries; task-local
inheritance is not assumed.

### Ordering, gaps and omissions

Ordinary envelopes increment sequence by one. `xray.gap` has inclusive
`first_sequence`, `last_sequence`, and `reason`; its envelope sequence is
`first_sequence`. The next expected sequence is `last_sequence + 1`, **not** the gap
envelope sequence plus one. Ready, gap and final controls cannot be crowded out by
the ordinary queue. A missing unannounced sequence is a protocol/incomplete-delivery
error for the HTTP client. The sink can preserve a discontinuous supplied stream,
but counts it as missing evidence rather than silently certifying continuity.

Domain `*_omitted` controls preserve size/encoding/capture exclusions. They are not
successful captures, empty payloads or proof of cancellation. Unknown event names
remain diagnostic content. Queue drops, hub contention losses, evicted payloads,
domain omissions and failed consumer export must remain distinguishable.

### `/v1/xray/finalize`

```json
{"schema_version":1,"observation_id":"<ready-observation-id>"}
```

The response reports the accepted engine cutoff with `observation_id`,
`final_sequence`, `dropped_events`, `hub_contention_drops`, and `evicted_payloads`.
Concurrent/retried cutoff requests coalesce while the observation is registered. A
pending/unavailable response (503 `xray_finalize_pending` or
`xray_finalize_unavailable`) is not permission to assume finalization succeeded.
Continue consuming SSE until the matching `xray.finalized` envelope with the same
identity and final sequence. Internally, engine cutoff can remain `FinalizePending`
while admitted publishers, ingress commands, or global loss reporters settle.
Asynchronous completion resumes that same cutoff; applications bound waiting and must
not cache pending as a terminal failure or report provisional success. Drain queued
events and tail gaps first. EOF before that envelope is incomplete. Retry support does
not promise later replay after registration/retention ends.

`hub_contention_drops` is the legacy wire name for conservative presequence
uncertainty, including global ingress count/byte exhaustion, publication-operation
limits, lifecycle contention, and reported external loss. It is not an exact
selected-session drop count and does not imply a corresponding sequence gap.
Registered global loss reporters fence receipt completion; unrelated hub reporting
can delay cutoff. Reports beginning after that uncertainty boundary need not enter
the frozen receipt. Finalization stops further capture for this
observer, not all observers or session execution. It proves neither provider
termination, receipt publication, canonical settlement, transport delivery nor
successful local recording. Those require their own outcomes.

### `/v1/xray/payload`

```json
{"schema_version":1,"observation_id":"<id>","session_id":"<session>","payload_id":"<id>","offset":0,"length":65536}
```

Only authorized deep observations can export their retained bytes. A typed
reference contains `schema_version`, `payload_id`, `session_id`, `content_type`,
`byte_len`, `sha256`. It is not a filesystem locator. Capture is all-or-nothing,
observation-owned and eviction-bounded. Payload producers reserve a separate bounded
pending count/byte budget and channel permit before copying/hashing, then revalidate
original deep-authorized generations and expiry before publication. The default
global pending limits are 64 captures and 8 MiB; retained-cache limits remain separate.
No reference returns without successful publication to at least one eligible original
target. Consumer-state locking cannot reject capture; transient lifecycle contention
and capacity/progress exhaustion still fail explicitly.

Reads resolve a fixed prior-publication prefix. Unresolved ingress is transient
engine `Busy`, not absent/empty success; asynchronous application reads wait within
their operational deadline and recheck scope, expiry, revocation, and lease membership
before releasing bytes. Cutoff settles payload commands as well as ordinary events.
A range response contains `schema_version`,
`observation_id`, the complete `payload` reference, `offset`, `bytes` (JSON byte
array), and `eof`. Zero requested length, overflow, oversized ranges, foreign/
shallow/missing observations and unavailable/evicted content fail closed. EOF can
be an empty successful range at declared length; it does not upgrade completeness.

The bundled client's full export caps payloads at one MiB, accepts a range size of up
to 64 KiB but requests at most 16 KiB at a time, validates
version/identity/offset/progress/EOF on every response, assembles bounded bytes, and
verifies full length/SHA-256 in both the client and sink. Reference locations are
declared by versioned `event.capture` attachments: each `payload_ref` attachment
supplies a JSON pointer relative to `event.data`. Unsupported versions,
missing/duplicate locations, malformed/foreign/conflicting references fail closed. An
explicit empty attachment list declares inline/control content without references;
absence means legacy opaque data, not an invitation to scan arbitrary JSON or claim
payload completeness. Objects with reference-shaped keys outside declared locations
remain ordinary content. Expected references are registered before fetching so failed
export remains missing in the manifest.

Fetch promptly while consuming events. After the cutoff, retained payloads stay
readable even when the SSE stream has ended. That retention ends when no payload read
has succeeded for `FINALIZED_PAYLOAD_IDLE` (60 seconds; each successful read renews
it), on release, or when the endpoint closes. Closing SSE before the cutoff ends it at
once. Unavailable/oversized captures produce explicit loss/omission, not truncated
success. Never substitute canonical session trace files, reconstruct content from
history or reinterpret unavailable payloads as empty complete data.

### `/v1/xray/release`

```json
{"schema_version":1,"observation_id":"<id>"}
```

Ends payload retention after the last export. It returns 204 once the observation is
gone, 409 `xray_finalize_required` before the cutoff, 404
`xray_observation_unavailable` for an unknown, expired or already released
observation, and 503 `xray_release_pending` when the release is not confirmed in time.

## Transport recovery

The CLI decouples SSE intake from stdout, payload fetches and recording with an
owned exporter child and bounded consumer queue (default 256;
`--consumer-queue-capacity` range 1–4096). Private framed IPC carries initialization
and envelopes; a version, embedded loaded-build digest, and executable metadata
handshake precedes bearer transfer. The bearer never enters argv or environment.
Internal child `Ready` acknowledges initialization/recorder creation, not delivery
of the session's `xray.ready` envelope or successful stdout/recording completion.
Status frames contain typed outcomes, not arbitrary child error text.
The child has an independent client; parent-local invalidation is not propagated
through shared memory. Server authorization/expiry/revocation still governs payload
requests, and the parent retains endpoint ownership through export shutdown.
A nonrenewing drain deadline bounds stalled output/IPC; owned-child kill/reap has
separate bounded waits. Unconfirmed reap remains unresolved failure with no recovery.
Overflow interrupts the recording and reports incomplete evidence; it never stalls
observed execution indefinitely. Optional `--reconnect transport` uses bounded fresh
bootstrap/admission attempts, new readiness/observation IDs and distinct recording
segments. It preserves transport/restart gaps rather than filling them from history.
Recovery does not replay events, reuse sequences as durable cursors, promise gapless
continuity, or upgrade a missing finalization/payload to successful completion.

## Minimal browser authenticated fetch example

This is an illustrative source-level example, not exercised code or a full viewer. It
requires the explicit Origin grant described above; an endpoint bootstrapped without
one rejects it. Obtain `endpoint` and a short-lived scoped `bearer` through trusted
out-of-band provisioning; keep the bearer in memory only. Native `EventSource` cannot
send the required authorization header, so use fetch. No token appears in a URL, local
storage, DOM, log, history or cookie.

```javascript
async function observeXray({ endpoint, bearer, sessionId, deep = false,
                             signal, onEnvelope, onReady }) {
  const origin = new URL(endpoint);
  if (origin.protocol !== "http:" || origin.pathname !== "/" ||
      origin.search || origin.hash || origin.username || origin.password ||
      !["127.0.0.1", "[::1]"].includes(origin.hostname)) {
    throw new Error("Expected provisioned literal loopback origin");
  }
  const headers = { Authorization: `Bearer ${bearer}`,
                    "Content-Type": "application/json" };
  const post = (path, body) => fetch(new URL(path, origin), {
    method: "POST", headers, body: JSON.stringify(body), signal,
    credentials: "omit", cache: "no-store", redirect: "error",
    referrerPolicy: "no-referrer"
  });
  const response = await post("/v1/xray/observe", {
    schema_version: 1, session_id: sessionId, deep_capture: deep
  });
  if (!response.ok || !response.body ||
      !response.headers.get("content-type")?.startsWith("text/event-stream")) {
    throw new Error("Observation unavailable");
  }
  const reader = response.body.getReader();
  const utf8 = new TextDecoder("utf-8", { fatal: true });
  let buffer = "", observationId, next = 1, finalized = false;
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) throw new Error("EOF without finalized envelope");
      buffer += utf8.decode(value, { stream: true });
      if (buffer.length > 2 * 1024 * 1024) throw new Error("SSE bound");
      for (;;) {
        const separator = /\r?\n\r?\n/.exec(buffer);
        if (!separator) break;
        const frame = buffer.slice(0, separator.index);
        buffer = buffer.slice(separator.index + separator[0].length);
        const data = frame.split(/\r?\n/).filter(s => s.startsWith("data:"))
          .map(s => s.slice(5).replace(/^ /, "")).join("\n");
        if (!data) continue; // heartbeat/comment, not progress
        const e = JSON.parse(data);
        if (e.schema_version !== 1 || !e.observation_id ||
            e.event?.correlation?.session_id !== sessionId ||
            (observationId && observationId !== e.observation_id) ||
            !Number.isSafeInteger(e.sequence) || e.sequence !== next) {
          throw new Error("Incompatible or discontinuous stream");
        }
        const control = e.event.domain === "xray";
        if (!observationId) {
          if (!control || e.event.name !== "ready" || e.sequence !== 1 ||
              e.event.data.schema_version !== 1 ||
              e.event.data.deep_capture !== deep || e.event.data.durable_replay !== false) {
            throw new Error("Ready barrier mismatch");
          }
          observationId = e.observation_id;
          // Callback may now submit through a separate ordinary application API.
          // Do not await a whole workload here: that would stall observation.
          onReady({ finalize: async () => {
            const cutoff = await post("/v1/xray/finalize", {
              schema_version: 1, observation_id: observationId
            });
            if (!cutoff.ok) throw new Error("Cutoff unconfirmed");
          }});
        }
        next = e.sequence + 1;
        if (control && e.event.name === "gap") {
          const gap = e.event.data;
          if (gap.first_sequence !== e.sequence ||
              !Number.isSafeInteger(gap.last_sequence) || gap.last_sequence < e.sequence) {
            throw new Error("Invalid gap");
          }
          next = gap.last_sequence + 1; // preserve/display loss, never hide it
        }
        if (control && e.event.name === "finalized") {
          if (e.event.data.observation_id !== observationId ||
              e.event.data.final_sequence !== e.sequence) throw new Error("Invalid cutoff");
          finalized = true;
        }
        onEnvelope(e); // bounded consumer; textContent only if rendering untrusted data
        if (finalized) return e.event.data; // delivery cutoff, NOT task/sink success
      }
    }
  } finally {
    await reader.cancel().catch(() => {}); // observation only; no session cancellation
  }
}
```

The example does not retain payloads, implement storage, reconnect, submit work or
score task success. An AbortSignal closes observation but cannot certify graceful
finalization. Catch its returned promise and any finalize promise; do not log
sensitive response data/errors. A production consumer also needs bounded retained
UI state, payload handling, safe integer/u64 policy, explicit loss indicators and
separate task/evidence outcomes. Browser mixed-content/private-network policy may
impose additional restrictions; no browser bypass is supplied.

## Recording bundles

The bundle contract has its own version, `RECORDING_SCHEMA_VERSION` (2). Version 2
adds `segment`; `inspect_bundle` also accepts version 1, which has none. The
replaceable sink consumes portable envelopes and references, not daemon/private
storage types. Its synchronous methods append envelopes, register expected payloads,
store complete verified payloads, finalize with the received cutoff or explicitly
interrupt. Call it on a consumer/blocking IO task, never from producer
instrumentation.

The filesystem implementation creates a **new absolute absent destination** with
existing non-symlink ancestors; it never appends/resumes/overwrites a prior bundle. On
Unix and Windows, directory-relative no-follow operations confine writes. Unix
directories are created mode 0700 and files mode 0600 (a restrictive umask may remove
bits). Other platforms fail unsupported, not permissive fallback. Paths such as
symlinked temporary roots need an intentionally resolved trusted parent, not a
reader-chosen substitute location.

Layout:

* `events.jsonl`: exact serialized envelopes, one newline each; rolling SHA-256,
  byte length, count and last envelope sequence in the manifest.
* `payloads/<sha256-of-id>-<sha256-of-content>.bin`: verified full payload bytes.
  Untrusted payload IDs never become path components. References map IDs to these
  generated relative names; expected but unavailable bytes have no retained path.
* `manifest.json`: version/identity, sensitive classification, lifecycle, event
  integrity, payload references/paths, missing-sequence and omitted-event counts,
  optional engine finalization and fixed failure code. `segment` is `initial`, or
  `restart_after_gap` with the `previous_observation_id` of a recovered capture.

Manifest publication writes a private temporary file, flushes it, atomically
renames it, and syncs the containing directory. Data/payload files are flushed before
successful close claims. Disk errors poison the recorder; updating a failed manifest
is best effort because a full disk may prevent even that. Drop attempts an interrupted
close. Process death can leave a `recording` manifest, pending manifest or partial
tail: all are incomplete, never auto-repaired. An active manifest can lag the JSONL
prefix; only successful final close claims the declared complete local stream.

Lifecycle is `recording`, `finalized`, `interrupted`, or `failed`. Finalize requires
the matching delivered terminal envelope, not merely the HTTP cutoff response. A
repeated identical final close is idempotent; conflicting/late input is rejected.
`evidence_complete` requires finalized state, an `initial` segment, no sequence
losses/domain omissions, no reported engine/contention drops or evictions, and all
registered payloads stored. It means complete **registered local observation
evidence**, not all-session content, all plugin diagnostics, raw provider equivalence,
or task success.

Default sink bounds are one MiB per serialized envelope/payload, 4096 references, one
GiB event+payload bytes, and four MiB serialized manifest metadata. These are
configurable recording resource policies, not architectural session limits.
`inspect_bundle` in `bcode_xray::recording` verifies a bundle offline under the same
bounds and returns its recorded state unchanged. No database implementation, signature
scheme, automatic maintenance, reconstruction or durable replay protocol is provided.
Other readers must bound input, reject unknown versions, no-follow/confine every
reference open, verify full length/digest before returning bytes, and preserve
explicit incomplete states.

## Outcome separation

Readiness, observed execution outcome, engine cutoff, transport drain, payload export,
local sink close and independent task evaluation are distinct facts. The CLI exposes
JSONL and errors; eval retains a separate evidence receipt with delivery/payload/
continuity scope. A successful task cannot repair lost evidence, and
a perfect recording does not establish task quality. See [eval use](xray.md#eval-use).
