//! A glance at an agent step's child session for the inspector: what the session is doing
//! and its latest messages, read from one bounded page of its history.
//!
//! The workflow UI cannot embed bcode's session view (it depends on no bcode session crate),
//! so the service answers with plain data ([`SessionGlance`]) that any host can show.

use std::collections::BTreeSet;
use std::str::FromStr;

use bcode_session_models::{
    SessionActivityQuery, SessionActivityScope, SessionActivityState, SessionApplication,
    SessionEventKind, SessionHistoryDirection, SessionHistoryQuery, SessionId,
};
use bcode_workflow_plugin_models::ui::{
    MAX_GLANCE_MESSAGES, SessionActivity, SessionGlance, SessionMessage, SessionRole, glance_text,
};

/// Latest history events one glance reads.
const GLANCE_EVENTS: usize = 96;

/// What a session is doing, from its observed activity states.
fn activity(states: &[SessionActivityState]) -> SessionActivity {
    let has = |wanted: SessionActivityState| states.contains(&wanted);
    if has(SessionActivityState::PermissionWait) {
        SessionActivity::WaitingForPermission
    } else if has(SessionActivityState::InputWait) {
        SessionActivity::WaitingForInput
    } else if has(SessionActivityState::Running) {
        SessionActivity::Running
    } else if has(SessionActivityState::Queued) {
        SessionActivity::Queued
    } else {
        SessionActivity::Idle
    }
}

/// A glance at `session` from `events` (oldest first) and its activity `states`. Streamed
/// text after the last finished message shows as a message still being written, unless the
/// session is idle.
#[must_use]
pub fn glance(
    session: &str,
    events: impl IntoIterator<Item = SessionEventKind>,
    states: &[SessionActivityState],
) -> SessionGlance {
    let mut messages: Vec<SessionMessage> = Vec::new();
    let mut tool_calls = BTreeSet::new();
    let mut streaming = String::new();
    let push = |messages: &mut Vec<SessionMessage>, role, text: &str| {
        let text = glance_text(text);
        if text.is_empty() {
            return;
        }
        let repeated = messages
            .last()
            .is_some_and(|last| last.role == role && last.text == text);
        if !repeated {
            messages.push(SessionMessage {
                role,
                text,
                streaming: false,
            });
        }
    };
    for event in events {
        match event {
            SessionEventKind::UserMessage { text, .. } => {
                streaming.clear();
                push(&mut messages, SessionRole::User, &text);
            }
            SessionEventKind::SubmissionAccepted { submission } => {
                streaming.clear();
                push(&mut messages, SessionRole::User, &submission.text);
            }
            SessionEventKind::AssistantMessage { text }
            | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => {
                streaming.clear();
                push(&mut messages, SessionRole::Assistant, &text);
            }
            SessionEventKind::AssistantDelta { text } => streaming.push_str(&text),
            SessionEventKind::ToolCallRequested {
                tool_call_id,
                tool_name,
                ..
            }
            | SessionEventKind::PositionedToolCallRequested {
                tool_call_id,
                tool_name,
                ..
            } => {
                if tool_calls.insert(tool_call_id) {
                    streaming.clear();
                    push(&mut messages, SessionRole::Tool, &tool_name);
                }
            }
            SessionEventKind::ModelTurnFinished { .. } => streaming.clear(),
            _ => {}
        }
    }
    let activity = activity(states);
    if !streaming.trim().is_empty() && activity != SessionActivity::Idle {
        messages.push(SessionMessage {
            role: SessionRole::Assistant,
            text: glance_text(&streaming),
            streaming: true,
        });
    }
    let skip = messages.len().saturating_sub(MAX_GLANCE_MESSAGES);
    SessionGlance {
        session: session.to_owned(),
        activity,
        messages: messages.split_off(skip),
    }
}

/// Read a glance at `session` through `application`.
///
/// # Errors
///
/// * A message when the session id is invalid or the application cannot read the session.
pub async fn read<A: SessionApplication>(
    application: &A,
    session: &str,
) -> Result<SessionGlance, String> {
    let id = SessionId::from_str(session).map_err(|error| format!("invalid session: {error}"))?;
    let page = application
        .session_history_page(
            id,
            SessionHistoryQuery {
                cursor: None,
                limit: GLANCE_EVENTS,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .map_err(|failure| failure.to_string())?;
    let activity = application
        .session_activity(
            id,
            SessionActivityQuery {
                scope: SessionActivityScope::Own,
                after: None,
                limit: 1,
            },
        )
        .await
        .map_err(|failure| failure.to_string())?;
    let mut events = page.events;
    events.sort_by_key(|event| event.sequence);
    Ok(glance(
        session,
        events.into_iter().map(|event| event.kind),
        &activity.own.states,
    ))
}

#[cfg(test)]
mod tests {
    use bcode_workflow_plugin_models::ui::MAX_GLANCE_TEXT;

    use super::*;

    fn assistant(text: &str) -> SessionEventKind {
        SessionEventKind::AssistantMessage { text: text.into() }
    }

    fn tool(id: &str, name: &str) -> SessionEventKind {
        SessionEventKind::ToolCallRequested {
            tool_call_id: id.into(),
            producer_plugin_id: None,
            tool_name: name.into(),
            arguments_json: "{}".into(),
            working_directory: None,
        }
    }

    #[test]
    fn a_glance_keeps_the_latest_messages_and_the_text_being_written() {
        let mut events = vec![assistant("first")];
        for index in 0..10 {
            events.push(tool(&format!("call-{index}"), &format!("tool-{index}")));
        }
        events.push(tool("call-9", "tool-9"));
        events.push(assistant("done with the tools"));
        events.push(SessionEventKind::AssistantDelta {
            text: "now writ".into(),
        });
        events.push(SessionEventKind::AssistantDelta { text: "ing".into() });
        let glance = glance("s", events, &[SessionActivityState::Running]);
        assert_eq!(glance.activity, SessionActivity::Running);
        assert_eq!(glance.messages.len(), MAX_GLANCE_MESSAGES);
        let last = glance.messages.last().expect("a message");
        assert_eq!(last.text, "now writing");
        assert!(last.streaming);
        let finished = &glance.messages[glance.messages.len() - 2];
        assert_eq!(finished.text, "done with the tools");
        assert_eq!(
            glance
                .messages
                .iter()
                .filter(|message| message.text == "tool-9")
                .count(),
            1,
            "a tool call shows once"
        );
        assert!(
            glance
                .messages
                .iter()
                .all(|message| message.text != "first")
        );
    }

    #[test]
    fn an_idle_session_drops_unfinished_text_and_long_text_is_cut() {
        let long = "x".repeat(MAX_GLANCE_TEXT + 50);
        let glance = glance(
            "s",
            vec![
                assistant(&long),
                SessionEventKind::AssistantDelta {
                    text: "abandoned".into(),
                },
            ],
            &[SessionActivityState::Idle],
        );
        assert_eq!(glance.activity, SessionActivity::Idle);
        assert_eq!(glance.messages.len(), 1);
        assert_eq!(glance.messages[0].text.chars().count(), MAX_GLANCE_TEXT + 1);
        assert!(glance.messages[0].text.ends_with('…'));
        assert_eq!(
            activity(&[
                SessionActivityState::Running,
                SessionActivityState::PermissionWait
            ]),
            SessionActivity::WaitingForPermission
        );
    }
}
