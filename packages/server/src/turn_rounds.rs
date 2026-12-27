//! Open tool rounds: a turn whose calls waited for the user goes on after a daemon restart.
//!
//! Before a call of a batch waits for permission or for an answer, the round is saved
//! ([`save`]). When it is over, it is closed ([`close`]) before the next model request. The
//! next daemon finds a round that is still open ([`recover`]), runs the same turn again, and goes
//! on with the calls that have no result ([`resume`]). Canonical events decide what is left to do for
//! each call, so a daemon that stops during recovery leaves the same evidence for the next one. A turn
//! that ends while its round is open settles the calls first ([`end`]).
//!
//! Format, bounds and rules: "Open tool rounds" in `docs/interactive-tools-architecture.md`.

use super::*;
use bcode_session_models::{
    MAX_TURN_ROUND_CALLS, OPEN_TURN_ROUND_VERSION, OpenTurnRound, SessionEvent,
    SubmissionContextIssue, TurnRoundCall, TurnRoundResume, TurnRoundState,
};
use provider_retry_recovery::{Dispatched, RetryCheckpoint};
use tool_host_retry::ToolBatchOutcome;

const ROUND_EVENT: &str = "turn_round_changed";
const CANCEL_EVENT: &str = "model_turn_cancel_requested";
const SYSTEM_EVENT: &str = "system_message";
/// How the notices begin that say what an open round waits for. They stand between a call and its
/// result, so they are not part of the model's context.
pub const WAIT_NOTICE: &str =
    "The daemon restarted while this turn waited for you. The turn cannot go on yet, because ";
/// The model loop's state is a provider retry checkpoint without a wait.
const RESUME_SCHEMA: &str = "bcode.provider-retry-checkpoint";
const RESUME_VERSION: u32 = 1;
/// Events read at once, and most pages read, to find what became of the calls of a round.
const PAGE_EVENTS: usize = 1024;
const MAX_PAGES: usize = 64;
/// Daemons that may begin to go on with a round without reaching the user.
const MAX_ATTEMPTS: u32 = 3;
/// How long a round waits for the client applications that provide its tools before the user is
/// told. It goes on whenever they return.
const PROVIDER_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(30)
};
/// Most child sessions of a turn that are searched for the one a call started.
const MAX_CHILDREN: usize = 64;

/// The rounds this daemon keeps open without running them, by session, with their turn.
pub type KeptRounds = Arc<StdMutex<BTreeMap<SessionId, String>>>;

/// What the running turn knows about its current tool round.
#[derive(Debug, Default)]
pub struct TurnRound {
    /// The round while nothing has waited in it yet. Held while it is being saved, so that
    /// calls that ask at the same time save it once, before any of them is shown.
    unsaved: Mutex<Option<Unsaved>>,
    stored: StdMutex<Stored>,
    /// The round of an earlier daemon that this turn goes on with, as it is stored.
    resumed: Mutex<Option<OpenTurnRound>>,
    /// The requests of the calls are recorded already, by the daemon that began the round.
    resuming: std::sync::atomic::AtomicBool,
    /// The sequence of the recorded request of each call.
    requests: StdMutex<BTreeMap<String, u64>>,
    /// What was judged for each call.
    checked: StdMutex<BTreeMap<String, Checked>>,
    /// What an earlier daemon asked the user, by call, until the call is judged again.
    asked: StdMutex<BTreeMap<String, Asked>>,
}

/// What of the round is in the session's store. One lock covers it, so that either a cancellation
/// sees the round or the round is not saved any more.
#[derive(Debug, Default)]
struct Stored {
    /// The turn of the round, from when it is being saved until it is closed.
    turn_id: Option<String>,
    /// The turn is being cancelled. Nothing is saved any more.
    cancelling: bool,
    /// The cancellation is stored.
    cancelled: bool,
}

/// What was judged for a call.
#[derive(Debug, Clone, Default)]
struct Checked {
    digest: Option<String>,
    /// The client application that provides the tool.
    provider: Option<String>,
}

#[derive(Debug)]
struct Unsaved {
    turn_id: String,
    submission_id: bcode_session_models::SubmissionId,
    activation_sequence: u64,
    calls: Vec<String>,
    json: String,
}

/// A permission request an earlier daemon recorded for a call.
#[derive(Debug, Clone)]
pub struct Asked {
    pub permission_id: String,
    pub policy_source: Option<String>,
    pub policy_reason: Option<String>,
    /// The user's decision, once recorded.
    pub decision: Option<bool>,
    tool_name: String,
    checked: Option<String>,
    /// The request no longer counts, however it was resolved.
    superseded: bool,
}

impl TurnRound {
    /// An earlier daemon stored the cancellation of the turn, so it is not stored again.
    pub fn cancellation_is_stored(&self) {
        let mut stored = lock(&self.stored);
        stored.cancelling = true;
        stored.cancelled = true;
    }

    /// Begin the round of `calls`, after which the model loop goes on from `resume`. Nothing is stored until one of them waits.
    pub async fn begin(
        &self,
        trigger: &SessionEvent,
        turn_id: &str,
        calls: &[bcode_model::ToolCall],
        resume: Option<String>,
    ) {
        let cancelling = {
            let mut stored = lock(&self.stored);
            stored.turn_id = None;
            stored.cancelling
        };
        *self.resumed.lock().await = None;
        lock(&self.requests).clear();
        lock(&self.checked).clear();
        let unsaved = submission_of(trigger)
            .filter(|_| !cancelling && calls.len() <= MAX_TURN_ROUND_CALLS)
            .zip(resume)
            .map(|(submission_id, json)| Unsaved {
                turn_id: turn_id.to_owned(),
                submission_id: submission_id.clone(),
                activation_sequence: trigger.sequence,
                calls: calls.iter().map(|call| call.id.clone()).collect(),
                json,
            });
        *self.unsaved.lock().await = unsaved;
    }

    /// Note the recorded request of a call.
    pub fn requested(&self, call_id: &str, sequence: u64) {
        lock(&self.requests).insert(call_id.to_owned(), sequence);
    }

    /// Note what is judged for each call.
    pub fn check(&self, requests: &[ToolAuthorizationRequest]) {
        let mut checked = lock(&self.checked);
        for request in requests {
            let provider = match &request.tool.source {
                ToolSource::Client { provider_id, .. } => Some(provider_id.clone()),
                ToolSource::Plugin { .. } | ToolSource::Inline => None,
            };
            let digest = digest(request);
            checked.insert(request.call.id.clone(), Checked { digest, provider });
        }
    }

