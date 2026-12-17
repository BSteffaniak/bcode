# Daemon startup performance baseline

Measured on 2026-07-31 from the `bcode/daemon-client-compatibility` worktree with the isolated daemon-startup harness.

## Endpoint and startup-fence scope

Default Unix socket discovery uses `/tmp` with a bounded basename scoped to user,
artifact identity, and resolved runtime scope (state root plus config directory).
It does not depend on `TMPDIR`:
clients using different temporary directories must reach the same matching daemon.
Explicit socket overrides retain their existing selection rules.

Startup lock and registry filenames include both artifact namespace and runtime
scope, so different config directories sharing a state root can coexist without
contending for a lock or overwriting each other's records. Historical unscoped
registry filenames remain readable; new records use scoped filenames.

The detached daemon retains the inherited startup lock for its lifetime. A
contending launcher probes the matching endpoint rather than replacing that daemon.
An endpoint mismatch can therefore surface as a startup coordination timeout;
removing the lock is not a recovery mechanism. Changing the default endpoint applies
to newly built artifact identities and does not relocate other artifacts' daemons.

For isolated experiments, pin both `BCODE_STATE_DIR` and
`BCODE_SESSION_STORE_DIR`, as an inherited session-store override can otherwise
select a different canonical session root despite an explicit state-root flag.

## Connection tracing

Set `BCODE_STARTUP_TRACE=1` to enable client connection and daemon startup debug
traces (unless `BCODE_LOG` or `RUST_LOG` supplies an explicit filter). Client
`daemon_connection` spans record total microseconds, whether daemon acquisition
was required, and success. Events distinguish local transport connection,
verified connection attempts (including timeout), successful identity handshake,
and the in-process startup gate. Lifecycle events record cross-process lock
acquisition and waiting for another launcher to supply a ready daemon.

These events deliberately omit runtime context, client-supplied names, and raw
errors. They are diagnostic traces, not persisted session content or new metrics.
Acquisition-required does not mean this client spawned a daemon: another client
may win coordination. A timed-out verified attempt without a completed transport
event identifies transport delay; a completed transport without a verified
handshake identifies handshake delay or rejection. Cancellation may leave a span
without a completion event.

This instrumentation does not change application readiness semantics. Detached
launch now waits for a versioned child notification followed by a verified
handshake; concurrent waiters and explicit in-process startup still probe. The
server still waits for application initialization before accepting clients. These
traces do not yet provide cross-process trace correlation or capability readiness.

## September 10 diagnostic sample

A three-sample release run with 16 concurrent clients, after correcting the
harness's forced-stop confirmation and inherited session/config environment,
measured warm handshake p95 **0.920 ms**, cached cold p95 **354.753 ms**, first cold
p95 **1,246.456 ms**, and concurrent cold wall time **1,308.538 ms**. This is a small
diagnostic sample, not a statistically established regression baseline or evidence
that the reported five-second interactive delay is resolved. It predates the
append-only log and launch-correlation changes in this update.

The first-start trace attributes about 71 ms to server initialization, compared
with about 980 ms from spawn to readiness notification. Most of that sample's
post-spawn delay therefore precedes the server initialization timer; moving
capability initialization alone would not explain or remove it. Process-entry,
loader, and CLI initialization timing remain to be separated.

The harness now explicitly isolates the session root and config directory and
removes inherited endpoint and inline-config overrides. Earlier runs with those
overrides inherited must not be used as isolated measurements.

## Installed-Bcode client launch

Frontends built separately from Bcode (`bcode-atlas`, `bcode-review`, the feedback CLI)
attach through `BcodeClient::for_installed_bcode` / `for_bcode_executable`, which run
`DaemonTarget::verify`: hash the selected executable, ask it for its identity with
`bcode artifact-id`, check its bytes again, select the daemon record and verify the live
`Hello`. Every later connection rechecks the executable's bytes and the live status.

