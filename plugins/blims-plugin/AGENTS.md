# Blims Plugin Agent Guidelines

These instructions apply to Blims plugin/domain work.

## Frontend-Agnostic Product Architecture

Blims domain behavior must be presentation-neutral.

A Blims capability such as conversation, initiative creation, permission review, artifact review, agent status inspection, or work proposal handling must be modeled as a domain/application action that returns structured state, events, handles, or updates.

Do not make a domain action assume a specific UI surface such as:

* stdout
* terminal alternate screen
* TUI rendering
* Bcode session attach
* web DOM
* 3D scene objects

Each frontend must manifest the same domain action natively:

* CLI: stdout, JSON, shell-friendly prompts, optional attach/follow
* TUI: in-game panels, modals, overlays, input boxes, game interactions
* Web: routes/components/events
* 3D: world objects, diegetic interactions, spatial UI

Domain actions return structured state/events. Frontends manifest those events natively. No domain action may assume stdout, alternate screen, web DOM, or 3D scene ownership.

## State and SQL

The event log is the company's state. Every other table is a projection of it. A new event updates
the projections in its own transaction. `projection_state` records the last event they include; when
that shows them behind or damaged, the next call rebuilds them from the whole log.

* Change state only by appending an event. Never write a projection directly: the next rebuild
  loses the change.
* Raise `PROJECTION_VERSION` with any change to a table, to the starter content or to what an event
  does to a projection. Existing databases are rebuilt only then.
* Change state in `with_database` or `in_transaction`, which take the write lock before the first
  read. Use `read_database` for what only reads.
* Give a new event the same effect in `apply_event_projection`, which updates the database, and in
  `replay_event`, which rebuilds it.
* Give a new service operation or `BlimsCommand` an example in `src/service/state_tests.rs`. Its
  tests run every operation and compare its rows with a rebuild from the events alone.
* Open a database with `open_database` only, in tests too. Switchy's `init` picks a backend from
  the features of every crate in the build: Turso in the `bcode` binary, `rusqlite` when the plugin
  is built alone.
* Worker leases and attempts are the only exception. They coordinate workers and are not company
  state.
* Use Switchy's structured query and schema interface (`select`, `insert`, `update`, `delete`,
  `create_table`). Do not add raw SQL, in tests and migrations either. The root `AGENTS.md` has the
  whole policy under "Durable SQL contribution policy".

## Conversation Rule

Starting a Blims agent conversation must be split into:

* frontend-neutral conversation creation/session orchestration
* frontend-specific presentation

The shared action may:

* request an agent talk prompt
* create or reuse a Bcode session
* send the initial message
* record the Blims conversation
* return a structured conversation handle

The shared action must not:

* print to stdout
* call `attach_session`
* enter or leave terminal modes
* render UI
* assume synchronous terminal ownership

CLI talk may attach or print because it is the CLI manifestation. TUI talk must stay inside the Blims TUI and render an in-game conversation surface.
