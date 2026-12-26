//! What the `agent` step needs from bcode's sessions, and its implementation over any
//! [`SessionApplication`] (in the daemon, a [`bcode_client::BcodeClient`] connected to it).

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bcode_session_models::{
    CreateSessionRequest, ExecutionInteractionRoute, ModelTurnOutcome,
    SESSION_DERIVATION_CONTRACT_VERSION, SessionActivityQuery, SessionActivityScope,
    SessionActivityState, SessionApplication, SessionChildCreateRequest, SessionDerivationLineage,
    SessionDerivationOperationId, SessionDerivationRequest, SessionDerivationSourcePolicy,
    SessionDerivationSourceSnapshot, SessionDerivationTerminalOutcome, SessionEventKind,
    SessionHistoryDirection, SessionHistoryQuery, SessionId, SessionOrigin, SessionSpawnRequest,
    SubmissionTarget, TurnAdmission, TurnAdmissionMetadata, TurnExecutionOptions, TurnId,
    TurnOrigin, TurnStructuredOutputRequest,
};
use bcode_workflow_ui_models::PersonWait;
use serde_json::Value;

/// The producer namespace of turns and sessions the `agent` step starts.
pub const AGENT_PRODUCER: &str = "bcode.workflow";

/// The derivation operation kind of a fork made for a `context = "fork"` agent step.
pub const FORK_OPERATION: &str = "bcode.workflow/agent-fork";

/// Name of the structured output object requested from schema-bound agents.
pub const STRUCTURED_OUTPUT_NAME: &str = "workflow_output";

/// Backward history pages read to find one turn's result.
const MAX_HISTORY_PAGES: usize = 8;

/// Backward history pages read to find a turn by its key: 8192 events, which only a session
/// that did very much since the step started can exceed.
const MAX_LOOKUP_PAGES: usize = 64;

/// How much older than the step an event may be stamped and still be read when a turn is looked
/// up, in milliseconds, as clocks are set back at times.
const LOOKUP_MARGIN_MS: u64 = 60_000;

/// Events per history page.
const HISTORY_PAGE: usize = 128;

/// A failed session operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionError {
    /// Stable code: the session application's, or one this module gives.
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
    /// Exact tools the person who launched the run pre-approved for its agent turns.
    pub pre_approved_tools: Vec<String>,
    /// The model selection of the client that launched the run, resolved by the session
    /// application for every turn; the daemon's configuration when absent.
    pub recipe: Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>,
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
    /// The session whose view shows the turn's permission requests and questions besides the
    /// agent's own session: the session that launched the run. The daemon admits it only for a
    /// session whose canonical creation declared that destination (see
    /// [`AgentSessions::spawn_child`]); deciding stays with the agent's session.
    pub interaction_destination: Option<String>,
}

/// The finished turn's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    /// How it ended.
    pub outcome: TurnEnd,
    /// All of the turn's response segments joined by blank lines, not only its final reply;
    /// without segments, its last assistant message.
    pub text: Option<String>,
    /// The turn's final answer: its last response segment, or its last assistant message when
    /// it has no segments. A structured output is read from this, as the daemon does when it
    /// decides whether the answer needs a correction round.
    pub answer: Option<String>,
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
/// [`Self::create_session`] admits no turn and takes no such identity: each call creates a
/// session.
#[async_trait]
pub trait AgentSessions: Send + Sync {
    /// Create child `child` of `parent` and admit its first turn, or return the turn of an
    /// identical earlier request. Returns the turn's id.
    ///
    /// When the request's [`AgentTurnRequest::interaction_destination`] is `parent`, the child's
    /// canonical creation retains that route, which is what lets later turns in the child route
    /// their interactions to `parent` as well.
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

    /// The turn admitted in `session` with `idempotency_key` at `since` (milliseconds since the
    /// Unix epoch) or later; `None` when there is none. It admits nothing, so it settles what
    /// became of an admission whose answer was lost.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session's history cannot be read, or is too long since then to
    ///   tell.
    async fn find_turn(
        &self,
        session: &str,
        idempotency_key: &str,
        since: u64,
    ) -> Result<Option<String>, SessionError>;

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

    /// What `session` is doing, as this daemon sees it.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session's activity cannot be read.
    async fn activity(&self, session: &str) -> Result<Activity, SessionError>;

