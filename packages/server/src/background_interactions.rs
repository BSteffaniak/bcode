//! Interactions a session keeps open after the invocation that asked them returned.
//!
//! A tool that can go on without an answer opens its request through
//! `background-interaction-host/v1` ([`bcode_plugin_sdk::background_interaction`]) and returns at
//! once. The interaction is a durable one the session owns: its record is created with the
//! asking call still running, and later answered, dismissed or withdrawn with an outcome of its
//! own ([`bcode_session_models::DurableInteractionTransition::Settle`]), not with a result of
//! that call. Its producer stays the only authority on what an answer means and how it reads.
//!
//! * **Answering.** While open it is an ordinary pending exchange: every client lists, opens and
//!   answers it as before. The end of its call or turn, a cancelled turn and a disconnected
//!   client leave it open. Only a settlement, or deleting the session, ends it.
//! * **Restarts.** The canonical record is the truth; the pending registry is rebuilt from it
//!   when a daemon first recovers the session ([`restore`]).
//! * **Reporting.** The outcome reaches the session once, as a session notification keyed by the
//!   interaction. A settlement whose notification was never accepted (the daemon stopped in
//!   between) is reported by [`restore`]. The session's own withdrawal, and an outcome it already
//!   read, are not reported again.
//!
//! Nothing here knows any producer: titles, reports and payloads are the producer's.

use super::ServerState;
use super::session_notifications::{self, SessionNotification};
use crate::durable_interaction::{self, withdrawn_by_session};
use bcode_plugin_sdk::background_interaction::{
    Interaction, NO_COMPATIBLE_CONSUMER, OpenInteractions, OpenRequest, UNSUPPORTED, Withdrawal,
    host_contract,
};
use bcode_session_models::{
    DurableInteractionKey, DurableInteractionQuery, DurableInteractionRecord, SessionId,
    ToolExchangeRequest, ToolExchangeResolution, ToolExchangeResponsePolicy,
};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

/// Most interactions one session keeps open at once.
pub const MAX_OPEN_PER_SESSION: usize = 32;
/// Pages of interaction records read when a session is restored or an old one is looked up.
const MAX_RECORD_PAGES: usize = 64;
/// First pause between attempts to report an outcome; it doubles up to [`MAX_RETRY_INTERVAL`].
#[cfg(not(test))]
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const RETRY_INTERVAL: Duration = Duration::from_millis(20);
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Failed attempts after which an outcome is left to the next restore of its session.
const MAX_REPORT_ATTEMPTS: u32 = 8;
/// Room a notification leaves for its own framing.
const NOTIFICATION_FRAME_BYTES: usize = 2048;

/// What marks a pending exchange as one its session owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundExchange {
    /// Turn that asked.
    pub turn_id: String,
    /// The producer's title.
    pub title: String,
    /// Canonical exchange request sequence, which orders them by age.
    pub sequence: u64,
}

/// One background interaction whose outcome its session has not been given yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundInteraction {
    /// Stable identity: the exchange id clients answer.
    pub id: String,
    /// The producer's title.
    pub title: String,
    /// Turn that asked.
    pub turn_id: String,
    /// Whether it already has an outcome that is on its way to the session as a notification.
    pub settled: bool,
}

/// Daemon memory of background interactions beyond the pending registry.
#[derive(Debug, Default)]
pub struct BackgroundInteractions {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    /// Sessions whose records this daemon has read back.
    restored: BTreeSet<SessionId>,
    /// Settled interactions whose notification is not accepted yet.
    reporting: BTreeMap<(SessionId, String), BackgroundInteraction>,
    /// Serializes reporting an outcome with the session reading it.
    learning: BTreeMap<SessionId, Arc<tokio::sync::Mutex<()>>>,
}

impl BackgroundInteractions {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn learning(&self, session_id: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.lock().learning.entry(session_id).or_default())
    }
}

