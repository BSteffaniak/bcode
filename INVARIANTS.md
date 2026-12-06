# Bcode Invariants

These invariants describe conditions that must remain true across valid changes to Bcode. They are acceptance criteria, not implementation suggestions.

An invariant is a durable condition of a valid product or architecture. Contributor workflow belongs in `AGENTS.md`; current design mechanics and migration details belong in `docs/`; validation commands belong in `AGENTS.md` or scripts; preferences should not be promoted to invariants without a concrete product or architectural reason.

## Product and platform boundaries

* **Bcode remains independently usable.** BMUX and other integrations may extend Bcode, but they must not become prerequisites for unrelated core operation.
* **Product semantics are frontend-independent.** Terminal, web, desktop, SDK, and future clients may present behavior differently, but no frontend exclusively defines shared product behavior.
* **Clients use defined application boundaries.** Frontends and integrations must not acquire private daemon, persistence, or provider implementation details to perform application behavior.
* **Daemon artifact versions are isolated.** A client may connect only to the exact daemon artifact identity it targets; when no matching daemon is available, startup coordination launches one matching daemon without replacing, blocking, or depending on other artifact versions.
* **Daemon state locations are isolated.** A client may connect only to a daemon serving the state location it resolved; daemons serving different state locations coexist without sharing endpoints, registries, or coordination state.
* **Workflow availability is independent of daemon artifact identity.** Multiple daemon instances, including different artifact versions, must be able to concurrently admit and execute independent workflows within the same state location. A daemon’s presence or lifetime must not reserve the workflow domain, prevent another daemon from using it, or require stopping other daemons for ordinary workflow use. Execution authority is scoped to individual runs, not the workflow domain, and is transferable through verified handoff rather than permanently bound to an artifact. Cross-version storage evolution must preserve this coexistence without bypassing compatibility checks or execution fencing.

## Package and dependency ownership

* **Crates are domain-owned.** A crate must represent an implemented capability or domain; generic `core`, `shared`, `common`, speculative, and placeholder crates are prohibited.
* **Shared model crates remain lightweight leaves.** Domain model crates may contain portable data types and lightweight type utilities, but not orchestration, persistence, network clients, plugin loading, provider behavior, or UI logic.
* **Dependencies point toward contracts.** Portable models and contracts must not depend on concrete implementations, renderers, daemon hosts, or parent implementation crates.
* **Implementation details do not leak through public contracts.** Cross-domain APIs use domain-owned typed abstractions rather than private implementation or third-party framework types.

## Rendering and frontend boundaries

* **Shared rendering remains renderer-neutral.** Shared application, session-view, and portable rendering layers must not depend on terminal drawing, input, frame, viewport, key, mouse, or BMUX terminal types. The terminal-independent `bmux_color` value and color-math crate is permitted; it must not itself reach terminal crates. Terminal-specific adaptation belongs at the TUI boundary. Behavior shared by multiple frontends must be modeled generically before being adapted by a renderer.
* **The TUI owns terminal-specific behavior.** Terminal layout, viewport behavior, scroll anchoring, hit testing, cursor behavior, terminal input mapping, frame drawing, and terminal-native plugin surfaces belong in the TUI.
* **Interactive presentation choices do not mutate declarative configuration.** Themes and other presentation defaults may be declared in configuration, but changes made through an interactive frontend persist only to user state and must not create or modify declarative configuration files.
* **Shared semantics precede renderer adaptation.** Renderers consume shared semantic session-view contracts and adapt them into native presentation; they must not independently reinterpret raw event logs when a shared semantic projection exists.
* **Renderers do not own canonical session state.** Renderers may retain ephemeral presentation state, but canonical session, interaction, and runtime state remains owned by Bcode's application and session layers.
* **Portable rendering does not special-case terminals.** Portable APIs must not add terminal branches, terminal-shaped data, or terminal dependencies to reproduce TUI behavior. Inherently terminal-only behavior stays at the terminal boundary.
* **Native presentation differences are allowed.** Renderer neutrality requires shared product semantics, not identical layout, appearance, or interaction mechanisms.
* **Plugin presentation retains a generic fallback.** Rich renderer-specific adapters may exist, but renderer-neutral structured presentation and interaction remain available as a fallback.

