//! Tool descriptions and input schemas.

use serde_json::{Value, json};

use super::{CONTEXT, EDIT_PLAN, RUN, SIGNAL, SPAWN};

/// The model-facing description of `tool`.
pub fn description(tool: &str) -> &'static str {
    match tool {
        RUN => {
            "Start a workflow run: a catalog workflow by `workflow` name, or an inline `definition` \
             (the canonical workflow object: name, steps, output_from). Returns the run id and \
             status; with `wait`, blocks until the run ends (or `timeout_ms`) and returns its \
             output or error. Called from inside a workflow step, the run is a child of that \
             step and counts against the run's depth limits."
        }
        SPAWN => {
            "Only inside a workflow agent step: add child tasks under your step and, by default, \
             wait for them. Each task is an `agent` (a sub-agent with its own prompt), a `call` \
             of a catalog workflow, or a `map` fanning one prompt or workflow out over `items`. \
             `join` decides when waiting ends: all_settled (every task ends), fail_fast (stop \
             at the first failure and abort the rest) or any (the first success; the rest are \
             aborted). Returns each task's status and output or error. Without `wait`, read \
             results later with workflow.context view=children."
        }
        EDIT_PLAN => {
            "Edit steps of a running workflow that have not started: add, replace or remove a \
             step, or change its `needs`. Defaults to the plan your own step belongs to. \
             Started steps cannot be edited."
        }
        CONTEXT => {
            "Read workflow state. Inside a workflow step, view=overview (the default) returns \
             your run, step, input and the outputs of the steps you depend on. Other views: \
             tasks (the task tree, paginated), task (one task in full), outputs (completed \
             step outputs, paginated), documents (run documents), children (tasks you \
             spawned). `pointer` (a JSON pointer) projects into values; `run` reads another \
             run."
        }
        SIGNAL => {
            "Deliver a signal to a waiting workflow step, such as an approval (`signal`: \
             \"approval\", `value`: {\"approved\": true}) or a typed input. Targets a `step` \
             key or a `task` (t<N>) in your run, or in `run`."
        }
        _ => "",
    }
}

fn agent_properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "prompt": {"type": "string", "minLength": 1, "description": "What the sub-agent does. Its input is appended as JSON."},
        "model": {"type": "string", "description": "Model to use; the session default when omitted."},
        "profile": {"type": "string", "description": "Agent profile to use."},
        "output_schema": {"type": "object", "description": "JSON Schema the sub-agent's answer must match; the output is then that value instead of {text}."},
    }) else {
        return serde_json::Map::new();
    };
    map
}

