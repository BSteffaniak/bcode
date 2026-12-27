//! Which model a session is on while skills need one of their own.
//!
//! The user's choice and the need of a skill are kept apart in the session's own history: a model
//! change records whether the user or a skill made it. What applies follows from the user's last
//! choice, the skills that are active, and the skill whose turn is running, so nothing is lost
//! when the daemon restarts. The rules are in `docs/skills.md`, "The model of a session with
//! skills".

use std::collections::{BTreeMap, BTreeSet};

use bcode_session::{SessionError, SessionRuntimeSelection};
use bcode_session_models::{ModelSelectionSource, SessionEvent, SessionEventKind, SessionId};
use bcode_skill_models::{SkillId, SkillModelRequest};

use super::{
    ErrorResponse, ServerError, ServerState, SessionModelSelectionOrigin, SkillModel,
    append_system_event, model_selection_gate, model_to_selection, provider_to_selection,
    publish_session_event, resolve_skill_model_request, session_error_response_for_daemon,
    session_model_selection, session_operations, session_skills, turn_admission_lock,
};

/// The skills whose turn or activation is under way in this daemon. They are in force, although the
/// session's history does not list them as active.
#[derive(Debug, Default)]
pub struct SkillsUnderWay(std::sync::Mutex<BTreeSet<(SessionId, SkillId)>>);

impl SkillsUnderWay {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeSet<(SessionId, SkillId)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn of(&self, session_id: SessionId) -> Vec<SkillId> {
        self.entries()
            .iter()
            .filter(|(session, _)| *session == session_id)
            .map(|(_, skill_id)| skill_id.clone())
            .collect()
    }

    /// Take `skill_id` as in force until the returned guard is dropped.
    #[must_use]
    pub fn begin(&self, session_id: SessionId, skill_id: &SkillId) -> UnderWay<'_> {
        let key = (session_id, skill_id.clone());
        self.entries().insert(key.clone());
        UnderWay { skills: self, key }
    }
}

/// Keeps one skill in force while it lives.
#[derive(Debug)]
pub struct UnderWay<'a> {
    skills: &'a SkillsUnderWay,
    key: (SessionId, SkillId),
}

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.skills.entries().remove(&self.key);
    }
}

/// The user's choices that this daemon set again when a skill ended.
///
/// Such an event is not a new choice, so what was accepted under the original one still runs.
#[derive(Debug, Default)]
pub struct RestoredChoices(std::sync::Mutex<BTreeMap<SessionId, RestoredChoice>>);

/// One choice that was set again, by the sequences of its events.
#[derive(Debug, Clone, Copy)]
struct RestoredChoice {
    /// The event the choice was made with; 0 for the default without any model change.
    original: u64,
    /// The latest event that only set it again.
    restored: u64,
}

impl RestoredChoices {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, RestoredChoice>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record that `restored` set again what `choice` had set, itself perhaps only set again.
    fn record(&self, session_id: SessionId, choice: u64, restored: u64) {
        let mut entries = self.entries();
        let original = entries
            .get(&session_id)
            .filter(|earlier| earlier.restored == choice)
            .map_or(choice, |earlier| earlier.original);
        entries.insert(session_id, RestoredChoice { original, restored });
        drop(entries);
    }

    /// Forget a session that was deleted.
    pub fn forget(&self, session_id: SessionId) {
        self.entries().remove(&session_id);
    }
}

/// Whether the session's model changed since the event `accepted`, other than by setting the choice
/// again that already applied then.
///
/// # Errors
/// Returns storage errors.
pub async fn changed_since(
    state: &ServerState,
    session_id: SessionId,
    accepted: u64,
) -> Result<bool, SessionError> {
    let revision = state.sessions.session_model_revision(session_id).await?;
    if revision <= accepted {
        return Ok(false);
    }
    let restored = state.restored_choices.entries().get(&session_id).copied();
    Ok(!restored.is_some_and(|choice| choice.restored == revision && accepted > choice.original))
}

const NOTE_SOURCE_ID: &str = "bcode.model-selection";
const NOTE_ID: &str = "skill-model";

/// The model one skill asks for.
#[derive(Debug, Clone)]
struct Need {
    skill_id: SkillId,
    /// Where the session's history says that the skill started; the running turn's comes last.
    started: u64,
    required: bool,
    request: SkillModelRequest,
}

impl Need {
    fn origin(&self) -> SessionModelSelectionOrigin {
        if self.required {
            SessionModelSelectionOrigin::SkillRequired(self.skill_id.clone())
        } else {
            SessionModelSelectionOrigin::SkillPreferred(self.skill_id.clone())
        }
    }
}