## Plugin ownership

* **Domain behavior belongs in plugins when practical.** Permission, provider, tool, command, integration, and plugin-contributed UI behavior should be plugin-owned rather than hardcoded in the host.
* **Plugin hosts provide plumbing rather than product behavior.** Hosts and runtimes own discovery, loading, routing, lifecycle, isolation, and contract enforcement without absorbing plugin-specific behavior.
* **Plugin interfaces are typed and compatibility-defined.** Cross-boundary plugin requests, responses, manifests, and contributed schemas are typed and serializable, with explicit compatibility semantics at independently evolving interface boundaries; separate versions are not required on every nested type or operation.
* **Bundled plugins remain disableable.** Bundled plugins may be enabled by default, but disabling one must not break unrelated Bcode capabilities.
* **Renderers do not take ownership of plugin behavior.** A renderer may adapt a plugin-owned schema but must not become the owner of the plugin's workflow or business rules.
* **Plugin presentation contributions are display data only.** Plugin-declared presentation, including manifest rules, summaries, targets, and sections, affects only how that plugin's own units are displayed; it never affects authorization, dispatch, execution, or the presentation of units produced by others.

## Session persistence

* **Event history is canonical.** The canonical session event store is authoritative; catalogs, manifests, projections, indexes, and in-memory views are derived.
* **A session has one canonical storage path.** Exactly one state location owns a session's canonical storage, and the path within that location derives only from the session ID. Writer identity, build identity, process, frontend, and aggregated discovery must not select alternate canonical storage for the same session ID, and an unavailable or unverifiable location must not resolve to a substitute location.
* **Normal session reads are bounded and non-mutating.** Catalog, open, attach, history, renderer, and model-context paths must not migrate, repair, reindex, or full-replay session history.
* **Damage is surfaced rather than concealed.** Missing, stale, corrupt, ambiguous, future, or inconsistent derived state produces a degraded or repair-required result unless trustworthy sidecars permit bounded incremental catch-up. A derived checkpoint behind canonical history, left by a build that does not maintain that derived state, is caught up from canonical history rather than treated as damage.
* **Session compatibility is decided by content.** A session requires only the storage features its content uses. Opening, reading, upgrading, or appending content that does not use a feature never makes a session require it, so builds of different versions can each use any session whose features they support.
* **Repair is explicit.** Full replay, reconstruction, reindexing, corruption repair, and destructive or ambiguous conversions require explicit maintenance operations with verified ownership and safety checks. Known, lossless format upgrades are governed by the migration safety contract.
* **Historical session behavior is migration-owned.** The session runtime and session models contain only current-format behavior. Historical classification, legacy payload handling, migration planning, and conversion belong to the session-migration domain. The session domain may expose narrowly scoped current-format migration-target capabilities without owning historical policy.
* **Canonical history is never silently merged.** Duplicate or historical session roots must not be merged automatically. When more than one state location claims the same session ID, the conflict is surfaced and no location is opened as authoritative until an explicit maintenance operation resolves it.
* **Aggregated session discovery does not confer authority.** Session discovery may span multiple state locations, but a session's mutations, ownership, and repair apply only to the location that owns its canonical storage.
* **Released session ownership is completely released.** When a session's runtime ownership is released, its lease, database connection, and derived handles are relinquished together; a released session must not retain process-level locks that block a later verified owner.

## Workflow execution

