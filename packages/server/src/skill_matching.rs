//! What `skills.auto_activate` does with the skills whose keywords a prompt contains.
//!
//! `suggest` names them in the session. `on` also starts the best match for the turn, as if the
//! user had sent the prompt with `/skill`: its instructions reach the model for this turn only, and
//! the session says which skill was started and why. Only a skill that the session offers can be
//! started, since both ways use the same registry.

use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionHistoryCursor, SessionHistoryDirection,
    SessionHistoryQuery, SessionId, TurnAdmissionMetadata,
};
use bcode_skill::SkillRegistry;
use bcode_skill_models::{SkillPermissionMode, SkillPermissionPolicy, SkillSummary};

use super::ServerState;

/// Source of the note about a started skill in session history.
const NOTICE_SOURCE_ID: &str = "bcode.skills";
/// Identifier of the note about a started skill in session history.
const NOTICE_ID: &str = "skill-auto-started";

/// A skill and those of its keywords that the prompt contains; never empty.
struct Match {
    skill: SkillSummary,
    keywords: Vec<String>,
}

/// Suggest or start the skills that match the prompt in `user_event`, as the session's
/// configuration says. A turn that is `recovering` after a restart of the daemon goes on with the
/// skill that the session already names.
pub async fn apply(
    state: &ServerState,
    session_id: SessionId,
    user_event: &SessionEvent,
    recovering: bool,
) {
    use bcode_config::SkillAutoActivateMode as Mode;

    if recovering {
        resume(state, session_id, user_event).await;
        return;
    }
    let Some(prompt) = super::user_message_text(user_event) else {
        return;
    };
    let config = state.session_config(session_id).await;
    if config.skills.auto_activate == Mode::Off {
        return;
    }
    let Some(registry) = state.session_skills(session_id).await else {
        return;
    };
    let Ok(active) = state.sessions.active_skills(session_id).await else {
        return;
    };
    let prompt = prompt.to_lowercase();
    let mut matches = registry
        .list()
        .skills
        .into_iter()
        .filter(|skill| !active.contains(&skill.id))
        .filter_map(|skill| matching(skill, &prompt))
        .collect::<Vec<_>>();
    if config.skills.auto_activate == Mode::On && takes_skill(user_event) {
        let catalog = super::skill_prompt_options_from_config(&config.skills.prompt);
        let best = matches
            .iter()
            .enumerate()
            .filter(|(_, found)| {
                catalog.advertises(&found.skill) && holds_for_one_turn(&registry, &found.skill)
            })
            .map(|(index, found)| (index, whole_words(found, &prompt)))
            .filter(|(_, words)| *words > 0)
            // The first of several equally good ones.
            .min_by_key(|(index, words)| (std::cmp::Reverse(*words), *index));
        if let Some((index, _)) = best {
            start(state, session_id, user_event, matches.remove(index)).await;
        }
    }
    for found in matches {
        let suggestion = SessionEventKind::SkillSuggested {
            skill_id: found.skill.id,
            reason: Some(format!("matched keyword '{}'", found.keywords[0])),
            suggested_at_ms: super::current_time_ms(),
        };
        record(state, session_id, suggestion).await;
    }
}

/// Whether a skill may be started for the turn. A person must have asked for it: in the prompt of a
/// program, or in the report of a child session, words must not choose the model's instructions.
/// Programs name their own work in the turn's correlation or in that of its origin; a spawn without
/// an origin is a program's, too. A turn that brings its own skill instructions does not take
/// others.
fn takes_skill(user_event: &SessionEvent) -> bool {
    let (SessionEventKind::UserMessage { admission, .. }
    | SessionEventKind::SubmissionActivated { admission, .. }) = &user_event.kind
    else {
        return false;
    };
    let TurnAdmissionMetadata {
        origin, execution, ..
    } = admission;
    execution.skill_contexts.is_empty()
        && execution.structured_output.is_none()
        && execution.correlation.is_none()
        && origin.as_ref().is_none_or(|origin| {
            origin.correlation_id.is_none()
                && origin.producer != crate::session_spawning::TURN_PRODUCER
        })
}