/// The background interactions of `session_id` whose outcome it has not been given yet, oldest
/// first: open ones, and settled ones whose notification is still being delivered. With
/// `turn_id`, only those that turn asked.
///
/// Reads daemon memory only, so it is cheap enough for every round of a turn.
pub async fn open_background_interactions(
    state: &ServerState,
    session_id: SessionId,
    turn_id: Option<&str>,
) -> Vec<BackgroundInteraction> {
    let mut open = {
        let pending = state.pending_tool_exchanges.lock().await;
        pending
            .values()
            .filter(|pending| pending.summary.session_id == session_id)
            .filter_map(|pending| {
                let background = pending.background.as_ref()?;
                Some((
                    background.sequence,
                    BackgroundInteraction {
                        id: pending.summary.request.exchange_id.clone(),
                        title: background.title.clone(),
                        turn_id: background.turn_id.clone(),
                        settled: false,
                    },
                ))
            })
            .collect::<Vec<_>>()
    };
    open.sort_by_key(|(sequence, _)| *sequence);
    let mut interactions = {
        let inner = state.background_interactions.lock();
        inner
            .reporting
            .range((session_id, String::new())..)
            .take_while(|((session, _), _)| *session == session_id)
            .map(|(_, interaction)| interaction.clone())
            .collect::<Vec<_>>()
    };
    // One being settled is briefly in both.
    let reporting = interactions
        .iter()
        .map(|interaction| interaction.id.clone())
        .collect::<BTreeSet<_>>();
    interactions.extend(
        open.into_iter()
            .map(|(_, interaction)| interaction)
            .filter(|interaction| !reporting.contains(&interaction.id)),
    );
    interactions.retain(|interaction| turn_id.is_none_or(|turn_id| interaction.turn_id == turn_id));
    interactions
}

/// The live invocation calling the host, verified by the bridge that received the request.
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    pub session: SessionId,
    pub plugin: &'a str,
    pub invocation: &'a str,
}

impl<'a> Caller<'a> {
    /// The live call `invocation` of `plugin` in `session`.
    #[must_use]
    pub const fn new(session: SessionId, plugin: &'a str, invocation: &'a str) -> Self {
        Self {
            session,
            plugin,
            invocation,
        }
    }
}

/// Whether `request` asks for this host contract.
#[must_use]
pub fn owns(request: &ToolInvocationServiceRequest) -> bool {
    request.interface_id == host_contract::INTERFACE_ID_STR
}

/// Why a request was refused: a stable code and a bounded message.
struct Refusal(&'static str, String);

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }

    fn unsupported(message: &str) -> Self {
        Self::new(UNSUPPORTED, message)
    }

    fn unavailable(what: &str) -> Self {
        Self::new("unavailable", what)
    }
}

/// Serve a live tool call's bridge request, which must name that call.
///
/// Runs in a task of its own. The caller polls bridge requests between other work of the call and
/// drops them when the call ends, while opening and withdrawing hold interaction and turn locks
/// and must not stop between the commit and its publication.
pub async fn serve(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    request: ToolInvocationServiceRequest,
    cancel_state: &super::TurnCancelState,
) -> ToolInvocationServiceResolution {
    if request.invocation_id != caller.invocation
        || request.route_id.is_some()
        || cancel_state.is_cancelled()
    {
        return ToolInvocationServiceResolution::Cancelled;
    }
    let (state, session) = (Arc::clone(state), caller.session);
    let (plugin, invocation_id) = (caller.plugin.to_owned(), caller.invocation.to_owned());
    tokio::spawn(async move {
        let caller = Caller::new(session, &plugin, &invocation_id);
        Box::pin(invocation(&state, caller, request)).await
    })
    .await
    .unwrap_or_else(|_| ToolInvocationServiceResolution::Failed {
        code: "unavailable".to_owned(),
        message: "the background interaction request failed".to_owned(),
    })
}

