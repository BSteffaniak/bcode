//! What the `agent` step needs from bcode's sessions, and its implementation over any
//! [`SessionApplication`] (in the daemon, a [`bcode_client::BcodeClient`] connected to it).

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bcode_session_models::{
    CreateSessionRequest, ModelTurnOutcome, SessionActivityQuery, SessionActivityScope,
    SessionActivityState, SessionApplication, SessionChildCreateRequest, SessionEventKind,
    SessionHistoryDirection, SessionHistoryQuery, SessionId, SessionOrigin, SessionSpawnRequest,
    TurnAdmission, TurnAdmissionMetadata, TurnExecutionOptions, TurnOrigin,
    TurnStructuredOutputRequest,
};
use serde_json::Value;

/// The producer namespace of turns and sessions the `agent` step starts.
pub const AGENT_PRODUCER: &str = "bcode.workflow";

/// Name of the structured output object requested from schema-bound agents.
pub const STRUCTURED_OUTPUT_NAME: &str = "workflow_output";

/// Backward history pages read to find one turn's result.
const MAX_HISTORY_PAGES: usize = 8;

/// Events per history page.
const HISTORY_PAGE: usize = 128;

/// A failed session operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionError {
    /// Stable code from the session application.
    pub code: String,
    /// What went wrong.
    pub message: String,
    /// Whether retrying the operation may succeed.
    pub transient: bool,
}

impl SessionError {
    /// A failure that retrying will not fix.
    #[must_use]
    pub fn terminal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            transient: false,
        }
    }

    /// A failure that retrying may fix, such as the daemon being unreachable.
    #[must_use]
    pub fn transient(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            transient: true,
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SessionError {}

/// How an agent turn runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentExecution {
    /// The agent profile.
    pub profile: Option<String>,
    /// The model.
    pub model: Option<String>,
    /// Tools the agent may use; all when absent.
    pub tool_allowlist: Option<Vec<String>>,
    /// A JSON schema the turn's final answer must satisfy, and the correction rounds allowed.
    pub structured_output: Option<(Value, u32)>,
}

/// One agent turn to admit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnRequest {
    /// The session's title.
    pub title: String,
    /// The session's working directory.
    pub working_directory: PathBuf,
    /// The turn's text.
    pub prompt: String,
    /// How it runs.
    pub execution: AgentExecution,
    /// Admitting the same turn again with this key returns the first admission.
    pub idempotency_key: String,
}

/// The finished turn's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    /// How it ended.
    pub outcome: TurnEnd,
    /// The final assistant text; with a structured output, its JSON.
    pub text: Option<String>,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    /// It completed.
    Completed,
    /// It was cancelled.
    Cancelled,
    /// It failed.
    Failed {
        /// The outcome's name, such as `error` or `idle_timeout`.
        reason: String,
        /// What the session reported.
        message: Option<String>,
    },
}

