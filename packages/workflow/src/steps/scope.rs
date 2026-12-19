//! Expression scopes and turning a step into a child task.

use bcode_workflow_models::{
    Block, Body, DefinitionRef, Expr, OutputRef, PartitionKey, Step, StepKey, StepKind, TaskError,
    TaskOutcome, TaskRecord, WaitStep,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    AGENT_KIND, BLOCK_KIND, CALL_KIND, LOOP_KIND, MAP_KIND, SCRIPT_KIND, SLEEP_KIND, WAIT_KIND,
};
use crate::expr::Variables;
use crate::hash::content_hash;
use crate::runtime::{ChildSpec, TaskRuntime};

/// The input of a `bcode.block` task.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlockInput {
    /// The definition whose steps the block runs, for a run's root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DefinitionRef>,
    /// Inline steps, for a `block` body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<Block>,
    /// Variables inherited from the enclosing scope: `input`, `params`, and `item`, `index`,
    /// `iteration` and `previous` inside a `map` or `loop`.
    #[serde(default)]
    pub scope: Value,
}

/// Expression variables for a block's steps: the inherited scope plus `steps`.
#[must_use]
pub fn plan_variables(scope: &Value, steps: &Map<String, Value>) -> Variables {
    let mut variables = Variables::new();
    if let Value::Object(entries) = scope {
        for (name, value) in entries {
            variables.insert(name.clone(), value.clone());
        }
    }
    variables.entry("input".into()).or_insert(Value::Null);
    variables.entry("params".into()).or_insert(Value::Null);
    variables.insert("steps".into(), Value::Object(steps.clone()));
    variables
}

/// `scope` with `extra` entries added, for a nested body.
#[must_use]
pub fn child_scope(scope: &Value, extra: &[(&str, Value)]) -> Value {
    let mut entries = match scope {
        Value::Object(entries) => entries.clone(),
        _ => Map::new(),
    };
    for (name, value) in extra {
        entries.insert((*name).to_owned(), value.clone());
    }
    Value::Object(entries)
}

/// The path of a step inside the block at `prefix`.
#[must_use]
pub fn step_path(prefix: Option<&StepKey>, key: &str) -> StepKey {
    prefix.map_or_else(
        || StepKey::from(key),
        |prefix| StepKey::from(format!("{prefix}/{key}")),
    )
}

/// The `steps.<key>` entry for a settled task.
#[must_use]
pub fn step_entry(outcome: &TaskOutcome) -> Value {
    json!({
        "status": outcome.status_name(),
        "output": outcome.result().cloned().unwrap_or(Value::Null),
    })
}

/// A lineage reference to a completed task's output.
#[must_use]
pub fn output_ref(task: &TaskRecord) -> Option<OutputRef> {
    let result = task.terminal_outcome()?.result()?;
    Some(OutputRef {
        definition: task.definition.as_ref()?.name.clone(),
        step_key: task.step_key.clone()?,
        partition_key: task.partition_key.clone(),
        content_hash: content_hash(result),
    })
}

fn expression_failure(step: &str, error: impl std::fmt::Display) -> TaskError {
    TaskError::terminal("expression_failed", format!("step {step}: {error}"))
}

/// Evaluate `source` for step `step`.
///
/// # Errors
///
/// * A terminal `expression_failed` failure.
pub fn evaluate(
    runtime: &TaskRuntime,
    step: &str,
    source: &str,
    variables: &Variables,
) -> Result<Value, TaskError> {
    runtime
        .expressions()
        .evaluate(source, variables)
        .map_err(|error| expression_failure(step, error))
}

/// The child task for `body`, executed at `key` with `scope`. `None` when a step body's guard
/// is false.
///
/// # Errors
///
/// * A terminal failure when an expression fails or a called definition is unknown.
pub async fn instantiate_body(
    runtime: &TaskRuntime,
    body: &Body,
    key: StepKey,
    scope: &Value,
) -> Result<Option<ChildSpec>, TaskError> {
    match body {
        Body::Step(step) => {
            instantiate(
                runtime,
                step,
                key,
                &plan_variables(scope, &Map::new()),
                scope,
                Vec::new(),
            )
            .await
        }
        Body::Block(block) => Ok(Some(
            ChildSpec::new(
                BLOCK_KIND,
                serde_json::to_value(BlockInput {
                    definition: None,
                    block: Some(block.clone()),
                    scope: scope.clone(),
                })
                .unwrap_or(Value::Null),
            )
            .with_step_key(key),
        )),
    }
}

/// The input of the task executing a `wait` step: its signal and key, deadline, schema and
/// evaluated prompt.
fn wait_input(
    runtime: &TaskRuntime,
    step: &Step,
    wait: &WaitStep,
    name: &str,
    variables: &Variables,
) -> Result<Value, TaskError> {
    let text = |expr: &Expr| -> Result<Option<String>, TaskError> {
        Ok(match evaluate(runtime, name, expr.source(), variables)? {
            Value::String(text) => Some(text),
            Value::Null => None,
            other => Some(other.to_string()),
        })
    };
    let signal_key = match &wait.signal_key {
        Some(expr) => text(expr)?.unwrap_or_else(|| "null".to_owned()),
        None => name.to_owned(),
    };
    let prompt = wait.prompt.as_ref().map(text).transpose()?.flatten();
    Ok(json!({
        "signal": wait.signal,
        "key": signal_key,
        "timeout_ms": step.timeout_ms,
        "on_timeout": wait.on_timeout,
        "schema": wait.schema,
        "prompt": prompt,
    }))
}