/// Serve one `background-interaction-host/v1` request of a live invocation.
async fn invocation(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    request: ToolInvocationServiceRequest,
) -> ToolInvocationServiceResolution {
    use host_contract::client;
    fn decode<T: serde::de::DeserializeOwned>(payload: serde_json::Value) -> Result<T, Refusal> {
        serde_json::from_value(payload)
            .map_err(|_| Refusal::new("invalid_request", "invalid background interaction request"))
    }
    fn encode(value: impl serde::Serialize) -> Result<serde_json::Value, Refusal> {
        serde_json::to_value(value)
            .map_err(|_| Refusal::unavailable("the background interaction could not be encoded"))
    }
    let operation = request.operation.as_str();
    let answer = async {
        if operation == host_contract::OP_OPEN.as_str() {
            let client::OpenRequest { request } = decode(request.payload)?;
            encode(open(state, caller, request).await?)
        } else if operation == host_contract::OP_LIST.as_str() {
            encode(list(state, caller).await)
        } else if operation == host_contract::OP_READ.as_str() {
            let client::ReadRequest { id } = decode(request.payload)?;
            encode(read(state, caller, &id).await?)
        } else if operation == host_contract::OP_WITHDRAW.as_str() {
            let client::WithdrawRequest { id } = decode(request.payload)?;
            encode(withdraw(state, caller, &id).await?)
        } else {
            Err(Refusal::new(
                "unsupported_operation",
                "unsupported background interaction operation",
            ))
        }
    };
    match Box::pin(answer).await {
        Ok(payload) => ToolInvocationServiceResolution::Responded { payload },
        Err(Refusal(code, message)) => ToolInvocationServiceResolution::Failed {
            code: code.to_owned(),
            message,
        },
    }
}

/// The caller's turn, when an outcome can be reported to it: the same turns that take
/// notifications as steering.
async fn reportable_turn(state: &ServerState, session_id: SessionId) -> Option<String> {
    let turn = state.session_current_turn(session_id).await?;
    let execution = turn.execution.as_ref()?;
    (turn.kind == super::RuntimeOperationKind::ModelTurn
        && !turn.cancel_state.is_cancelled()
        && execution.correlation.is_none()
        && execution.request_context_id.is_none()
        && execution.structured_output.is_none())
    .then_some(turn.turn_id)
}

/// Why the caller may not open `request` now, if it may not.
async fn admit(
    state: &ServerState,
    caller: Caller<'_>,
    request: &OpenRequest,
) -> Result<(), Refusal> {
    let session_id = caller.session;
    match state
        .sessions
        .durable_interaction_for_invocation(session_id, caller.invocation.to_owned())
        .await
    {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(Refusal::new(
                "already_open",
                "the invocation already opened an interaction",
            ));
        }
        Err(bcode_session::SessionError::DbUnavailable(_)) => {
            return Err(Refusal::unsupported("the session has no durable storage"));
        }
        Err(_) => return Err(Refusal::unavailable("session storage is unavailable")),
    }
    let execution_owned = state
        .sessions
        .session_summary(session_id)
        .await
        .map_err(|_| Refusal::unavailable("session storage is unavailable"))?
        .execution
        .is_some();
    if execution_owned
        || !durable_interaction::supports_background(
            state,
            session_id,
            caller.plugin,
            (&request.schema, request.schema_version),
        )
        .await
    {
        return Err(Refusal::unsupported(
            "the session or plugin does not support background interactions",
        ));
    }
    if open_background_interactions(state, session_id, None)
        .await
        .len()
        >= MAX_OPEN_PER_SESSION
    {
        return Err(Refusal::new(
            "limit_reached",
            format!("the session already has {MAX_OPEN_PER_SESSION} open interactions"),
        ));
    }
    if state
        .pending_tool_exchanges
        .lock()
        .await
        .contains_key(&request.id)
    {
        return Err(Refusal::new(
            "duplicate",
            "an interaction with this identity is already pending",
        ));
    }
    Ok(())
}

