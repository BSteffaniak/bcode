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

All three describe the same model. A definition read from one format, written in another and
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
| `triggers` | Trigger bindings (`kind`, `config`, `input`), provided by trigger plugins. |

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
sees `item` and `index`.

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
is bounded only by the run's limits, and validation warns about it.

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
step path.

```yaml
- key: approve
  kind: wait
  signal: approval
  timeout: 1d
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

A child bcode session. Fields: `prompt`, `profile`, `model`, `tools` (`allow` and `deny`
lists), `context` (`fresh`, `fork` or `shared`) and `response`: `text`,
`{ type = "schema", schema = ..., max_corrections = ... }`, or
`{ type = "contribute", field = ... }`. Definitions with agent steps validate today; running
them needs the agent step adapter.

### `script` (provided by plugins)

A TS or Lua entry point: `runtime` and `entry`. Running it needs a script runtime plugin.

### Plugin steps (provided by plugins)

`kind = "<plugin>.<op>"`, with optional `version` (default 1) and `config`, a static value
passed to the plugin. The plugin name `bcode` is reserved. Plugin steps validate whether or
not their plugin is installed; a run waits on a step whose kind no plugin provides.

## Expressions

`when`, `input`, `output_from`, `over`, `until`, `signal_key`, `params` and sleep `until` are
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

Nested bodies inherit `input`, `params` and the enclosing `item`/`index`/`iteration`/
`previous`, but `steps` always means the steps of the expression's own block. A step that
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
permissions = "review"  # permission profile, inherited by child runs
retry = 2               # default retry policy for steps without one

[policy.limits]
max_concurrency = 8         # tasks of one run running at once
max_depth = 3               # call nesting depth
max_descendants = 50        # child runs below the root run
max_wall_time_ms = 3600000  # the run is aborted past this
```

All limits are optional; nothing is capped unless you set it.

A retry policy is `{ max_attempts, initial_backoff_ms, max_backoff_ms, multiplier_percent }`.
`max_attempts` counts the first attempt. Retries apply only to transient failures; schema
violations, denials, cancellations and timeouts are terminal. A step's own `retry` replaces
the definition's default; a called run uses its own definition's default.

A step's `timeout` covers the step from its first start, retries included. When it passes,
the step's owned work is aborted first and the step then fails with `timeout`. A `wait`
step's `timeout` is its signal deadline instead, governed by `on_timeout`.

## Discovery

bcode looks for definitions in these roots, highest precedence first:

1. `<workspace>/.bcode/workflows`
2. `<workspace>/workflows`
3. configured repository roots, all with equal precedence
4. `<config_dir>/workflows`
5. `<state_dir>/workflows`
6. templates contributed by plugins

Scans are bounded and not recursive: each root's own files, plus package directories directly
inside it. Hidden entries are ignored.

When several sources define the same name, the highest-precedence one is used and the others
are shadowed. Two sources of equal precedence with the same name are ambiguous, and neither
runs until one is renamed. A source that fails to read, parse or validate stays in the
catalog with its diagnostics and does not run; it still shadows lower-precedence copies, so a
broken file is never silently replaced by another one.

Diagnostics carry a code, the step path (such as `reviews/inspect`), a severity and, for
TOML files and for syntax errors in every format, a line and column.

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

## Templates

A template is a definition contributed by a plugin, ranked after every root. It must declare
a `params` schema, which describes what a caller supplies when running it; a template without
one is not runnable. A file with the same name shadows the template.