* **Workflow plans remain dynamically revisable.** Authorized callers may construct and revise workflow execution graphs during execution, including adding, replacing, removing, and reconnecting planned work. Authored definitions must not impose immutable execution topology. Revisions preserve execution history and explicitly reconcile affected active work.
* **Recursive composition is a supported execution capability.** Workflows may recursively compose and reuse procedures. Recursion depth, descendant count, and execution allowances are governed by explicit configurable policy rather than unconditional architectural ceilings. Recursive procedure reuse must not be confused with cyclic ownership or inconsistent execution state.
* **Workflow execution does not prescribe collaboration strategy.** Planning, decomposition, roles, workspace selection, and integration strategy remain authorable and revisable by authorized callers. The runtime provides execution, coordination, and policy enforcement without mandating a particular multi-agent methodology.

## Runtime, tools, and permissions

* **The runtime remains domain-generic.** Turn scheduling, cancellation, streaming, tool dispatch, and loop mechanics must not hardcode behavior owned by a particular tool, plugin, provider, command, or UI.
* **Active workflow execution is ownership-fenced.** A daemon may dispatch, continue, reconcile, cancel, resume, or terminalize an active workflow only while holding its current durable execution authority; foreign or stale owners defer without mutation, and authority transfers only after prior ownership is verifiably relinquished or ended. Explicit, authorized detachment of a workflow’s session association is exempt from execution-ownership fencing and must not require contacting, verifying, or acquiring authority from its current or previous daemon. Detachment changes only the association; it does not cancel, resume, reconcile, or terminalize work, alter execution authority or outcomes, or claim that unresolved operations had no effects.
* **Cancellation is end-to-end.** Cancellation propagates through scheduling, provider work, tool execution, persisted state, and client-visible terminal outcomes.
* **Authorization precedes side effects.** Tools and commands must not perform side effects before applicable policy and user-permission decisions complete.
* **Permission bypass widens only at admission and narrows at once.** A turn skips discretionary permission policy only while it was admitted in bypass and its session has not stepped out of bypass since. Stepping a session into bypass applies only to turns admitted afterwards; stepping out may revoke a running turn's bypass before its next tool call. A session's runtime bypass is never persisted, and a turn resumed after a daemon restart does not bypass until its session is stepped into bypass again.
* **Permission decisions use canonical operation facts.** Policy evaluates normalized operation facts rather than presentation text or untrusted tool descriptions.
* **Tool results are untrusted input.** Tool output is bounded and treated as potentially partial, malformed, secret-bearing, adversarial, or misleading before entering model or UI context.
* **Presentation does not determine execution semantics.** Display metadata and renderer-specific presentation, including structural presentation, must not affect authorization, dispatch, execution outcomes, or persisted session state.

## Models and providers

* **Provider details remain provider-owned.** Authentication, wire formats, provider-specific metadata, retry interpretation, and request conversion belong in provider integrations or the provider runtime.
* **Application contracts use normalized model semantics.** The rest of Bcode consumes normalized messages, events, usage, errors, stop reasons, and capabilities rather than provider-native payloads.
* **Schema adaptations are reversible.** Provider dialect adaptations of structured-output and tool schemas must not change which values the canonical schema accepts, and structured output and tool-call arguments reach tools and application consumers in their canonical representation.
* **Model resolution is centralized.** Aliases, provider selection, capability checks, and fallback resolution use the model catalog and resolution path rather than local ad hoc matching.
* **Context accounting has one semantic source.** Request estimation, provider-reported usage, occupancy, and context display must not invent contradictory accounting rules in individual frontends or providers.
* **Retry and fallback preserve safety.** Retries and provider fallback must not duplicate committed side effects, weaken permission requirements, or misrepresent the final provider or outcome.

## Public frontend contracts

* **Frontend contracts remain portable.** Public frontend events and snapshots must not depend on TUI models, daemon IPC types, web-framework types, terminal primitives, or plugin implementation types.
* **Provider-private data does not leak.** Provider request representations, secrets, and opaque metadata do not enter public frontend contracts unless explicitly normalized and approved.
* **Event ordering is explicit.** Frontend event streams preserve defined session, turn, sequence, duplicate-delivery, and terminal-transition semantics.
* **State transfer does not imply durable resume.** Snapshots and event envelopes must not be described as reconnect-safe or durably resumable unless the transport defines retention, acknowledgment, replay, and conflict behavior.