    /// Whether the user was asked about the call before the daemon restarted.
    pub fn was_asked(&self, call_id: &str) -> bool {
        lock(&self.asked).contains_key(call_id)
    }

    /// Whether the requests of the calls are recorded already.
    pub fn is_resuming(&self) -> bool {
        self.resuming.load(Ordering::SeqCst)
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The model loop's state for the request that follows a tool round, when a later daemon would accept
/// it.
pub fn encode_resume(
    activation_sequence: u64,
    state: (&ModelTurnRecoveryState, &ModelTurnRoundState, u32, u64),
) -> Option<String> {
    let checkpoint = provider_retry_recovery::after_tools(activation_sequence, state);
    let json = serde_json::to_string(&checkpoint).ok()?;
    provider_retry_recovery::parse(&json).ok()?;
    Some(json)
}

/// The queued submission of `trigger`, when its turn needs neither memory of this daemon nor an
/// execution owner.
const fn submission_of(trigger: &SessionEvent) -> Option<&bcode_session_models::SubmissionId> {
    match &trigger.kind {
        SessionEventKind::SubmissionActivated {
            submission_id,
            admission,
            ..
        } if admission.execution.request_context_id.is_none()
            && admission.context.request_only_handle.is_none()
            && admission.execution.correlation.is_none() =>
        {
            Some(submission_id)
        }
        _ => None,
    }
}

/// SHA-256 of what is judged for a call.
fn digest(request: &ToolAuthorizationRequest) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    let owner = match &request.tool.source {
        ToolSource::Inline => ("inline", ""),
        ToolSource::Plugin { plugin_id } => ("plugin", plugin_id.as_str()),
        ToolSource::Client { provider_id, .. } => ("client", provider_id.as_str()),
    };
    let judged = serde_json::to_vec(&(
        owner,
        &request.call.name,
        &request.call.arguments,
        &request.facts,
    ))
    .ok()?;
    let mut hash = Sha256::new();
    hash.update(b"bcode.turn-round.checked.v1\0");
    hash.update(judged);
    Some(hex::encode(hash.finalize()))
}

/// Save the current round before one of its calls waits for the user.
///
/// A round that cannot be saved is reported in the log. Its calls wait as they would without it, and
/// a restart does not continue them.
pub async fn save(state: &ServerState, session_id: SessionId, round: &TurnRound) {
    let mut unsaved = round.unsaved.lock().await;
    let Some(pending) = unsaved.take() else {
        return;
    };
    {
        let mut stored = lock(&round.stored);
        if stored.cancelling {
            return;
        }
        stored.turn_id = Some(pending.turn_id.clone());
    }
    match Box::pin(store(state, session_id, &pending, round)).await {
        Ok(true) => {}
        Ok(false) => lock(&round.stored).turn_id = None,
        Err(error) => {
            lock(&round.stored).turn_id = None;
            tracing::warn!(%session_id, turn_id = pending.turn_id, %error, "a tool round was not saved; a restart will not continue it");
        }
    }
    drop(unsaved);
}

/// Returns false when the submission does not record what a later daemon needs to run its turn.
async fn store(
    state: &ServerState,
    session_id: SessionId,
    pending: &Unsaved,
    round: &TurnRound,
) -> Result<bool, bcode_session::SessionError> {
    let submission = state
        .sessions
        .submission(session_id, pending.submission_id.clone())
        .await?;
    if submission.is_none_or(|record| record.effective_execution_descriptor().is_none()) {
        return Ok(false);
    }
    let requests = lock(&round.requests).clone();
    let checked = lock(&round.checked).clone();
    let calls = pending
        .calls
        .iter()
        .map(|id| {
            Some(TurnRoundCall {
                tool_call_id: id.clone(),
                request_sequence: *requests.get(id)?,
                checked: checked.get(id).and_then(|checked| checked.digest.clone()),
                provider: checked.get(id).and_then(|checked| checked.provider.clone()),
                superseded_request: None,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("a call of the round has no recorded request"))?;
    let open = OpenTurnRound {
        version: OPEN_TURN_ROUND_VERSION,
        activation_sequence: pending.activation_sequence,
        attempts: 0,
        calls,
        resume: TurnRoundResume {
            schema: RESUME_SCHEMA.into(),
            version: RESUME_VERSION,
            json: pending.json.clone(),
        },
    };
    append_open(state, session_id, &pending.turn_id, &open).await?;
    Ok(true)
}

/// Store that the turn is cancelled, if a later daemon could go on with its round. This comes before
/// anything else a cancellation does: its requests are declined next, and without this event a later
/// daemon would take that for the user's decision and go on with the other calls.
///
/// Returns whether the cancellation is stored. It never waits for the running turn, which stands
/// still while its cancellation is processed.
pub async fn cancel(
    state: &ServerState,
    session_id: SessionId,
    round: &TurnRound,
    requested_by: Option<ClientId>,
) -> bool {
    let turn_id = {
        let mut stored = lock(&round.stored);
        stored.cancelling = true;
        if stored.cancelled {
            return true;
        }
        stored.turn_id.clone()
    };
    let Some(turn_id) = turn_id else {
        return false;
    };
    let cancelled =
        append_model_turn_cancel_requested_event(state, session_id, turn_id, requested_by).await;
    if cancelled {
        lock(&round.stored).cancelled = true;
    }
    cancelled
}

/// The user was reached: the daemon did not stop on the way, so its attempt does not count.
pub async fn reached_user(state: &ServerState, session_id: SessionId, round: &TurnRound) {
    let updated = update(state, session_id, round, |round| {
        std::mem::take(&mut round.attempts) != 0
    });
    if let Err(error) = Box::pin(updated).await {
        tracing::warn!(%session_id, %error, "a restart that reached the user still counts as an attempt");
    }
}

/// Change the stored round of an earlier daemon. Nothing is stored when `change` returns false.
async fn update(
    state: &ServerState,
    session_id: SessionId,
    round: &TurnRound,
    change: impl FnOnce(&mut OpenTurnRound) -> bool + Send,
) -> Result<(), bcode_session::SessionError> {
    let mut resumed = round.resumed.lock().await;
    let turn_id = lock(&round.stored).turn_id.clone();
    if let (Some(turn_id), Some(open)) = (turn_id, resumed.as_mut()) {
        let mut changed = open.clone();
        if change(&mut changed) {
            append_open(state, session_id, &turn_id, &changed).await?;
            *open = changed;
        }
    }
    drop(resumed);
    Ok(())
}

async fn append_open(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    round: &OpenTurnRound,
) -> Result<(), bcode_session::SessionError> {
    let round = Box::new(round.clone());
    append(state, session_id, turn_id, TurnRoundState::Open { round }).await
}

/// Close the round once every call has its result.
///
/// # Errors
/// When the round stays open. The turn must not make another model request then: a later daemon
/// would go on from this round and repeat it.
pub async fn close(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    round: &TurnRound,
) -> Result<(), bcode_session::SessionError> {
    let open = lock(&round.stored).turn_id.is_some();
    if open {
        append(state, session_id, turn_id, TurnRoundState::Closed).await?;
        lock(&round.stored).turn_id = None;
    }
    Ok(())
}

async fn append(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    round: TurnRoundState,
) -> Result<(), bcode_session::SessionError> {
    let event = state
        .sessions
        .append_event(
            session_id,
            SessionEventKind::TurnRoundChanged {
                turn_id: turn_id.to_owned(),
                round,
            },
        )
        .await?;
    publish_session_event(state, &event).await;
    Ok(())
}

fn invalid(message: &str) -> bcode_session::SessionError {
    bcode_session::SessionError::EventSerialization(message.to_owned())
}

/// The session's open round and its turn, unless the turn has ended.
async fn open_round(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Option<(String, OpenTurnRound)>, bcode_session::SessionError> {
    let Some(event) = state
        .sessions
        .latest_event_of_type(session_id, ROUND_EVENT)
        .await?
    else {
        return Ok(None);
    };
    let SessionEventKind::TurnRoundChanged {
        turn_id,
        round: TurnRoundState::Open { round },
    } = event.kind
    else {
        return Ok(None);
    };
    round.validate().map_err(invalid)?;
    let ended = state
        .sessions
        .session_turn_evidence(session_id, &turn_id)
        .await?
        .iter()
        .any(|event| matches!(event.kind, SessionEventKind::ModelTurnFinished { .. }));
    Ok((!ended).then_some((turn_id, *round)))
}

/// The open round of `turn_id`, and where its model loop goes on.
///
/// # Errors
/// Storage failures and a round this build cannot read.
pub async fn open_round_of(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<Option<(OpenTurnRound, RetryCheckpoint)>, bcode_session::SessionError> {
    let Some((_, round)) = open_round(state, session_id)
        .await?
        .filter(|(owner, _)| owner == turn_id)
    else {
        return Ok(None);
    };
    if round.resume.schema != RESUME_SCHEMA || round.resume.version != RESUME_VERSION {
        return Err(invalid("the state of the open tool round is unsupported"));
    }
    let checkpoint = provider_retry_recovery::parse(&round.resume.json)?;
    Ok(Some((round, checkpoint)))
}

/// Run the turn of an open round that an earlier daemon left behind, if there is one. The caller
/// holds the session's recovery lock.
///
/// Returns whether the turn keeps its round: it goes on, or it waits for something that is not
/// available now, which the user is told. Otherwise the session is recovered as one without an open
/// round; a round that cannot go on is closed first, and the user is told.
///
/// # Errors
/// Storage failures and a round this build cannot read. Nothing is changed then.
pub async fn recover(
    state: &Arc<ServerState>,
    session_id: SessionId,
    active: &[bcode_session::db::RuntimeWorkProjection],
) -> Result<bool, ServerError> {
    let Some((turn_id, _)) = open_round(state, session_id).await? else {
        lock(&state.kept_rounds).remove(&session_id);
        return Ok(false);
    };
    // Attaching to a session and taking it over both recover it. The turn may not be the current one
    // yet when the second recovery comes, and its stored attempt is the one that runs now.
    if goes_on(state, session_id, &turn_id) {
        return Ok(true);
    }
    let (round, _) = open_round_of(state, session_id, &turn_id)
        .await?
        .ok_or_else(|| invalid("the open tool round changed"))?;
    let cancelled = is_cancelled(state, session_id, &turn_id, active).await?;
    if cancelled {
        // The earlier daemon may have stopped before it did this.
        Box::pin(native_delegation::cancel_turn_dependents(
            state, session_id, &turn_id,
        ))
        .await;
    }
    let why = if round.attempts >= MAX_ATTEMPTS {
        Some(GiveUp::Attempts)
    } else if !cancelled
        && has_moved(
            state,
            session_id,
            &evidence(state, session_id, &round).await?,
        )
        .await?
    {
        Some(GiveUp::Changed)
    } else {
        if !cancelled && provider_is_missing(state, session_id, &turn_id, &round).await? {
            return Ok(true);
        }
        match Box::pin(go_on(state, session_id, &turn_id, &round, cancelled)).await? {
            // Nothing runs the turn yet. It is offered again, and can be cancelled until then.
            Dispatched::Busy if state.session_current_turn(session_id).await.is_none() => {
                lock(&state.kept_rounds).insert(session_id, turn_id);
                if !cancelled {
                    let message = "the session is busy with something else right now. None of its waiting tool calls was run, and your request is kept. Open the session again to retry, or cancel the turn.";
                    tell_waiting(state, session_id, message).await?;
                }
                return Ok(true);
            }
            Dispatched::Accepted | Dispatched::Busy => None,
            Dispatched::Refused(Some(SubmissionContextIssue::Unavailable)) if !cancelled => {
                lock(&state.kept_rounds).insert(session_id, turn_id);
                let message = "its model, account or configuration is not available right now. None of its waiting tool calls was run, and your request is kept. Open the session again to retry, or cancel the turn.";
                tell_waiting(state, session_id, message).await?;
                return Ok(true);
            }
            Dispatched::Refused(_) | Dispatched::NoSubmission => Some(GiveUp::Changed),
        }
    };
    lock(&state.kept_rounds).remove(&session_id);
    let Some(why) = why else {
        return Ok(true);
    };
    let settlement = Settlement {
        not_started: if cancelled {
            "The turn was cancelled before this call ran."
        } else {
            "The daemon restarted before this call ran. It was not executed, because its turn cannot go on."
        }
        .to_owned(),
        // The recovery of a session without an open round takes care of them.
        keeps_questions: true,
    };
    let open = evidence(state, session_id, &round).await?;
    abandon(state, session_id, &open, &settlement).await?;
    append(state, session_id, &turn_id, TurnRoundState::Closed).await?;
    if !cancelled {
        append_system_event(state, session_id, why.message().to_owned()).await;
    }
    Ok(false)
}

/// Why a round is given up instead of dispatched.
#[derive(Debug, Clone, Copy)]
enum GiveUp {
    Attempts,
    Changed,
}

impl GiveUp {
    const fn message(self) -> &'static str {
        match self {
            Self::Attempts => {
                "The daemon restarted while this turn waited for you. It then stopped three times while it tried to go on with the turn, so Bcode gave up. The tool calls that had not started were not run. Send your message again to retry."
            }
            Self::Changed => {
                "The daemon restarted while this turn waited for you. The turn cannot go on with its tool calls, because the model, account, configuration or directory it began with changed."
            }
        }
    }
}

/// Whether the user cancelled the turn before its daemon stopped.
///
/// # Errors
/// Storage failures.
pub async fn is_cancelled(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    active: &[bcode_session::db::RuntimeWorkProjection],
) -> Result<bool, bcode_session::SessionError> {
    if active.iter().any(|work| {
        work.work_id.0 == format!("model_{turn_id}") && work.status == RuntimeWorkStatus::Cancelling
    }) {
        return Ok(true);
    }
    let latest = state
        .sessions
        .latest_event_of_type(session_id, CANCEL_EVENT)
        .await?;
    Ok(latest.is_some_and(|event| {
        matches!(&event.kind, SessionEventKind::ModelTurnCancelRequested { turn_id: cancelled, .. }
            if cancelled == turn_id)
    }))
}

/// Dispatch the turn of `round`. The attempt is stored before the turn begins.
async fn go_on(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    round: &OpenTurnRound,
    cancelled: bool,
) -> Result<Dispatched, ServerError> {
    let mut counted = round.clone();
    counted.attempts = counted.attempts.saturating_add(1);
    let cancel_state = Arc::new(TurnCancelState::default());
    *cancel_state.round.resumed.lock().await = Some(counted.clone());
    *lock(&cancel_state.round.stored) = Stored {
        turn_id: Some(turn_id.to_owned()),
        cancelling: cancelled,
        cancelled,
    };
    if cancelled {
        cancel_state.cancel().await;
    }
    Box::pin(provider_retry_recovery::dispatch(
        state,
        session_id,
        turn_id,
        round.activation_sequence,
        cancel_state,
        append_open(state, session_id, turn_id, &counted),
    ))
    .await
}

/// Whether a client application that provides the tool of a waiting call is away. The round then
/// stays open: it goes on when the application claims the session, and the user is told when that
/// takes longer than [`PROVIDER_WAIT`].
async fn provider_is_missing(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    round: &OpenTurnRound,
) -> Result<bool, bcode_session::SessionError> {
    if round.calls.iter().all(|call| call.provider.is_none()) {
        return Ok(false);
    }
    // Before looking: an application that comes later sees that the round waits for it.
    let known = lock(&state.kept_rounds).insert(session_id, turn_id.to_owned());
    if missing_provider(state, session_id, round).await?.is_none() {
        return Ok(false);
    }
    if known.as_deref() != Some(turn_id) {
        let weak = Arc::downgrade(state);
        let turn_id = turn_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(PROVIDER_WAIT).await;
            if let Some(state) = weak.upgrade()
                && let Err(error) = report_missing_provider(&state, session_id, &turn_id).await
            {
                tracing::warn!(%session_id, %error, "the user was not told what an open tool round waits for");
            }
        });
    }
    Ok(true)
}

/// The first call that waits for a client application that is away: the application and the tool.
async fn missing_provider(
    state: &ServerState,
    session_id: SessionId,
    round: &OpenTurnRound,
) -> Result<Option<(String, String)>, bcode_session::SessionError> {
    let offered = state.client_tools.offered_tools(session_id);
    let open = evidence(state, session_id, round).await?;
    let waiting = open.into_iter().filter(|it| {
        let declined = it
            .asked
            .as_ref()
            .is_some_and(|asked| !asked.superseded && asked.decision == Some(false));
        !it.started && !declined
    });
    Ok(waiting.into_iter().find_map(|it| {
        let provider = round
            .calls
            .iter()
            .find(|call| call.tool_call_id == it.call.id)?
            .provider
            .clone()?;
        let available = offered
            .iter()
            .any(|tool| tool.provider_id == provider && tool.definition.name == it.call.name);
        (!available).then_some((provider, it.call.name))
    }))
}

async fn report_missing_provider(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
) -> Result<(), bcode_session::SessionError> {
    let recovery = restart_answers::recovery_lock(state, session_id).await;
    let _serialized = recovery.lock().await;
    if lock(&state.kept_rounds)
        .get(&session_id)
        .is_none_or(|kept| kept != turn_id)
    {
        return Ok(());
    }
    let Some((round, _)) = open_round_of(state, session_id, turn_id).await? else {
        return Ok(());
    };
    if let Some((provider, tool)) = missing_provider(state, session_id, &round).await? {
        let message = format!(
            "the application `{provider}`, which provides the tool `{tool}`, is not connected. The call was not run, and your request is kept. The turn goes on when the application is back. You can also cancel the turn."
        );
        tell_waiting(state, session_id, &message).await?;
    }
    Ok(())
}

/// A client application offers its tools to the session now. A round that waited for them goes on.
pub fn provider_arrived(state: &Arc<ServerState>, session_id: SessionId) {
    if lock(&state.kept_rounds).contains_key(&session_id) {
        let state = Arc::clone(state);
        tokio::spawn(async move {
            recover_abandoned_session_runtime_work_best_effort(&state, session_id).await;
        });
    }
}

/// The turn whose round is stored as open. When nothing runs in the session, a later recovery would
/// go on with it. A session that cannot be read has none.
pub async fn kept_turn(state: &ServerState, session_id: SessionId) -> Option<String> {
    match open_round(state, session_id).await {
        Ok(open) => open.map(|(turn_id, _)| turn_id),
        Err(error) => {
            tracing::debug!(%session_id, %error, "no open tool round could be read");
            None
        }
    }
}

/// Whether this daemon goes on with `turn_id` of an earlier one: the turn waits in the runtime or runs.
pub fn goes_on(state: &ServerState, session_id: SessionId, turn_id: &str) -> bool {
    state.recovering_turns.goes_on(session_id, turn_id)
}

/// Cancel a turn that this daemon goes on with and that waits in the runtime, so that nothing takes
/// its cancellation there: `turn_id`, or whichever waits. The turn then begins as cancelled and
/// settles its calls. The caller holds the admission lock.
///
/// The cancellation is stored first, and once: a daemon that stops in between must not go on with
/// the turn. When it cannot be stored, the turn is stopped here all the same, and the next request
/// tries to store it again.
///
/// Returns the cancelled turn.
pub async fn cancel_waiting(
    state: &ServerState,
    session_id: SessionId,
    turn_id: Option<&str>,
    requested_by: Option<ClientId>,
) -> Option<String> {
    let (waiting, turn) = state
        .recovering_turns
        .waiting(session_id)
        .filter(|(waiting, _)| turn_id.is_none_or(|turn_id| turn_id == waiting))?;
    if !cancel(state, session_id, &turn.round, requested_by).await {
        // A turn that goes on after a provider retry has no open round.
        let stored = append_model_turn_cancel_requested_event(
            state,
            session_id,
            waiting.clone(),
            requested_by,
        )
        .await;
        lock(&turn.round.stored).cancelled |= stored;
        if !stored {
            tracing::warn!(%session_id, turn_id = waiting, "a later daemon may go on with a cancelled turn");
        }
    }
    #[cfg(test)]
    test_pause::at(test_pause::Point::CancelStored, session_id).await;
    turn.close();
    Some(waiting)
}

/// [`cancel_waiting`], with the children tied to the turn.
///
/// Returns false when `turn_id` does not wait in the runtime.
pub async fn cancel_resumed(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
    requested_by: Option<ClientId>,
) -> bool {
    let cancelled = {
        let lock = turn_admission_lock(state, session_id).await;
        let _admission = lock.lock().await;
        cancel_waiting(state, session_id, Some(turn_id), requested_by).await
    };
    if cancelled.is_none() {
        return false;
    }
    Box::pin(native_delegation::cancel_turn_dependents(
        state, session_id, turn_id,
    ))
    .await;
    true
}

/// Whether a recovery of this daemon left the session's open round waiting.
#[cfg(test)]
pub fn is_kept(state: &ServerState, session_id: SessionId) -> bool {
    lock(&state.kept_rounds).contains_key(&session_id)
}

/// Store that a turn no daemon runs is cancelled, before its open round is settled.
///
/// # Errors
/// Storage failures.
pub async fn cancel_kept(
    state: &ServerState,
    session_id: SessionId,
    turn_id: &str,
) -> Result<(), bcode_session::SessionError> {
    let open = open_round(state, session_id).await?;
    if open.is_some_and(|(owner, _)| owner == turn_id)
        && !is_cancelled(state, session_id, turn_id, &[]).await?
    {
        let event = state
            .sessions
            .append_model_turn_cancel_requested(
                session_id,
                turn_id.to_owned(),
                Some(current_unix_millis()),
                None,
            )
            .await?;
        publish_session_event(state, &event).await;
    }
    lock(&state.kept_rounds).remove(&session_id);
    Ok(())
}

/// Tell the user why the round waits. That is found again whenever the session is recovered.
async fn tell_waiting(
    state: &ServerState,
    session_id: SessionId,
    message: &str,
) -> Result<(), bcode_session::SessionError> {
    let message = format!("{WAIT_NOTICE}{message}");
    let latest = state
        .sessions
        .latest_event_of_type(session_id, SYSTEM_EVENT)
        .await?;
    let told = latest.is_some_and(
        |event| matches!(&event.kind, SessionEventKind::SystemMessage { text } if *text == message),
    );
    if !told {
        append_system_event(state, session_id, message).await;
    }
    Ok(())
}

/// Settle the calls of a round that is still open when its turn ends, before the end is stored.
/// Whatever ended the turn early, each call gets a result and the user is told what did not run.
pub async fn end(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    cancel_state: &Arc<TurnCancelState>,
    completion: &ModelTurnCompletion,
) {
    if lock(&cancel_state.round.stored).turn_id.is_none() {
        return;
    }
    let ended = end_open(state, session_id, turn_id, cancel_state, completion);
    if let Err(error) = Box::pin(ended).await {
        tracing::warn!(%session_id, turn_id, %error, "the open tool round of an ended turn was not settled");
    }
}

async fn end_open(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    cancel_state: &Arc<TurnCancelState>,
    completion: &ModelTurnCompletion,
) -> Result<(), ServerError> {
    let Some((_, round)) = open_round(state, session_id)
        .await?
        .filter(|(owner, _)| owner == turn_id)
    else {
        return Ok(());
    };
    let mut open = evidence(state, session_id, &round).await?;
    for evidence in &open {
        adopt_tool_work(state, session_id, &evidence.call, cancel_state).await;
    }
    if open.iter().any(|evidence| evidence.question.is_some()) {
        // The turn cannot take an answer any more: a question that still waits is withdrawn.
        let ended = TurnCancelState::default();
        ended.close();
        for evidence in &open {
            ask_question_again(state, session_id, evidence, &ended).await;
        }
        let left = evidence(state, session_id, &round).await?;
        for evidence in &open {
            if !left.iter().any(|left| left.call.id == evidence.call.id) {
                let work = WorkId::new(format!("tool_{}", evidence.call.id));
                let status = RuntimeWorkStatus::Cancelled;
                finish_registered_runtime_work(state, session_id, work, status, None).await;
            }
        }
        open = left;
    }
    let cancelled =
        completion.outcome == ModelTurnOutcome::Cancelled || cancel_state.is_cancelled();
    let reason = completion.message.as_deref().unwrap_or("it ended early");
    let settlement = Settlement {
        not_started: if cancelled {
            "The turn was cancelled before this call ran.".to_owned()
        } else {
            format!("This call was not executed, because its turn could not go on: {reason}")
        },
        keeps_questions: false,
    };
    abandon(state, session_id, &open, &settlement).await?;
    close(state, session_id, turn_id, &cancel_state.round).await?;
    let resumed = cancel_state.round.resumed.lock().await.is_some();
    if resumed && !cancelled && !open.is_empty() {
        append_system_event(
            state,
            session_id,
            format!(
                "The daemon restarted while this turn waited for you, and the turn could not go on: {reason}. Its tool calls that had not started were not run."
            ),
        )
        .await;
    }
    Ok(())
}

/// What the calls of a round that is given up are told.
struct Settlement {
    /// The result of a call that never started.
    not_started: String,
    /// Whether a question the user can still answer stays.
    keeps_questions: bool,
}

/// Settle the calls of a round that does not go on.
async fn abandon(
    state: &Arc<ServerState>,
    session_id: SessionId,
    open: &[Evidence],
    settlement: &Settlement,
) -> Result<(), ServerError> {
    for evidence in open {
        let id = &evidence.call.id;
        if evidence.started {
            let waits = settlement.keeps_questions
                && durable_interaction::committed_wait_for_invocation(state, session_id, id)
                    .await
                    .map_err(|error| invalid(error.message()))?
                    .is_some();
            if !waits {
                settle(state, session_id, id, &unverified(evidence)).await?;
            }
        } else {
            if let Some(asked) = &evidence.asked {
                withdraw(state, session_id, asked).await?;
            }
            settle(state, session_id, id, &settlement.not_started).await?;
        }
    }
    Ok(())
}

/// The result of a call that may have run.
fn unverified(evidence: &Evidence) -> String {
    let tool = &evidence.call.name;
    evidence.child.map_or_else(
        || {
            format!(
                "Tool `{tool}` was interrupted while it was running. Its outcome could not be verified, so Bcode did not execute it again."
            )
        },
        |child| {
            format!(
                "Tool `{tool}` was interrupted while it was running. It had started the session {child}, which may still be running or may have finished its work. Its outcome could not be verified, so Bcode did not execute it again. Look at that session before you delegate the same work again."
            )
        },
    )
}

/// What the canonical events say about a call without a result.
struct Evidence {
    call: bcode_model::ToolCall,
    /// The directory the call was requested for.
    working_directory: Option<PathBuf>,
    request_sequence: u64,
    started: bool,
    finished: bool,
    asked: Option<Asked>,
    question: Option<(bcode_session_models::ToolExchangeRequest, u64)>,
    /// The session the call started, when it delegated work.
    child: Option<SessionId>,
}

/// Read what became of the calls of `round` that have no result, in the order of the model.
async fn evidence(
    state: &ServerState,
    session_id: SessionId,
    round: &OpenTurnRound,
) -> Result<Vec<Evidence>, bcode_session::SessionError> {
    let calls = &round.calls;
    let Some(mut from) = calls.iter().map(|call| call.request_sequence).min() else {
        return Ok(Vec::new());
    };
    let last = state
        .sessions
        .current_session_generation(session_id)
        .await?;
    let mut found = BTreeMap::<String, Evidence>::new();
    let mut children = Vec::new();
    for _ in 0..MAX_PAGES {
        let events = state
            .sessions
            .session_events_range(session_id, from, last, PAGE_EVENTS)
            .await?;
        for event in &events {
            if let SessionEventKind::SessionChildLinked { child_id } = event.kind {
                children.push(child_id);
            }
            observe(calls, event, &mut found);
        }
        match events.last() {
            Some(event) if event.sequence < last => from = event.sequence + 1,
            _ => {
                let mut unfinished = Vec::new();
                for call in calls {
                    let evidence = found
                        .remove(&call.tool_call_id)
                        .ok_or_else(|| invalid("a call of the open tool round has no request"))?;
                    if !evidence.finished {
                        unfinished.push(evidence);
                    }
                }
                find_children(state, session_id, &children, &mut unfinished).await;
                return Ok(unfinished);
            }
        }
    }
    Err(invalid("the open tool round has too much history to read"))
}

/// Name the sessions that started calls of a round had delegated work to.
async fn find_children(
    state: &ServerState,
    session_id: SessionId,
    children: &[SessionId],
    unfinished: &mut [Evidence],
) {
    if !unfinished.iter().any(|evidence| evidence.started) {
        return;
    }
    for child in children.iter().rev().take(MAX_CHILDREN) {
        match native_delegation::delegation_intent(state, *child).await {
            Ok(Some((parent, intent))) if parent == session_id => {
                for evidence in unfinished.iter_mut().filter(|evidence| evidence.started) {
                    if evidence.call.id == intent.invocation_id {
                        evidence.child = Some(*child);
                    }
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%session_id, %child, %error, "a delegated session could not be read");
            }
        }
    }
}

/// Whether a call that has not started was requested for another directory than the session has now.
/// It would run in the present one, which is not what was approved.
async fn has_moved(
    state: &ServerState,
    session_id: SessionId,
    open: &[Evidence],
) -> Result<bool, bcode_session::SessionError> {
    if open.iter().all(|call| call.started) {
        return Ok(false);
    }
    // Until it is loaded, a session without readable metadata has a placeholder for its directory.
    state.sessions.load_current_session(session_id).await?;
    let now = state.sessions.session_working_directory(session_id).await?;
    Ok(open
        .iter()
        .any(|call| !call.started && call.working_directory.as_ref() != Some(&now)))
}

fn observe(calls: &[TurnRoundCall], event: &SessionEvent, found: &mut BTreeMap<String, Evidence>) {
    match &event.kind {
        SessionEventKind::PositionedToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        }
        | SessionEventKind::ToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        } if calls.iter().any(|call| {
            call.tool_call_id == *tool_call_id && call.request_sequence == event.sequence
        }) =>
        {
            found.insert(
                tool_call_id.clone(),
                Evidence {
                    call: bcode_model::ToolCall {
                        id: tool_call_id.clone(),
                        name: tool_name.clone(),
                        arguments: serde_json::from_str(arguments_json).unwrap_or_default(),
                    },
                    working_directory: working_directory.clone(),
                    request_sequence: event.sequence,
                    started: false,
                    finished: false,
                    asked: None,
                    question: None,
                    child: None,
                },
            );
        }
        SessionEventKind::ToolInvocationLifecycle { event } => {
            if let Some(evidence) = found.get_mut(&event.invocation_id) {
                evidence.started = true;
            }
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            if let Some(evidence) = found.get_mut(&record.invocation_id) {
                evidence.finished = true;
            }
        }
        SessionEventKind::PermissionRequested {
            permission_id,
            tool_call_id,
            tool_name,
            policy_source,
            policy_reason,
            owner: None,
            ..
        } => {
            if let Some(evidence) = found.get_mut(tool_call_id) {
                let call = calls.iter().find(|call| call.tool_call_id == *tool_call_id);
                evidence.asked = Some(Asked {
                    permission_id: permission_id.clone(),
                    policy_source: policy_source.clone(),
                    policy_reason: policy_reason.clone(),
                    decision: None,
                    tool_name: tool_name.clone(),
                    checked: call.and_then(|call| call.checked.clone()),
                    superseded: call.is_some_and(|call| {
                        call.superseded_request.as_ref() == Some(permission_id)
                    }),
                });
            }
        }
        SessionEventKind::PermissionResolved {
            permission_id,
            approved,
        } => {
            for asked in found.values_mut().filter_map(|it| it.asked.as_mut()) {
                if asked.permission_id == *permission_id {
                    asked.decision = Some(*approved);
                }
            }
        }
        SessionEventKind::ToolExchangeRequested { request } => {
            if let Some(evidence) = found.get_mut(&request.invocation_id) {
                evidence.question = Some((request.clone(), event.sequence));
            }
        }
        _ => {}
    }
}

/// Go on with the open round of a recovered turn, if it has one, and give the model loop its state.
///
/// Returns whether there was one. Otherwise the turn is recovered as a provider retry.
///
/// # Errors
/// How the turn ends when it cannot go on.
#[allow(clippy::too_many_arguments)]
pub async fn resume_open(
    state: &Arc<ServerState>,
    session_id: SessionId,
    turn_id: &str,
    model_loop: (
        &mut ModelTurnRecoveryState,
        &mut ModelTurnRoundState,
        &mut u32,
        &mut u64,
    ),
    cancel_state: &Arc<TurnCancelState>,
    command_context: &mut RuntimeCommandContext<'_>,
    execution: &bcode_session_models::TurnExecutionOptions,
    options: bcode_tool::ToolExecutionOptions,
    catalog: Option<Arc<tool_catalog::Snapshot>>,
) -> Result<bool, ModelTurnCompletion> {
    let failed = |what: &str, error: bcode_session::SessionError| {
        ModelTurnCompletion::with_message(
            ModelTurnOutcome::Error,
            format!("the open tool round could not {what}: {error}"),
        )
    };
    let Some((round, checkpoint)) = Box::pin(open_round_of(state, session_id, turn_id))
        .await
        .map_err(|error| failed("be read", error))?
    else {
        return Ok(false);
    };
    provider_retry_recovery::apply(checkpoint, model_loop)
        .map_err(|error| failed("go on", error))?;
    let outcome = Box::pin(resume(
        state,
        session_id,
        &round,
        Arc::clone(cancel_state),
        command_context,
        execution,
        options,
        catalog,
    ))
    .await
    .map_err(|error| failed("go on", error))?;
    Box::pin(finish_tool_round(
        state,
        session_id,
        turn_id,
        outcome,
        cancel_state,
    ))
    .await?;
    Ok(true)
}

/// Go on with the calls of an open round that have no result. Unless this completes, the round stays
/// open and [`end`] settles what is left.
#[allow(clippy::too_many_arguments)]
async fn resume(
    state: &Arc<ServerState>,
    session_id: SessionId,
    round: &OpenTurnRound,
    cancel_state: Arc<TurnCancelState>,
    command_context: &mut RuntimeCommandContext<'_>,
    execution: &bcode_session_models::TurnExecutionOptions,
    options: bcode_tool::ToolExecutionOptions,
    catalog: Option<Arc<tool_catalog::Snapshot>>,
) -> Result<ToolBatchOutcome, bcode_session::SessionError> {
    let calls = evidence(state, session_id, round).await?;
    for evidence in &calls {
        adopt_tool_work(state, session_id, &evidence.call, &cancel_state).await;
    }
    let (started, waiting): (Vec<_>, Vec<_>) = calls.into_iter().partition(|it| it.started);
    if !started.is_empty() {
        settle_started(
            state,
            session_id,
            round,
            started,
            &cancel_state,
            command_context,
        )
        .await?;
    }
    if cancel_state.is_cancelled() {
        return Ok(ToolBatchOutcome::Cancelled);
    }
    if waiting.is_empty() {
        return Ok(ToolBatchOutcome::Completed);
    }
    // Looked at again: the directory can change until the turn runs.
    if has_moved(state, session_id, &waiting).await? {
        return Err(invalid("the session's directory changed"));
    }
    let mut calls = Vec::with_capacity(waiting.len());
    for evidence in waiting {
        if let Some(asked) = evidence.asked {
            lock(&cancel_state.round.asked).insert(evidence.call.id.clone(), asked);
        }
        calls.push(evidence.call);
    }
    cancel_state.round.resuming.store(true, Ordering::SeqCst);
    let outcome = execute_model_tool_batch(
        state,
        session_id,
        calls,
        &BTreeMap::new(),
        Arc::clone(&cancel_state),
        command_context,
        execution,
        options,
        catalog,
    )
    .await;
    cancel_state.round.resuming.store(false, Ordering::SeqCst);
    // What is left was refused, or could not be prepared, before the user's decision counted.
    let refused = std::mem::take(&mut *lock(&cancel_state.round.asked));
    if outcome != ToolBatchOutcome::Completed {
        return Ok(outcome);
    }
    for asked in refused.into_values() {
        withdraw(state, session_id, &asked).await?;
        if asked.superseded || asked.decision != Some(false) {
            append_system_event(
                state,
                session_id,
                format!(
                    "The daemon restarted while `{}` waited for your permission. It was not run: the rules or tools in force now do not allow it.",
                    asked.tool_name
                ),
            )
            .await;
        }
    }
    Ok(outcome)
}

/// Finish the calls that were started: a question is offered again, anything else may have run.
async fn settle_started(
    state: &Arc<ServerState>,
    session_id: SessionId,
    round: &OpenTurnRound,
    started: Vec<Evidence>,
    cancel_state: &TurnCancelState,
    command_context: &mut RuntimeCommandContext<'_>,
) -> Result<(), bcode_session::SessionError> {
    let scope = TurnScope::without_events(
        format!("server-resumed-questions:{session_id}"),
        TurnGeneration::new(1),
    );
    let questions = futures::future::join_all(started.iter().map(|evidence| {
        Box::pin(ask_question_again(
            state,
            session_id,
            evidence,
            cancel_state,
        ))
    }));
    wait_for_server_tool_batch(
        state,
        session_id,
        command_context,
        cancel_state,
        &scope,
        Box::pin(questions),
    )
    .await;
    let unfinished = evidence(state, session_id, round)
        .await?
        .into_iter()
        .map(|evidence| evidence.call.id)
        .collect::<BTreeSet<_>>();
    for evidence in &started {
        if unfinished.contains(&evidence.call.id) {
            let message = unverified(evidence);
            settle(state, session_id, &evidence.call.id, &message).await?;
        } else {
            finish_registered_runtime_work(
                state,
                session_id,
                WorkId::new(format!("tool_{}", evidence.call.id)),
                RuntimeWorkStatus::Completed,
                None,
            )
            .await;
        }
    }
    Ok(())
}

/// Offer the durable question of a call again and wait until it ends. Its producer records the
/// answer as the result of the call. A call without such a question returns at once.
async fn ask_question_again(
    state: &Arc<ServerState>,
    session_id: SessionId,
    evidence: &Evidence,
    cancel_state: &TurnCancelState,
) {
    let Some((request, exchange_sequence)) = &evidence.question else {
        return;
    };
    match durable_interaction::committed_wait_for_invocation(state, session_id, &evidence.call.id)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%session_id, call = evidence.call.id, error = error.message(), "a question from before the restart cannot be offered again");
            return;
        }
    }
    let exchange = Box::pin(interaction_operations::execute_tool_exchange_at(
        state,
        session_id,
        &evidence.call.id,
        request,
        cancel_state,
        evidence.request_sequence,
        *exchange_sequence,
    ));
    let shown = async {
        while !interaction_operations::list_pending_tool_exchanges(state)
            .await
            .iter()
            .any(|pending| pending.request.exchange_id == request.exchange_id)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        reached_user(state, session_id, &cancel_state.round).await;
    };
    let resolution = tokio::select! {
        biased;
        resolution = exchange => resolution,
        () = async { shown.await; std::future::pending().await } => return,
    };
    if let Ok(resolution) = resolution {
        // An answer is committed already; this commits any other ending.
        Box::pin(settle_ended_durable_exchange(
            state,
            session_id,
            request,
            &resolution,
        ))
        .await;
    }
}