    /// Cancel `turn` if it still runs or waits to run, or whatever runs in `session` when the
    /// turn is unknown. Only then does `clear_queue` drop the session's queued work too; a
    /// session the step shares with someone else keeps theirs.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when cancellation cannot be requested.
    async fn cancel(
        &self,
        session: &str,
        turn: Option<&str>,
        clear_queue: bool,
    ) -> Result<(), SessionError>;

    /// The source of a fork of `parent` as it is now: an opaque value to commit before
    /// forking, so a repeated [`Self::fork`] presents the identical request.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the session cannot be read, or forking is unsupported.
    async fn fork_source(&self, parent: &str) -> Result<Value, SessionError> {
        let _ = parent;
        Err(SessionError::terminal(
            "fork_unsupported",
            "this session application cannot fork sessions",
        ))
    }

    /// Fork the session `source` describes into a new session, or return the session an
    /// identical earlier request created. Returns the new session's id.
    ///
    /// # Errors
    ///
    /// * [`SessionError`] when the fork is refused or fails.
    async fn fork(
        &self,
        source: &Value,
        idempotency_key: &str,
        title: &str,
    ) -> Result<String, SessionError> {
        let _ = (source, idempotency_key, title);
        Err(SessionError::terminal(
            "fork_unsupported",
            "this session application cannot fork sessions",
        ))
    }
}

/// A session's activity as this daemon sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Work runs or is queued.
    Busy,
    /// A turn waits on a person: for a permission decision, or for an answer. The session
    /// has work, as with [`Self::Busy`]; the step only reports the wait.
    WaitingOnPerson(PersonWait),
    /// The session has no work, whether or not this daemon schedules it.
    Idle,
    /// This daemon cannot tell, for example because another daemon may own the session, or
    /// nothing has recovered it yet.
    Unknown,
}

/// A session's activity from its observed activity states. A wait on a person wins over
/// running work, so the wait is reported while it lasts.
#[must_use]
pub fn activity_of(states: &[SessionActivityState]) -> Activity {
    if states.contains(&SessionActivityState::PermissionWait) {
        Activity::WaitingOnPerson(PersonWait::Permission)
    } else if states.contains(&SessionActivityState::InputWait) {
        Activity::WaitingOnPerson(PersonWait::Input)
    } else if states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::Running | SessionActivityState::Queued
        )
    }) {
        Activity::Busy
    } else if states.is_empty() || states.contains(&SessionActivityState::Unknown) {
        Activity::Unknown
    } else {
        Activity::Idle
    }
}

/// The failure code of an operation on a session another live daemon owns.
pub const SESSION_ACTIVE_ELSEWHERE: &str = "session_active_elsewhere";

fn parse_session(id: &str) -> Result<SessionId, SessionError> {
    SessionId::from_str(id)
        .map_err(|_| SessionError::terminal("invalid_session_id", format!("bad session id {id}")))
}

/// Failure codes of a problem that passes, so the identical operation may succeed later.
const PASSING_FAILURES: [&str; 11] = [
    "unavailable",
    "daemon_unavailable",
    "transport",
    "timeout",
    "connection_failed",
    // The connection failed before the answer arrived; whether the operation happened is
    // unknown, which repeating it with the same identities settles.
    "session_transport_unavailable",
    // The daemon is stopping or restarting.
    "session_application_stopped",
    bcode_client::DAEMON_STOPPED_CODE,
    // Another holder kept the session's or its database's lock for too long.
    "session_database_locked",
    // The account the child inherits is in use, such as while its credentials are refreshed.
    "session_spawn_account_busy",
    SESSION_ACTIVE_ELSEWHERE,
];

fn classified(code: String, message: String) -> SessionError {
    SessionError {
        transient: PASSING_FAILURES.contains(&code.as_str()),
        code,
        message,
    }
}

fn failure(failure: bcode_session_models::SessionApplicationFailure) -> SessionError {
    classified(failure.code, failure.message)
}

fn admission(request: &AgentTurnRequest) -> Result<TurnAdmissionMetadata, SessionError> {
    let interaction_route = request
        .interaction_destination
        .as_deref()
        .map(parse_session)
        .transpose()?
        .map(|destination_session_id| ExecutionInteractionRoute {
            version: 1,
            destination_session_id,
        });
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
        interaction_route,
        pre_approved_tools: request.execution.pre_approved_tools.clone(),
        ..TurnExecutionOptions::default()
    };
    Ok(TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: AGENT_PRODUCER.to_owned(),
            correlation_id: Some(request.idempotency_key.clone()),
            display_label: Some(request.title.clone()),
        }),
        idempotency_key: Some(request.idempotency_key.clone()),
        execution,
        execution_recipe: request.execution.recipe.clone(),
        ..TurnAdmissionMetadata::default()
    })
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