async fn open(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    request: OpenRequest,
) -> Result<Interaction, Refusal> {
    let session_id = caller.session;
    if !request.is_bounded() {
        return Err(Refusal::new(
            "invalid_request",
            "the background interaction is empty or exceeds its bounds",
        ));
    }
    let Some(turn_id) = reportable_turn(state, session_id).await else {
        return Err(Refusal::unsupported(
            "the current turn cannot be told of a later outcome",
        ));
    };
    admit(state, caller, &request).await?;
    let exchange = ToolExchangeRequest {
        invocation_id: caller.invocation.to_owned(),
        exchange_id: request.id.clone(),
        producer_id: caller.plugin.to_owned(),
        schema: request.schema,
        schema_version: request.schema_version,
        payload: request.payload,
        response_policy: if request.required {
            ToolExchangeResponsePolicy::Required
        } else {
            ToolExchangeResponsePolicy::Optional
        },
    };
    // Once open it waits for a client however long that takes, but one that nobody could answer
    // when it was asked is refused, like a blocking request.
    if !crate::interaction_operations::has_exchange_consumer(state, &exchange).await {
        return Err(Refusal::new(
            NO_COMPATIBLE_CONSUMER,
            "no connected client can answer the request",
        ));
    }
    let sequence = super::append_tool_exchange_requested_event(state, session_id, exchange.clone())
        .await
        .map_err(|message| Refusal::new("unavailable", message))?;
    let background = BackgroundExchange {
        turn_id,
        title: request.title,
        sequence,
    };
    if let Err(message) = commit_open(state, session_id, &exchange, &background).await {
        // Nothing was advertised. Storage refuses this ending if the interaction did commit,
        // and then a restore of the session finds it.
        super::append_tool_exchange_resolved_event(
            state,
            session_id,
            bcode_session_models::ToolExchangeResolutionEvent {
                invocation_id: exchange.invocation_id,
                exchange_id: exchange.exchange_id,
                resolution: ToolExchangeResolution::Failed {
                    code: "background_open_failed".to_owned(),
                    message: message.clone(),
                },
            },
        )
        .await;
        return Err(Refusal::new("open_failed", message));
    }
    let route = state
        .session_current_turn(session_id)
        .await
        .and_then(|turn| turn.interaction_route);
    crate::interaction_operations::register_background_exchange(
        state,
        session_id,
        &exchange,
        route,
        background.clone(),
    )
    .await;
    Ok(Interaction {
        id: exchange.exchange_id,
        title: background.title,
        turn_id: background.turn_id,
        report: None,
    })
}

async fn commit_open(
    state: &Arc<ServerState>,
    session_id: SessionId,
    exchange: &ToolExchangeRequest,
    background: &BackgroundExchange,
) -> Result<(), String> {
    let facts = state
        .sessions
        .durable_interaction_source(
            session_id,
            exchange.invocation_id.clone(),
            exchange.exchange_id.clone(),
        )
        .await
        .map_err(|_| "the asking call could not be verified".to_owned())?;
    Box::pin(durable_interaction::open_background(
        state,
        session_id,
        facts.invocation.sequence,
        background.sequence,
        &background.title,
    ))
    .await
    .map(drop)
    .map_err(|error| format!("the interaction could not be recorded: {}", error.message()))
}

fn describe(record: &DurableInteractionRecord) -> Interaction {
    let background = record.background.as_ref();
    Interaction {
        id: record.key.interaction_id.clone(),
        title: background.map_or_else(String::new, |state| state.title.clone()),
        turn_id: record.key.turn_id.clone(),
        report: background.and_then(|state| state.report.clone()),
    }
}