/// What the skills in force ask for.
#[derive(Debug, Default)]
struct Needs {
    /// The skill that started last comes first.
    known: Vec<Need>,
    /// An active skill that cannot be loaded, so what it needs is unknown.
    unknown: Option<SkillId>,
}

/// The needs that apply over the user's `choice`, the deciding one first.
///
/// A required model applies unless the user chose a model after the skill started; a preferred one
/// only when the user chose none. Of two skills, the one that started last decides.
fn applicable<'a>(
    choice: Option<&SessionEvent>,
    needs: &'a [Need],
) -> impl Iterator<Item = &'a Need> {
    let chosen = choice
        .filter(|event| selection_source(event).is_some_and(ModelSelectionSource::is_sticky))
        .map(|event| event.sequence);
    let required = needs
        .iter()
        .filter(move |need| need.required && chosen.is_none_or(|chosen| need.started > chosen));
    let preferred = needs
        .iter()
        .filter(move |need| !need.required && chosen.is_none());
    required.chain(preferred)
}

const fn selection_source(event: &SessionEvent) -> Option<ModelSelectionSource> {
    match &event.kind {
        SessionEventKind::ModelChanged {
            selection_source, ..
        } => Some(*selection_source),
        _ => None,
    }
}

/// What the skills in force ask for: the active ones without `ending`, and with `started_here` those
/// whose turn or activation is under way.
async fn needs(
    state: &ServerState,
    session_id: SessionId,
    started_here: bool,
    ending: Option<&SkillId>,
) -> Result<Needs, SessionError> {
    let mut needs = Needs::default();
    let mut add = |skill_id: SkillId, started, policy: bcode_skill_models::SkillModelPolicy| {
        let required = policy.required.is_some();
        if let Some(request) = policy.required.or(policy.preferred) {
            needs.known.push(Need {
                skill_id,
                started,
                required,
                request,
            });
        }
    };
    let starting = if started_here {
        state.skills_under_way.of(session_id)
    } else {
        Vec::new()
    };
    if !starting.is_empty()
        && let Some(registry) = Box::pin(state.session_skills(session_id)).await
    {
        for skill_id in starting {
            if let Ok(manifest) = registry.describe(&skill_id) {
                add(skill_id, u64::MAX, manifest.model_policy);
            }
        }
    }
    let active = Box::pin(session_skills::active_skills(state, session_id)).await?;
    let mut unknown = None;
    for skill in active {
        if Some(&skill.id) == ending {
            continue;
        }
        match skill.definition {
            Ok(definition) => add(
                skill.id,
                skill.activated_event_seq,
                definition.manifest.model_policy,
            ),
            Err(_) => unknown = Some(skill.id),
        }
    }
    needs
        .known
        .sort_by_key(|need| std::cmp::Reverse(need.started));
    needs.unknown = unknown;
    Ok(needs)
}

/// The model selection a session goes on with, and why.
pub struct Resolved {
    pub selection: SessionRuntimeSelection,
    pub origin: SessionModelSelectionOrigin,
    /// The reasoning effort that the skill asks for with its model.
    pub effort: Option<bcode_skill_models::SkillThinkingEffort>,
}