Measured 2026-12-17 on Linux (ext4, load average 12-25) with a 4.8 GB debug `bcode`
(`--features distribution`) and debug `bcode-atlas`, isolated state, `strace -f` for
process and socket timings and `BCODE_STARTUP_TRACE=1` lifecycle traces:

| Launch | Before | After |
| --- | ---: | ---: |
| Daemon running | failed after 15.2 s: three `artifact-id` probes, each killed at its 5 s deadline while hashing 4.8 GB | 130 ms to verified `Hello` (64 ms probe, no hashing); first frame 3.1-3.3 s, of which ~3 s is the daemon creating the new session |
| No daemon, fresh state | failed after 20.4 s (client hash 5.1 s, then three timed-out probes) | 37 s at load 25: one source hash, one copy, one image hash; daemon bootstrap reuses the image digest (0.4 ms) |
| `server start`, image published | 7.3 s | about 1 s (daemon start-up only) |

Root causes:

* The `artifact-id` probe resolved a raw build's identity by hashing its whole executable,
  with no reuse, on every verification. Debug executables are gigabytes, so the probe
  missed its 5 s deadline under load and Atlas's three identity attempts all failed.
* The executable digest cache could not help the probe: the probe resolved its state
  directory without the caller's `--state-root`, and failed verifications were retried
  from scratch.
* Every verification and every pooled connection rehashed through the cache (a stat and a
  file read each) and probed again; Atlas's start poll repeated the whole verification.
* First publication hashed the image twice (while copying, then when pinning it), because
  the image's status-change time moves on rename, and the daemon hashed it a third time.

Design:

* **Digest reuse** (`bcode_daemon_lifecycle` `digest_cache`). A digest is reused, from a
  per-process memo and from `<state>/executable-digests/`, only for the same device, inode,
  size, and nanosecond modification and status-change times, and only when the file had
  *settled*: its last change precedes the observation taken before hashing by more than
  the file system's timestamp granularity (100 ms with sub-second timestamps, 2 s
  otherwise). Any later write, truncation, `chmod` or rename stamps a status-change time
  after that observation, and owners cannot set status-change times back, so a recorded
  key cannot describe different bytes unless the system clock moves backwards. Keys must
  be identical before and after hashing, so bytes that change mid-hash are never recorded.
  Unsettled files, mismatches, unreadable or malformed entries, and entries of an older
  format (which did not require settled files) are hashed. Files of 256 MiB or more that
  will settle within 100 ms wait for it rather than being hashed without a reusable key.
  The cache can only skip a hash; it never accepts anything a hash would reject.
* **Probe reuse.** `bcode artifact-id` resolves identity through the lifecycle bootstrap,
  so it reuses the digest of its own exact bytes. `DaemonTarget::verify` runs the probe
  with `BCODE_STATE_DIR` set to the location being verified, the directory where it has
  just verified the digest, and remembers the answer per SHA-256 for the rest of the
  process: an executable's identity is a function of its bytes (an embedded producer ID,
  or a raw build's own digest). The bytes are still verified before every use, and the
  live handshake must still report the same artifact and digest.
* **Publication.** The image is copied (kernel-side where available) without hashing,
  renamed into place, and then hashed once as published, before metadata makes it usable.
  That digest is reusable, so neither the pin nor the daemon's own bootstrap hashes it
  again. Existing valid images are reused without copying.
* Atlas starts the daemon with the state root in the environment as well as `--state-root`,
  because the CLI's executable bootstrap runs before it parses arguments.

Regression coverage counts work rather than time: a lifecycle test verifies and uses an
explicit target three times, then requires exactly one identity probe and one executable
hash in the process, and a fresh hash (but no new probe) after the file changes.

Follow-up findings (same host and builds):

* **Every non-daemon CLI command hashed its executable.** Tracing initialization opened the
  daemon log, whose name includes the artifact identity, before the executable bootstrap had
  resolved it, so a raw build hashed itself without digest reuse. The CLI now bootstraps
  first. `bcode server status` against a running debug daemon fell from 3.3-6.0 s to
  0.12-0.19 s; `server start` launched by Atlas no longer hashes its executable.
