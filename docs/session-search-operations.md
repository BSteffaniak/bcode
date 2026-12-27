# Session Search Operations

Bcode session search is an optional derived capability. Canonical session history remains owned by
the daemon and remains available through `session list`, `session history`, `session around`,
`session inspect`, and explicit `session export` when every search provider is absent or disabled.
Never open `catalog.db`, `session.db`, WAL files, provider checkpoint files, or provider indexes to
investigate a session.

## Interpret no-results narrowly

Human search output says in its first line whether the answer is final:

* `No match. All indexed content in scope was searched.` is a real answer for the content it lists.
* `No match yet. 128 of 300 parts read.` means that the search is not finished. Go on as printed, or
  add `--all`.
* `No match in what was searched, but not everything was searched.` means that something was left out.
  The lines below name it: tool output that needs `--deep`, sessions that are not in the search index
  yet, an index that an earlier release wrote, or a provider that did not answer.

`coverage_complete` in JSON is true only when nothing in scope was left out. It covers the content that
enabled providers index: message-only defaults do not search reasoning, for example, and the output
names what is not in the index. `pending_sessions = 0` does not prove that all historical sessions have
been indexed, because historical ingestion is explicit.

For a known session, use bounded `session history`, `session around`, or `session inspect` to verify
canonical evidence. Compare `session list --all-directories --json` with per-session coverage in
`session search-status --json` when investigating catalog gaps. Treat missing coverage as unknown,
not proof that the session is empty. Do not repair or backfill implicitly to answer a read request;
use the explicit maintenance workflow below when authorized.

## Compatibility inventory and canonical migration

Inspect compatibility without mutating canonical sessions:

```sh
bcode session migrate-inventory --json
bcode session migrate-inventory --session <session-id> --after-timestamp-ms <ms>
```

The inventory categorizes ready, migration-required, owner-blocked, temporarily locked,
repair-required, format-incompatible, and missing sessions with bounded counts and capped examples.
`bcode session doctor --scan --json` reports the same actionable categories alongside its
non-mutating repair reports; its JSON is stdout-only and is safe to pipe to `jq` or a consumer that
closes early. Use the reported action: retry transient ownership/locks, repair damaged storage
explicitly, or upgrade Bcode for future formats. Inventory and doctor never migrate or backfill
search.

Start confirmed canonical migration for all eligible sessions, or add `--session`/timestamp filters:

```sh
bcode session migrate-start \
  --confirm migrate-supported-sessions \
  --foreground
```

For detached operation handling:

```sh
bcode session migrate-start --confirm migrate-supported-sessions --json
bcode session migrate-status <operation-id> --json
bcode session migrate-wait <operation-id> --after-revision <revision> --json
bcode session migrate-cancel <operation-id> --json
```

Migration performs a verified per-session backup before canonical mutation and reuses the normal
migration receipt and strict validation path. Completed sessions remain current on repeated
invocation. Cancellation takes effect between sessions; it does not undo a completed transactional
migration. Aggregate operation IDs and revisions are transient daemon-local notifications, not
reconnect-safe or durable resume tokens. After daemon restart, explicitly invoke inventory or
migration again; durable current classification and receipts identify remaining work.

Canonical migration and search backfill are separate operations. Migration never invokes providers,
and backfill never changes canonical history.

## Historical backfill recovery

Complete backfill traverses all selected bounded catalog pages and automatically continues after
ordinary slice deadlines. `needs_attention` means coordination completed but one or more sessions or
providers remain blocked/incomplete; inspect categorized issue samples, address their action, and
explicitly invoke backfill again. Provider checkpoints make re-invocation idempotent. A daemon
restart discards aggregate backfill operation state, so old operation IDs cannot be resumed; start a
new backfill and let canonical tails/checkpoints reconstruct remaining work.

Typical actions:

* migration required: run compatibility inventory, then confirmed canonical migration;
* owner blocked or temporarily locked: release/stop the owner, wait, and retry;
* quota exceeded: adjust provider-owned quota/storage policy, then retry;
* corrupt provider state: purge/rebuild only that provider, then backfill;
* repair required or format incompatible: use canonical diagnosis/repair or upgrade Bcode; never
  repair canonical history from a derived index.

## Enablement and storage

Global search execution and ingestion are controlled independently of plugin selection:

```toml
[session_search]
enabled = true
```

Set `enabled = false` to suppress provider inventory, queries, maintenance, dirty-session scheduling,
and ingestion-worker startup while preserving canonical investigation commands. Disabling search or
a provider does not delete retained derived data.

The standard distribution enables both bundled local providers by default. Their disposable state
roots are host-managed beneath the artifact-isolated Bcode state directory, so local search requires
no plugin selection or `storage_root` setting. Tantivy indexes ordinary transcript content. The
compressed provider separately copies eligible high-volume shell/tool output into quota-bounded
derived state for explicit deep queries. Disable either provider independently when that retained
coverage is not wanted:

```toml
[plugins]
disabled = ["bcode.compressed-session-search"]
```

Disabling compressed search stops its ingestion and query I/O without deleting retained derived
state; explicit deep query intent is still required even while the provider is enabled.

Plugin settings remain provider-owned overrides. An explicit `storage_root` replaces the host-managed
root and is not automatically retired with stale daemon artifacts:

```toml
[plugins.config."bcode.tantivy-session-search"]
storage_root = "/absolute/path/to/bcode-derived/session-search/tantivy"
quota_bytes = 2147483648
writer_memory_bytes = 33554432
sensitive_content = ["assistant_reasoning"]
```

Host-managed roots live under
`<bcode-state>/derived/plugins/<daemon-artifact-namespace>/<plugin-id>/`. They are separate from
canonical sessions. Conservative daemon lifecycle cleanup removes a namespace root only after the
matching daemon record is positively classified stale; malformed identities, ambiguous records, and
symlink namespace boundaries fail closed. Explicitly configured provider roots are outside this
cleanup policy.

`storage_root` must be an absolute, confined, non-root directory. Do not place it inside a canonical
session directory. The provider stores only disposable derived state under that root. It refuses a
directory that holds other files, except those that macOS adds to any directory, and purge and
rebuild then delete nothing. Its default quota is 2 GiB and its default writer cache is 32 MiB;
writer memory below 15 MiB is rejected. Changing quota or content policy makes retained state
incompatible until explicit rebuild.

The default content policy includes session titles, user/assistant/system messages, shell command
text, tool errors, and compaction summaries. Reasoning, shell output, tool arguments, successful tool
output, permissions, runtime diagnostics, trace metadata, and artifact metadata require explicit
provider allowlisting. Enabling a sensitive category copies bounded normalized text into provider
storage until purge.

## Investigation and query workflows

List canonical sessions and inspect bounded canonical events:

```sh
bcode session list --json
bcode session history SESSION_ID --limit 100 --json
bcode session around SESSION_ID SEQUENCE --before 20 --after 20 --json
bcode session inspect SESSION_ID failed-tool-calls --limit 50 --json
```

Search transcript terms or an exact phrase:

```sh
bcode session search 'database locked' --json --hydrate
bcode session search 'permission denied' --match phrase --content tool-error --json
```

Search for errors of failed tools, or restrict by working directory or canonical timestamp:

```sh
bcode session search 'exit status' --tool-status failed --json
bcode session search 'exit status' --tool shell.run --tool-status failed --deep --json
bcode session search 'migration' --working-directory /workspace/project \
  --after-timestamp-ms 1767225600000 --before-timestamp-ms 1769817600000 --json
```

A tool status is `completed`, `failed` or `cancelled`. Tool errors and output carry it, and a shell
command does not, because it is recorded before its result. Only shell output has both a tool name
and a status, so a search by both needs `--deep`. A filter that no searched content can answer, such
as `--model` without indexed trace metadata, is refused with the content that it needs. The
transcript index leaves out words of 256 or more bytes and refuses to search for them. Sessions
indexed by an earlier release also lack the words from 40 bytes on, such as full commit hashes,
until they are indexed again.

Sensitive content must be both provider-allowlisted and explicitly targeted. The shared planner
rejects `shell_output` and `tool_output` in ordinary mode, so those categories always require
`--deep`.

```sh
bcode session search 'credential refresh' --content assistant-reasoning --json
bcode session search 'segmentation fault' --content shell-output --deep --json
```

Use explain-plan before expensive or sensitive queries:

```sh
bcode session search-explain 'segmentation fault' --content shell-output --deep --json
```

Search JSON distinguishes query completion from corpus coverage. Always inspect `outcome`,
`query_complete`, `coverage_complete`, provider reports, failures, exclusions, and hydration outcome.
The outcome `no_results` is reported only for a complete search. `incomplete_query` and
`incomplete_coverage` are not proof that the text is absent.

A deep search reads a long history in bounded steps. One command takes one step and prints how to go
on; `--all` takes every step, prints hits as they are found, and can be stopped with Ctrl-C:

```sh
bcode session search 'segmentation fault' --deep --all
bcode session search 'segmentation fault' --deep --cursor 'CURSOR'
```

Repeat the same query, filters, and match mode with `--cursor`; a cursor of another search is refused.
`--limit` and `--deadline-ms` may change between the commands.
In JSON the cursors are in `next_cursors`. The search does not include hits of the commands before it,
so its result is never reported as complete. When the index changed between two steps, the command says
that a match can be missing: search again. The same helps when it says that sessions were not checked
for newer events, because each search checks more of them. A session that is open in another daemon,
such as one of another Bcode build, cannot be checked until it is closed there. In the TUI, `alt+n` goes on and `esc` stops a running step.

