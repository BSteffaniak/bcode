# Filesystem multi-edit

`filesystem.multi_edit` accepts JSON:

```json
{"files":[{"path":"src/example.rs","edits":[{"old_text":"existing text","new_text":"replacement text"}]}]}
```

Every search matches exactly once against the original file snapshot. Edits do not
match text inserted by preceding edits. Empty batches, empty edit lists, empty
search text, ambiguous/missing matches, overlaps, duplicate canonical targets and
file-identity aliases are rejected before publication. Existing `filesystem.edit`
and `filesystem.write` retain their separate interfaces.

## Mutation semantics

The native TUI hydrates bounded retained old/new source previews through the generic
artifact stream and reuses the single-file diff viewer. It retains at most 64 source
windows of 8192 bytes each; multipart sources preview only their first part. These
are explicitly labeled partial source comparisons, not complete diffs. Full retained
source and unified-diff references remain available through artifact tools. Preview
cache eviction affects presentation only, never persisted outcomes.

The batch validates all snapshots before publication. Replacement is literal:
untouched UTF-8 bytes, BOM, mixed line endings and final-newline state are not
normalized. Multi-edit rejects hard-linked targets. It publishes through
same-directory staging, preserving Unix permission bits and checking staged
content and permissions. This is not a promise to preserve every filesystem
attribute (such as ACLs, extended attributes or ownership).

Bcode mutation coordination is advisory and does not serialize external writers.
Snapshots and identities are checked before publication, but external changes can
still race the final check and rename. There is no portable byte-conditional
replacement guarantee and no cross-file transaction. Earlier commits are not
rolled back or automatically retried when later work fails.

Cancellation stops further work; an already completed publication remains
committed. An invocation that cannot settle must not be interpreted as having
made no changes.

## Snapshot limits

Matching and publication operate on complete files, so the batch holds each
target's original text and its edited result in memory until publication. The
size of a file therefore bounds memory regardless of how small the requested
change is. Two limits apply, configured under
`[plugins.config."bcode.filesystem".multi_edit]`:

* `max_file_bytes` (default 16 MiB): the largest target file, and the largest
  edited result. Also bounds single-file `filesystem.edit`.
* `max_batch_bytes` (default 64 MiB): the combined original and edited bytes
  retained across every file in the batch.

Both must be positive. Exceeding either fails the whole batch before any file is
written. The error names the file, its size, which limit it exceeded, and how to
proceed: raise the configured limit or split the batch. Replacement text remains
separately bounded to 4 MiB per request.

## Batch artifact contract

Producer: `bcode.filesystem`. Schema: `bcode.filesystem.batch`, schema version `1`.
This is separate from the existing `bcode.filesystem.change` single-file schema.
Artifact identity and `tool_call_id` associate the result with its invocation;
they do not authorize a retry or establish a durable resume protocol.

Metadata contains `version: 1`, `is_error`, and an ordered `files` array. Each file
contains `path`, `status`, `error` (string or null), and `change` (object or null).
Statuses are:

* `committed`: publication completed.
* `unchanged`: the requested result equals the snapshot.
* `failed`: work failed before a successful publication was reported.
* `cancelled`: cancellation stopped this file before publication.
* `not_attempted`: an earlier stop prevented processing this file.
* `unknown`: a rename was attempted but its outcome is not established. Inspect
  the target before deciding what to do; do not automatically retry.

Consumers must reject unsupported schema/metadata versions and must not interpret
unknown statuses as success. Unknown representations should remain available via
the generic artifact fallback rather than being guessed as a known version.

Only confirmed commits contain change data. Exact changed-region before/after pairs
have `omitted: false`, `old_text`, `new_text`, `old_start_line`, and
`new_start_line`. Identical whole-line prefixes and suffixes are excluded before
budgeting; start lines are one-based positions in the original and resulting
sources, not necessarily 1. Empty sides represent line insertion or deletion.
Changed bytes, including final-newline differences, are never truncated or
normalized. These are source text, not terminal layout or execution input.
The current display budget is 16 KiB combined raw text per file and 64 KiB per
batch. JSON escaping can expand text bytes by up to six times. Oversized pairs
instead contain `omitted: true`, `reason: "display_budget"`, `old_bytes`, and
`new_bytes`. Omission never means unchanged. No partial text is presented as a
complete diff. Oversized changes additionally retain an exact whole-file unified
text diff under `retained.diff`, exposed through standard `file-N-diff` artifact
references (or ordered multipart references). Fixed `before`/`after` headers avoid
path injection. This linear-time presentation is not a minimal diff or a mutation
interface. It preserves CRLF and explicit missing-final-newline markers. Its byte
size is at most twice the combined source bytes plus 128 bytes, and only one file's
diff is built at a time. Full retained diffs are accessible through artifact tools;
the inline TUI displays bounded previews rather than a complete large-diff browser.

The compact text response preserves paths, statuses and errors, replacing change
text with availability and omission reason. Artifact content is not duplicated
into that text response. This alone does not establish how every model-context
or frontend consumer handles artifacts.

## Retained sources

Omitted changes attempt to retain complete old/new sources through the host artifact
sink. Each unavailable source includes a bounded reason: `size_limit` (with
`max_bytes`), `cancelled`, `storage_failure`, or `bridge_unavailable`. Arbitrary
host error text is not copied into the result. When a complete source exceeds the
host write limit, retention retries as at most 64 ordered binary parts, each no
larger than that limit. A multipart source has `version: 1`, total `byte_len`, and
`parts` carrying byte `offset`, `byte_len`, artifact identity and reference. Parts
may split UTF-8 sequences; concatenate bytes before decoding. Unsupported multipart
versions must not be interpreted. Each part is exposed as a standard artifact
reference. Single-reference sources retain their existing shape. If any part fails,
the source is unavailable; already written parts are not a complete source.
Native oversized-change summaries show unified-diff references before source
snapshots, including byte-ordered multipart references and explicit unavailable
states. The inline TUI previews only the first part of multipart sources;
complete content is accessible through the ordered artifact references.
Retention failure does not change an already committed outcome.

## Presentation

While request arguments stream, the native TUI displays proposed edit fragments
before execution, including when a file path has not arrived yet. Draft previews
are bounded and labeled as not applied; they do not establish mutation outcomes.
Final results use the batch artifact's per-file statuses and retained changes.

The native batch adapter reuses single-file diff presentation, validates
version/status/display bounds, and namespaces file source anchors.

## Configuration

`filesystem.multi_edit` is independently selectable through `[tools]` and
`[agent.<id>.tools]`. The default build profile exposes it; the default plan
profile does not. Selecting or disabling it does not select or disable
`filesystem.edit` or `filesystem.write`.

## Format and scope

JSON replacement arrays are the portable request format. Search and replacement
strings use JSON escaping. Matching uses original snapshots, so a replacement
cannot target text introduced by another replacement in the same batch.

The tool does not accept JSON-wrapped patches or grammar-constrained freeform
patches. One batch can replace multiple single-edit invocations for independent
replacements; this does not imply a particular token cost, latency, or
model-generated edit accuracy.

Fuzzy/regex matching, create/delete/rename languages, automatic shell verification
or LSP diagnostics in the critical path, cross-file transactions and crash-proof
exact mutation accounting are excluded.
