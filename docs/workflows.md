# Writing workflows

A workflow is a definition: a named set of steps, how data flows between them, and the
policies a run of it follows. This page is the reference for writing definitions by hand.
Curated, validated examples live in [`examples/workflows`](../examples/workflows).

## Files and formats

A definition is one file named `<name>.workflow.<extension>`:

| Extension | Format |
|---|---|
| `.toml` | TOML |
| `.yaml`, `.yml` | YAML |
| `.json` | JSON |

Script files, `<name>.workflow.js`, `.mjs`, `.ts` or `.lua`, are discovered too when the
runtime for their language is installed; see [Script workflows](#script-workflows).

All three formats describe the same model. A definition read from one format, written in another and
read back is identical and keeps the same content hash, so you can convert freely.
[`examples/workflows/formats`](../examples/workflows/formats) holds one definition in all
three.

A definition's identity is its `name` plus the hash of its content. `version` is a label for
people; it does not change identity. Keep the file name and `name` the same: discovery warns
when they differ.

TOML has two traps worth knowing:

* Keys after a `[[steps]]` header belong to that step. Put top-level fields such as
  `output_from` before the first table header.
* TOML has no `null`. A definition holding `null` inside a schema or plugin configuration
  can be written as YAML or JSON only.

### Top-level fields

| Field | Meaning |
|---|---|
| `name` | Required. No `/` or whitespace. |
| `version`, `description` | Labels for people. |
| `input` | JSON Schema of the run input. |
| `params` | JSON Schema of the run parameters (see [Templates](#templates)). |
| `output` | JSON Schema of the run output. |
| `steps` | The steps, in any order; `needs` decides the order they run in. |
| `output_from` | Expression for the run's output; `null` when absent. |
| `policy` | See [Policies](#policies). |
| `triggers` | Trigger bindings that start runs; see [Triggers](#triggers). |

### Step fields

Every step has these fields, whatever its kind:

| Field | Meaning |
|---|---|
| `key` | Required. Unique within its block. No whitespace, `/`, `[`, `]` or `#`. |
| `kind` | Required. See [Step kinds](#step-kinds). |
| `needs` | Steps of the same block that must complete first: a key or a list of keys. |
| `when` | Boolean expression; the step is skipped when it is false. A step whose need was skipped is skipped too. |
| `input` | Expression for the step's input; `null` when absent. |
| `output` | JSON Schema the step's output must match. |
| `retry` | Retry policy for transient failures, or just an attempt count. |
| `timeout` / `timeout_ms` | Maximum time from the step's start to its outcome. |
| `effect` | Overrides the kind's effect class: `pure`, `idempotent`, `reconcilable`, `unsafe`. |
| `partition` | Reserved for partitioned pipelines: `{ key = "<expr>" }` gives the step's partition key. |

Durations are whole milliseconds or text with a unit: `250ms`, `30s`, `5m`, `2h`, `1d`.

### Shorthands

These forms are accepted on input and lowered to the canonical form; written files always use
the canonical form.

| You write | It means |
|---|---|
| `needs = "build"` | `needs = ["build"]` |
| `when = true` | `when = "true"` |
| `kind = "shell.exec"`, `kind = "shell.exec@2"` | a plugin step: `kind = "plugin"`, `plugin = "shell"`, `op = "exec"`, `version` 1 or 2 |
| `timeout = "5m"` | `timeout_ms = 300000` |
| `duration = "30s"` on a `sleep` | `duration_ms = 30000` |
| `retry = 3` | `retry = { max_attempts = 3 }` |
| `response = "text"` on an `agent` | `response = { type = "text" }` |
| `body = { steps = [...] }` | `body = { block = { steps = [...] } }` |
| `body = { kind = "agent", ... }` | `body = { step = { key = "body", kind = "agent", ... } }` |

## Step kinds

### `map`

Runs a body once per element of a list, as its own task keyed `<step>[<index>]`. The body
sees `item` and `index`. When the step sets `input`, its value is the `input` the body sees;
otherwise the body sees the enclosing `input`. That is how a body reaches what earlier steps
produced, since `steps` inside a body means the body's own steps.

```yaml
- key: reviews
  kind: map
  over: input.files
  join: all_settled     # all_settled | fail_fast | any
  concurrency: 4
  body:
    kind: agent
    prompt: Review this file.
    input: "{'file': item}"
```

| `join` | Result |
|---|---|
| `all_settled` (default) | Every element's outcome, in order, failed or not. |
| `fail_fast` | Every output, or a failure as soon as one element fails; the rest are aborted. |
| `any` | The first completed output; the rest are aborted. |

### `loop`

Repeats a body until `until` holds or `max` iterations ran. The body sees `iteration`
(starting at 0) and `previous`, the last iteration's output; `until` sees `output`, the
current iteration's output. When `max` is reached, `on_exhausted = "fail"` (default) fails
the step and `"emit"` completes with the last output. A loop with neither `until` nor `max`
is bounded only by the run's limits, and validation warns about it. As with `map`, a `loop`
with an `input` hands its value to the body as `input`.

```toml
[[steps]]
key = "attempts"
kind = "loop"
max = 5
until = "output.passed"

[steps.body]
output_from = "{'passed': steps.check.output.exit_code == 0}"

[[steps.body.steps]]
key = "check"
kind = "shell.exec"
config = { command = "cargo test" }
```

### `wait`

Parks until a typed signal arrives. `schema` is required: delivered values are checked
against it and rejected when they do not match. `timeout` sets the deadline;
`on_timeout = "fail"` (default) fails the step and `"complete"` completes it with `null`.
`signal_key` optionally computes the key the signal is delivered under; it defaults to the
step path. `prompt` is an expression giving the text shown to whoever answers, such as a
question: `/workflows` shows it on the gate, and the run snapshot carries it as the gate's
`prompt`.

```yaml
- key: approve
  kind: wait
  signal: approval
  timeout: 1d
  prompt: "'Deploy ' + input.version + '?'"
  schema:
    type: object
    required: [approved]
    properties: {approved: {type: boolean}}
```

### `sleep`

Waits for `duration` (or `duration_ms`), or until `until`, an expression giving epoch
milliseconds. Set exactly one.

### `call`

Runs another workflow as a child run and completes with its output. `workflow` names it;
`hash` pins an exact content hash, otherwise the newest registered definition with that name
is resolved once and pinned on the step. `input` becomes the child's input and `params` (an
expression) its parameters; both are checked against the child's schemas. Recursion is
allowed within the run's depth and descendant limits.

```toml
[[steps]]
key = "summary"
kind = "call"
workflow = "hello"
input = "{'path': '.'}"
```

### `agent` (provided by plugins)

A child bcode session. Fields: `prompt`, `profile`, `model`, `tools` (an `allow` list),
`context` (`fresh`, `fork` or `shared`) and `response`: `text`,
`{ type = "schema", schema = ..., max_corrections = ... }`, or
`{ type = "contribute", field = ... }`.

The workflow plugin runs agent steps. The agent receives `prompt`, followed by the step's
`input` as JSON, and works in the run's working directory. Where it runs follows `context`:

| `context` | Session |
|---|---|
| `fresh` | A new session: a child of the run's session when the run belongs to one. |
| `fork` | A fork of the run's session as it is when the step starts. |
| `shared` | The run's session itself; aborting the step cancels only its own turn. |

`fork` and `shared` need a run started from a session, and fail with
`agent_context_requires_session` otherwise. `tools.allow` limits the agent's tools. Sessions
take no deny list, so a `tools.deny` list is a validation error
(`agent_tools_deny_unsupported`).

| `response` | Step output |
|---|---|
| `text` | `{ text, session_id, turn_id }` |
| `schema` | the JSON value the agent produced, checked against `schema` with up to `max_corrections` (default 2) correction rounds |
| `contribute` | the step input object with `field` set to the value the agent produced |

An agent step survives restarts: its session and turn are recorded before anything depends
on them, so a daemon that picks up the run reattaches to the same session instead of
starting another. A session operation that fails for a reason that passes (the daemon cannot
be reached or is restarting, the account the child inherits is busy, the session's database is
locked) is tried again for some 40 seconds under the same identities, so it never makes a
second child; only then does the step fail, as `transient`, and an attempt its retry policy
starts continues with the same session.
A turn the daemon running it lost when it stopped is continued in the
same session; the step never continues a turn another daemon may still be running. Aborting
the run, or the step's time-out, cancels the agent's turn, also one that still waits in the
session's queue or whose admission was never answered; with `context = "shared"` it cancels
nothing else in the calling session. A turn that fails on its own fails the step: with an
unavailable provider or a stalled provider stream as `transient` (`agent_provider_unavailable`,
`agent_idle_timeout`), so a retry policy applies, and otherwise as `terminal`
(`agent_failed`). A structured value is read from the turn's final answer alone, so text before
a tool call or an answer that a correction round replaced does not matter, and the answer may
wrap the JSON in a code fence or a sentence. An answer still wrong after its correction rounds
fails the step with `agent_failed`; one that cannot be read with `agent_output_invalid`.

#### Blocked on a person

An agent's session may stop to wait for a person: a tool call waits for a permission decision,
or the agent asked a question or opened a form. The step reports this while it lasts: each poll
of its turn records what the session waits for (`permission` or `input`), and the next poll that
finds no such wait clears it. This is an observation only. The step keeps polling as for any
running turn, its task status does not change (it stays `sleeping` between polls), and nothing
about how the run continues depends on it. It shows within a poll (at most five seconds) of the
wait starting and ending, and only while the step's task is live.

Where it shows:

* the run's summary counts the blocked steps (`blocked_on_person`, also in `bcode workflows
  inspect --json` and the run list), and each task detail carries `waiting_on`;
* `/workflows`: the run list shows `⚠N` beside the gates badge `◐N`, the graph marks the
  step `⚠` and says what it needs ("needs approval", "needs an answer"), and the run overview
  lists the blocked steps;
* the transcript's run card of a `workflow.run` result lists each blocked step, e.g.
  `⚠ work/implement needs approval · /inbox`;
* `bcode workflows watch`, `run --wait` and `bcode goal` print when a step becomes blocked,
  with the exact commands that resolve each request, and when it continues:

  ```text
  ⚠ work/implement needs approval: workflow.spawn: review the change
    $ bcode inbox approve perm:perm-3f2…
    $ bcode inbox approve perm:perm-3f2… --remember
    $ bcode inbox deny perm:perm-3f2…
    $ bcode inbox open perm:perm-3f2…
  work/implement continues: nothing waits on a person any more
  ```

* the inbox lists the request itself (the permission or question, not the step), with the run
  and step it belongs to; see [Inbox](inbox.md). The TUI's attention indicator counts that one
  item, so a blocked step is never counted twice.

#### Where an agent's prompts appear

When the run was started from a chat session (`/goal` or `/loop` typed there, or a workflow tool
call it made), a `fresh` agent step's permission requests and questions pop up in that chat, the
way a native sub-agent's do. The prompt says where it comes from, e.g. `Permission requested:
shell.run (from session "build · implement" · workflow run 3f2a… (build) · step implement)`.
The request also stays listed once in the inbox (as "routed to this session"), and the TUI adds
no arrival notice for it while that chat is shown, since the prompt is already on screen.

The step spawns its child with an interaction route to the run's session, and every later turn in
that child (continuations of lost turns) carries the same route. Routing only decides where the
prompt is shown: approving, denying or answering it still resolves it in the agent's own session,
and the launching chat's agent gets no authority over it. The daemon admits the route only toward
the session the child was created under, and only because the child's immutable creation record
declares it (see [Interaction routing](permissions.md#interaction-routing)).

* `shared` steps run in the launching session itself, so their prompts are already there.
* `fork` steps are not routed: a fork has no creation record the daemon can cheaply check against
  the run's session. Their prompts reach a person through the inbox, the TUI's attention
  indicator and notices, and the blocked-step views above.
* A run with no launching session (started by a trigger, or from a shell rather than a chat)
  routes nothing; the inbox and notifications are where its prompts show.
* Children recorded by builds before routing existed keep running unrouted after an upgrade.
* Detaching a run from its session does not move prompts of agent children already spawned: they
  are canonical children of that session and keep routing there.

#### Pre-approving tools for a run

A run's agents can be launched with some tools pre-approved, so they pause less often. Only the
person launching the run chooses them, and only for that run:

* **Preview.** Before starting, the launchers ask the workflow service what the run's agents will
  likely ask about (`preview-approvals`, read-only: it stores nothing). The service reads the definition's agent
  steps (grouped by profile and `tools.allow`) and asks the agent policy owner
  (`agent-profile/v1` `preview-tool-approvals`) which of each agent's tools its rules make
  ask: an exact `ask` rule, or the shell, file write/edit/read and web rule categories whose
  fallback asks ("asks") or that have an `ask` rule for some commands, paths or URLs ("may ask").
  It is best effort: a tool without rules that changes something asks too when its call is
  mutating, which no preview can tell, and agents a script starts are previewed as the default
  agent.
* **Choice.** Without a choice nothing is pre-approved; the launcher shows the preview and the
  flag that pre-approves its tools. `--pre-approve <tool>[,<tool>]` pre-approves exactly the named
  tools, `--pre-approve-listed` every tool the preview lists. They work with `bcode workflows run`,
  `bcode goal`, `/goal` and `/loop` (where the preview appears in the reply, with how to stop and
  relaunch with the tools pre-approved). The workflows UI launch form and the `workflow.run` tool
  never pre-approve anything.
* **Scope.** The run records the exact tool names (`pre_approved_tools`, shown by `bcode workflows
  inspect`, `RunSummary.pre_approved_tools` and the `/workflows` run overview). Every agent turn the
  run admits carries them, including continuations of lost turns, turns admitted by another daemon
  after a restart, `shared` turns in the launching session and steps added by plan revisions. Turns
  of other runs, the launching session's own turns, sub-agents an agent delegates to, runs started
  by `call` steps, retries and continuations of the run (`/goal continue`, `bcode goal continue`)
  do not have them: choose again when launching those. Nothing adds to the list after launch; to
  withdraw it, abort the run.
* **Effect.** A pre-approved tool runs without a prompt only where the agent policy itself would
  ask for that tool. Denials, uncertain shell analyses, skill prompts, read-only or disabled turn
  tool policies and every structural check still apply, and the run is never put in permission
  bypass. A pre-approval covers every call of the tool: a pre-approved `shell.run` runs any command
  your rules do not deny. See [Turn pre-approvals](permissions.md#turn-pre-approvals). An agent with
  `refuse_instead_of_asking` never waits: what it was not pre-approved for is refused
  ([agents that nobody attends](permissions.md#agents-that-nobody-attends)).
* **Compatibility.** The field is additive. Runs recorded before it have none, and a build that
  does not know it ignores it, so its agents ask as before.
#### Which model agent steps use

Agent steps act with the model selection of whoever started the run, not the daemon's
configuration. When `bcode goal`, `bcode workflows run`, the workflows UI, `/goal` or
`/loop` starts a run, the client records its selection as a secret-free recipe: the
configuration files it loaded and the model profile, auth profile and auth pool it chose.
The run stores the recipe, child runs inherit it, and every turn of every agent step resolves
it again in the daemon, reading credentials fresh from the vault. A run therefore keeps
using the launching client's model after that client exits and after a daemon restart, and
no credential is ever stored with the run. `/goal` and `/loop` use the selection of the
session they are typed in; the others use the launching process's selection. A step's own
`model` still overrides the model the recipe names.

A turn fails rather than falling back to another model when its recipe cannot be resolved:
`execution_recipe_incompatible` when a configuration file the client loaded has changed
since the run started, `execution_recipe_unavailable` when one is missing or the named
profile or pool has no usable credential.

Some selections cannot be recorded, and starting a run with them fails with the reason
instead of silently using the daemon's configuration:

* A key read from an environment variable, such as `XAI_API_KEY`, exists only in the
  launching shell. `bcode auth import --selected` saves it to your vault as an auth profile
  and switches your model selection to it; `bcode goal` and `bcode workflows run` offer to
  do this when they run in a terminal.
* An account chosen with account routing, or an external connection such as another coding
  agent's sign-in, cannot be recorded yet; select an auth profile or pool for the model.
* Configuration given as inline overrides has no file to read again.

Restoring a recipe reads the configuration files the client loaded again, verified by content
digest. By default any such file is read, including symlinks into a store such as Nix's;
`[config_recovery] reads = "confined"` limits reads to the working directory, the
configuration directory and `allowed_roots`.

Runs started without a launching client, such as trigger-started runs and evaluation runs,
use the daemon's configuration. A daemon older than this behavior ignores a recorded
selection and uses its own configuration.

### `script` (provided by plugins)

Runs a script: `runtime` (`js` or `lua`) and `entry`, the script's file name beside the
definition. Discovery reads the entry and inlines it as `source`, so the definition's hash pins
the code a run executes. Saving the definition from the editor leaves that text out again, so
later edits of the script file take effect. Running it needs the runtime's plugin. See
[Script workflows](#script-workflows).

```toml
[[steps]]
key = "triage"
kind = "script"
runtime = "js"
entry = "triage.js"
input = "input"
```

### Plugin steps (provided by plugins)

`kind = "<plugin>.<op>"`, with optional `version` (default 1) and `config`, a static value
passed to the plugin. The plugin name `bcode` is reserved. Plugin steps validate whether or
not their plugin is installed, but a run is admitted only while every plugin step's kind is
provided: otherwise starting it is refused with `step_kind_unavailable`, and a trigger's event
[waits](#delivery-guarantees). A plugin that becomes unreachable during a call fails the step
as a transient `plugin_unavailable`. When the plugin declares schemas for the step's input,
config or output, a value outside them fails the step. See [Extending workflows with
plugins](#extending-workflows-with-plugins) for writing one.

### `shell.exec`

Runs one shell command (`bash -o pipefail -c`; `cmd /C` on Windows) and captures its result.

```toml
[[steps]]
key = "test"
kind = "shell.exec"
effect = "idempotent"   # safe to rerun after a crash
config = { command = "cargo test", transient_codes = [75] }
```

| Field | Where | Meaning |
|---|---|---|
| `command` | `config`, or the step input when `config` has none | Required. |
| `cwd` | step input, then `config` | Working directory. Relative paths resolve against the run's working directory, which is also the default. |
| `env` | `config`, then step input (the input wins per name) | Extra environment variables. |
| `inherit_env` | `config` | Names of private variables that the command inherits all the same, such as `["GH_TOKEN"]`. |
| `stdin` | step input | Text written to standard input. |
| `max_output_bytes` | `config` | Bytes kept of stdout and of stderr each (default 1 MiB); the rest is dropped and flagged. |
| `success_codes` | `config` | Exit codes that complete the step (default `[0]`). |
| `transient_codes` | `config` | Failing exit codes that are retryable. Others fail terminally. |

The output is `{ exit_code, signal, success, stdout, stderr, stdout_truncated,
stderr_truncated, duration_ms }`. A failing exit fails the step with `exit_status`, carrying
the same object as the error's detail.

The command inherits the environment of Bcode without the private variables that `shell.run`
removes too:

* `GH_TOKEN` and `GITHUB_TOKEN`
* `ACTIONS_ID_TOKEN_REQUEST_TOKEN` and `ACTIONS_ID_TOKEN_REQUEST_URL`
* `BCODE_IPC_ENDPOINT`, `BCODE_IPC_ENDPOINT_NAMESPACE`, `BCODE_DAEMON_LOG` and
  `BCODE_EXECUTABLE_DIGEST`
* `BCODE_CONFIG`, `BCODE_CONFIG_TOML`, `BCODE_MODEL_PROFILE`, `BCODE_MODEL_PROVIDER`,
  `BCODE_PROVIDER`, `BCODE_AUTH_PROFILE`, `BCODE_OPENAI_MODEL`, `BCODE_XAI_MODEL`,
  `BCODE_BEDROCK_MODEL`, `BCODE_OPENAI_AUTH_PROFILE` and `BCODE_XAI_AUTH_PROFILE`, which chose the
  settings of whatever command started the server; a `bcode` in a step uses your ordinary configuration, or the file that `env` names
* those that an application which hosts Bcode registers
* those in the configured `tools.shell.remove_env`

A step that needs one of the first four groups names it in `inherit_env`; the value comes from the
environment and appears neither in the workflow nor in its run:

```toml
[[steps]]
key = "pull-request"
kind = "shell.exec"
config = { command = "gh pr create --fill", inherit_env = ["GH_TOKEN"] }
```

The last two groups stay private: naming one of those in `inherit_env` fails the step with
`shell_configuration`. So does a shell configuration (`bcode.toml`) that cannot be read, and the
command does not start. A variable that `env` names is always set.

> **Upgrading:** earlier versions passed every variable on. A step that runs `gh`, or another
> program that reads one of these variables, now needs `inherit_env`.

`shell.exec` is `unsafe` by default: a command cut off by a crash is not rerun, and the step
fails as `interrupted`. Declare `effect = "idempotent"` on steps that are safe to repeat. An
abort or a step timeout kills the command.

The step belongs to the shell plugin (`bcode.shell`) and is available while that plugin is
enabled. With the shell plugin disabled, starting a workflow with a `shell.exec` step is
refused with `step_kind_unavailable`, naming the step.

## Expressions

`when`, `input`, `output_from`, `over`, `until`, `signal_key`, wait `prompt`, `params` and
sleep `until` are
[CEL](https://cel.dev) expressions, written as strings. They are deterministic: no clock, no
randomness, no I/O, and bounded in source size, iterations and result size.

| Variable | Available |
|---|---|
| `input` | Everywhere: the run's input. |
| `params` | Everywhere: the run's parameters. |
| `steps.<key>.output`, `steps.<key>.status` | Steps of the same block that the expression's step needs, directly or through other needs. A block's `output_from` sees all of its steps. |
| `item`, `index` | Inside a `map` body. |
| `iteration`, `previous` | Inside a `loop` body and its `until`. |
| `output` | A `loop`'s `until`. |

Nested bodies inherit `input` (replaced by a `map` or `loop` step's own `input` when it has
one), `params` and the enclosing `item`/`index`/`iteration`/`previous`, but `steps` always
means the steps of the expression's own block. A step that
runs alone as a `map` or `loop` body sees no `steps`.

Validation compiles every expression and reports variables out of scope, including reading
`steps.<key>` without needing `<key>`, which would race with that step. Reading `steps` by a
computed key cannot be checked and is reported as a warning.

## Schemas

Every schema in a definition (`input`, `params`, `output`, step `output`, `wait` `schema`,
agent `response.schema`) must itself be a valid JSON Schema. The default draft is 2020-12; a
`$schema` keyword selects another. References resolve only inside the schema: remote and
file references are rejected.

Schemas are enforced at runtime:

* the run input and parameters are checked when the run is admitted, and a mismatch refuses
  the run;
* a step's output is checked when it completes, and a mismatch fails the step with
  `output_schema_violation`, which is not retried;
* a signal value is checked on delivery, and a mismatch rejects the delivery while the step
  keeps waiting.

## Policies

```toml
[policy]
pool = "reviews"        # named concurrency pool configured on the engine
priority = 5            # higher runs are scheduled first
retry = 2               # default retry policy for steps without one

[policy.limits]
max_concurrency = 8         # tasks of one run running at once
max_depth = 3               # call nesting depth
max_descendants = 50        # child runs below the root run
max_wall_time_ms = 3600000  # the run is aborted past this
```

All limits are optional; nothing is capped unless you set it.

A policy cannot restrict what the steps may do. `permissions = "<profile>"` is reserved for that and
nothing enforces it yet, so a definition or submission with it is refused
(`permission_profile_unsupported`) instead of running without the restriction. The rules of each
step's agent apply: give the steps an agent with
[the rules they need](permissions.md#config-shape).

Pools are configured on the engine, each with the most tasks it may run at once, and each
daemon's engine enforces its own pools over the runs it drives. Each run is driven by one daemon
at a time, so with one daemon a pool is a global bound; with several daemons sharing a store,
each applies the bound separately, and the total can reach the limit times the number of
daemons. Give each daemon its share of the limit when that matters. A task holds a pool slot,
like a `max_concurrency` slot, while one of its phases executes. A task that is waiting,
sleeping or parked on external work it will reattach to holds none.

A retry policy is `{ max_attempts, initial_backoff_ms, max_backoff_ms, multiplier_percent }`.
`max_attempts` counts the first attempt. Retries apply only to transient failures; schema
violations, denials, cancellations and timeouts are terminal. A step's own `retry` replaces
the definition's default; a called run uses its own definition's default.

A step's `timeout` covers the step from its first start, retries included. When it passes,
the step's owned work is aborted first and the step then fails with `timeout`. A `wait`
step's `timeout` is its signal deadline instead, governed by `on_timeout`.

## Triggers

A trigger starts runs of a workflow when something happens: a schedule ticks, a signal or
webhook arrives, files or a repository change. A **binding** attaches one trigger to one
workflow, in the definition's `triggers` list or in configuration.

```toml
[[triggers]]
name = "nightly"          # optional; defaults to the kind
kind = "cron"
config = { schedule = "0 3 * * *", timezone = "Europe/Berlin" }
input = "{'scheduled_at': event.scheduled_at}"
```

| Field | Meaning |
|---|---|
| `kind` | Required. The trigger kind: `manual`, `cron`, `signal`, or one a plugin provides. |
| `name` | The binding's name, unique within the workflow. No whitespace, `#` or `/`. Defaults to the kind, so two bindings of one kind need names. |
| `config` | The kind's configuration, checked against the kind's schema. |
| `input` | Expression for the run's input; the event's payload when absent. |
| `params` | Expression for the run's parameters; `null` when absent. |
| `working_directory` | Expression for the directory the run works in, an absolute path, such as `event.repo`. Runs a trigger starts have no working directory otherwise, so their `agent` steps and relative `shell.exec` steps cannot run. |

A binding's identity is `<workflow>#<name>`, such as `nightly-check#nightly`, where
`<workflow>` is the name the workflow is run by (`<package>/<export>` for a package export).
It never depends on where the file lives or where bcode runs, so moving the file or deploying
bcode elsewhere keeps the binding's position. Configuration can add bindings to any workflow
with the same fields plus `workflow`; a configured binding must not reuse a name the
workflow's own bindings use.

The `input`, `params` and `working_directory` expressions read two variables:

| Variable | Holds |
|---|---|
| `event` | The event's payload; each kind below lists what it puts there. |
| `trigger` | `binding`, `workflow`, `kind` and `event_id`. |

The run's `input` and `params` are not in scope; validation reports any other variable, an
expression that does not compile, an unknown kind (a warning: the binding validates but does
not start until a plugin provides the kind), and configuration that does not match the kind.

Mappings are also checked against the workflow's `input` and `params` schemas when the binding
is bound, as far as that is possible before an event arrives:

* a workflow whose `params` schema rejects `null` needs a `params` mapping
  (`trigger_params_required`);
* a mapping that reads neither `event` nor `trigger` is evaluated, and its value must match the
  schema;
* a mapping that builds an object literal must supply every property the schema requires, and
  only declared properties when the schema sets `additionalProperties = false`.

These are errors (`trigger_mapping_mismatch`): the binding does not start. What depends on the
event is checked when the event is admitted: an event whose mapping fails, whose input or
parameters the schemas reject, or whose working directory is not an absolute path, can never
fit. It is consumed without a run, and the binding's status shows why. An event whose run only
cannot start now is not consumed (see [Delivery guarantees](#delivery-guarantees)).

Mapping parameters is how one [template](#templates) serves several triggers: bind it once
per trigger, each binding with its own mapping. Two configured bindings of a `deploy` template
whose parameters name an environment:

```yaml
- workflow: deploy
  name: staging
  kind: signal
  config: {name: push}
  params: "{'env': 'staging', 'canary': event.canary}"
- workflow: deploy
  name: release
  kind: signal
  config: {name: release}
  input: "{'tag': event.tag}"
  params: "{'env': 'prod'}"
```

### `manual`

Marks a workflow as launched by hand: `/workflows`, `bcode workflows run`, or agent tools. It
takes no configuration and produces no events.

### `cron`

A durable schedule.

```yaml
triggers:
  - kind: cron
    config:
      schedule: "*/15 9-17 * * MON-FRI"
      timezone: America/New_York
      missed: all
      max_catch_up: 4
```

| Config | Meaning |
|---|---|
| `schedule` | Required. Five fields (minute, hour, day of month, month, day of week), or six with seconds first. Ranges, steps, lists, names (`MON`, `JAN`), `L`, `W` and `#` are supported. |
| `timezone` | IANA zone the schedule is read in, such as `Europe/Berlin`; UTC by default. |
| `missed` | What happens to ticks that passed while no daemon ran the binding: `skip`, `latest` (default) or `all`. |
| `max_catch_up` | The most missed ticks `all` fires, newest kept (default 10, at most 1000). |
| `grace_ms` | How late a tick may fire and still count as on time (default 60000). |

The binding's cursor is the last tick it handled. When a daemon starts the binding it looks at
the ticks since then:

* the newest one fires as usual when it is no older than `grace_ms`;
* the others, and the newest when it is older, are missed: `skip` drops them, `latest` fires
  only the newest, and `all` fires each, oldest first, up to `max_catch_up`.

A binding's first start records the current time, so ticks before the binding existed are
never missed. A tick whose run cannot start now waits as any other event does, and the policy
decides about it when the binding starts again: with `skip`, one that waited longer than
`grace_ms` is dropped.

Each tick's event identity is its UTC time, such as `2026-01-01T03:00:00Z`.
`event` holds `scheduled_at` (in the schedule's timezone), `scheduled_at_ms`, `fired_at_ms`,
`missed` and `schedule`.

### `signal`

Named events from outside. `bcode workflows signal <name> --json '<payload>'` emits one; its
payload becomes `event`. Each event carries an identity chosen by the sender, and sending the
same identity again returns the run it started instead of starting another.

| Config | Meaning |
|---|---|
| `name` | The signal name; defaults to the binding's name. Several bindings may share a name, and a signal sent under it reaches each of them. A binding can also be addressed by its identity, `<workflow>#<name>`. |
| `webhook` | Accept webhook deliveries (default `false`). |
| `require_verified_token` | Refuse webhook deliveries whose token the daemon did not verify (default `true`). |

Webhooks arrive through an opt-in, token-authenticated HTTP listener in the daemon. It is off
until you configure it under the workflow plugin's configuration:

```toml
[plugins.config."bcode.workflow".webhook]
enabled = true
bind = "127.0.0.1:8787"       # loopback only; any other address is refused
token_env = "BCODE_WEBHOOK_TOKEN" # or token = "..."
# max_body_bytes = 1048576
# forward_headers = ["x-hub-signature-256"]
```

Deliveries are `POST /webhooks/<target>`, where `<target>` is a signal name or a binding
identity with `#` written `%23`. Every request must carry the token, as
`Authorization: Bearer <token>` or `X-Bcode-Webhook-Token: <token>`; anything else is refused
with `401` before it reaches a binding. The listener answers `202` with each binding's outcome
(`admitted` or `existing`), `404` for an unknown target, `409` for a binding that does not
accept webhooks and `503` when a binding's run cannot start now: nothing keeps the delivery, so
send it again later. White space around the configured token is ignored. Exposing it beyond the
machine (a tunnel or proxy) is up to you.

A delivery's event identity is the sender's delivery identity (`X-GitHub-Delivery`,
`X-Delivery-Id`, `Idempotency-Key` or `X-Request-Id`), or a hash of its content when there is
none, so redeliveries find their run. `event` holds `body` (parsed JSON for a JSON content
type, otherwise the text), `headers` (`user-agent`, the GitHub event headers and any
configured ones, lowercase), `content_type` and `token_verified`.

### Repository and file triggers

The git plugin (`bcode.git`) provides three kinds on top of the live change detection that
keeps `bcode git` current. Each reads the repository's state when something changes there and
compares it with the binding's cursor, so a restarted daemon picks up exactly where the last
one stopped and an event is never admitted twice. `repo` is an absolute path to the
repository or a directory inside it.

| Kind | Config | One event per | `event` |
|---|---|---|---|
| `git.commit` | `repo`, `branch` (a name such as `main`, or a full ref such as `refs/remotes/origin/main`), `first_parent` (default `false`) | new commit on the branch, oldest first | `commit`, `parents`, `author`, `time`, `subject`, `branch`, `repo` |
| `git.ref` | `repo`, `refs` (globs, default `["refs/heads/*"]`) | ref created, moved or deleted | `ref`, `change` (`created`, `moved` or `deleted`), `before`, `after`, `repo` |
| `fs.change` | `repo`, `paths` (globs relative to the worktree root) | batch of changes found together | `added`, `modified`, `removed`, `repo` |

In globs `*` stops at `/` and `**` crosses it. Watch a pushed or fetched branch with
`git.ref` over `refs/remotes/origin/*`. `fs.change` sees tracked files and untracked files that
are not ignored, compared by content.

A binding's first start records the current state, so history before the binding existed is
not replayed. A commit's event identity is its object name; ref and file events are numbered
from the cursor.

```toml
[[triggers]]
name = "main"
kind = "git.commit"
input = "{'commit': event.commit, 'subject': event.subject}"
working_directory = "event.repo"   # the run's steps work in the repository
config = { repo = "/Users/me/src/app", branch = "main" }
```

### Delivery guarantees

* **Exactly-once admission.** An event's run is admitted with the idempotency key
  `trigger/<binding>/<event_id>`, and the binding's cursor moves to the event's position in the
  same transaction. A crash before that transaction loses neither: the trigger restarts from
  the old position and produces the event again. A crash after it leaves both durable: the
  trigger resumes past the event, and an event produced again anyway finds its existing run.
* **Events wait for what is missing.** An event whose run cannot start for the moment, such as
  one of a workflow with a step of a disabled plugin, is not consumed: the cursor stays, and the
  binding backs off with the reason. Once the plugin is enabled again the event starts its run.
  Only an event that can never fit is dropped, and `bcode workflows triggers` shows it. Signals
  and webhooks have no queue: the sender gets the reason and sends the event again, under the
  same identity.
* **One owner per binding.** Daemons sharing a store take a lease per binding, so one daemon at
  a time runs each trigger; another takes over when the holder stops or its lease expires.
  A daemon that lost a binding can neither admit runs for it nor move its cursor. Signals and
  webhooks need no lease: any daemon accepts them, and the idempotency key keeps them
  exactly-once.
* **Supervision.** A trigger that fails or crashes is restarted with exponential backoff; the
  backoff starts over once it admits an event again. A trigger that finds its configuration
  wrong is shown as failed and starts again only when its configuration changes, or in another
  daemon. Each binding reports its health (running, on standby behind another daemon, backing
  off, failed, finished), its cursor, its last event and its diagnostics.

## Running workflows in bcode

The bundled workflow plugin (`bcode.workflow`) runs workflows inside the bcode daemon. It is
enabled by default. Disable it like any plugin (`[plugins] disabled = ["bcode.workflow"]`);
bcode keeps working without it, and runs it stored stay in the store until a daemon with the
plugin enabled picks them up.

```sh
bcode workflows list                        # the catalog, seen from the current directory
bcode workflows validate review.workflow.toml
bcode workflows run review --input '{"files": ["a.rs"]}' --wait
bcode workflows watch <run>                 # follow a run until it ends
bcode workflows inspect <run> --json
bcode workflows signal <run> approve approval --json '{"approved": true}'
bcode workflows signal deploy --json '{"version": "1.2.0"}' --event-id release-1.2.0
bcode workflows triggers                    # every trigger binding's health, and why it waits
bcode workflows abort <run> --reason "superseded"
bcode workflows                             # the interactive UI
```

* `run`, `list` and `validate` resolve definitions from the current directory as the
  workspace; the run's steps work in that directory.
* `signal` with a run, a target and a signal delivers a value to a waiting step (`approve`)
  or task (`t7`). `signal` with only a name emits a named event to every `signal` trigger
  with that name, or to one binding named `<workflow>#<binding>`; resending an event id
  returns the runs it started. It exits with `3` when every trigger that listens refused the
  event.
* `run` without `--wait` prints the run id and exits `0`; `--headless` only changes the
  output of `run --wait`. `run --wait` and `watch` exit with `0` (completed), `1` (failed), `2`
  (aborted), `3` (usage or validation error) or `4` (infrastructure error). Both follow the run
  through a lost connection and give up when it stays away for a minute.

### In the terminal UI: `/workflows`

`/workflows` (or **Workflows: Open** in the command palette) opens the workflow UI over the
whole chat screen. `/workflows <name>` opens it at the launch form of that catalog entry, and
`/workflows <run-id>` at that run; the composer completes the argument with catalog entries,
the workflows of recent runs and recent run ids. It has three areas, switched with `1`, `2`,
`3` or `[`/`]`:

* **Discover:** the catalog seen from the session's working directory, with each entry's
  outline and diagnostics. `r` opens the launch form, built from the definition's input
  schema; `ctrl+s` starts the run. A run started here belongs to the chat session, so its
  agent steps run as child sessions of it.
* **Runs:** the run list and the live run graph. The graph grows as tasks appear; `map` and
  `loop` steps form clusters (`space` folds one). The inspector beside the graph has an
  overview, input and output, attempts, signals and gates (`a` approve, `d` deny, `i`
  answer), the agent step's session, and the definition and lineage. The Session tab shows
  what the session is doing and its latest messages, refreshed while the tab is open. `o`
  opens the selected agent step's session in bcode's chat view; leaving the chat with bcode's
  exit key (`ctrl+d` by default) returns to `/workflows` where you left it.
  A step [blocked on a person](#blocked-on-a-person) is marked `⚠` on the graph and counted
  `⚠N` in the run list. Selecting it lists what its session waits for, read every two seconds
  while it stays selected and blocked, with an action for each request: **Approve**,
  **Approve and remember** (when the request's policy offers it) and **Deny** for a
  permission, **Answer in its session** for a question or form, and **Open the inbox**. With no
  gate on the step, `a` approves its first pending permission, `m` approves and remembers it
  and `d` denies it; `I` opens the inbox. Decisions go to the permission's owner exactly as
  `bcode inbox approve|deny` sends them; questions are answered in their session.
* **Author:** the same graph as an editor; `ctrl+s` saves the definition to its file, in the
  file's format. A file with something the editor does not show, such as an unknown field, is
  not saved over: fix it in the file first. A script workflow opens read-only: edit its source
  in your own editor. Quitting or opening another definition with unsaved changes asks first:
  `d` discards them, and any other key keeps them.

`y` copies the selection's id. `esc` clears the search or moves focus back to the list;
`q` or `ctrl+c` closes the UI. Every key is an action in a
`workflows.*` scope, rebindable like bcode's own:

```toml
[tui.keybindings.scopes."workflows.plane"]
"ctrl+f" = "bcode.workflows.plane.fold"
space = ""                                  # unbind
```

When an agent starts a run with `workflow.run`, the transcript shows a card of the run: its
status, each step's status and the steps blocked on a person, as they were when the tool
returned.

### The standalone app: `bcode-workflows`

`bcode-workflows` is the same UI and command line as a separate binary
(`cargo build -p bcode_workflow_ui_standalone`). It talks to the installed bcode: `--bcode
<path>`, else `BCODE_BIN`, else `bcode` on `PATH`, whose daemon it starts when none is
running for the current state and configuration scope. It takes the same subcommands as
`bcode workflows`, plus `-C <dir>` to run as if started in `<dir>`:

```sh
bcode-workflows                     # the UI, full screen
bcode-workflows ui review           # the UI, at the launch form of `review`
bcode-workflows list
bcode-workflows run review --wait --json
bcode-workflows watch <run>
```

In the standalone UI (and in `bcode workflows`), `o` opens an agent step's session with
`bcode tui <session>` on the same terminal and returns to the workflows when it exits. Both
present bcode's theme: `[tui.theme]` under the palette and profile chosen in bcode's
appearance picker, followed as they change.

### Agent tools

The workflow plugin gives agents five tools. Their inputs are typed JSON schemas and their
results are compact JSON.

| Tool | What it does |
|---|---|
| `workflow.run` | Starts a catalog workflow (`workflow`) or an inline definition (`definition`) with `input` and `params`. Returns the run id and status; with `wait: true` it blocks until the run ends (or `timeout_ms`) and returns the output or error and every step's status. |
| `workflow.spawn` | Inside an agent step only: adds child tasks under the step. Each task is an `agent` (`prompt`, optional `model`, `profile`, `output_schema`, `input`), a `call` of a catalog workflow, or a `map` of one prompt or workflow over `items`. By default it waits for the `join` (`all_settled`, `fail_fast` or `any`; the losers of `fail_fast` and `any` are aborted) and returns each task's status and output. |
| `workflow.edit_plan` | Typed plan edits (`add_step`, `replace_step`, `remove_step`, `set_needs`) on steps that have not started; by default on the plan that contains the calling step. |
| `workflow.context` | Reads workflow state. Inside an agent step the default view is the caller's run, step, input and the outputs of the steps it depends on. Other views: `tasks`, `task`, `outputs`, `documents` and `children` (what the step spawned), paginated with `offset` and `limit` and projected with a JSON `pointer`. |
| `workflow.signal` | Delivers a signal to a waiting `step` or `task`: `{"signal": "approval", "step": "gate", "value": {"approved": true}}`. |

A session started by an `agent` step knows its run and step: the step commits the session's id
before the session starts, and the tools find the step through it. Inside a step:

* `workflow.run` starts a **child run** of the step. It inherits the run's pinned policy, so
  `max_depth` and `max_descendants` bound recursion through child runs. The child run is
  owned by the step: when the step's agent finishes, the step waits for the child run to end
  before it reports its output, and aborting the step (or its run) aborts the child run
  first, even when another daemon drives it.
* `workflow.spawn` adds tasks owned by the step. They appear in the run's graph under the
  step (`review/security`, `review/files[0]`). The `join` is recorded with them and applied by
  the engine, whether or not the tool still waits and across restarts: under `fail_fast` a
  failed task aborts the rest, and under `any` a completed task does. When the step's agent
  finishes, the step waits for them to settle before it reports its output; aborting the step
  aborts them.
* `workflow.signal` and `workflow.edit_plan` reach the runs of the step's call tree. Outside a
  workflow they reach the runs the calling session started.

The default `build` agent is offered all five; `plan` is offered only `workflow.context`.
`workflow.context` only reads and needs no permission. The other tools start or change work:
they ask by default, under the permission category `workflow`. Their limits are configurable:

```toml
[plugins.config."bcode.workflow".tools]
max_spawn_depth = 3          # agents nested through workflow.spawn, the caller included
max_spawn_tasks = 64         # tasks one workflow.spawn adds, counting each map element
max_wait_ms = 1800000        # the longest a tool waits for a run or a join
```

### Where things live

* Runs are stored in `<state dir>/workflow/workflows.db`. Every daemon sharing that state
  directory, of any bcode version, can admit runs. Each run is driven by the one daemon that
  holds its lease; a daemon that stops releases its leases, and one that dies loses them
  after `lease_ttl_ms`, when another daemon takes the runs over and continues them.
* The daemon binds the triggers of definitions in `<config_dir>/workflows`,
  `<state_dir>/workflows`, the configured `repositories`, and the configured
  `trigger_workspaces`. It rediscovers them every 30 seconds.

### Configuration

```toml
[plugins.config."bcode.workflow"]
host = true                       # drive runs and triggers in this daemon
lease_ttl_ms = 30000              # how long a silent daemon keeps its runs
start_delay_ms = 1500             # delay before an idle daemon starts driving runs
state_dir = "/var/lib/bcode-wf"   # store directory (default <state dir>/workflow)
repositories = ["/srv/workflows"] # extra discovery roots
trigger_workspaces = ["/src/app"] # workspaces whose own definitions' triggers are bound

[plugins.config."bcode.workflow".tools]
max_spawn_depth = 3               # see Agent tools

[[plugins.config."bcode.workflow".bindings]]
workflow = "nightly-check"
kind = "cron"
config = { schedule = "0 3 * * *" }
```

### Programmatic access

The daemon serves workflows as the plugin service `workflow/v1`, declared in BPDL
(`plugins/workflow-plugin/models/bpdl/workflow.bpdl`) and generated into
`bcode_workflow_plugin_models::contract`; callers exchange the generated client's checked frames.
The records it carries are declared there too: the engine's data model (`workflow-model` in
`packages/workflow/models/bpdl/workflow-contracts.bpdl`) and the UI's snapshots and control
targets (`workflow-ui-model` in `packages/workflow-ui/models/bpdl/workflow-ui.bpdl`).
Identities are distinct BPDL newtypes (`RunId`, `TaskId`, `StepKey`, `Timestamp`, ...) that
travel as their plain values, and a definition travels as its canonical JSON.
`bcode_workflow_ui_client` wraps the service as a typed `WorkflowClient` and as a `ServiceHost`
that the workflow UI and command line run on. Live views are long polls: `watch-run` returns a
run's new commits and its state after them, and `watch-runs` and `watch-catalog` return the run
list or catalog when they change.

## Evaluating workflows

`bcode eval` runs workflows with the `workflow` executor. Each repetition starts a run in an
isolated daemon (the variant's `config_toml` overlay applies, as for agent variants), working
in the case workspace, follows it through `watch-run` until it ends or the case deadline
passes (then it aborts the run), and captures:

* `workflow-run.json`: the final run snapshot;
* `workflow-steps.json`: every task's step, kind, status, attempts, timing, child session,
  output and error;
* `stdout.log`: the run output;
* `oracle.json` and the measurements `workflow.wall_time_ms`, `workflow.timed_out`,
  `workflow.run_completed`, `workflow.completion_claimed`, `workflow.oracle_passed`,
  `workflow.false_completion`, `workflow.artifact_correct`, `workflow.preservation_passed`,
  `workflow.tasks`, `workflow.failed_tasks`, `workflow.agent_steps`, `workflow.iterations`
  (judged loop iterations) and `workflow.step.<step>.duration_ms`.

The variant's `metadata.workflow` configures it; a case's `metadata.workflow` overrides fields:

```toml
[[variants]]
id = "goal-solo"
executor = "workflow"
[variants.metadata.workflow]
definition = "goal"                      # a catalog name: definition, package export or template
files = ["definitions/x.workflow.yaml"]  # optional: copied into the workspace's .bcode/workflows
params = { objective = "{{prompt}}", agents = "solo" }  # "{{prompt}}" becomes the case prompt
success_pointer = "/status"              # where the output says whether the run succeeded
success_values = ["achieved"]
oracle_command = "python3 '{{suite_dir}}/oracles/check.py'"  # hidden grading, exit code 0
answer_file = "answer.json"              # grade a delivered file instead of the output
expected_json = { sum = 4 }
expected_contains = ["done"]
preserve_files = ["input.json"]          # must stay byte-identical
expect_rejection = false                 # a negative control must not claim success
```

A repetition passes when the run claims success, the preserved files are unchanged and the
grading (when any is configured) passes; a negative control passes when the run completes and does
not claim success, and one that crashes was not measured. `workflow.false_completion` is a claimed success that grading, preservation or the
control contradicts. `scripts/check-swarm-eval.sh` runs the offline suites in
[`fixtures/evals/swarm`](../fixtures/evals/swarm) and
[`fixtures/evals/workflow`](../fixtures/evals/workflow) against the fake provider; the coding
and representative suites there need a real model.

## Discovery

bcode looks for definitions in these roots, highest precedence first:

1. `<workspace>/.bcode/workflows`
2. `<workspace>/workflows`
3. configured repository roots, all with equal precedence
4. `<config_dir>/workflows`
5. `<state_dir>/workflows`
6. templates contributed by plugins

Scans are bounded and not recursive: each root's own files, plus package directories directly
inside it. Hidden entries are ignored. Package members may be script files too.

When several sources define the same name, the highest-precedence one is used and the others
are shadowed. Two sources of equal precedence with the same name are ambiguous, and neither
runs until one is renamed. A source that fails to read, parse or validate stays in the
catalog with its diagnostics and does not run; it still shadows lower-precedence copies, so a
broken file is never silently replaced by another one.

Diagnostics carry a code, the step path (such as `reviews/inspect`), a severity and, for
TOML files and for syntax errors in every format, a line and column.

Discovery only reads. Script files and script entries are loaded under discovery's own limits,
much tighter than a run's: 500 ms and 16 MiB per file, and 5 s for all the scripts of one
discovery. Each export (`workflow`, `outline`, `meta`) may be at most 1 MiB as JSON, the same
bound a definition file has. A script past a limit is cataloged as invalid with
`script_time_limit`, `script_memory_limit`, `export_too_large` or, once the discovery's script
time is spent, `discovery_budget_exhausted`; discovery carries on with the other files.

## Script workflows

A workflow can also be a program. A script file is discovered as
`<name>.workflow.js`, `.mjs`, `.ts` or `.lua`. Each language's runtime is a bundled plugin,
enabled by default: `bcode.workflow-js` (QuickJS; TypeScript types are stripped) and
`bcode.workflow-lua` (Lua 5.4). Disable one like any plugin:

```toml
[plugins]
disabled = ["bcode.workflow-lua"]
```

Files in a disabled runtime's language stay in the catalog as invalid, with a
`runtime_disabled` diagnostic naming the plugin, and a `script` step in that language fails
with the same message. A file is one of two things:

* **A static definition.** When the module exports `workflow` as data, the file is read
  exactly like TOML: the same shorthands, validation and content hash. Scripts are a
  convenient way to build definitions with loops and helper functions.
* **A script workflow.** Otherwise its entry point runs as the single step `main` of a
  definition named after the file. The definition carries the source, so a run always
  executes the code it was started with.

```js
// review.workflow.js
export const meta = { description: "Review files in parallel", input: { type: "object" } };
export const outline = [{ key: "reviews", kind: "map" }, { key: "report", kind: "agent" }];

export default async function (wf) {
  const reviews = await wf.map(wf.input.files, (file) =>
    wf.agent({ prompt: "Review this file.", input: { file } }),
  );
  return await wf.agent({ key: "report", prompt: "Merge these reviews.", input: { reviews } });
}
```

```lua
-- approval.workflow.lua
return {
  main = function(wf)
    local draft = wf.agent({ key = "draft", prompt = "Draft it.", input = wf.input }):await()
    local verdict = wf.wait("approval", { key = "approve", schema = { type = "object" } }):await()
    return { draft = draft, approved = verdict.approved }
  end,
}
```

A JavaScript module exports its entry point as `default` (or `main`); a Lua chunk returns a
function or a table with `main`. Both may export `meta` (`description` and `input`, `output`
and `params` schemas) and `outline`, the children the script expects to create, as
`{ key, kind, needs, label }` entries keyed as the script keys them. The catalog previews a
script with an outline as its declared steps, and one without as a single script node.
[`examples/workflows/scripts`](../examples/workflows/scripts) has a fan-out review in
JavaScript and an approval loop in Lua.

### The `wf` API

| Call | What it does |
|---|---|
| `wf.input`, `wf.params` | The step's input and the run's parameters. |
| `wf.agent(spec)` | A child bcode session; `spec` holds the [`agent`](#agent-provided-by-plugins) fields plus `input`. |
| `wf.step(kind, input, options)` | A task of any registered kind, such as `shell.exec`; `options.config` and `options.version` as for [plugin steps](#plugin-steps-provided-by-plugins). |
| `wf.call(workflow, input, options)` | A child run of another workflow, by name or with `options.hash`. |
| `wf.map(items, fn)` | Calls `fn(item, index)` for each item and joins the results like `wf.all`. With an async `fn` in JavaScript it returns a promise, not a handle. |
| `wf.map(items, spec)` | A durable [`map`](#map) task over a definition body: `spec.body`, `join`, `concurrency`. |
| `wf.wait(signal, options)` | Waits for a typed signal, whose name must not contain `/`; `schema`, `timeout_ms`, `on_timeout`, `signal_key`, `prompt`. |
| `wf.sleep(ms)`, `wf.sleep({ until })` | A durable timer. |
| `wf.all(handles)` | Every output in order; the first failure aborts the others and is thrown. |
| `wf.allSettled(handles)` (`wf.all_settled` in Lua) | Every outcome, `{ status, value }` or `{ status, error }`, once all have settled. |
| `wf.any(handles)` | The first output; the others are aborted. Throws once every member has failed. |
| `wf.now()`, `wf.now({ key })` | The engine clock in epoch milliseconds, recorded so reruns read the same value. |
| `wf.document(id)` | A run document with `get()` and `set(value)`, shared by the whole run. |
| `wf.log(...)` | A line in the step's log (`console.log` and `print` too). |

Every child call also takes `key`, `timeout_ms`, `retry`, `output` (a schema the child's output
must match) and `effect`, and returns a handle. In JavaScript a handle is awaitable; in Lua,
`handle:await()` returns the output. A failed child raises an error with `code`, `message` and
`status`; catch it with `try` or `pcall` to handle it. A call that cannot work raises
`invalid_call` where it is made: in JavaScript also one given a promise, or a value holding a
promise or a handle nobody awaited. `workflow-js-plugin` ships `wf.d.ts`
with types for the whole API.

### How a script runs

A script runs as one durable task, and its calls create child tasks under it. When the script
awaits a child that has not finished, the execution stops there, the task waits without
holding a thread, and once the child settles **the script runs again from the top**. On the
way back down, each call finds the child its key names and attaches to it, taking its result
if it has finished, instead of starting another. A crash or restart is handled the same way.

This has consequences:

* **Keys.** A call's key is `options.key` when given, otherwise its position among the
  unkeyed calls in its scope (`#0`, `#1`, ...). Calls `wf.map`'s function makes before its
  first `await` are scoped under `<map key>[<index>]/`; calls after it belong to the enclosing
  scope. Children appear in the run as `main/<key>`, and a wait's signal is delivered to that
  step key under its `signal_key`, which defaults to the key.
* **Same calls, same order.** Every run of the script must make the same calls in the same
  order up to the point it reached before. If a call's key names a child created for a
  different request, the step fails with `script_call_mismatch` instead of attaching to the
  wrong child.
* **Concurrent branches need keys.** Positions are only stable while the order of calls is.
  Up to the first `await` that finds unfinished children, it is: the script, its input and
  the outcomes it has seen fix it. Past that point one branch of the script (an async
  function, a promise callback) is parked while others go on, and a later run, in which the
  parked branch's children have finished, can interleave the branches differently. So an
  unkeyed call made while any part of the script is parked fails the step with
  `script_unkeyed_call`, naming what is parked; pass `key` to every call in concurrently
  running branches, and to `wf.now` there too: an unkeyed `wf.now()` is recorded by its
  position, so past that point it fails the same way, and `wf.now({ key })` is recorded under
  its key instead. Calls made together before awaiting, such as
  `wf.all([wf.step(...), wf.step(...)])` or a `wf.map` function that returns its call, need no
  keys. Lua scripts have no concurrent branches.
* **Tables in Lua.** `pairs` and `next` go through a table in key order: numbers, strings, then
  booleans. More than one key of another type (tables, functions) has no order that lasts and
  raises an error. The address in `tostring` of a table still differs on every run, so do not
  use it in a call.
* **Effects outside `wf` are yours.** Code between calls runs again on every rerun. Keep it
  free of effects, or make the effects safe to repeat. Run anything with effects as a child.
* **Recorded choices.** `wf.now()` returns the same values on every rerun (by position, or by
  key when given), and `wf.any` and
  `wf.all` decide the same winner or failure once they have decided.
* **Unawaited children end with the script.** When the entry point returns, children it never
  awaited are aborted, so await what you start.

Scripts are sandboxed: no filesystem, network, processes, module imports, ambient time or
randomness, only `wf` and pure standard-library functions. Each execution has a time limit
(`script_time_limit`), a memory limit (`script_memory_limit`) and a bound on nested calls
(an ordinary error, like any stack overflow), and a script that suspends
too many times fails with `script_rerun_limit`. An uncaught error fails the step with
`script_error`.

A breached limit is final. `try`/`catch`, promise handlers, `pcall` and `xpcall` cannot catch
it: the runtime keeps stopping the script, and the step fails with the limit even when the
script caught an error and returned. Only the runtime's own enforcement reports a limit; a
script throwing an error that reads like one (`out of memory`, `not enough memory`) fails with
`script_error`.

## Packages

A package is a directory holding `workflow-package.toml` (or `.yaml`, `.json`):

```toml
name = "release"
version = "0.1.0"
members = ["changelog.workflow.toml", "tag.workflow.yaml", "verify.workflow.toml"]

[exports]
changelog = "changelog.workflow.toml"
tag = "tag.workflow.yaml"
```

* `members` are file names inside the package directory.
* `exports` name the members you can run, as `<package>/<export>`, such as
  `release/tag`. Members that are not exported can still be reached with `call`.
* The package lock is the content hash of each member. An optional `[lock]` table of
  member to hash pins the package: a member whose content no longer matches makes every
  export unrunnable.

Running an export registers its definition and every valid member of its package, so `call`
steps between members resolve.

[`examples/workflows`](../examples/workflows) has three packages: `release`, and two for
everyday git work. `code-review` reviews a diff (`code-review/diff`) or a commit
(`code-review/commit`, which a `git.commit` binding runs for every new commit on a branch, in
the repository the event names). `git-sync` rebases a branch onto its upstream, runs a check,
summarises what came in with an agent and optionally pushes, on demand or on a `cron`
schedule.

## Templates

A template is a definition contributed by a plugin, ranked after every root. It must declare
a `params` schema, which describes what a caller supplies when running it; a template without
one is not runnable. A file with the same name shadows the template. Start one with its
parameters (`start-run` with `params` through the service); its source is listed in the
catalog entry's `template`.

Plugins contribute templates through `workflow-template/v1` (see
[A template](#a-template)). The loop plugin's `loop` and `goal` templates are the bundled
ones; see [Loops and goals](#loops-and-goals).

## Loops and goals

The loop plugin (`bcode.loop`) rebuilds loops and goals as two templates, a `loop.judge`
step, and thin launchers. Disabling the plugin removes all of it. The runs need the workflow
plugin: with `bcode.workflow` disabled, the launchers stay listed but refuse at once, naming
the plugin to enable.

| Launcher | Starts |
|---|---|
| `/loop <prompt> --until <stop condition> [--max <iterations>]` | the `loop` template |
| `/goal <objective> [--until <stop condition>] [--max <iterations>] [--swarm \| --solo]` | the `goal` template |
| `/loop continue [<run>] [--max <iterations>]`, `/goal continue [<run>] [--max <iterations>]` | the same template, continuing a finished run |
| `/goal answer <text>` | nothing new: answers the question the session's newest goal waits on |
| `bcode goal <objective> [options]` | the `goal` template, followed until it ends |
| `bcode goal continue <run> [--max-iterations <n>]` | the `goal` template, continuing `<run>`, followed until it ends |
| `bcode goal answer <run> <text>` | nothing new: answers the question `<run>` waits on |

`/loop`, `/goal` and `bcode goal` take `--pre-approve <tool>[,<tool>]` or `--pre-approve-listed`
to pre-approve tools for the run's agents; without either they show which tools the agents will
likely ask about and how to pre-approve them (see
[Pre-approving tools for a run](#pre-approving-tools-for-a-run)).

The slash commands start the run in the session's directory, as the session's run, so its
agents work in child sessions of the session. In the terminal UI they open `/workflows` on
the new run; their reply also names the run, to follow with `/workflows <run>` or
`bcode workflows watch <run>` where no workflow UI is at hand. `/loop status` and `/goal status` list
the session's newest run's iterations, and the question it waits on; `/loop stop` and
`/goal stop` abort it. `continue` and `answer` act on the session's newest run of the template
unless `continue` names a run.

`bcode goal` takes `--stop-condition`, `--guidance`, `--max-iterations`, `--max-stalled`,
`--agents auto|solo|swarm`, `--session`, `--workspace` and the judgement options below. It
prints a line per judged iteration, the planner's questions with the command that answers
them, and the result, and exits with `0` when the goal was achieved, `1` when it ended
otherwise and `2` when it was aborted. `--detach` only starts the run; `--json` prints the
started run, or the finished run's output. `bcode goal continue` takes `--detach` and `--json`
too. An objective that begins with the word `continue` or `answer` is read as that subcommand.

### Continuing a finished run

A loop or goal that stopped without reaching its stop condition (`exhausted`, `stalled`,
`blocked`, a goal's `unverified`, or a run that failed or was aborted after it had a plan) can
be continued. Continuing reads the finished run and starts a new run of the same template with
the same parameters, session and working directory, a fresh iteration allowance (`--max`, or
the template's default), and a `continues` parameter that names the earlier run and carries
what it established:

* for a goal: its plan, the user's answers to the planner, the checkpoints as last evaluated,
  the evidence and summary of its last iteration, and the evaluator's last handoff (for an
  `unverified` goal, the gaps the verification found). The new run skips planning;
* for a loop: the evidence, summary and handoff of its last iteration;
* `iterations`: how many iterations the goal or loop ran before, across every run it continues.

The earlier run is left as it ended; the `continues` parameter in the new run's input is the
durable link, and `/goal status` shows it. Continuing the same run twice returns the run that
already continues it: the reply says so, and that the run keeps the limit it was started with,
whatever the new `--max` is (with `--json`, `existing` is `true`). A run that is still active,
that reached its stop condition, or a goal that ended before it had a plan, is not continued.

### The `loop` template

Parameters: `prompt` and `stop_condition` (required), `max_iterations` (default 10, at most
200), `max_stalled` (default 3), `judgement` and `continues`. Each iteration is a block of three steps:

1. `work`, an agent that works on `prompt`, reading the previous iteration's feedback;
2. `evaluate`, a read-only agent that checks `stop_condition` against inspectable evidence and
   answers with `condition_met`, `evidence`, `summary`, `feedback` and, when someone outside
   the loop must act, `external_blocker`;
3. `judge`, the `loop.judge` step, which decides whether the loop stops.

The run's output is the last judgement: `outcome` (`complete`, `blocked`, `stalled` or
`exhausted`), `iterations`, `evidence`, `summary` and `feedback`.

### The `goal` template

Parameters: `objective` (required), `stop_condition`, `guidance`, `agents` (`auto`, `solo` or
`swarm`), `max_iterations` (default 20), `max_stalled`, `judgement` and `continues`.

1. `planning`: a `loop` of planning rounds. In each, the `plan` agent researches the repository
   read-only and turns the objective into an `implementation_prompt`, a `stop_condition` (the
   authored one, when given) and ordered `checkpoints`. When it cannot understand the objective
   it asks one question instead, and the round's `clarify` step waits for a `clarification`
   signal with the value `{"answer": "<text>"}`. The gate shows the question in `/workflows`
   (answer it there with `i`), in `/goal status` and in `bcode goal`'s output; `/goal answer`
   and `bcode goal answer` deliver it. The wait is durable, so a goal keeps waiting across
   daemon restarts. The next round plans again with every question and answer so far
   (`clarifications`), which also reach the working and verifying agents. The tenth round does
   not wait: a goal still unclear after nine answers ends with
   `status = "clarification_required"` and the `question`. With `continues`, planning is
   skipped and the earlier run's plan and answers are used.
2. `work`: a `loop` whose `input` is the plan. Each iteration an agent implements toward the
   next open checkpoint, delegating independent parts with `workflow.spawn` when `agents` allows
   it; a read-only evaluator marks checkpoints done with evidence; `loop.judge` decides. The
   checkpoints carry from iteration to iteration through `previous`.
3. `verify`: when the loop judged the goal complete, a fresh agent verifies the objective
   independently.

The run's output has `status`: `achieved` (verified), `unverified` (verification found gaps,
listed in `gaps`), `blocked`, `stalled`, `exhausted` or `clarification_required`, plus
`iterations`, `checkpoints`, `evidence` and `summary`.

### `loop.judge`

The judge never accepts a completion the evaluator did not claim. It withholds a claimed
completion that has no evidence, blank evidence or more than 16 KiB of it, or that leaves a
checkpoint open. It stops the loop as:

* `complete` when the completion stands;
* `blocked` when the evaluator reports an `external_blocker`;
* `stalled` after `max_stalled` iterations in a row without progress. An iteration whose next
  action repeats the one that made no progress gets a "replan" next action instead;
* `exhausted` when `max_iterations` ran.

With `judgement` set, a judgement model must also confirm the completion. `provider_plugin_id`,
`model_id` and `auth_profile` pin the model (the configured judgement selection otherwise),
`threshold_percent` is the probability it must reach (default 90), and `on_failure` decides what
an unavailable model means: `withhold` (default) keeps iterating, `agent` accepts the
evaluator's answer, `fail` fails the run. The model can only withhold completion. It runs
through the host's optional judgement service as progress monitoring, so the
`progress_monitoring` judgement opt-out turns it off.

`loop.judge` is an ordinary plugin step, so any definition can use it after its own evaluator.

Outside workflows no judge decides whether a session continues: the host keeps a turn open while
recorded work is unfinished or running. See [open work](open-work.md).

## Extending workflows with plugins

Plugins add step kinds, trigger kinds, script runtimes and templates through four versioned
service interfaces. Like every plugin service, a contribution is declared in the plugin's manifest, so
only enabled plugins contribute. The request and response types live in
`bcode_workflow_models::contract`; a plugin depends on that models crate, not on the engine.
The four contracts are declared in BPDL
(`packages/workflow/models/bpdl/workflow-contracts.bpdl`): a provider answers the generated
client's checked frames (`bcode_plugin_sdk::decode_endpoint_request` and `endpoint_response`
over the interface's `client` module, such as `contract::step::client`) and declares the
contract in its product registrations, and the daemon bridges the engine's JSON calls to those
frames. The workflow host asks each enabled provider to `describe` its contributions when
the engine starts, and a provider whose `describe` fails contributes nothing and leaves a
warning.

| Interface | Contributes | Operations |
|---|---|---|
| `workflow-step/v1` | `<namespace>.<op>` step kinds | `describe` → `StepKindsDescription`; `run` (`StepRunRequest` → `StepRunResponse`); `abort` (`StepAbortRequest`) |
| `workflow-trigger/v1` | trigger kinds | `describe` → `TriggerKindsDescription`; `poll` (`TriggerPollRequest` → `TriggerPollResponse`) |
| `workflow-runtime/v1` | a script runtime | `describe` → `RuntimeDescription` |
| `workflow-template/v1` | templates | `describe` → `TemplatesDescription` |

Declare each interface you implement:

```toml
[[services]]
description  = "Deploy steps"
interface_id = "workflow-step/v1"
name         = "Deploy Workflow Steps"
```

Answer service errors with `ServiceResponse::error(code, message)`. The code
`invalid_config` means the step's or binding's configuration is unusable: a step fails
terminally and a trigger binding stops until its configuration changes. Any other error is
treated as transient: a step fails with a retryable failure and a trigger restarts with
backoff.

### A step kind

`describe` lists the kinds:

```rust
use bcode_workflow_models::contract::{StepKindDescriptor, StepKindsDescription, CONTRACT_VERSION};
use bcode_workflow_models::EffectClass;

StepKindsDescription {
    contract_version: CONTRACT_VERSION,
    kinds: vec![StepKindDescriptor {
        namespace: "deploy".into(), // steps write kind = "deploy.release"
        op: "release".into(),
        version: 1,
        effect: EffectClass::Reconcilable,
        description: Some("Release a build".into()),
        input: Some(serde_json::json!({"type": "object", "required": ["build"]})),
        config: None,
        output: None,
    }],
}
```

Each phase of a task of the kind is one `run` call with the step's evaluated `input`, its
static `config`, the run and task identities and an `idempotency_key` that stays the same for
the task across phases, restarts and daemons. Answer one of:

* `Completed { output }`: the step's result.
* `Failed { class, code, message }`: `transient` failures follow the step's retry policy;
  `terminal` and `ambiguous` ones do not.
* `Pending { handle, poll_after_ms }`: the work continues elsewhere. The engine commits
  `handle`, sleeps durably, and calls `run` again with it as `resume`. Use this for anything
  longer than a call should block, such as a deployment you poll.

The declared `effect` decides recovery when a daemon stops in the middle of a call:

| Effect | After an interrupted call |
|---|---|
| `pure`, `idempotent` | `run` is called again. |
| `reconcilable` | `run` is called again with the same `idempotency_key`; find the work it started instead of starting it again. |
| `unsafe` | The step fails as `interrupted` and is never called again automatically. |

The namespace `bcode` is reserved, and a kind whose name the host or an earlier plugin (in
plugin-id order) already registered is skipped with a diagnostic.

### A trigger kind

`describe` lists the kinds with their configuration schemas. A running binding then calls
`poll` in a loop with its `binding` identity, `config` and durable `cursor` (absent on the
binding's first poll), and how long you may wait (`wait_ms`) for something to happen:

* Return new events oldest first, each with a stable `event_id` and the `cursor_after` it.
  The engine admits each event's run and stores its cursor in one transaction, so admission
  is exactly once: the same `event_id` never starts a second run, and the next poll starts
  from the stored cursor.
* On a binding's first poll, return no events and the starting position as `cursor`, so
  history before the binding existed is not replayed.
* When nothing has happened, wait for a change for up to `wait_ms`, then answer with no
  events; the engine polls again at once, or after `retry_after_ms`.
* Return `finished` when the trigger will produce nothing more.

Keep nothing durable in the plugin: everything a poll needs must be in the cursor. Derive
event identities from the cursor and the change (a commit's object name, a sequence number
held in the cursor), so a poll repeated from the same cursor returns the same events. The git
plugin's `git.commit`, `git.ref` and `fs.change` kinds are complete examples.

### A template

`describe` returns each template's source text with its format (`toml`, `yaml` or `json`),
exactly as a definition file would hold it:

```rust
use bcode_workflow_models::Format;
use bcode_workflow_models::contract::{TemplateDescriptor, TemplatesDescription, CONTRACT_VERSION};

TemplatesDescription {
    contract_version: CONTRACT_VERSION,
    templates: vec![TemplateDescriptor {
        format: Format::Yaml,
        source: include_str!("../workflows/deploy.workflow.yaml").to_owned(),
    }],
}
```

The host reads each source like a definition file when its engine starts. A source that does
not parse is skipped with a `template_skipped` warning; one that parses is cataloged, and
validation problems show on its catalog entry. The loop plugin's `loop` and `goal` templates are
complete examples.

### A script runtime

Scripts call back into the engine on every `wf.*` call, so a runtime runs in the workflow
host's process rather than behind a service call. A runtime plugin is a library crate that:

* implements `bcode_workflow::script::ScriptRuntime` (see [Script workflows](#script-workflows)
  for the sandboxing rules);
* declares `workflow-runtime/v1` in its manifest and answers `describe` with
  `bcode_workflow::plugin::runtime_description`;
* exports a `LinkedRuntime` pairing the runtime with its plugin id. The workflow plugin links
  it behind a cargo feature (`js-runtime`, `lua-runtime`), which the bundle selects whenever it
  bundles the runtime's plugin.

The host runs a linked runtime while its plugin is enabled. While it is disabled, files in
its language report `runtime_disabled`. An enabled runtime plugin that the build does not
link is reported with `runtime_not_linked`. `workflow-js-plugin` and `workflow-lua-plugin` are
the reference implementations.