/// The turn that `events` show was admitted with `idempotency_key` by the `agent` step.
pub(super) fn admitted_with(
    events: &[bcode_session_models::SessionEvent],
    idempotency_key: &str,
) -> Option<String> {
    events.iter().find_map(|event| {
        let (admission, turn) = match &event.kind {
            SessionEventKind::UserMessage { admission, .. } => (
                admission,
                TurnId::from_accepted_event(event.session_id, event.sequence),
            ),
            SessionEventKind::SubmissionAccepted { submission } => match &submission.target {
                SubmissionTarget::OwnTurn { turn_id } => (&submission.admission, turn_id.clone()),
                SubmissionTarget::Steering { .. } => return None,
            },
            _ => return None,
        };
        (admission.idempotency_identity() == Some((AGENT_PRODUCER, idempotency_key)))
            .then_some(turn.0)
    })
}

/// The turn a spawn admitted, or why there is none.
pub(super) fn spawned_turn(
    result: bcode_session_models::SessionSpawnResult,
) -> Result<String, SessionError> {
    if let Some(admitted) = result.admission {
        return admitted_turn(admitted);
    }
    Err(result.failure.map_or_else(
        || SessionError::transient("spawn_incomplete", "the child session was not admitted"),
        |failure| classified(failure.code, failure.message),
    ))
}

/// Called after every operation, to give back the connections it used.
pub type Release = Arc<dyn Fn() + Send + Sync>;

/// Runs a [`Release`] when dropped, at the end of the operation that holds it.
pub struct ReleaseGuard(Option<Release>);

impl ReleaseGuard {
    /// A guard running `release`, if any, when dropped.
    #[must_use]
    pub const fn new(release: Option<Release>) -> Self {
        Self(release)
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if let Some(release) = &self.0 {
            release();
        }
    }
}