/// Resolve who set the `stored` selection of the session, and what applies when it was a skill
/// that has ended since.
///
/// With `after_turn`, a skill that only has its turn running counts as ended.
///
/// This reads only. [`give_back_interrupted`] records what it finds.
pub async fn resolve(
    state: &ServerState,
    session_id: SessionId,
    stored: SessionRuntimeSelection,
    after_turn: bool,
) -> Resolved {
    let unchanged = |selection: SessionRuntimeSelection| Resolved {
        origin: super::origin_for_selection_source(selection.model_selection_source),
        selection,
        effort: None,
    };
    if !stored.model_selection_source.is_from_skill() {
        return unchanged(stored);
    }
    let read = async {
        let choice = state.sessions.last_model_choice(session_id).await?;
        let needs = needs(state, session_id, !after_turn, None).await?;
        Ok::<_, SessionError>((choice, needs))
    };
    let (choice, needs) = match read.await {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%session_id, %error, "who set the session's model could not be read");
            return unchanged(stored);
        }
    };
    // More than one can apply when the model of the deciding one was not available.
    let need = applicable(choice.as_ref(), &needs.known)
        .find(|need| stored.model_id.as_deref() == Some(need.request.model.as_str()))
        .or_else(|| applicable(choice.as_ref(), &needs.known).next());
    if let Some(need) = need {
        let mut selection = stored;
        if after_turn && selection.model_id.as_deref() != Some(need.request.model.as_str()) {
            let policy = state.session_config(session_id).await.skills.model_policy;
            if let SkillModel::Listed(provider, model) | SkillModel::Unchecked(provider, model) =
                resolve_skill_model_request(state, &policy, &need.skill_id, &need.request).await
            {
                selection.provider_plugin_id = Some(provider);
                selection.model_id = Some(model);
            }
        }
        return Resolved {
            selection,
            origin: need.origin(),
            effort: need.request.thinking_effort.clone(),
        };
    }
    if let Some(skill_id) = needs.unknown {
        return Resolved {
            selection: stored,
            origin: SessionModelSelectionOrigin::SkillRequired(skill_id),
            effort: None,
        };
    }
    let mut selection = SessionRuntimeSelection {
        agent_id: stored.agent_id,
        ..SessionRuntimeSelection::default()
    };
    if let Some(SessionEventKind::ModelChanged {
        provider,
        model,
        selection_source,
        external_auth_binding,
        account_reference,
        ..
    }) = choice.map(|event| event.kind)
    {
        selection.provider_plugin_id = Some(provider);
        selection.model_id = Some(model);
        selection.model_selection_source = selection_source;
        selection.external_auth_binding = external_auth_binding;
        selection.account_reference = account_reference;
    }
    unchanged(selection)
}

/// The skill that sets the model the session is on, if one does.
pub async fn governing_skill(state: &ServerState, session_id: SessionId) -> Option<SkillId> {
    Box::pin(session_model_selection(state, session_id)).await;
    match state
        .session_model_selection_origins
        .lock()
        .await
        .get(&session_id)
    {
        Some(
            SessionModelSelectionOrigin::SkillRequired(skill_id)
            | SessionModelSelectionOrigin::SkillPreferred(skill_id),
        ) => Some(skill_id.clone()),
        _ => None,
    }
}

/// Whether the model the session is on is that of a skill whose turn or activation is under way.
pub async fn turn_governs(state: &ServerState, session_id: SessionId) -> bool {
    let under_way = state.skills_under_way.of(session_id);
    !under_way.is_empty()
        && governing_skill(state, session_id)
            .await
            .is_some_and(|governing| under_way.contains(&governing))
}

/// Let the next reader resolve the session's selection from its history again.
async fn forget_selection(state: &ServerState, session_id: SessionId) {
    state
        .session_model_selections
        .lock()
        .await
        .remove(&session_id);
    state
        .session_model_selection_origins
        .lock()
        .await
        .remove(&session_id);
}

/// Tell the user, outside of the model's context.
pub async fn note(state: &ServerState, session_id: SessionId, text: String) {
    if let Err(error) = session_operations::append_presentation_note(
        state,
        session_id,
        NOTE_SOURCE_ID.to_owned(),
        NOTE_ID.to_owned(),
        text,
        bcode_command::CommandTextFormat::Markdown,
    )
    .await
    {
        tracing::warn!(%session_id, %error, "note about a skill's model was not saved");
    }
}

fn named(provider: &str, model: &str) -> String {
    match (provider_to_selection(provider), model_to_selection(model)) {
        (Some(provider), Some(model)) => format!("`{model}` ({provider})"),
        (None, Some(model)) => format!("`{model}`"),
        (_, None) => "the configured default".to_owned(),
    }
}

/// Put the session on the model `provider` and `model` that `skill_id` asks for. The skill is under
/// way, so its need is in force before the change is saved.
///
/// # Errors
/// Returns storage and ownership errors; the session's model is unchanged then.
pub async fn apply(
    state: &ServerState,
    session_id: SessionId,
    skill_id: &SkillId,
    (provider, model): (String, String),
    request: &SkillModelRequest,
    required: bool,
) -> Result<(), ErrorResponse> {
    let previous = session_model_selection(state, session_id).await;
    let text = format!(
        "Skill `{skill_id}` sets the model of this session to {}. Your own choice applies again when the skill ends.",
        named(&provider, &model)
    );
    let source = if required {
        ModelSelectionSource::SkillRequired
    } else {
        ModelSelectionSource::SkillPreferred
    };
    let gate = model_selection_gate(state, session_id).await;
    let guard = gate.lock().await;
    let event = state
        .sessions
        .append_model_changed(session_id, provider, model, source)
        .await
        .map_err(|error| {
            session_error_response_for_daemon(&state.daemon_status.instance_id, &error)
        })?;
    forget_selection(state, session_id).await;
    drop(guard);
    session_model_selection(state, session_id).await;
    if request.thinking_effort.is_none()
        && let Some(selection) = state
            .session_model_selections
            .lock()
            .await
            .get_mut(&session_id)
    {
        // A skill that asks for a model only leaves the reasoning as it is.
        selection.reasoning_effort = previous.reasoning_effort;
        selection.reasoning_summary = previous.reasoning_summary;
    }
    publish_session_event(state, &event).await;
    note(state, session_id, text).await;
    Ok(())
}

