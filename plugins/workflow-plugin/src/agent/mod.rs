//! The `agent` step: a child bcode session.
//!
//! The engine dispatches `kind = "agent"` steps (and scripts' `wf.agent(...)`) to the task
//! kind [`AGENT_KIND`] with the input `{ "step": <AgentStep>, "input": <step input> }`.
//!
//! # Lifecycle
//!
//! The kind is `reconcilable`. Each phase:
//!
//! 1. finds or creates the session and turn, committing their identities as memos before
//!    anything can depend on them:
//!    * when the run belongs to a session, the agent's session is that session's child. Its
//!      id is chosen and committed first, and the child is then spawned with it, so a phase
//!      cut off anywhere reattaches to the same child and turn;
//!    * otherwise a top-level session is created and its id committed right after. A crash
//!      between the two leaves at most one empty session behind; the turn itself is admitted
//!      under an idempotency key derived from the task, so it never runs twice;
//! 2. reads the turn's result. While the turn runs, the task parks on a durable sleep and
//!    polls again when woken, so no phase stays open for the length of an agent turn.
//!
//! A turn can be lost, as when the daemon running it dies: it then ends in error once a
//! daemon looks at the session again, or shows no work while unfinished. On such an error
//! (or after `LOST_TURN_IDLE_MS` without work), the step clears what is left of the turn
//! and admits a continuation turn in the same session (under its own idempotency key, memoed like the
//! first) and follows that one instead, a bounded number of times.
//!
//! An abort cancels the child's turn and ends the task as aborted. Detaching the run from its
//! session changes nothing here.
//!
//! # Output
//!
//! | `response` | Output |
//! |---|---|
//! | `text` | `{ "text", "session_id", "turn_id" }` |
//! | `schema` | the structured value the turn produced |
//! | `contribute` | the step input object with `field` set to the value the agent produced |
//!
//! A turn that ends in error, or whose structured answer cannot be read, fails the step
//! (`agent_failed`, `agent_output_invalid`); the error detail names the session and turn.

pub mod sessions;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::models::{
    AgentContext, AgentResponse, AgentStep, EffectClass, TaskError, TaskOutcome, Timestamp,
};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{PhaseResult, TaskKind, TaskRuntime};
use serde_json::{Value, json};

use self::sessions::{
    AgentExecution, AgentSessions, AgentTurnRequest, SessionError, TurnEnd, TurnResult,
};

/// First poll delay while a turn runs, in milliseconds.
const FIRST_POLL_MS: u64 = 250;

/// Longest poll delay while a turn runs, in milliseconds.
const MAX_POLL_MS: u64 = 5_000;

/// Memo holding the session (and, for a child, its parent).
const SESSION_MEMO: &str = "session";

/// Memo holding the admitted turn.
const TURN_MEMO: &str = "turn";

/// How long the session must show no work, with the turn unfinished, before the turn counts
/// as lost, in milliseconds.
const LOST_TURN_IDLE_MS: u64 = 5_000;

/// Turn outcomes that a continuation turn may get past: errors (including a turn whose
/// daemon stopped under it) and an unavailable provider.
const RESUMABLE_FAILURES: [&str; 2] = ["error", "provider_unavailable"];

/// Continuation turns admitted for lost or failed turns before the step fails.
const MAX_RESUMES: u32 = 3;

/// The text of a continuation turn.
const RESUME_PROMPT: &str = "Your previous turn was interrupted before it finished. Continue \
                             the task and give your final answer.";

/// The `agent` task kind.
pub struct AgentKind {
    sessions: Arc<dyn AgentSessions>,
}

impl std::fmt::Debug for AgentKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AgentKind").finish_non_exhaustive()
    }
}

impl AgentKind {
    /// An agent kind that runs its sessions through `sessions`.
    #[must_use]
    pub fn new(sessions: Arc<dyn AgentSessions>) -> Self {
        Self { sessions }
    }
}

/// The session a task's agent runs in, as memoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSession {
    /// The session.
    pub session: String,
    /// The current turn, once admitted.
    pub turn: Option<String>,
    /// How many times a lost turn was resumed with a continuation turn.
    pub resumes: u32,
}