/// [`AgentSessions`] over a session application.
///
/// [`AgentSessions::turn_result`] reads at most the latest 1024 history events: a turn that
/// finished before them reads as still running, and one that started before them lacks its
/// earlier text.
pub struct ApplicationSessions<A> {
    application: A,
    release: Option<Release>,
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
            release: None,
        }
    }

    /// Call `release` after every operation. A client of its own daemon gives back its idle
    /// connections this way, so it is not counted as an attached client between operations.
    #[must_use]
    pub fn with_release(mut self, release: Release) -> Self {
        self.release = Some(release);
        self
    }

    fn operation(&self) -> ReleaseGuard {
        ReleaseGuard(self.release.clone())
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
        let _release = self.operation();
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
                admission: admission(request)?,
                auth_profile: None,
                managed: None,
                delegation: None,
            })
            .await;
        spawned_turn(result)
    }

    async fn create_session(
        &self,
        title: &str,
        working_directory: &std::path::Path,
    ) -> Result<String, SessionError> {
        let _release = self.operation();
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
        let _release = self.operation();
        let admitted = self
            .application
            .submit_turn(
                parse_session(session)?,
                request.prompt.clone(),
                admission(request)?,
            )
            .await
            .map_err(failure)?;
        admitted_turn(admitted)
    }

    async fn find_turn(
        &self,
        session: &str,
        idempotency_key: &str,
        since: u64,
    ) -> Result<Option<String>, SessionError> {
        let _release = self.operation();
        let session = parse_session(session)?;
        let oldest = since.saturating_sub(LOOKUP_MARGIN_MS);
        let mut cursor = None;
        for _ in 0..MAX_LOOKUP_PAGES {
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
            if let Some(turn) = admitted_with(&page.events, idempotency_key) {
                return Ok(Some(turn));
            }
            if !page.has_more || page.events.iter().any(|event| event.timestamp_ms < oldest) {
                return Ok(None);
            }
            cursor = page.next_cursor;
        }
        Err(SessionError::terminal(
            "turn_lookup_limit",
            "the session's history since the step started is too long to look for its turn",
        ))
    }

    async fn turn_result(
        &self,
        session: &str,
        turn: &str,
    ) -> Result<Option<TurnResult>, SessionError> {
        let _release = self.operation();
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
        // Oldest first, so the last one is the final answer.
        segments.reverse();
        segments.sort_by_key(|(order, _)| *order);
        let segments: Vec<String> = segments.into_iter().map(|(_, text)| text).collect();
        let message = message.filter(|text| !text.trim().is_empty());
        let answer = segments.last().cloned().or_else(|| message.clone());
        let text = if segments.is_empty() {
            message
        } else {
            Some(segments.join("\n\n"))
        };
        let outcome = match outcome {
            ModelTurnOutcome::Completed => TurnEnd::Completed,
            ModelTurnOutcome::Cancelled => TurnEnd::Cancelled,
            other => TurnEnd::Failed {
                reason: outcome_reason(other).to_owned(),
                message: reported,
            },
        };
        Ok(Some(TurnResult {
            outcome,
            text,
            answer,
        }))
    }

    async fn activity(&self, session: &str) -> Result<Activity, SessionError> {
        let _release = self.operation();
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
        Ok(activity_of(&page.own.states))
    }

    async fn cancel(
        &self,
        session: &str,
        turn: Option<&str>,
        clear_queue: bool,
    ) -> Result<(), SessionError> {
        let _release = self.operation();
        self.application
            .cancel_session_turn(
                parse_session(session)?,
                clear_queue,
                turn.map(str::to_owned),
            )
            .await
            .map_err(failure)?;
        Ok(())
    }

    async fn fork_source(&self, parent: &str) -> Result<Value, SessionError> {
        let _release = self.operation();
        let snapshot = self
            .application
            .session_derivation_snapshot(parse_session(parent)?)
            .await
            .map_err(failure)?;
        let operation = SessionDerivationOperationId::new();
        Ok(serde_json::json!({ "snapshot": snapshot, "operation": operation }))
    }

    async fn fork(
        &self,
        source: &Value,
        idempotency_key: &str,
        title: &str,
    ) -> Result<String, SessionError> {
        let _release = self.operation();
        let invalid = |error: serde_json::Error| {
            SessionError::terminal("fork_source_invalid", error.to_string())
        };
        let snapshot = source.get("snapshot").cloned().unwrap_or_default();
        let operation = source.get("operation").cloned().unwrap_or_default();
        let source: SessionDerivationSourceSnapshot =
            serde_json::from_value(snapshot).map_err(invalid)?;
        let operation: SessionDerivationOperationId =
            serde_json::from_value(operation).map_err(invalid)?;
        let outcome = self
            .application
            .derive_session(SessionDerivationRequest {
                version: SESSION_DERIVATION_CONTRACT_VERSION,
                operation_id: operation,
                idempotency_key: idempotency_key.to_owned(),
                cutoff_sequence: source.latest_sequence,
                source,
                source_policy: SessionDerivationSourcePolicy::StablePrefix,
                destination_working_directory: None,
                destination_name: Some(title.to_owned()),
                initial_draft: None,
                lineage: SessionDerivationLineage {
                    producer: AGENT_PRODUCER.to_owned(),
                    operation_kind: FORK_OPERATION.to_owned(),
                    selected_source_sequence: None,
                },
            })
            .await
            .map_err(failure)?;
        match outcome {
            SessionDerivationTerminalOutcome::Succeeded { session } => Ok(session.id.to_string()),
            SessionDerivationTerminalOutcome::Cancelled => Err(SessionError::terminal(
                "fork_cancelled",
                "forking the calling session was cancelled",
            )),
            SessionDerivationTerminalOutcome::Failed { code, message } => {
                Err(SessionError::terminal(code, message))
            }
        }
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

    async fn find_turn(
        &self,
        session: &str,
        idempotency_key: &str,
        since: u64,
    ) -> Result<Option<String>, SessionError> {
        self.first(|sessions| sessions.find_turn(session, idempotency_key, since))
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

    async fn activity(&self, session: &str) -> Result<Activity, SessionError> {
        self.first(|sessions| sessions.activity(session)).await
    }

    async fn cancel(
        &self,
        session: &str,
        turn: Option<&str>,
        clear_queue: bool,
    ) -> Result<(), SessionError> {
        self.first(|sessions| sessions.cancel(session, turn, clear_queue))
            .await
    }

    async fn fork_source(&self, parent: &str) -> Result<Value, SessionError> {
        self.first(|sessions| sessions.fork_source(parent)).await
    }

    async fn fork(
        &self,
        source: &Value,
        idempotency_key: &str,
        title: &str,
    ) -> Result<String, SessionError> {
        self.first(|sessions| sessions.fork(source, idempotency_key, title))
            .await
    }
}