## Status and maintenance

Inspect capabilities, versions, quota, document count, degraded state, and per-session coverage:

```sh
bcode session search-status --json
```

Historical backfill is explicit. With no provider scope, one foreground command traverses bounded
catalog pages for every enabled provider and waits for a terminal aggregate result:

```sh
bcode session search-backfill --json
```

Use `--provider` for a scoped run, and optional session/timestamp filters to restrict the complete
selection:

```sh
bcode session search-backfill --provider bcode.tantivy-session-search \
  --session SESSION_ID --deadline-ms 30000 --json
```

`--deadline-ms` bounds each provider/catalog slice, not the complete operation. The daemon owns cursor
continuation and repeats bounded convergence passes when the catalog changes; callers do not manually
stitch pages. Between slices, cooperative scheduling admits waiting ordinary queries and incremental
ingestion before maintenance continues. Canonical session writes never wait for this provider-work
scheduler. Ctrl-C requests cancellation through the addressable operation before the command exits.
Reissuing the command is idempotent because providers validate deterministic batches against durable
sequence/text checkpoints.

For detached work, start an addressable operation and use its returned operation ID:

```sh
bcode session search-backfill-start --provider bcode.tantivy-session-search \
  --session SESSION_ID --deadline-ms 30000 --json
bcode session search-backfill-status OPERATION_ID --json
bcode session search-backfill-wait OPERATION_ID \
  --after-revision REVISION --timeout-ms 30000 --json
bcode session search-backfill-cancel OPERATION_ID --json
```

Operation revisions and wait notifications are bounded in-process state. They are intentionally lost
when the daemon restarts and do not define reconnect-safe or durable resume. Provider-owned sequence
and text checkpoints are the durable continuation boundary; after restart, issue a new bounded
backfill operation, which resumes from those checkpoints.

A complete operation selects at most 256 sessions per internal catalog page and continues inside the
daemon until every page is exhausted, a slice deadline produces an honest incomplete terminal result,
or cancellation/failure occurs. Users do not pass `next_cursor` for the complete command. The bounded
single-provider page contract retains its stable `next_cursor` for internal coordination and API
compatibility.

Backfill resumes from provider-owned sequence/text checkpoints and reports aggregate selected,
complete, incomplete, failed, and page counts per provider. Reissuing bounded work is checkpoint-safe; it is not a
claim of reconnect-safe or transport-level durable resume. Deadline, incomplete, or failed outcomes
must be inspected before claiming complete coverage.

Rebuild discards provider state and creates an empty compatible index. It does not backfill history:

```sh
bcode session search-rebuild --provider bcode.tantivy-session-search \
  --confirm rebuild-bcode.tantivy-session-search --json
```

Run explicit backfill after a successful rebuild. Purge removes only provider-owned derived data and
does not mutate canonical sessions:

```sh
bcode session search-purge --provider bcode.tantivy-session-search \
  --confirm purge-bcode.tantivy-session-search --json
```

## Recovery guidance

* `disabled` or no provider: use canonical investigation, then enable global search and the selected
  provider if derived search is wanted.
* `stale` or incomplete coverage: run selected/time-bounded backfill and inspect terminal progress.
* quota exhaustion: increase the configured quota or purge/rebuild intentionally; no automatic
  eviction occurs and completeness remains false.
* sessions indexed by an earlier projection: they stay searchable, and the next commit or a backfill
  indexes each one again. Until then filters by role and tool status, and searches for words of 40 or
  more bytes, do not find their records.
* incompatible policy, normalization, record, tokenizer, or index version: rebuild, then backfill.
* interrupted rebuild: provider status reports `rebuilding` from a confined provider-owned marker and
  normal provider use fails closed. Retry the exact confirmed rebuild; after it creates a compatible
  empty index and clears the marker, run bounded backfill. The marker is lifecycle evidence, not a
  replayable operation log.
* corrupt/degraded provider state: preserve canonical storage, purge or rebuild only the provider
  root, then backfill.
* canonical `repair_required` or incompatible hydration: use `session diagnose`, `session doctor`,
  and explicit canonical repair/migration commands. Never use a derived index to repair canonical
  history. Search ingestion refuses active canonical migration. After repair or truncation, a
  provider checkpoint ahead of the canonical tail or bound to an older writer/event/projection
  generation requires explicit provider rebuild followed by bounded backfill. A search names such
  sessions as an index that does not fit the history.
* Imported canonical Bcode sessions may be filtered by stable import source ID. Native search records
  do not contain source database paths or external source-session persistence details. Use the
  matching source-specific history skill when the original source-native conversation is required.
