//! Plugin step kinds: a task kind that forwards each phase to the contributing plugin.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::contract::{
    INVALID_CONFIG_CODE, OP_RUN_STEP, STEP_INTERFACE_ID, StepKindDescriptor, StepRunRequest,
    StepRunResponse,
};
use bcode_workflow_models::{EffectClass, TaskError};
use serde_json::{Value, json};

use super::{PluginCallError, PluginServices, call_typed};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::TaskRuntime;
use crate::schema;

/// The memo a reconcilable step commits before its first call, naming the work it starts.
const INVOCATION_MEMO: &str = "invocation";
/// The effect a non-repeatable step opens before its first call.
const EFFECT_NAME: &str = "plugin_step";

/// A `<namespace>.<op>` task kind contributed by a plugin through `bcode.workflow-step/v1`.
///
/// Each phase is one [`OP_RUN_STEP`] call. A task's input is `{ "input": ..., "config": ... }`,
/// as definitions lower plugin steps. Before calling, the step's input and config are checked
/// against the schemas the plugin declared, and a completed output against its output schema.
///
/// Recovery follows the declared effect class: a reconcilable kind commits its idempotency key
/// as a memo before the first call, and an unsafe kind opens an effect so a phase cut off
/// mid-call fails as `interrupted` instead of calling again. A
/// [`StepRunResponse::Pending`] answer is committed as a sleep whose checkpoint carries the
/// handle, so the work is found again after a restart.
#[derive(Debug, Clone)]
pub struct PluginStepKind {
    name: String,
    plugin_id: String,
    descriptor: StepKindDescriptor,
    services: Arc<dyn PluginServices>,
    timeout: Duration,
}

impl PluginStepKind {
    /// The kind `descriptor` describes, run by `plugin_id` through `services`, each call taking
    /// at most `timeout`.
    #[must_use]
    pub fn new(
        plugin_id: impl Into<String>,
        descriptor: StepKindDescriptor,
        services: Arc<dyn PluginServices>,
        timeout: Duration,
    ) -> Self {
        Self {
            name: descriptor.kind(),
            plugin_id: plugin_id.into(),
            descriptor,
            services,
            timeout,
        }
    }

    /// The contributing plugin.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// What the plugin declared.
    #[must_use]
    pub const fn descriptor(&self) -> &StepKindDescriptor {
        &self.descriptor
    }

    fn check(
        &self,
        field: &str,
        schema: Option<&bcode_workflow_models::Schema>,
        value: &Value,
    ) -> Result<(), TaskError> {
        let Some(schema) = schema else {
            return Ok(());
        };
        let value = if value.is_null() && field == "config" {
            json!({})
        } else {
            value.clone()
        };
        schema::check_value(&schema.0, &value).map_err(|problems| {
            TaskError::terminal(
                "schema_mismatch",
                format!(
                    "{} {field} does not match its schema: {}",
                    self.name,
                    problems.join("; ")
                ),
            )
        })
    }
}

fn call_failure(kind: &str, error: PluginCallError) -> TaskError {
    match error {
        PluginCallError::Service { code, message } if code == INVALID_CONFIG_CODE => {
            TaskError::terminal(code, message)
        }
        PluginCallError::Service { code, message } => {
            TaskError::transient(code, format!("{kind}: {message}"))
        }
        PluginCallError::Unavailable(plugin) => TaskError::transient(
            "plugin_unavailable",
            format!("{kind} needs plugin {plugin}, which is not available"),
        ),
        PluginCallError::TimedOut => {
            TaskError::transient("plugin_timeout", format!("{kind} did not answer in time"))
        }
        PluginCallError::Transport(message) => {
            TaskError::transient("plugin_transport", format!("{kind}: {message}"))
        }
    }
}

#[async_trait]
impl TaskKind for PluginStepKind {
    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> u32 {
        self.descriptor.version
    }

    fn effect(&self) -> EffectClass {
        self.descriptor.effect
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let input = runtime.input().get("input").cloned().unwrap_or(Value::Null);
        let config = runtime
            .input()
            .get("config")
            .cloned()
            .unwrap_or(Value::Null);
        self.check("input", self.descriptor.input.as_ref(), &input)?;
        self.check("config", self.descriptor.config.as_ref(), &config)?;
        let resume = runtime.checkpoint().get("handle").cloned();
        let idempotency_key = format!("{}/{}", runtime.run_id(), runtime.task_id());
        if resume.is_none() {
            match runtime.record().effect {
                EffectClass::Reconcilable => {
                    runtime
                        .memo(INVOCATION_MEMO, json!(idempotency_key))
                        .await?;
                }
                EffectClass::Unsafe => runtime.begin_effect(EFFECT_NAME).await?,
                EffectClass::Pure | EffectClass::Idempotent => {}
            }
        }
        let request = StepRunRequest {
            kind: self.name.clone(),
            version: runtime.record().version,
            run_id: runtime.run_id().to_string(),
            task_id: runtime.task_id().to_string(),
            step_key: runtime.record().step_key.as_ref().map(ToString::to_string),
            idempotency_key,
            input,
            config,
            resume,
        };
        let response: StepRunResponse = call_typed(
            &self.services,
            &self.plugin_id,
            STEP_INTERFACE_ID,
            OP_RUN_STEP,
            &request,
            self.timeout,
        )
        .await
        .map_err(|error| call_failure(&self.name, error))?;
        match response {
            StepRunResponse::Completed { output } => {
                self.check("output", self.descriptor.output.as_ref(), &output)?;
                runtime.complete(output).await
            }
            StepRunResponse::Failed {
                class,
                code,
                message,
            } => Err(TaskError::new(class, code, message).into()),
            StepRunResponse::Pending {
                handle,
                poll_after_ms,
            } => {
                let until = runtime.now().plus_millis(poll_after_ms);
                runtime
                    .sleep(Some(until), Vec::new(), json!({ "handle": handle }))
                    .await
            }
        }
    }
}