async fn settle(
    state: &ServerState,
    session_id: SessionId,
    call_id: &str,
    message: &str,
) -> Result<(), bcode_session::SessionError> {
    append_tool_finished_event_inner(
        state,
        session_id,
        ToolFinishedEventInput {
            tool_call_id: call_id.to_owned(),
            result: message.to_owned(),
            is_error: true,
            content: Vec::new(),
            semantic_result: None,
        },
    )
    .await
    .map(drop)
}

/// Own the runtime work an earlier daemon recorded for a call, so that it ends with the call.
async fn adopt_tool_work(
    state: &ServerState,
    session_id: SessionId,
    call: &bcode_model::ToolCall,
    cancel_state: &Arc<TurnCancelState>,
) {
    let ownership = match state
        .sessions
        .acquire_session_ownership(session_id, bcode_session::SessionOwnershipKind::RuntimeWork)
        .await
    {
        Ok(ownership) => ownership,
        Err(error) => {
            tracing::warn!(%session_id, %error, "failed to acquire recovered tool ownership");
            return;
        }
    };
    let mut spec = RuntimeWorkSpec::new(
        WorkId::new(format!("tool_{}", call.id)),
        RuntimeWorkKind::Tool,
        call.name.clone(),
        CancellationHandle::SessionTurn(Arc::clone(cancel_state)),
    )
    .with_tool_call_id(Some(call.id.clone()));
    spec.ownership = Some(ownership);
    state.runtime_work.start(session_id, spec).await;
}