fn spawn_task_schema() -> Value {
    let mut agent = agent_properties();
    agent.insert("key".into(), key_schema());
    agent.insert("kind".into(), json!({"const": "agent"}));
    agent.insert(
        "input".into(),
        json!({"description": "Input passed to the sub-agent."}),
    );
    agent.insert("timeout_ms".into(), timeout_schema());
    let mut map_agent = agent_properties();
    map_agent.remove("prompt");
    json!({
        "oneOf": [
            {
                "type": "object",
                "properties": Value::Object(agent),
                "required": ["key", "kind", "prompt"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "properties": {
                    "key": key_schema(),
                    "kind": {"const": "call"},
                    "workflow": {"type": "string", "description": "Catalog workflow name."},
                    "input": {"description": "Run input."},
                    "params": {"description": "Run parameters."},
                    "timeout_ms": timeout_schema(),
                },
                "required": ["key", "kind", "workflow"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "properties": {
                    "key": key_schema(),
                    "kind": {"const": "map"},
                    "items": {"type": "array", "description": "One element per sub-task; each element is that sub-task's input."},
                    "prompt": {"type": "string", "minLength": 1, "description": "Prompt of the sub-agent run per element."},
                    "workflow": {"type": "string", "description": "Catalog workflow run per element instead of a prompt."},
                    "model": {"type": "string"},
                    "profile": {"type": "string"},
                    "output_schema": {"type": "object"},
                    "concurrency": {"type": "integer", "minimum": 1, "description": "Elements running at once."},
                    "timeout_ms": timeout_schema(),
                },
                "required": ["key", "kind", "items"],
                "additionalProperties": false,
            },
        ]
    })
}

fn key_schema() -> Value {
    json!({"type": "string", "pattern": "^[^/\\[\\]#\\s]+$", "description": "Unique name of the task within your step."})
}

fn timeout_schema() -> Value {
    json!({"type": "integer", "minimum": 1, "description": "Milliseconds."})
}

fn run_property() -> Value {
    json!({"type": "string", "description": "Run id; your own run when omitted."})
}

fn step_schema() -> Value {
    json!({
        "type": "object",
        "description": "A workflow step: {key, kind, needs?, when?, input?, ...kind fields}, e.g. {\"key\": \"review\", \"kind\": \"agent\", \"prompt\": \"...\", \"needs\": [\"build\"]}.",
        "required": ["key", "kind"],
    })
}

/// The input schema of `tool`.
pub fn input_schema(tool: &str) -> Value {
    match tool {
        RUN => json!({
            "type": "object",
            "properties": {
                "workflow": {"type": "string", "description": "Catalog workflow name (`<package>/<export>` for a package export)."},
                "definition": {"type": "object", "description": "Inline workflow definition, instead of `workflow`."},
                "input": {"description": "Run input."},
                "params": {"description": "Definition parameters."},
                "wait": {"type": "boolean", "description": "Wait for the run to end (default false)."},
                "timeout_ms": {"type": "integer", "minimum": 1, "description": "Longest wait, in milliseconds."},
                "idempotency_key": {"type": "string", "description": "Starting again with the same key returns the same run."},
            },
            "additionalProperties": false,
        }),
        SPAWN => json!({
            "type": "object",
            "properties": {
                "tasks": {"type": "array", "minItems": 1, "items": spawn_task_schema()},
                "join": {"type": "string", "enum": ["all_settled", "fail_fast", "any"], "description": "When waiting ends (default all_settled)."},
                "wait": {"type": "boolean", "description": "Wait for the join (default true)."},
                "timeout_ms": {"type": "integer", "minimum": 1, "description": "Longest wait, in milliseconds."},
            },
            "required": ["tasks"],
            "additionalProperties": false,
        }),
        EDIT_PLAN => json!({
            "type": "object",
            "properties": {
                "run": run_property(),
                "block": {"type": "string", "description": "The block task whose plan to edit (t<N>); the plan containing your step, else the run's root, when omitted."},
                "ops": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "oneOf": [
                            {"type": "object", "properties": {"op": {"const": "add_step"}, "step": step_schema()}, "required": ["op", "step"], "additionalProperties": false},
                            {"type": "object", "properties": {"op": {"const": "replace_step"}, "step": step_schema()}, "required": ["op", "step"], "additionalProperties": false},
                            {"type": "object", "properties": {"op": {"const": "remove_step"}, "key": {"type": "string"}}, "required": ["op", "key"], "additionalProperties": false},
                            {"type": "object", "properties": {"op": {"const": "set_needs"}, "key": {"type": "string"}, "needs": {"type": "array", "items": {"type": "string"}}}, "required": ["op", "key", "needs"], "additionalProperties": false},
                        ]
                    }
                },
            },
            "required": ["ops"],
            "additionalProperties": false,
        }),
        CONTEXT => json!({
            "type": "object",
            "properties": {
                "run": run_property(),
                "view": {"type": "string", "enum": ["overview", "tasks", "task", "outputs", "documents", "children"]},
                "task": {"type": "string", "description": "For view=task: a task (t<N>) or a step key."},
                "pointer": {"type": "string", "description": "JSON pointer into each value, e.g. /items/0."},
                "offset": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200},
            },
            "additionalProperties": false,
        }),
        SIGNAL => json!({
            "type": "object",
            "properties": {
                "run": run_property(),
                "step": {"type": "string", "description": "The waiting step's key."},
                "task": {"type": "string", "description": "The waiting task (t<N>), instead of `step`."},
                "signal": {"type": "string", "minLength": 1, "description": "The signal name, or name/key."},
                "value": {"description": "The signal value."},
            },
            "required": ["signal"],
            "additionalProperties": false,
        }),
        _ => json!({"type": "object"}),
    }
}
