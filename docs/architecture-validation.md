# Architecture validation

Architecture is validated through types, domain-owned behavioral tests, and a small resolved
Cargo dependency check. Repository source text is not an executable contract. Renaming a helper,
reformatting a function, or moving a test should not require an architecture test update.

## Dependency checks

Run `cargo run -p xtask -- architecture [--target <triple>]` and
`cargo test -p xtask architecture::tests`. CI checks Linux, macOS, and Windows target graphs.
No cross-target compilation is needed for graph checks.

The command reads Cargo metadata, follows package IDs (including renamed dependencies), ignores
dev-only edges, includes build edges, and reports a dependency path for each violation. It checks:

* Model packages cannot reach their implementation parent, selected host/persistence/network
  implementations, or terminal renderers.
* The router engine cannot reach concrete router services or Bcode hosts.
* Portable session-view and HyperChad packages cannot reach terminal renderers.
  `bmux_color` is not a terminal renderer; portable packages may depend on it, and any path from it
  to `bmux_tui*` fails this check transitively.
* Minimal app and CLI profiles exclude heavyweight optional implementations; distribution and
  web-enabled profiles include their intended implementations.
* The bundled-plugin registry without features excludes search backends.
* The transcript engine (`bcode_tui_transcript`) and the browser surface (`bcode_tui_web` with
  `wasm`) resolve without the daemon client, plugin hosting or provider authentication, so both
  compile for `wasm32-unknown-unknown`. `bcode_session_view` gates its daemon-backed helpers behind
  its `client` feature, which only native hosts enable.
* The `app` profile excludes the git client (`bcode_git_ui`); `distribution` includes it.
* The standalone `bcode-git` binary excludes plugin hosting, configuration, the main TUI, client,
  server, session, agent runtime, model and HTTP crates.
* The review CLI library excludes daemon and plugin implementations. The `bcode-review`
  executable must link that library, the server, and bundled plugins including code review.
  Neither may pull in the chat TUI.
* The `bcode_git` repository layer cannot reach terminal renderers.
* `bcode_config_layers` (raw config discovery, overlay and `[composition]` layering shared with
  lightweight binaries) cannot reach any other Bcode crate, HyperChad, host implementations or
  terminal renderers; typed configuration stays in `bcode_config`.
* Production/build graphs exclude nonportable `sha2-asm`.
* Every workspace `bmux_*` patch is a git patch, and `Cargo.lock` resolves every `bmux_*` package
  from the git source that patch declares, never from a local path override (also
  `cargo xtask bmux-lock-check`; see [`bmux-development.md`](bmux-development.md)). This check
  runs first and reads the files directly, so its failures are reported even when `--locked`
  resolution fails.

Workspace-default resolution checks model/router boundaries. Portable frontend and feature profiles
use temporary consumer workspaces so unrelated workspace members cannot unify their features.
These probes resolve metadata only; they are not product crates or compiled fixtures. They seed
resolution with the repository lockfile and resolve offline after the workspace resolution. The
repository lockfile is never rewritten by the probes. Missing cached dependencies fail explicitly.
This is a selected configuration matrix, not proof for every possible feature combination.

Rules are ordinary Rust predicates, not a rule language or an exhaustive permitted-edge snapshot.
Tests exercise graph traversal with renamed, transitive, build-only, dev-only, and cyclic edges.
The graph cannot detect business logic hidden inside an otherwise permitted crate.

## Portable plugin contracts

IPC and configuration consume plugin-owned metadata from `bcode_plugin_models`, not the
concrete plugin runtime. Template descriptors parameterize workflow schema/definition types;
runtime loading and validation remain in `bcode_plugin`. Selection and visual-route metadata
retain their existing representation while rendering and route selection remain outside models.
This removes the former IPC/config paths through `bcode_plugin -> bmux_plugin -> bmux_tui`.
The resolved dependency check enforces portable frontend boundaries; no exception was added.

The minimal app already uses the bundled-plugin registry and `zstd` through `bmux_codec`.
Registry plumbing and codec compression are not evidence that optional search providers are enabled;
the checker bans concrete optional implementations instead of those overbroad package exclusions.

## SQL migration boundary

`architecture` also checks resolved SQL feature activation, explicit requests/default enablement,
and Bcode-owned direct-driver edges. This check includes dev/build edges in workspace metadata;
the portable contract checks above intentionally continue to ignore dev-only edges. Shipped
app/distribution/CLI/web profiles and each independently resolved plugin run the SQL check too.
Isolated probes copy root Cargo patches (including absolute local paths) so they inspect the
resolved dependency graph rather than silently selecting unpatched upstream code.

SQL contribution requirements are in `AGENTS.md`. Raw SQL activation, requests, forwarding,
upstream default enablement, and every Bcode-owned direct-driver edge are rejected unconditionally.
There are no direct-driver transition allowances. The legacy
`BCODE_ARCHITECTURE_SQL_CLOSURE=1` selection remains compatible but adds no exceptions or checks.
Run `cargo test -p xtask architecture` for metadata behavior tests (normal/dev/build edges,
feature forwarding/defaults, closure and allowed Switchy internals).

Cargo metadata describes additive feature resolution, not per-call authorization or API exclusion.
Compile upstream no-raw probes and migrated downstream consumers/tests in isolated workspaces;
ordinary workspace compilation can mask missing opt-outs. Run relevant domain tests and plugin
builds as well. No fixture is exempt merely because it is a dev dependency.

## Behavioral and compiler protection

Keep tests in the domain that owns the behavior. Existing lease/process tests, artifact identity
matrix, offline prompt-cache evals, adapter fixtures, and theme lifecycle tests remain. Registrar
`Send` and `Sync` restrictions are checked with compile-fail doctests, independently for each trait.
The compiler's existing `unsafe_op_in_unsafe_fn` denial remains in plugin boundary crates.

For further coverage, test actual failure modes: permission decisions preceding effects, damaged
session reads remaining non-mutating, bounded history access, terminal outcome stability, and
unrelated capabilities working with plugins disabled. Do not create a replacement test for every
removed source assertion or a central test-name inventory.

Shell wrappers that actually build artifacts, run evals, or inspect resolved dependency output are
not source-contract tests. The existing Windows dependency wrapper remains usable from release CI;
its duplicate manifest-spelling assertion was removed.
