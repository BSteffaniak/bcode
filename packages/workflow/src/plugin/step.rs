//! Plugin step kinds: a task kind that forwards each phase to the contributing plugin.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bcode_workflow_models::contract::step::client::{
    AbortEndpoint, AbortRequest, RunEndpoint, RunRequest,
};
use bcode_workflow_models::contract::{
    HANDLE_UNKNOWN_CODE, INVALID_CONFIG_CODE, StepAbortRequest, StepKindDescriptor, StepRunRequest,
    StepRunResponse,
};
use bcode_workflow_models::{EffectClass, TaskError, TaskOutcome};
use serde_json::{Value, json};

use super::{PluginCallError, PluginServices, call_endpoint};
use crate::registry::{PhaseResult, TaskKind};
use crate::runtime::{PhaseError, RuntimeError, TaskRuntime};
use crate::schema;

/// The memo a reconcilable step commits before its first call, naming the work it starts.
const INVOCATION_MEMO: &str = "invocation";
/// The effect a non-repeatable step opens before its first call.
const EFFECT_NAME: &str = "plugin_step";

/// A `<namespace>.<op>` task kind contributed by a plugin through `workflow-step/v1`.
///
/// Each phase is one `run` call. A task's input is `{ "input": ..., "config": ... }`,
/// as definitions lower plugin steps. Before calling, the step's input and config are checked
/// against the schemas the plugin declared, and a completed output against its output schema.
///
/// Recovery follows the task's effect class (the declared one unless the step overrides it): a
/// reconcilable task commits its idempotency key as a memo before the first call, and an unsafe
/// task opens an effect so a first call cut off fails as `interrupted` instead of being made
/// again. A
/// [`StepRunResponse::Pending`] answer is committed as a sleep whose checkpoint carries the
/// handle, so the work is found again after a restart. When the plugin no longer knows the
/// handle ([`HANDLE_UNKNOWN_CODE`]), a `pure` or `idempotent` step starts again and any other
/// fails as `interrupted`.
///
/// A call that times out, or otherwise fails without a [`StepRunResponse`], is a transient
/// failure that the retry policy applies to whatever the effect class. Only a service error
/// with [`INVALID_CONFIG_CODE`] is terminal.
///
/// The run's working directory travels with every `run` call. A call in flight when an abort
/// reaching the task is requested is left behind at once, and the abort handler sends
/// `abort` so the plugin stops the task's work.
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

    fn check(&self, field: &str, schema: Option<&Value>, value: &Value) -> Result<(), TaskError> {
        let Some(schema) = schema else {
            return Ok(());
        };
        let value = if value.is_null() && field == "config" {
            json!({})
        } else {
            value.clone()
        };
        schema::check_value(schema, &value).map_err(|problems| {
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

impl PluginStepKind {
    /// One run call, stopped early when an abort reaching the task is requested.
    async fn call_run(
        &self,
        runtime: &TaskRuntime,
        request: &StepRunRequest,
    ) -> Result<StepRunResponse, PhaseError> {
        let mut abort = runtime.abort_signal();
        let request = RunRequest {
            request: request.clone(),
        };
        let call =
            call_endpoint::<RunEndpoint>(&self.services, &self.plugin_id, &request, self.timeout);
        tokio::select! {
            response = call => response.map_err(|error| call_failure(&self.name, error).into()),
            () = abort.requested() => Err(RuntimeError::Stopped.into()),
        }
    }
}

/// Whether a step whose pending work was lost may simply start again.
const fn restartable(effect: EffectClass) -> bool {
    matches!(effect, EffectClass::Pure | EffectClass::Idempotent)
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
        let idempotency_key = idempotency_key(runtime);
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
        let mut request = StepRunRequest {
            kind: self.name.clone(),
            version: runtime.record().version,
            run_id: runtime.run_id().to_string(),
            task_id: crate::models::task_label(runtime.task_id()),
            step_key: runtime.record().step_key.as_ref().map(ToString::to_string),
            idempotency_key,
            input,
            config,
            resume,
            working_directory: runtime
                .run()
                .working_directory
                .as_ref()
                .map(|directory| directory.to_string_lossy().into_owned()),
        };
        let mut response = self.call_run(runtime, &request).await?;
        if let StepRunResponse::Failed { code, .. } = &response
            && code == HANDLE_UNKNOWN_CODE
            && request.resume.is_some()
        {
            if !restartable(runtime.record().effect) {
                return Err(TaskError::ambiguous(
                    "interrupted",
                    format!(
                        "{} lost the work it had started, as a restart does; it is not \
                         repeated",
                        self.name
                    ),
                )
                .into());
            }
            request.resume = None;
            response = self.call_run(runtime, &request).await?;
        }
        match response {
            StepRunResponse::Completed { output } => {
                self.check("output", self.descriptor.output.as_ref(), &output)?;
                runtime.complete(output).await
            }
            StepRunResponse::Failed {
                class,
                code,
                message,
                detail,
            } => {
                let error = TaskError::new(class, code, message);
                Err(match detail {
                    Some(detail) => error.with_detail(detail),
                    None => error,
                }
                .into())
            }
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

    /// Tell the plugin, best effort, when the task called it before, then end as aborted.
    async fn abort(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let record = runtime.record();
        if record.started_at.is_some() {
            let request = StepAbortRequest {
                kind: self.name.clone(),
                version: record.version,
                run_id: runtime.run_id().to_string(),
                task_id: crate::models::task_label(runtime.task_id()),
                step_key: record.step_key.as_ref().map(ToString::to_string),
                idempotency_key: idempotency_key(runtime),
                handle: runtime.checkpoint().get("handle").cloned(),
                reason: record.abort_reason.clone(),
            };
            let answer = call_endpoint::<AbortEndpoint>(
                &self.services,
                &self.plugin_id,
                &AbortRequest { request },
                self.timeout,
            )
            .await;
            match answer {
                Ok(()) => {}
                Err(PluginCallError::Service { code, .. }) if code == UNSUPPORTED_OPERATION => {}
                Err(error) => tracing::warn!(
                    kind = self.name,
                    task = runtime.task_id().0,
                    %error,
                    "workflow: a plugin step's work may outlive its aborted task"
                ),
            }
        }
        let reason = runtime.record().abort_reason.clone();
        runtime.finish(TaskOutcome::Aborted { reason }).await
    }
}

/// The key a plugin step's work is found by: stable for the task across phases, attempts,
/// restarts and daemons.
fn idempotency_key(runtime: &TaskRuntime) -> String {
    format!(
        "{}/{}",
        runtime.run_id(),
        crate::models::task_label(runtime.task_id())
    )
}

/// The service error code of a plugin that does not implement an operation.
const UNSUPPORTED_OPERATION: &str = "unsupported_operation";