/// The session operations the `agent` step uses.
///
/// Every admission is idempotent: repeating a call with the same identities returns the
/// first one's session and turn, so a step that crashed mid-admission reattaches.
#[async_trait]
pub trait AgentSessions: Send + Sync {
    /// Create child `child` of `parent` and admit its first turn, or return the turn of an
    /// identical earlier request. Returns the turn's id.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session or turn cannot be created.
    async fn spawn_child(
        &self,
        parent: &str,
        child: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError>;

    /// Create a top-level session; returns its id.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session cannot be created.
    async fn create_session(
        &self,
        title: &str,
        working_directory: &std::path::Path,
    ) -> Result<String, SessionError>;

    /// Admit a turn in `session`, or return the turn admitted earlier with the same key.
    /// Returns the turn's id.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the turn is rejected or cannot be admitted.
    async fn submit(
        &self,
        session: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError>;

    /// The turn's result once it finished; `None` while it runs.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session's history cannot be read.
    async fn turn_result(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<Option<TurnResult>, SessionError>;

    /// Whether `session` has work running, queued or waiting on a person. A session whose
    /// turn has not finished but which has no such work lost the turn, as when its daemon
    /// died mid-turn. A session no scheduler holds (its activity is unknown) has none.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session's activity cannot be read.
    async fn is_active(&self, session: &str) -> Result<bool, SessionError>;

    /// Make sure this daemon schedules `session`'s work. A daemon that started after the
    /// session's last one died holds no scheduler for it until something attaches to it, and
    /// queued turns wait until then.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session cannot be attached.
    async fn ensure_scheduled(&self, session: &str) -> Result<(), SessionError> {
        let _ = session;
        Ok(())
    }

    /// Cancel `turn` if it is still running, or whatever runs in `session` when the turn is
    /// unknown, and drop the session's queued work.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when cancellation cannot be requested.
    async fn cancel(&self, session: &str, turn: Option<&str>) -> Result<(), SessionError>;
}

fn parse_session(id: &str) -> Result<SessionId, SessionError> {
    SessionId::from_str(id)
        .map_err(|_| SessionError::terminal("invalid_session_id", format!("bad session id {id}")))
}

fn failure(failure: bcode_session_models::SessionApplicationFailure) -> SessionError {
    let transient = matches!(
        failure.code.as_str(),
        "unavailable" | "daemon_unavailable" | "transport" | "timeout" | "connection_failed"
    );
    SessionError {
        code: failure.code,
        message: failure.message,
        transient,
    }
}

fn admission(request: &AgentTurnRequest) -> TurnAdmissionMetadata {
    let execution = TurnExecutionOptions {
        agent_profile: request.execution.profile.clone(),
        model_id: request.execution.model.clone(),
        tool_allowlist: request.execution.tool_allowlist.clone(),
        structured_output: request.execution.structured_output.as_ref().map(
            |(schema, max_corrections)| TurnStructuredOutputRequest {
                name: STRUCTURED_OUTPUT_NAME.to_owned(),
                schema: schema.clone(),
                strict: false,
                max_corrections: *max_corrections,
            },
        ),
        ..TurnExecutionOptions::default()
    };
    TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: AGENT_PRODUCER.to_owned(),
            correlation_id: Some(request.idempotency_key.clone()),
            display_label: Some(request.title.clone()),
        }),
        idempotency_key: Some(request.idempotency_key.clone()),
        execution,
        ..TurnAdmissionMetadata::default()
    }
}

fn admitted_turn(admission: TurnAdmission) -> Result<String, SessionError> {
    match admission {
        TurnAdmission::Accepted(receipt)
        | TurnAdmission::Existing(receipt)
        | TurnAdmission::Deferred(receipt) => Ok(receipt.turn_id.0),
        TurnAdmission::CancelledBeforeStart(receipt) => Err(SessionError::terminal(
            "cancelled_before_start",
            format!("turn {} was cancelled before it started", receipt.turn_id.0),
        )),
        TurnAdmission::Rejected(reason) => Err(SessionError::terminal(
            "turn_rejected",
            format!("the session rejected the turn: {reason:?}"),
        )),
    }
}

/// An attachment to a session; the daemon keeps scheduling the session while it is held.
pub type Attachment = Box<dyn std::any::Any + Send>;

/// Attaches to a session so the daemon schedules it.
pub type Attach =
    Arc<dyn Fn(SessionId) -> BoxFuture<'static, Result<Attachment, SessionError>> + Send + Sync>;

/// [`AgentSessions`] over a session application.
pub struct ApplicationSessions<A> {
    application: A,
    attach: Option<Attach>,
    /// Attachments held until the session's awaited turn ends.
    attached: std::sync::Mutex<std::collections::BTreeMap<String, Attachment>>,
}

impl<A: std::fmt::Debug> std::fmt::Debug for ApplicationSessions<A> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApplicationSessions")
            .field("application", &self.application)
            .finish_non_exhaustive()
    }
}

impl<A> ApplicationSessions<A> {
    /// Use `application`.
    #[must_use]
    pub const fn new(application: A) -> Self {
        Self {
            application,
            attach: None,
            attached: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    fn release(&self, session: &str) {
        self.attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session);
    }

    /// Attach to sessions with `attach` in [`AgentSessions::ensure_scheduled`].
    #[must_use]
    pub fn with_attach(mut self, attach: Attach) -> Self {
        self.attach = Some(attach);
        self
    }
}

const fn outcome_reason(outcome: ModelTurnOutcome) -> &'static str {
    match outcome {
        ModelTurnOutcome::Completed => "completed",
        ModelTurnOutcome::Cancelled => "cancelled",
        ModelTurnOutcome::Error => "error",
        ModelTurnOutcome::IdleTimeout => "idle_timeout",
        ModelTurnOutcome::ToolRoundLimitReached => "tool_round_limit_reached",
        ModelTurnOutcome::ProviderUnavailable => "provider_unavailable",
    }
}