/// The turn of a skill ended: when it set the session's model, set what applies without it.
///
/// A failure to save that is told to the user. The skill is over, so the session goes on without
/// its model all the same, and the next daemon or attach saves it.
pub async fn end_turn(
    state: &ServerState,
    session_id: SessionId,
    skill_id: &SkillId,
    under_way: UnderWay<'_>,
) {
    let governed = governing_skill(state, session_id).await.as_ref() == Some(skill_id);
    drop(under_way);
    if !governed {
        return;
    }
    if let Err(error) = Box::pin(give_back(state, session_id, Some(skill_id), false)).await {
        forget_selection(state, session_id).await;
        tracing::warn!(%session_id, skill = %skill_id, %error, "the end of a skill's model was not saved");
        append_system_event(
            state,
            session_id,
            format!(
                "Skill {skill_id} ended, but the change back from its model could not be saved: {error}"
            ),
        )
        .await;
    }
}

/// End the active skill `skill_id` for the user. When it sets the session's model, what applies
/// without it is saved together with its end.
///
/// # Errors
/// Returns storage and ownership errors; the skill is still active and keeps its model then.
pub async fn deactivate(
    state: &ServerState,
    session_id: SessionId,
    skill_id: &SkillId,
) -> Result<(), ServerError> {
    if governing_skill(state, session_id).await.as_ref() == Some(skill_id) {
        return Box::pin(give_back(state, session_id, Some(skill_id), true)).await;
    }
    let event = state
        .sessions
        .append_event(session_id, deactivated(skill_id))
        .await?;
    publish_session_event(state, &event).await;
    Ok(())
}

fn deactivated(skill_id: &SkillId) -> SessionEventKind {
    SessionEventKind::SkillDeactivated {
        skill_id: skill_id.clone(),
        deactivated_at_ms: super::current_time_ms(),
    }
}

/// Record the end of a skill's model that could not be recorded when the skill ended: its daemon
/// was stopped, or a message's turn was open. While one is, this waits for the turn's end.
pub async fn give_back_interrupted(state: &ServerState, session_id: SessionId) {
    let Ok(stored) = state.sessions.current_runtime_selection(session_id).await else {
        return;
    };
    if !stored.model_selection_source.is_from_skill()
        || !state.skills_under_way.of(session_id).is_empty()
        || state.session_has_active_turn(session_id).await
        || super::message_turn_is_open(state, session_id)
            .await
            .unwrap_or(true)
    {
        return;
    }
    let resolved = resolve(state, session_id, stored, false).await;
    if super::selection_source_for_origin(&resolved.origin).is_from_skill()
        || resolved.selection.model_selection_source.is_from_skill()
    {
        return;
    }
    if let Err(error) = Box::pin(give_back(state, session_id, None, false)).await {
        // Another daemon may own the session; it, or the next attach, does this then.
        tracing::warn!(%session_id, %error, "the end of an interrupted skill's model was not saved");
    }
}

/// The model change that applies next, and what to tell the user about it.
struct Next {
    change: SessionEventKind,
    /// The sequence of the choice that the change sets again; `None` for a skill's model.
    choice: Option<u64>,
    /// Why skills in force do not have the model they need.
    unavailable: Vec<String>,
    now: String,
}