/// Give a recovered turn the skill that was started for it, without recording it again.
async fn resume(state: &ServerState, session_id: SessionId, user_event: &SessionEvent) {
    // It was recorded right after the message, before the turn's first request.
    const EVENTS: usize = 64;
    let page = state
        .sessions
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: Some(SessionHistoryCursor {
                    sequence: user_event.sequence,
                }),
                limit: EVENTS,
                direction: SessionHistoryDirection::Forward,
            },
        )
        .await;
    let events = match page {
        Ok(page) => page.events,
        Err(error) => {
            tracing::warn!(%session_id, %error, "the skill of a recovered turn was not read");
            return;
        }
    };
    let started = events
        .into_iter()
        .take_while(|event| !matches!(event.kind, SessionEventKind::ModelTurnStarted { .. }))
        .find_map(|event| match event.kind {
            SessionEventKind::SkillInvoked {
                skill_id,
                arguments,
                ..
            } => Some(super::SkillTurnInvocation {
                skill_id,
                arguments,
            }),
            _ => None,
        });
    if let Some(started) = started {
        state
            .turn_skills
            .lock()
            .await
            .insert((session_id, user_event.sequence), started);
    }
}

fn matching(skill: SkillSummary, prompt: &str) -> Option<Match> {
    let keywords = skill
        .activation
        .keywords
        .iter()
        .filter(|keyword| !keyword.trim().is_empty() && prompt.contains(&keyword.to_lowercase()))
        .cloned()
        .collect::<Vec<_>>();
    (!keywords.is_empty()).then_some(Match { skill, keywords })
}

/// Whether the skill's instructions are all that it brings to a turn. A skill that requires a model
/// is left to the user, who then chooses its price, too. So is a skill with tool rules: they are
/// applied only while a skill is active, which a skill started for one turn is not.
fn holds_for_one_turn(registry: &SkillRegistry, skill: &SkillSummary) -> bool {
    registry.describe(&skill.id).is_ok_and(|manifest| {
        manifest.model_policy.required.is_none() && !has_tool_rules(&manifest.permission_policy)
    })
}

/// Whether the policy could have an opinion about a tool call.
const fn has_tool_rules(policy: &SkillPermissionPolicy) -> bool {
    match policy.mode {
        SkillPermissionMode::Disabled => false,
        SkillPermissionMode::Inherit => !policy.tools.is_empty() || !policy.categories.is_empty(),
        SkillPermissionMode::Enforce
        | SkillPermissionMode::Ask
        | SkillPermissionMode::Warn
        | SkillPermissionMode::Strict => true,
    }
}

/// How many of the matched keywords stand in the prompt as words of their own. `go` in `good`
/// may suggest a skill but does not start it.
fn whole_words(found: &Match, prompt: &str) -> usize {
    found
        .keywords
        .iter()
        .filter(|keyword| contains_word(prompt, &keyword.to_lowercase()))
        .count()
}

fn contains_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        ![before, after]
            .into_iter()
            .flatten()
            .any(char::is_alphanumeric)
    })
}

async fn start(
    state: &ServerState,
    session_id: SessionId,
    user_event: &SessionEvent,
    found: Match,
) {
    let skill_id = found.skill.id;
    let notice = format!(
        "Started the skill {skill_id} for this turn, since the message contains '{}' (skills.auto_activate = \"on\").",
        found.keywords.join("', '")
    );
    let invoked = SessionEventKind::SkillInvoked {
        skill_id: skill_id.clone(),
        arguments: String::new(),
        source: Some(found.skill.source),
        invoked_at_ms: super::current_time_ms(),
    };
    // What the session cannot show is not started.
    if !record(state, session_id, invoked).await {
        return;
    }
    if let Err(error) = crate::session_operations::append_presentation_note(
        state,
        session_id,
        NOTICE_SOURCE_ID.to_owned(),
        NOTICE_ID.to_owned(),
        notice,
        bcode_command::CommandTextFormat::PlainText,
    )
    .await
    {
        tracing::warn!(%error, "the reason for starting a skill was not recorded");
    }
    state.turn_skills.lock().await.insert(
        (session_id, user_event.sequence),
        super::SkillTurnInvocation {
            skill_id,
            arguments: String::new(),
        },
    );
}

/// Append and publish `event`, and tell whether that worked.
async fn record(state: &ServerState, session_id: SessionId, event: SessionEventKind) -> bool {
    match state.sessions.append_event(session_id, event).await {
        Ok(event) => {
            super::publish_session_event(state, &event).await;
            true
        }
        Err(error) => {
            tracing::warn!(%session_id, %error, "a matching skill was not recorded");
            false
        }
    }
}