/// End a request the user did not decide, so that no later reader takes it for an open one.
async fn withdraw(
    state: &ServerState,
    session_id: SessionId,
    asked: &Asked,
) -> Result<(), bcode_session::SessionError> {
    if asked.decision.is_none() {
        let event = state
            .sessions
            .append_permission_resolved(session_id, asked.permission_id.clone(), false)
            .await?;
        publish_session_event(state, &event).await;
    }
    Ok(())
}

/// What an earlier daemon asked about a call that is about to be asked about.
pub enum Earlier {
    /// Nothing.
    None,
    /// The recorded request still describes the call.
    Same(Asked),
    /// The call is judged differently now. The recorded request is withdrawn; this tells the
    /// user why another one follows.
    Changed(&'static str),
}

/// What an earlier daemon asked about the call, for the request that is about to be shown.
///
/// # Errors
/// When the earlier request could not be superseded.
pub async fn earlier_request(
    state: &ServerState,
    session_id: SessionId,
    round: &TurnRound,
    call_id: &str,
) -> Result<Earlier, bcode_session::SessionError> {
    let asked = lock(&round.asked).remove(call_id);
    let checked = lock(&round.checked)
        .get(call_id)
        .cloned()
        .unwrap_or_default();
    if let Some(asked) = &asked {
        let unchanged = asked.checked.is_some() && checked.digest == asked.checked;
        if !asked.superseded && (unchanged || asked.decision == Some(false)) {
            return Ok(Earlier::Same(asked.clone()));
        }
    }
    // Stored before the request is withdrawn: a daemon that stops in between must neither count the
    // earlier answer for the new judgement nor take the withdrawal for one. A call that is asked
    // about for the first time may also be judged differently than when the round was saved.
    let superseded = asked.as_ref().map(|asked| asked.permission_id.clone());
    Box::pin(update(state, session_id, round, |round| {
        let call = round
            .calls
            .iter_mut()
            .find(|call| call.tool_call_id == call_id);
        call.is_some_and(|call| {
            let superseded = superseded.or_else(|| call.superseded_request.clone());
            let changed = call.checked != checked.digest || call.superseded_request != superseded;
            call.checked = checked.digest;
            call.provider = checked.provider;
            call.superseded_request = superseded;
            changed
        })
    }))
    .await?;
    let Some(asked) = asked else {
        return Ok(Earlier::None);
    };
    withdraw(state, session_id, &asked).await?;
    Ok(Earlier::Changed(
        "The daemon restarted, and this call is judged differently now. You are asked again.",
    ))
}