/// What applies without the skill `ending`: the model of another skill, or the user's choice.
async fn next_model(
    state: &ServerState,
    session_id: SessionId,
    policy: &bcode_config::SkillModelPolicyConfig,
    ending: Option<&SkillId>,
) -> Result<Next, SessionError> {
    let choice = state.sessions.last_model_choice(session_id).await?;
    let needs = needs(state, session_id, true, ending).await?;
    let mut unavailable = Vec::new();
    if let Some(skill_id) = &needs.unknown {
        unavailable.push(format!(
            "Skill `{skill_id}` is active but cannot be loaded, so a model it needs is not used."
        ));
    }
    for need in applicable(choice.as_ref(), &needs.known) {
        let resolved =
            resolve_skill_model_request(state, policy, &need.skill_id, &need.request).await;
        let unchecked = matches!(resolved, SkillModel::Unchecked(..));
        let (SkillModel::Listed(provider, model) | SkillModel::Unchecked(provider, model)) =
            resolved
        else {
            unavailable.push(format!(
                "Skill `{}` needs model `{}`, which is not available.",
                need.skill_id, need.request.model
            ));
            continue;
        };
        let mut now = format!(
            "Skill `{}` sets the model of this session to {}.",
            need.skill_id,
            named(&provider, &model)
        );
        if unchecked {
            // The skill still needs its model when the provider is back.
            now.push_str(" Its provider could not be asked whether it has the model.");
        }
        let source = super::selection_source_for_origin(&need.origin());
        return Ok(Next {
            change: model_change(provider, model, source),
            choice: None,
            unavailable,
            now,
        });
    }
    let chosen = choice.as_ref().map_or(0, |event| event.sequence);
    let change = choice
        .filter(|event| selection_source(event).is_some_and(ModelSelectionSource::is_sticky))
        .map_or_else(
            || {
                model_change(
                    state
                        .selected_provider_plugin_id
                        .clone()
                        .unwrap_or_else(|| "<auto>".to_owned()),
                    state
                        .selected_model_id
                        .clone()
                        .unwrap_or_else(|| "<default>".to_owned()),
                    ModelSelectionSource::ConfigDefault,
                )
            },
            // With its account and the configuration that authorized it.
            |event| event.kind,
        );
    let now = match &change {
        SessionEventKind::ModelChanged {
            provider, model, ..
        } => format!(
            "The model of this session is {} again.",
            named(provider, model)
        ),
        _ => String::new(),
    };
    Ok(Next {
        change,
        choice: Some(chosen),
        unavailable,
        now,
    })
}

/// Set the model that applies without `ended`: that of another skill, or the user's choice.
///
/// With `deactivating`, `ended` is still active, and its deactivation is saved in the same step.
///
/// A message's turn that is open may go on after a restart, and only as long as the model did not
/// change since it started. The model change is left to [`give_back_interrupted`] then; what is
/// sent meanwhile gets the model that applies without the skill all the same.
async fn give_back(
    state: &ServerState,
    session_id: SessionId,
    ended: Option<&SkillId>,
    deactivating: bool,
) -> Result<(), ServerError> {
    let policy = state.session_config(session_id).await.skills.model_policy;
    let ending = ended.filter(|_| deactivating);
    // Messages' turns start and end under the admission lock.
    let admission = turn_admission_lock(state, session_id).await;
    let gate = model_selection_gate(state, session_id).await;
    let (events, next, changed) = loop {
        let latest = state
            .sessions
            .latest_event_of_type(session_id, "model_changed")
            .await?;
        // Asks the providers, so not under the locks.
        let next = next_model(state, session_id, &policy, ending).await?;
        let admitted = admission.lock().await;
        let guard = gate.lock().await;
        let revision = state.sessions.session_model_revision(session_id).await?;
        if revision != latest.as_ref().map_or(0, |event| event.sequence) {
            // The user chose a model, or another skill started, meanwhile.
            continue;
        }
        let changed = latest.is_none_or(|event| event.kind != next.change)
            && !super::message_turn_is_open(state, session_id).await?;
        let kinds = changed
            .then(|| next.change.clone())
            .into_iter()
            .chain(ending.map(deactivated))
            .collect::<Vec<_>>();
        let events = if kinds.is_empty() {
            Vec::new()
        } else {
            state.sessions.append_events(session_id, kinds).await?
        };
        if changed && let (Some(choice), Some(event)) = (next.choice, events.first()) {
            state
                .restored_choices
                .record(session_id, choice, event.sequence);
        }
        forget_selection(state, session_id).await;
        drop(guard);
        drop(admitted);
        break (events, next, changed);
    };
    for event in &events {
        publish_session_event(state, event).await;
    }
    if !changed {
        return Ok(());
    }
    let mut text = ended.map_or_else(
        || "The skill that set the model has ended.".to_owned(),
        |skill_id| format!("Skill `{skill_id}` ended."),
    );
    for part in next.unavailable.iter().chain([&next.now]) {
        text.push(' ');
        text.push_str(part);
    }
    note(state, session_id, text).await;
    Ok(())
}

const fn model_change(
    provider: String,
    model: String,
    selection_source: ModelSelectionSource,
) -> SessionEventKind {
    SessionEventKind::ModelChanged {
        provider,
        model,
        selection_source,
        external_auth_binding: None,
        account_reference: None,
        execution_fingerprint: None,
    }
}