/// The session and turn memoed on a running agent task, keyed per attempt.
#[must_use]
pub fn memoed_session(record: &bcode_workflow::models::TaskRecord) -> Option<AgentSession> {
    let session = record
        .memos
        .get(&memo_name(SESSION_MEMO, record.attempt))?
        .get("id")?
        .as_str()?
        .to_owned();
    let turn_memo = |resume: u32| {
        record
            .memos
            .get(&turn_memo(record.attempt, resume))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut resumes = 0;
    while turn_memo(resumes + 1).is_some() {
        resumes += 1;
    }
    Some(AgentSession {
        session,
        turn: turn_memo(resumes),
        resumes,
    })
}

/// The memo of the turn admitted for `attempt`: the first, or resume number `resume`.
fn turn_memo(attempt: u32, resume: u32) -> String {
    let base = memo_name(TURN_MEMO, attempt);
    if resume == 0 {
        base
    } else {
        format!("{base}#{resume}")
    }
}

/// The session named by an ended agent task's output or error detail.
#[must_use]
pub fn recorded_session(value: &Value) -> Option<String> {
    value.get("session_id")?.as_str().map(str::to_owned)
}

fn memo_name(base: &str, attempt: u32) -> String {
    format!("{base}@{attempt}")
}

fn session_error(error: &SessionError) -> TaskError {
    if error.transient {
        TaskError::transient(error.code.clone(), error.message.clone())
    } else {
        TaskError::terminal(error.code.clone(), error.message.clone())
    }
}

/// The step and its input, from the task input.
fn step_of(input: &Value) -> Result<(AgentStep, Value), TaskError> {
    let step = input
        .get("step")
        .cloned()
        .ok_or_else(|| TaskError::terminal("invalid_input", "agent task without a step"))?;
    let step: AgentStep = serde_json::from_value(step)
        .map_err(|error| TaskError::terminal("invalid_input", error.to_string()))?;
    Ok((step, input.get("input").cloned().unwrap_or(Value::Null)))
}

/// The prompt the agent receives: the step's prompt, then its input as JSON.
fn prompt(step: &AgentStep, input: &Value) -> String {
    if input.is_null() {
        return step.prompt.clone();
    }
    let input = serde_json::to_string_pretty(input).unwrap_or_default();
    format!("{}\n\nInput:\n```json\n{input}\n```", step.prompt)
}

/// The structured output the response asks for.
fn structured_output(step: &AgentStep, output_schema: Option<&Value>) -> Option<(Value, u32)> {
    match &step.response {
        AgentResponse::Text => None,
        AgentResponse::Schema {
            schema,
            max_corrections,
        } => Some((schema.0.clone(), max_corrections.unwrap_or(2))),
        AgentResponse::Contribute { field } => {
            let property = output_schema
                .and_then(|schema| schema.get("properties"))
                .and_then(|properties| properties.get(field))
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some((
                json!({
                    "type": "object",
                    "properties": { field: property },
                    "required": [field],
                }),
                2,
            ))
        }
    }
}

/// The step's output from a completed turn.
fn output(
    step: &AgentStep,
    input: &Value,
    session: &AgentSession,
    turn: &str,
    text: Option<String>,
) -> Result<Value, TaskError> {
    let detail = json!({ "session_id": session.session, "turn_id": turn, "text": text });
    let parse = |text: Option<&String>| -> Result<Value, TaskError> {
        text.and_then(|text| serde_json::from_str(text).ok())
            .ok_or_else(|| {
                TaskError::terminal(
                    "agent_output_invalid",
                    "the agent did not answer with the requested JSON",
                )
                .with_detail(detail.clone())
            })
    };
    match &step.response {
        AgentResponse::Text => Ok(json!({
            "text": text.unwrap_or_default(),
            "session_id": session.session,
            "turn_id": turn,
        })),
        AgentResponse::Schema { .. } => parse(text.as_ref()),
        AgentResponse::Contribute { field } => {
            let answer = parse(text.as_ref())?;
            let value = answer.get(field).cloned().unwrap_or(answer);
            let mut merged = match input {
                Value::Object(object) => object.clone(),
                _ => serde_json::Map::new(),
            };
            merged.insert(field.clone(), value);
            Ok(Value::Object(merged))
        }
    }
}

impl AgentKind {
    /// Find or start the task's session and turn.
    async fn ensure_turn(
        &self,
        runtime: &mut TaskRuntime,
        step: &AgentStep,
        input: &Value,
    ) -> Result<AgentSession, bcode_workflow::PhaseError> {
        let attempt = runtime.record().attempt;
        if let Some(session) = memoed_session(runtime.record())
            && session.turn.is_some()
        {
            return Ok(session);
        }
        let working_directory: PathBuf =
            runtime.run().working_directory.clone().ok_or_else(|| {
                TaskError::terminal(
                    "working_directory_required",
                    "the agent step needs the run's working directory: start the run from a \
                     workspace",
                )
            })?;
        let key = format!(
            "workflow/{}/{}/{attempt}",
            runtime.run_id(),
            runtime.task_id().0
        );
        let title = runtime.record().step_key.as_ref().map_or_else(
            || format!("workflow {}", runtime.run().definition.name),
            |step_key| format!("{} · {step_key}", runtime.run().definition.name),
        );
        let request = AgentTurnRequest {
            title,
            working_directory,
            prompt: prompt(step, input),
            execution: AgentExecution {
                profile: step.profile.clone(),
                model: step.model.clone(),
                tool_allowlist: step
                    .tools
                    .as_ref()
                    .filter(|tools| !tools.allow.is_empty())
                    .map(|tools| tools.allow.clone()),
                structured_output: structured_output(
                    step,
                    runtime
                        .record()
                        .output_schema
                        .as_ref()
                        .map(|schema| &schema.0),
                ),
            },
            idempotency_key: key,
        };
        let session_memo = memo_name(SESSION_MEMO, attempt);
        let turn = if let Some(parent) = runtime.run().session.clone() {
            let candidate = json!({
                "id": bcode_session_models::SessionId::new().to_string(),
                "parent": parent,
            });
            let chosen = runtime.memo(&session_memo, candidate).await?;
            let child = chosen["id"].as_str().unwrap_or_default().to_owned();
            let parent = chosen["parent"].as_str().unwrap_or(&parent).to_owned();
            self.sessions
                .spawn_child(&parent, &child, &request)
                .await
                .map_err(|error| session_error(&error))?
        } else {
            let session = if let Some(session) = memoed_session(runtime.record()) {
                session.session
            } else {
                let created = self
                    .sessions
                    .create_session(&request.title, &request.working_directory)
                    .await
                    .map_err(|error| session_error(&error))?;
                let chosen = runtime
                    .memo(&session_memo, json!({ "id": created }))
                    .await?;
                chosen["id"].as_str().unwrap_or(&created).to_owned()
            };
            self.sessions
                .submit(&session, &request)
                .await
                .map_err(|error| session_error(&error))?
        };
        runtime
            .memo(&turn_memo(attempt, 0), Value::String(turn))
            .await?;
        Ok(memoed_session(runtime.record()).ok_or_else(|| {
            TaskError::ambiguous("memo_lost", "the agent session memo was not committed")
        })?)
    }
}

impl AgentKind {
    /// Admit a continuation turn in the session whose turn was lost, and poll it next.
    async fn resume(
        &self,
        runtime: &mut TaskRuntime,
        step: &AgentStep,
        session: &AgentSession,
    ) -> PhaseResult {
        let detail = json!({ "session_id": session.session, "turn_id": session.turn });
        if session.resumes >= MAX_RESUMES {
            return Err(TaskError::ambiguous(
                "agent_turn_lost",
                "the agent's turn was lost repeatedly without finishing",
            )
            .with_detail(detail)
            .into());
        }
        let resume = session.resumes + 1;
        let attempt = runtime.record().attempt;
        let working_directory = runtime.run().working_directory.clone().unwrap_or_default();
        let request = AgentTurnRequest {
            title: "resume".to_owned(),
            working_directory,
            prompt: RESUME_PROMPT.to_owned(),
            execution: AgentExecution {
                profile: step.profile.clone(),
                model: step.model.clone(),
                tool_allowlist: None,
                structured_output: structured_output(
                    step,
                    runtime
                        .record()
                        .output_schema
                        .as_ref()
                        .map(|schema| &schema.0),
                ),
            },
            idempotency_key: format!(
                "workflow/{}/{}/{attempt}/resume-{resume}",
                runtime.run_id(),
                runtime.task_id().0
            ),
        };
        tracing::info!(
            session = session.session,
            resume,
            "workflow: resuming an agent turn that was lost"
        );
        // Have this daemon schedule the session, and clear what is left of the lost turn, so
        // the continuation runs.
        if let Err(error) = self.sessions.ensure_scheduled(&session.session).await {
            tracing::debug!(%error, "workflow: cannot attach to an agent session");
        }
        if let Err(error) = self
            .sessions
            .cancel(&session.session, session.turn.as_deref())
            .await
        {
            tracing::debug!(%error, "workflow: cannot clear a lost agent turn");
        }
        let turn = self
            .sessions
            .submit(&session.session, &request)
            .await
            .map_err(|error| session_error(&error))?;
        runtime
            .memo(&turn_memo(attempt, resume), Value::String(turn))
            .await?;
        let until = runtime.now().plus_millis(FIRST_POLL_MS);
        runtime
            .sleep(
                Some(until),
                Vec::new(),
                json!({ "polls": 0, "session_id": session.session }),
            )
            .await
    }
}

#[async_trait]
impl TaskKind for AgentKind {
    fn name(&self) -> &'static str {
        AGENT_KIND
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Reconcilable
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        let (step, input) = step_of(runtime.input())?;
        if step.context != AgentContext::Fresh {
            return Err(TaskError::terminal(
                "agent_context_unsupported",
                "only `context = \"fresh\"` agent steps can run yet",
            )
            .into());
        }
        let session = self.ensure_turn(runtime, &step, &input).await?;
        let turn = session.turn.clone().unwrap_or_default();
        let result = self
            .sessions
            .turn_result(&session.session, &turn)
            .await
            .map_err(|error| session_error(&error))?;
        let Some(TurnResult { outcome, text }) = result else {
            let polls = runtime
                .checkpoint()
                .get("polls")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let now = runtime.now();
            let active = self
                .sessions
                .is_active(&session.session)
                .await
                .map_err(|error| session_error(&error))?;
            if !active && let Err(error) = self.sessions.ensure_scheduled(&session.session).await {
                tracing::debug!(%error, "workflow: cannot attach to an agent session");
            }
            let idle_since = if active {
                None
            } else {
                Some(
                    runtime
                        .checkpoint()
                        .get("idle_since")
                        .and_then(Value::as_u64)
                        .unwrap_or(now.0),
                )
            };
            if idle_since.is_some_and(|since| now.0.saturating_sub(since) >= LOST_TURN_IDLE_MS) {
                return self.resume(runtime, &step, &session).await;
            }
            let delay = FIRST_POLL_MS
                .saturating_mul(1_u64 << polls.min(16))
                .min(MAX_POLL_MS);
            let until: Timestamp = runtime.now().plus_millis(delay);
            return runtime
                .sleep(
                    Some(until),
                    Vec::new(),
                    json!({
                        "polls": polls + 1,
                        "idle_since": idle_since,
                        "session_id": session.session,
                    }),
                )
                .await;
        };
        let detail = json!({ "session_id": session.session, "turn_id": turn });
        match outcome {
            TurnEnd::Completed => {
                let value = output(&step, &input, &session, &turn, text)?;
                runtime.complete(value).await
            }
            TurnEnd::Cancelled => Err(TaskError::terminal(
                "agent_cancelled",
                "the agent's turn was cancelled outside the workflow",
            )
            .with_detail(detail)
            .into()),
            TurnEnd::Failed { reason, .. }
                if RESUMABLE_FAILURES.contains(&reason.as_str())
                    && session.resumes < MAX_RESUMES =>
            {
                self.resume(runtime, &step, &session).await
            }
            TurnEnd::Failed { reason, message } => Err(TaskError::terminal(
                "agent_failed",
                message.unwrap_or_else(|| format!("the agent's turn ended with {reason}")),
            )
            .with_detail(detail)
            .into()),
        }
    }

    async fn abort(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        if let Some(AgentSession { session, turn, .. }) = memoed_session(runtime.record())
            && let Err(error) = self.sessions.cancel(&session, turn.as_deref()).await
        {
            tracing::warn!(%error, session, turn, "workflow: cannot cancel an aborted agent");
        }
        let reason = runtime.record().abort_reason.clone();
        runtime.finish(TaskOutcome::Aborted { reason }).await
    }
}

#[cfg(test)]
mod tests;