## Security, privacy, and data handling

* **Public diagnostics are secret-safe.** Provider errors, tool failures, traces, and logs expose normalized messages without leaking secrets at public boundaries.
* **Untrusted paths remain confined.** Artifact, session, import, plugin, and tool-controlled paths are canonicalized and confined to authorized roots before access.
* **Persistence is explicit.** Request-only context, retrieved memory, provider metadata, and temporary tool data do not become durable session content implicitly.
* **Sensitive ambiguity fails closed.** Ambiguous authorization, unsupported versions, inconsistent durable state, and unverifiable ownership do not silently fall back to permissive behavior.

## Reliability and compatibility

* **Derived state is disposable.** Derived data is identifiable and its presence is not proof of canonical validity.
* **Daemon processes are disposable.** Loss or replacement of a daemon must not by itself terminate a client session or authoritative nonterminal work. Clients reconnect through normal application boundaries to a matching daemon for the same artifact identity and state location; recovery restores bounded state and resumes or reconciles work only when safe and ownership-authorized, without repeating ambiguous side effects.
* **Domain-local durable failures remain isolated.** Missing, incompatible, corrupt, or maintenance-required state owned by one optional domain must not prevent the daemon or unrelated capabilities from starting. The affected domain may perform a safe automatic upgrade; otherwise it fails closed, preserves its durable state, and reports actionable degraded or maintenance-required status.
* **Normal interactive paths are bounded.** Attach, refresh, rendering, catalog discovery, context construction, and routine history access have bounded work and memory behavior. Bounded access does not impose fixed architectural limits on workflow lifetime, total graph size, or recursive composition; large or ongoing execution remains accessible through incremental operations.
* **Terminal outcomes are stable.** Once a turn, interaction, or persisted stream reaches its authoritative terminal state, stale live updates cannot reopen or overwrite it.
* **Duplicate delivery is safe where promised.** Contracts that permit retries or duplicate delivery define idempotency and conflicting-duplicate behavior.
* **Persisted and public contracts have explicit compatibility semantics.** Durable data and cross-boundary contracts define how compatibility is recognized, unsupported representations are handled, and existing state is preserved. Versioning belongs at independently evolving compatibility boundaries; every nested type or operation need not carry a separate version.
* **Unknown future state is not guessed.** Unknown schema versions and unsupported variants are preserved, rejected, or surfaced according to contract rather than silently interpreted as known older forms. Data of an unknown feature that its contract declares safe to ignore is preserved and ignored; data an older build cannot safely write or read makes the affected state read-only or unavailable to that build.
* **Migrations preserve canonical authority.** A migration may change representation but must not replace canonical authority with an index, renderer state, or transient process state.
* **Safe upgrades may run automatically.** A known, supported migration may run automatically through domain-owned upgrade coordination when it preserves canonical data and authority, verifies exclusive migration ownership, prevents incompatible concurrent access, and provides interruption-safe recovery. Unknown versions, unverifiable ownership, and migrations that cannot satisfy these conditions preserve existing state and surface an actionable maintenance-required result.

## Invariant evolution

* **Invariant conflicts block silent implementation.** When a request and an invariant, or two invariants, require incompatible outcomes, agents surface the conflict and obtain an explicit architectural decision rather than choosing silently.
* **Exceptions are explicit.** Existing violations and migration states are not implicit exceptions; any intended exception must have a clear scope and rationale.
* **Invariant changes update the architecture coherently.** Intentionally changing an invariant requires corresponding updates to affected architecture documentation, tests, and mechanical guards where they exist.
* **Mechanically checkable boundaries should be enforced.** Important invariants gain dependency checks, architecture scripts, compile-time boundaries, or focused tests when practical.