/// The task kind, version and input that execute `step` with its evaluated `input`.
async fn task_for_kind(
    runtime: &TaskRuntime,
    step: &Step,
    name: &str,
    variables: &Variables,
    scope: &Value,
    input: Value,
) -> Result<(String, Option<u32>, Value), TaskError> {
    let name = name.to_owned();
    Ok(match &step.kind {
        StepKind::Plugin(plugin) => (
            plugin.task_kind(),
            Some(plugin.version),
            json!({ "input": input, "config": plugin.config }),
        ),
        StepKind::Agent(agent) => (
            AGENT_KIND.to_owned(),
            None,
            json!({ "step": agent, "input": input }),
        ),
        StepKind::Script(script) => (
            SCRIPT_KIND.to_owned(),
            None,
            json!({ "step": script, "input": input, "params": scope.get("params") }),
        ),
        StepKind::Map(map) => {
            let items = match evaluate(runtime, &name, map.over.source(), variables)? {
                Value::Array(items) => items,
                other => {
                    return Err(expression_failure(
                        &name,
                        format!("map over must be a list, got {other}"),
                    ));
                }
            };
            (
                MAP_KIND.to_owned(),
                None,
                json!({ "map": map, "items": items, "scope": scope }),
            )
        }
        StepKind::Loop(step) => (
            LOOP_KIND.to_owned(),
            None,
            json!({ "step": step, "scope": scope }),
        ),
        StepKind::Wait(wait) => (
            WAIT_KIND.to_owned(),
            None,
            wait_input(runtime, step, wait, &name, variables)?,
        ),
        StepKind::Sleep(sleep) => {
            let until = match &sleep.until {
                Some(expr) => Some(evaluate(runtime, &name, expr.source(), variables)?),
                None => None,
            };
            (
                SLEEP_KIND.to_owned(),
                None,
                json!({ "until": until, "duration_ms": sleep.duration_ms }),
            )
        }
        StepKind::Call(call) => {
            let definition = match &call.hash {
                Some(hash) => DefinitionRef::new(call.workflow.clone(), hash.clone()),
                None => runtime
                    .latest_definition(&call.workflow)
                    .await
                    .map_err(|error| TaskError::transient("storage", error.to_string()))?
                    .ok_or_else(|| {
                        TaskError::terminal(
                            "definition_not_found",
                            format!("no pinned definition named {}", call.workflow),
                        )
                    })?,
            };
            let params = match &call.params {
                Some(expr) => evaluate(runtime, &name, expr.source(), variables)?,
                None => Value::Null,
            };
            (
                CALL_KIND.to_owned(),
                None,
                json!({ "definition": definition, "input": input, "params": params }),
            )
        }
    })
}

/// The child task for `step`, executed at `key`. `variables` evaluate the step's own
/// expressions; `scope` is what nested bodies inherit. `None` when the guard is false.
///
/// # Errors
///
/// * A terminal failure when an expression fails or a called definition is unknown.
pub async fn instantiate(
    runtime: &TaskRuntime,
    step: &Step,
    key: StepKey,
    variables: &Variables,
    scope: &Value,
    upstream: Vec<OutputRef>,
) -> Result<Option<ChildSpec>, TaskError> {
    let name = key.as_str().to_owned();
    if let Some(when) = &step.when {
        let holds = runtime
            .expressions()
            .evaluate_bool(when.source(), variables)
            .map_err(|error| expression_failure(&name, error))?;
        if !holds {
            return Ok(None);
        }
    }
    let input = match &step.input {
        Some(expr) => evaluate(runtime, &name, expr.source(), variables)?,
        None => Value::Null,
    };
    let partition_key = match &step.partition {
        Some(mapping) => match evaluate(runtime, &name, mapping.key.source(), variables)? {
            Value::String(partition) if !partition.is_empty() => {
                Some(PartitionKey::from(partition))
            }
            other => {
                return Err(expression_failure(
                    &name,
                    format!("partition key must be a non-empty string, got {other}"),
                ));
            }
        },
        None => None,
    };
    // A `map` or `loop` with an `input` hands it to its body as `input`, so a body can work
    // on what the steps before it produced; without one the body sees the enclosing `input`.
    let rescoped;
    let scope = if step.input.is_some() && matches!(step.kind, StepKind::Map(_) | StepKind::Loop(_))
    {
        rescoped = child_scope(scope, &[("input", input.clone())]);
        &rescoped
    } else {
        scope
    };
    let (kind, version, task_input) =
        task_for_kind(runtime, step, &name, variables, scope, input).await?;
    let mut spec = ChildSpec::new(kind, task_input).with_step_key(key);
    spec.version = version;
    spec.partition_key = partition_key;
    spec.upstream = upstream;
    spec.effect = step.effect;
    spec.retry = step
        .retry
        .clone()
        .or_else(|| runtime.run().policy.retry.clone());
    spec.output_schema.clone_from(&step.output);
    // A `wait` step's timeout is its own deadline, with its own `on_timeout` behavior.
    if !matches!(step.kind, StepKind::Wait(_)) {
        spec.timeout_ms = step.timeout_ms;
    }
    Ok(Some(spec))
}