* deletion races: canonical deletion wins; provider generation tombstones reject stale ingestion
  that could otherwise recreate deleted derived records.

Provider search, ingestion, corruption, quota, and maintenance failures must never delay, roll back,
or replace canonical session writes.

## Selected large-output provider limits

The selected deep-search provider is an independently compressed in-process chunk scanner. Before it
may be enabled, implementation and tests must enforce:

* 256 KiB maximum uncompressed normalized UTF-8 per chunk and 64 records per chunk;
* 128 records per invocation, 256 MiB normalized text per session, and 8 GiB compressed provider
  quota;
* SHA-256 checksums for compressed and normalized bytes plus versioned atomic manifests;
* 64 MiB decompressed cache, two concurrent scans, 200 hits, 4 KiB previews, and request deadlines;
* no automatic eviction—quota refusal preserves retained data and reports incomplete coverage;
* literal/phrase and explicitly advertised bounded Rust-regex semantics, not claimed `rg`
  compatibility;
* cancellation checks around chunk open, decompression, scanning, and hit emission;
* isolated degraded coverage for missing/corrupt/partial chunks rather than silent empty results.

These are provider-owned derived-state limits. They do not expand canonical read bounds or permit the
provider to open canonical storage.

The default compressed deep-output provider stores only approved normalized `shell_output` and
`tool_output` records delivered through the session-search service. It owns a versioned manifest and
independently checksummed Zstd chunks under its confined `storage_root`; it never opens canonical
session storage. The provider is separately compiled, selected, configured, and disableable from
Tantivy. Although default-enabled for bounded ingestion, it advertises scan execution only for
literal terms, phrase, and bounded Rust-regex semantics reached through explicit deep query intent.

Provider defaults and hard bounds are 256 KiB/64 records per chunk, 128 chunks per search step,
256 MiB normalized bytes per session, 8 GiB compressed provider quota, 64 MiB cache, 200 hits, and
4 KiB previews. Search deadlines and cancellation are checked between chunks and records. Missing,
partial, corrupt, checksum-invalid, or suspicious high-ratio chunks are left out and counted in the
answer instead of producing silent empty results. Checkpoints and duplicate digests are atomically published with the manifest;
they support safe newly requested continuation but do not provide reconnect-safe or durable
transport resume.

Initial release evidence over a deterministic 25,000-record repeated-output corpus measured
21,088,894 normalized bytes to 342,551 compressed bytes (1.6%), 3.706 seconds ingestion,
0.084/0.094/0.335 ms warm-query p50/p95/p99, 0.138/0.211/0.211 ms cold-query p50/p95/p99,
and 0.195 ms for two concurrent scans. A fresh already-built release test process isolated provider
execution from Cargo/compiler overhead: it measured 166.4 MiB maximum RSS, 161.4 MiB peak footprint,
0.66 user CPU seconds, and 0.13 system CPU seconds for the 3.64-second 25,000-record benchmark body.
This remains a conservative provider-process ceiling because the process includes the Rust test
harness and corpus construction, but it is isolated from compilation. The isolated rerun measured
21,088,894 normalized bytes to 337,548 compressed bytes (1.6%), 3.594 seconds ingestion,
0.088/0.108/0.778 ms warm query, 0.144/0.175/0.175 ms cold query, and 0.180 ms for two scans.

## Measured limits

The deterministic Tantivy provider baseline now covers both 25,000 and 100,000 records. The final-size
100,000-record run measured 1.063 ms p50 and 1.260 ms p95 warm query latency, 78.653 ms p50 and
132.091 ms p95 commit latency per 250-record batch, 3.943 ms reopen time, and 17.3% index
amplification using a 15 MiB writer cache. A fresh already-built release test process measured
70,074,368 bytes (66.8 MiB) maximum RSS and 33,980,944 bytes peak memory footprint under macOS
`/usr/bin/time -l`; this is a conservative whole-provider-process value including the test harness,
record construction, ingestion, query, and reopen phases, not coordinator-only incremental RSS.
These provider results satisfy the initial 100 ms ordinary-query and 50% amplification budgets. A
grouped production-path hydration benchmark measured 0.510/1.129 ms p50/p95 for 20 exact locators
over a 1,000-event persistent session, within the 100 ms bounded-read budget. Nearby same-session
locators use bounded inclusive reads while sparse gaps split; missing exact sequences remain stale.
A 10,000-event ordinary-append fixture exceeded a 20-minute setup envelope before measurement, so
larger representative application/daemon distributions remain open. Commit latency belongs to
detached asynchronous provider work, not the canonical append path. Daemon startup modes and
daemon-level p50/p95/p99 measurements remain outstanding; see `docs/session-search-baseline.md`.