* **New sessions were fsync-bound, not debug-bound.** Creating a session database applied
  each schema migration as its own commit, with tracking-row updates: about 240 WAL flushes
  at ~9 ms each, ~2.3 s of a ~2.9 s `create_session`, independent of build profile. A new
  database now applies its migrations in one transaction (all or none), so
  `create_session` takes ~0.4 s and a warm Atlas launch reaches its first frame in
  0.8-0.95 s, down from 2.8-3.3 s. A release build pays the same flushes, so the saving is not
  specific to debug builds (estimated from the flush count; not measured in release).
* **A brand-new state directory** used to hash the executable in the client, the probe and
  the launcher. The installed-Bcode client now creates the state root (as it already did the
  configuration directory) before verifying the executable, so its digest is recorded where
  the probe and the start command look. A first launch now hashes the source once and the
  published image once.

## Environment

* Host: macOS Darwin 25.5.0, Apple arm64.
* Profile: Cargo `release` with the `distribution` feature set.
* Current artifact size: 101,639,600 bytes.
* Current full sample set: 20 serial samples; 16 clients for concurrent cold startup.
* Isolation: every cold sample used a fresh `BCODE_STATE_DIR`, `TMPDIR`, `BCODE_SOCKET`, and config. No invoking daemon variables were inherited.
* Command: `BCODE_STARTUP_TRACE=1 BCODE_DAEMON_PERF_SAMPLES=20 BCODE_DAEMON_PERF_CONCURRENT_CLIENTS=16 scripts/measure-daemon-startup.sh`.

Generated JSON reports and raw samples are written under `target/daemon-startup-performance/` and are intentionally build artifacts rather than committed source.

## Current results

| Scenario | p50 | p95 | Notes |
| --- | ---: | ---: | --- |
| In-process local connect + verified `Hello` | 0.511 ms | 4.319 ms | Measures from an already-constructed client and excludes process launch/config-context assembly. Passes the 5 ms budget. |
| Warm CLI `server status` | 65.184 ms | 89.508 ms | Includes CLI process launch and status request. |
| CLI process baseline (`--version`) | 52.048 ms | 64.683 ms | Warm status p95 overhead is 24.825 ms. Passes the 25 ms budget. |
| Cached cold connect | 252.993 ms | 263.271 ms | Existing verified image. Passes the 500 ms budget. |
| First cold connect | 1.739 s | 3.501 s | Fresh image publication. Does not meet the 1.5 s p95 budget. |
| 16-client concurrent cold wall time | 1.801 s | n/a | One daemon process/record; within first-cold budget plus 500 ms coordination allowance. |

## Current startup stage evidence

The lifecycle and server traces show:

* Copy-on-write clone from the retained exact artifact handle: under 1 ms on APFS.
* SHA-256 verification plus durable image synchronization: about 78 ms for the 101.6 MB image.
* Full server entry through verified `Hello`: about 40 ms.
* The remaining first-cold tail is dominated by launching the newly published 101.6 MB product image on this host; one captured run spent about 1.76 s between child spawn and server entry.

A measured daemon-sidecar experiment did not close this requirement. A 76 MB server-only product binary shared the exact embedded artifact ID and improved a five-sample first-cold median to 0.886 s, but its p95 was 1.648 s. The required 20-sample run measured 1.370 s p50 / 2.585 s p95 and 3.074 s concurrent cold wall time. Direct fresh-clone launch probes remained highly variable, and explicit `codesign --verify --strict` added cost without prewarming execution. The sidecar experiment was removed rather than adding release complexity that did not meet the locked tail budget.

The measured optimizations preserve the architecture boundaries:

* lifecycle readiness now uses the exact verified `Hello` contract rather than `ServerStatus`;
* readiness validates artifact, protocol, build, writer epoch, and event schema without runtime executable hashing;
* cached-image discovery verifies content-addressed metadata and cached bytes without first hashing the source artifact;
* SHA-256 uses the crate's AArch64 acceleration where available;
* first materialization attempts a retained-handle copy-on-write clone on supported macOS/Linux filesystems, synchronizes the clone, and falls back to a plain copy; the image is then hashed once as published, before its metadata is written (see [Installed-Bcode client launch](#installed-bcode-client-launch));
* successful `Hello` remains full readiness—no partial-ready protocol is justified.

## Current session-search release measurements (2026-08-03)

Release-mode validation on macOS arm64 recorded:

* Startup harness, 5 serial samples and 4 concurrent clients:
  * warm verified handshake p50/p95: 0.743/0.939 ms;
  * warm status p50/p95: 58.262/73.993 ms against 49.420/55.447 ms process baseline;
  * cached cold p50/p95: 368.414/384.227 ms;
  * first cold p50/p95: 357.017/396.619 ms;
  * search disabled cold p50/p95: 345.524/426.048 ms;
  * search enabled with empty default provider p50/p95: 332.733/382.439 ms;
  * 4-client concurrent cold wall time: 328.117 ms.
* Tantivy, 25,000 records / 26,811,315 normalized bytes:
  * ingestion 9.387 s (2,663 records/s);
  * index 4,694,193 bytes, 0.175x amplification;
  * query p50/p95/p99 0.713/11.741/27.746 ms;
  * commit p50/p95/p99 84.581/153.853/200.524 ms;
  * reopen 3.176 ms.
* Compressed provider, 25,000 records / 21,088,894 normalized bytes:
  * ingestion 9.081 s;
  * 342,373 compressed bytes, 1.6% ratio;
  * warm query p50/p95/p99 0.184/0.230/0.855 ms;
  * cold query p50/p95/p99 0.422/2.277/2.277 ms;
  * two concurrent scans 0.725 ms.
* Canonical hydration, 1,000-event session, 20 hits, 20 runs: p50/p95/p99
  2.294/23.024/23.024 ms, below the 100 ms p95 budget.
* Incremental ingestion, 16 sessions x 256 events: 198.914 ms total lag, 20,591 events/s,
  32 bounded provider calls.
* Complete real-provider orchestration, 16 sessions and both providers:
  * first complete backfill 2.132 s;
  * unchanged idempotent rerun 4.877 ms;
  * ordinary Tantivy query admitted during backfill 24.058 ms;
  * final provider roots 18,135 Tantivy bytes and 7,088 compressed-provider bytes;
  * `/usr/bin/time -l`: 0.23 s user CPU, 0.62 s system CPU, 99,368,960-byte maximum RSS
    (76,907,192-byte peak footprint).
* Actual-binary cancellation over 120 historical sessions reached terminal cancelled state within
  the one-second observation interval after cancellation request.

Startup remains within the locked warm-handshake, warm-overhead, cached-cold, first-cold, and
concurrent-launch budgets. Provider query, amplification, hydration, cancellation, cooperative-query,
and incremental-ingestion measurements remain within their existing focused budgets. CPU and peak
RSS are recorded for the complete multi-provider orchestration process. Provider-local CPU/RSS are
included in that in-process sample rather than attributed separately.

## Initial budgets

These product budgets remain locked:

* In-process warm connect + verified `Hello`: p95 **<= 5 ms**.
* Warm CLI daemon-backed command overhead above same-artifact `--version`: p95 **<= 25 ms**.
* Cached cold connect, measured from an already-running client process: p95 **<= 500 ms**.
* First cold connect for an approximately 106 MB artifact, measured from an already-running client process: p95 **<= 1.5 s**.
* Concurrent cold launch: exactly one daemon process; all 16 clients complete within the first-cold p95 plus **500 ms** coordination allowance.

The harness blocks on warm-handshake and cached-cold p95. Full CLI totals remain host-sensitive and are normalized against the same binary's process baseline. First-cold remains an open optimization target; it must not be marked complete until its p95 meets budget without weakening exact-image integrity, full readiness, or release architecture.