async fn list(state: &ServerState, caller: Caller<'_>) -> OpenInteractions {
    let owned = {
        let pending = state.pending_tool_exchanges.lock().await;
        pending
            .values()
            .filter(|pending| pending.summary.request.producer_id == caller.plugin)
            .map(|pending| pending.summary.request.exchange_id.clone())
            .collect::<BTreeSet<_>>()
    };
    OpenInteractions {
        interactions: open_background_interactions(state, caller.session, None)
            .await
            .into_iter()
            .filter(|interaction| !interaction.settled && owned.contains(&interaction.id))
            .map(|interaction| Interaction {
                id: interaction.id,
                title: interaction.title,
                turn_id: interaction.turn_id,
                report: None,
            })
            .collect(),
    }
}

/// Every background interaction record of a session, by the pages storage serves.
async fn background_keys(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Vec<(DurableInteractionKey, bool)>, bcode_session::SessionError> {
    let mut keys = Vec::new();
    let mut after_event_sequence = None;
    for _ in 0..MAX_RECORD_PAGES {
        // Records move to later sequences only, so an unpinned ascending read misses none.
        let page = state
            .sessions
            .durable_interaction_page(
                session_id,
                DurableInteractionQuery {
                    limit: bcode_session_models::MAX_DURABLE_INTERACTION_PAGE,
                    after_event_sequence,
                    expected_generation: None,
                },
            )
            .await?;
        keys.extend(
            page.entries
                .into_iter()
                .filter(|entry| entry.background)
                .map(|entry| (entry.key, entry.terminal)),
        );
        after_event_sequence = page.next_after_event_sequence;
        if after_event_sequence.is_none() {
            return Ok(keys);
        }
    }
    tracing::warn!(%session_id, "session has more interaction records than one restore reads");
    Ok(keys)
}

/// The record of the caller's interaction `id`, open or settled.
async fn find(
    state: &ServerState,
    caller: Caller<'_>,
    id: &str,
) -> Result<DurableInteractionRecord, Refusal> {
    let unavailable = |_| Refusal::unavailable("session storage is unavailable");
    let key = background_keys(state, caller.session)
        .await
        .map_err(unavailable)?
        .into_iter()
        .rev()
        .map(|(key, _)| key)
        .find(|key| key.interaction_id == id);
    let record = match key {
        Some(key) => state
            .sessions
            .durable_interaction(caller.session, key)
            .await
            .map_err(unavailable)?,
        None => None,
    };
    record
        .filter(|record| record.producer_plugin_id == caller.plugin)
        .ok_or_else(|| Refusal::new("not_found", format!("there is no interaction `{id}`")))
}

async fn read(state: &ServerState, caller: Caller<'_>, id: &str) -> Result<Interaction, Refusal> {
    let record = find(state, caller, id).await?;
    if record.outcome.is_some() {
        learned(state, caller.session, &record).await;
    }
    Ok(describe(&record))
}

async fn withdraw(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    id: &str,
) -> Result<Withdrawal, Refusal> {
    let record = find(state, caller, id).await?;
    let withdrawn = if record.outcome.is_some() {
        false
    } else {
        Box::pin(durable_interaction::resolve_background(
            state,
            caller.session,
            &record.key,
            &ToolExchangeResolution::Cancelled,
            true,
        ))
        .await
        .map_err(|error| {
            Refusal::new(
                "not_withdrawn",
                format!(
                    "the interaction could not be withdrawn: {}",
                    error.message()
                ),
            )
        })?
        .1
    };
    let interaction = if withdrawn {
        find(state, caller, id)
            .await
            .map(|record| describe(&record))?
    } else {
        // An outcome won the race: the caller learns it here.
        read(state, caller, id).await?
    };
    Ok(Withdrawal {
        interaction,
        withdrawn,
    })
}

/// A settlement committed. The caller holds the controller lock and has yet to drop the pending
/// exchange, so the interaction never looks concluded before its outcome is on its way.
pub async fn settled(
    state: &Arc<ServerState>,
    session_id: SessionId,
    key: &DurableInteractionKey,
    report: bool,
) {
    if !report {
        return;
    }
    let title = state
        .pending_tool_exchanges
        .lock()
        .await
        .get(&key.interaction_id)
        .and_then(|pending| pending.background.as_ref())
        .map(|background| background.title.clone())
        .unwrap_or_default();
    report_later(state, session_id, key.clone(), title);
}

/// Report a settled interaction in the background, unless that is already under way.
fn report_later(
    state: &Arc<ServerState>,
    session_id: SessionId,
    key: DurableInteractionKey,
    title: String,
) {
    let entry = (session_id, key.interaction_id.clone());
    if state
        .background_interactions
        .lock()
        .reporting
        .insert(
            entry,
            BackgroundInteraction {
                id: key.interaction_id.clone(),
                title,
                turn_id: key.turn_id.clone(),
                settled: true,
            },
        )
        .is_some()
    {
        return;
    }
    tokio::spawn(report(Arc::downgrade(state), session_id, key));
}

async fn report(state: Weak<ServerState>, session_id: SessionId, key: DurableInteractionKey) {
    let mut attempts = 0;
    loop {
        let Some(state) = state.upgrade() else {
            return;
        };
        let learning = state.background_interactions.learning(session_id);
        let result = {
            let _serialized = learning.lock().await;
            match state
                .sessions
                .durable_interaction(session_id, key.clone())
                .await
            {
                Ok(Some(record)) => Box::pin(deliver(&state, session_id, &record)).await,
                Ok(None) => Ok(()),
                Err(_) => Err("the outcome could not be read".to_owned()),
            }
        };
        attempts += 1;
        let done = match result {
            Ok(()) => true,
            Err(reason) if attempts >= MAX_REPORT_ATTEMPTS => {
                tracing::warn!(%session_id, id = key.interaction_id, reason,
                    "background interaction outcome not delivered; left for the next restore");
                state
                    .background_interactions
                    .lock()
                    .restored
                    .remove(&session_id);
                true
            }
            Err(_) => false,
        };
        if done {
            state
                .background_interactions
                .lock()
                .reporting
                .remove(&(session_id, key.interaction_id));
            return;
        }
        drop(state);
        tokio::time::sleep(
            RETRY_INTERVAL
                .saturating_mul(2_u32.saturating_pow(attempts - 1))
                .min(MAX_RETRY_INTERVAL),
        )
        .await;
    }
}

fn idempotency_key(interaction_id: &str) -> String {
    use sha2::Digest as _;
    // Hashed, so that every valid identity fits the key's bound.
    let digest = sha2::Sha256::digest(interaction_id.as_bytes());
    format!("interaction:{}:outcome", hex::encode(&digest[..16]))
}

/// Deliver the outcome of `record`; accepted at most once per interaction.
async fn deliver(
    state: &ServerState,
    session_id: SessionId,
    record: &DurableInteractionRecord,
) -> Result<(), String> {
    let Some((title, report)) = record
        .background
        .as_ref()
        .and_then(|background| Some((&background.title, background.report.as_ref()?)))
    else {
        return Ok(());
    };
    let (_, tool) = durable_interaction::background_source(state, session_id, record)
        .await
        .map_err(|error| error.message().to_owned())?;
    let id = &record.key.interaction_id;
    let shown = bounded_text(
        report,
        session_notifications::MAX_TEXT_BYTES - NOTIFICATION_FRAME_BYTES,
    );
    let cut = if shown.len() < report.trim().len() {
        "\n\nThe report above is cut; read the interaction by its id to see all of it."
    } else {
        ""
    };
    let delivery = session_notifications::deliver(
        state,
        session_id,
        SessionNotification {
            producer: record.producer_plugin_id.clone(),
            idempotency_key: idempotency_key(id),
            text: format!(
                "The `{tool}` request you left open now has an outcome.\nid: {id}\nasked: {title}\n\n{shown}{cut}"
            ),
            display_label: bounded_text(
                &format!("{tool} outcome"),
                session_notifications::MAX_LABEL_BYTES,
            ),
        },
    )
    .await?;
    tracing::debug!(%session_id, id, ?delivery, "background interaction outcome");
    Ok(())
}

/// The session read the outcome of `record`, so its notification is spent: accepted if it was
/// not yet, and cancelled before any turn sees it. Both are durable, so no daemon reports it
/// again.
async fn learned(state: &ServerState, session_id: SessionId, record: &DurableInteractionRecord) {
    if withdrawn_by_session(record) {
        return;
    }
    let learning = state.background_interactions.learning(session_id);
    let _serialized = learning.lock().await;
    let spent = async {
        Box::pin(deliver(state, session_id, record)).await?;
        session_notifications::withdraw(
            state,
            session_id,
            &record.producer_plugin_id,
            &idempotency_key(&record.key.interaction_id),
        )
        .await
    };
    if let Err(reason) = spent.await {
        tracing::debug!(%session_id, id = record.key.interaction_id, reason,
            "the notification of an outcome its session read could not be withdrawn");
    }
}

/// Bring back the session's open interactions and report outcomes it was never given, once per
/// daemon. Reads records only: nothing is asked again and no turn is claimed.
pub async fn restore(state: &Arc<ServerState>, session_id: SessionId) {
    if !state
        .background_interactions
        .lock()
        .restored
        .insert(session_id)
    {
        return;
    }
    if let Err(reason) = restore_records(state, session_id).await {
        state
            .background_interactions
            .lock()
            .restored
            .remove(&session_id);
        tracing::debug!(%session_id, reason, "background interactions not restored");
    }
}

async fn restore_records(state: &Arc<ServerState>, session_id: SessionId) -> Result<(), String> {
    let keys = match background_keys(state, session_id).await {
        Ok(keys) => keys,
        // Without durable storage there is nothing to restore.
        Err(bcode_session::SessionError::DbUnavailable(_)) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    if keys.is_empty() {
        return Ok(());
    }
    let mut route = None;
    for (key, terminal) in keys {
        let Some(record) = state
            .sessions
            .durable_interaction(session_id, key.clone())
            .await
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        let Some(background) = &record.background else {
            continue;
        };
        if terminal || record.outcome.is_some() {
            let reported = withdrawn_by_session(&record)
                || session_notifications::already_delivered(
                    state,
                    session_id,
                    &record.producer_plugin_id,
                    &idempotency_key(&key.interaction_id),
                )
                .await?;
            if !reported {
                report_later(state, session_id, key, background.title.clone());
            }
            continue;
        }
        let (request, _) = durable_interaction::background_source(state, session_id, &record)
            .await
            .map_err(|error| error.message().to_owned())?;
        if route.is_none() {
            route = Some(
                session_notifications::latest_turn_source(state, session_id)
                    .await?
                    .and_then(|source| source.execution.interaction_route),
            );
        }
        crate::interaction_operations::register_background_exchange(
            state,
            session_id,
            &request,
            route.clone().flatten(),
            BackgroundExchange {
                turn_id: key.turn_id,
                title: background.title.clone(),
                sequence: record.exchange_request_event_sequence,
            },
        )
        .await;
    }
    Ok(())
}

/// Forget the interactions of a deleted session; their records are gone with it.
pub async fn end_session(state: &ServerState, session_id: SessionId) {
    crate::interaction_operations::drop_background_exchanges(state, session_id).await;
    let mut inner = state.background_interactions.lock();
    inner.restored.remove(&session_id);
    inner.learning.remove(&session_id);
    inner
        .reporting
        .retain(|(session, _), _| *session != session_id);
}

/// `text` within `limit` bytes, cut at a character boundary with a mark, and never empty.
#[must_use]
pub fn bounded_text(text: &str, limit: usize) -> String {
    const MARK: &str = "...";
    let text = text.trim();
    if text.is_empty() {
        return "(no text)".to_owned();
    }
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(MARK.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARK}", &text[..end])
}

#[cfg(test)]
#[path = "background_interactions_tests.rs"]
mod tests;