#[async_trait]
impl<A> AgentSessions for ApplicationSessions<A>
where
    A: SessionApplication + Send + Sync,
{
    async fn spawn_child(
        &self,
        parent: &str,
        child: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        let result = self
            .application
            .spawn_session(SessionSpawnRequest {
                version: 1,
                creation: SessionChildCreateRequest {
                    child_id: parse_session(child)?,
                    parent_id: parse_session(parent)?,
                    name: Some(request.title.clone()),
                    working_directory: request.working_directory.clone(),
                },
                worktree_directory: None,
                input: request.prompt.clone(),
                admission: admission(request),
                auth_profile: None,
                managed: None,
                delegation: None,
            })
            .await;
        if let Some(admitted) = result.admission {
            return admitted_turn(admitted);
        }
        Err(result.failure.map_or_else(
            || SessionError::transient("spawn_incomplete", "the child session was not admitted"),
            |failure| SessionError::terminal(failure.code, failure.message),
        ))
    }

    async fn create_session(
        &self,
        title: &str,
        working_directory: &std::path::Path,
    ) -> Result<String, SessionError> {
        let summary = self
            .application
            .create_session(CreateSessionRequest {
                name: Some(title.to_owned()),
                working_directory: working_directory.to_owned(),
                origin: Some(SessionOrigin::new(AGENT_PRODUCER).with_display_name("workflows")),
            })
            .await
            .map_err(failure)?;
        Ok(summary.id.to_string())
    }

    async fn submit(
        &self,
        session: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        let admitted = self
            .application
            .submit_turn(
                parse_session(session)?,
                request.prompt.clone(),
                admission(request),
            )
            .await
            .map_err(failure)?;
        admitted_turn(admitted)
    }

    async fn turn_result(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<Option<TurnResult>, SessionError> {
        let session = parse_session(session)?;
        let mut cursor = None;
        let mut finished = None;
        let mut segments: Vec<(u32, String)> = Vec::new();
        let mut message = None;
        'pages: for _ in 0..MAX_HISTORY_PAGES {
            let page = self
                .application
                .session_history_page(
                    session,
                    SessionHistoryQuery {
                        cursor,
                        limit: HISTORY_PAGE,
                        direction: SessionHistoryDirection::Backward,
                    },
                )
                .await
                .map_err(failure)?;
            let mut events = page.events;
            events.sort_by_key(|event| std::cmp::Reverse(event.sequence));
            for event in events {
                match event.kind {
                    SessionEventKind::ModelTurnFinished {
                        turn_id,
                        outcome,
                        message: reported,
                    } if turn_id == turn => {
                        finished = Some((outcome, reported));
                    }
                    SessionEventKind::PositionedAssistantResponseSegment {
                        turn_id,
                        segment_order,
                        text,
                        ..
                    } if turn_id == turn => segments.push((segment_order, text)),
                    SessionEventKind::AssistantMessage { text }
                        if finished.is_some() && message.is_none() =>
                    {
                        message = Some(text);
                    }
                    SessionEventKind::ModelTurnStarted { turn_id } if turn_id == turn => {
                        break 'pages;
                    }
                    _ => {}
                }
            }
            if !page.has_more {
                break;
            }
            cursor = page.next_cursor;
        }
        let Some((outcome, reported)) = finished else {
            return Ok(None);
        };
        self.release(&session.to_string());
        segments.sort_by_key(|(order, _)| *order);
        let text = if segments.is_empty() {
            message.filter(|text| !text.trim().is_empty())
        } else {
            Some(
                segments
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        };
        let outcome = match outcome {
            ModelTurnOutcome::Completed => TurnEnd::Completed,
            ModelTurnOutcome::Cancelled => TurnEnd::Cancelled,
            other => TurnEnd::Failed {
                reason: outcome_reason(other).to_owned(),
                message: reported,
            },
        };
        Ok(Some(TurnResult { outcome, text }))
    }

    async fn is_active(&self, session: &str) -> Result<bool, SessionError> {
        let page = self
            .application
            .session_activity(
                parse_session(session)?,
                SessionActivityQuery {
                    scope: SessionActivityScope::Own,
                    after: None,
                    limit: 1,
                },
            )
            .await
            .map_err(failure)?;
        Ok(page.own.states.iter().any(|state| {
            matches!(
                state,
                SessionActivityState::Running
                    | SessionActivityState::Queued
                    | SessionActivityState::PermissionWait
                    | SessionActivityState::InputWait
            )
        }))
    }

    async fn ensure_scheduled(&self, session: &str) -> Result<(), SessionError> {
        let Some(attach) = &self.attach else {
            return Ok(());
        };
        let held = self
            .attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(session);
        if !held {
            let attachment = attach(parse_session(session)?).await?;
            self.attached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session.to_owned(), attachment);
        }
        Ok(())
    }

    async fn cancel(&self, session: &str, turn: Option<&str>) -> Result<(), SessionError> {
        self.application
            .cancel_session_turn(parse_session(session)?, true, turn.map(str::to_owned))
            .await
            .map_err(failure)?;
        self.release(session);
        Ok(())
    }
}

