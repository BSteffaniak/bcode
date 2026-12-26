//! The requests an agent step blocked on a person waits on, named as the inbox names them.
//!
//! An agent step's session that waits for a permission decision or an answer appears in the
//! inbox as that permission or question. Clients that follow a run (the workflow UI, `bcode
//! workflows watch`, `bcode goal`) read the session's pending requests through the daemon's
//! `list_permissions` and `list_pending_tool_exchanges` and convert them here, with the inbox's
//! own item builders, so they show the same ids and summaries as `bcode inbox`. [`session_requests`]
//! gives the builders no workflow context, so its commands lack the inbox's one for opening the
//! run.

use bcode_inbox_plugin_models::{AttentionAction, AttentionItem, AttentionSource};
use bcode_session_models::{PendingToolExchangeSummary, PermissionSummary};
use bcode_workflow_ui_models::{PersonRequest, PersonRequestKind};

/// A [`PersonRequest`] from an inbox item; `None` for items that are not permissions or
/// questions.
#[must_use]
pub fn person_request(item: &AttentionItem) -> Option<PersonRequest> {
    let kind = match &item.source {
        AttentionSource::Permission { .. } => PersonRequestKind::Permission,
        AttentionSource::Question { .. } => PersonRequestKind::Question,
        AttentionSource::WorkflowGate { .. } => return None,
    };
    Some(PersonRequest {
        id: item.id.clone(),
        source_id: item.source_id().to_owned(),
        kind,
        session_id: item.session_id.map(|id| id.to_string()).unwrap_or_default(),
        summary: item.summary.clone(),
        can_remember: item.allows(AttentionAction::ApproveAndRemember),
        commands: item.commands(),
    })
}

/// The requests of `session_id` among the daemon's pending `permissions` and `questions`.
#[must_use]
pub fn session_requests(
    session_id: &str,
    permissions: &[PermissionSummary],
    questions: &[PendingToolExchangeSummary],
) -> Vec<PersonRequest> {
    let permissions = permissions
        .iter()
        .filter(|permission| permission.session_id.to_string() == session_id)
        .map(|permission| AttentionItem::from_permission(permission, None, None));
    let questions = questions
        .iter()
        .filter(|question| question.session_id.to_string() == session_id)
        .map(|question| AttentionItem::from_question(question, None, None));
    permissions
        .chain(questions)
        .filter_map(|item| person_request(&item))
        .collect()
}

#[cfg(test)]
mod tests {
    use bcode_session_models::{PermissionSummary, SessionId};

    use super::*;

    fn permission(id: &str, session: SessionId, remember: bool) -> PermissionSummary {
        serde_json::from_value(serde_json::json!({
            "permission_id": id,
            "session_id": session,
            "tool_call_id": "call-1",
            "tool_name": "workflow.spawn",
            "arguments_json": "{\"description\":\"review the change\"}",
            "agent_id": "build",
            "can_remember_policy": remember,
        }))
        .expect("a permission summary")
    }

    #[test]
    fn a_sessions_permissions_carry_the_inbox_ids_summaries_and_commands() {
        let session = SessionId::new();
        let other = SessionId::new();
        let requests = session_requests(
            &session.to_string(),
            &[
                permission("p-1", session, true),
                permission("p-2", other, false),
            ],
            &[],
        );
        assert_eq!(requests.len(), 1, "only the session's own: {requests:?}");
        let request = &requests[0];
        assert_eq!(request.id, "perm:p-1");
        assert_eq!(request.source_id, "p-1");
        assert_eq!(request.kind, PersonRequestKind::Permission);
        assert_eq!(request.summary, "workflow.spawn: review the change");
        assert!(request.can_remember);
        assert_eq!(
            request.commands[..3],
            [
                "bcode inbox approve perm:p-1",
                "bcode inbox approve perm:p-1 --remember",
                "bcode inbox deny perm:p-1",
            ]
        );
    }
}