/// The code a daemon answers a client of another state location with.
pub const INCOMPATIBLE_STATE_LOCATION: &str = "incompatible_state_location";

/// [`AgentSessions`] over several candidate connections to the same daemon, tried in order.
///
/// A daemon identifies its state location either by its resolved location or by its
/// process's runtime scope, depending on how it started, and accepts only the identity it
/// uses. The first candidate the daemon does not refuse as
/// [`INCOMPATIBLE_STATE_LOCATION`] is kept for later calls.
pub struct CandidateSessions {
    candidates: Vec<Arc<dyn AgentSessions>>,
    chosen: AtomicUsize,
}

impl std::fmt::Debug for CandidateSessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CandidateSessions")
            .field("candidates", &self.candidates.len())
            .finish_non_exhaustive()
    }
}

impl CandidateSessions {
    /// Try `candidates` in order.
    #[must_use]
    pub fn new(candidates: Vec<Arc<dyn AgentSessions>>) -> Self {
        Self {
            candidates,
            chosen: AtomicUsize::new(0),
        }
    }

    async fn first<'a, T, F>(&'a self, call: F) -> Result<T, SessionError>
    where
        F: Fn(&'a dyn AgentSessions) -> BoxFuture<'a, Result<T, SessionError>>,
    {
        let start = self.chosen.load(Ordering::Relaxed);
        let mut last = SessionError::terminal("no_session_application", "no session connection");
        for index in (start..self.candidates.len()).chain(0..start) {
            match call(&*self.candidates[index]).await {
                Err(error) if error.code == INCOMPATIBLE_STATE_LOCATION => last = error,
                result => {
                    self.chosen.store(index, Ordering::Relaxed);
                    return result;
                }
            }
        }
        Err(last)
    }
}

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[async_trait]
impl AgentSessions for CandidateSessions {
    async fn spawn_child(
        &self,
        parent: &str,
        child: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        self.first(|sessions| sessions.spawn_child(parent, child, request))
            .await
    }

    async fn create_session(
        &self,
        title: &str,
        working_directory: &std::path::Path,
    ) -> Result<String, SessionError> {
        self.first(|sessions| sessions.create_session(title, working_directory))
            .await
    }

    async fn submit(
        &self,
        session: &str,
        request: &AgentTurnRequest,
    ) -> Result<String, SessionError> {
        self.first(|sessions| sessions.submit(session, request))
            .await
    }

    async fn turn_result(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<Option<TurnResult>, SessionError> {
        self.first(|sessions| sessions.turn_result(session, turn))
            .await
    }

    async fn is_active(&self, session: &str) -> Result<bool, SessionError> {
        self.first(|sessions| sessions.is_active(session)).await
    }

    async fn ensure_scheduled(&self, session: &str) -> Result<(), SessionError> {
        self.first(|sessions| sessions.ensure_scheduled(session))
            .await
    }

    async fn cancel(&self, session: &str, turn: Option<&str>) -> Result<(), SessionError> {
        self.first(|sessions| sessions.cancel(session, turn)).await
    }
}
