//! Building items from their sources' summaries, and the commands that act on them.
//!
//! These are pure conversions of the daemon's pending-permission and pending-exchange summaries,
//! shared by the inbox plugin and by other clients that show a single session's requests (such
//! as the workflow UI for a blocked agent step), so both name, summarize and act on a request the
//! same way.

use bcode_session_models::{PendingToolExchangeSummary, PermissionOwner, PermissionSummary};
use serde_json::Value;

use crate::{
    AttentionAction, AttentionGroup, AttentionItem, AttentionKind, AttentionRelation,
    AttentionSource, WorkflowContext, permission_item_id, question_item_id,
};

/// Most characters [`clip_summary`] keeps, not counting the ellipsis it adds when it cuts. A
/// content preview limit; renderers clip to cells.
pub const MAX_SUMMARY_CHARS: usize = 160;

/// Argument fields that best describe a tool call, in preference order.
const SALIENT_ARGUMENTS: [&str; 9] = [
    "command",
    "cmd",
    "path",
    "file_path",
    "url",
    "pattern",
    "query",
    "name",
    "description",
];

/// Question payload fields that carry the question text, in preference order.
const QUESTION_TEXT_FIELDS: [&str; 6] =
    ["question", "title", "prompt", "message", "header", "text"];

impl AttentionGroup {
    /// The group of an item related to the viewing session by `relation`, if at all.
    #[must_use]
    pub const fn of(relation: Option<AttentionRelation>) -> Self {
        if relation.is_some() {
            Self::Mine
        } else {
            Self::Other
        }
    }
}

impl AttentionItem {
    /// The item for a pending permission, in `workflow` when known, related to the viewing
    /// session by `relation`.
    #[must_use]
    pub fn from_permission(
        permission: &PermissionSummary,
        workflow: Option<WorkflowContext>,
        relation: Option<AttentionRelation>,
    ) -> Self {
        let arguments = serde_json::from_str::<Value>(&permission.arguments_json).ok();
        let brief = match &permission.owner {
            Some(PermissionOwner::Page { .. }) => {
                let hosts = bcode_session_models::url_hosts(&permission.resources);
                if hosts.is_empty() {
                    "page resources".to_owned()
                } else {
                    format!("page resources from {}", hosts.join(", "))
                }
            }
            None => arguments
                .as_ref()
                .map_or_else(|| one_line(&permission.arguments_json), argument_brief),
        };
        let summary = clip_summary(&if brief.is_empty() {
            permission.tool_name.clone()
        } else {
            format!("{}: {brief}", permission.tool_name)
        });
        let mut detail = vec![
            format!("Tool: {}", permission.tool_name),
            format!("Agent: {}", permission.agent_id),
        ];
        detail.extend(workflow_lines(workflow.as_ref()));
        if let Some(source) = &permission.policy_source {
            detail.push(format!("Policy: {source}"));
        }
        if let Some(reason) = &permission.policy_reason {
            detail.push(format!("Reason: {reason}"));
        }
        if !permission.resources.is_empty() {
            detail.push(format!("Resources: {}", permission.resources.join(", ")));
        }
        if let Some(batch) = &permission.batch {
            detail.push(format!(
                "Batch: call {} of {} ({})",
                batch.call_index + 1,
                batch.call_count,
                batch.batch_id
            ));
        }
        detail.push(format!(
            "Remember: {}",
            if permission.can_remember_policy {
                "available"
            } else {
                "not offered by this request's policy"
            }
        ));
        detail.push("Arguments:".to_owned());
        detail.push(arguments.as_ref().map_or_else(
            || permission.arguments_json.clone(),
            |value| serde_json::to_string_pretty(value).unwrap_or_default(),
        ));
        let mut actions = vec![AttentionAction::Approve];
        if permission.can_remember_policy {
            actions.push(AttentionAction::ApproveAndRemember);
        }
        actions.extend([AttentionAction::Deny, AttentionAction::OpenSession]);
        if workflow.is_some() {
            actions.push(AttentionAction::OpenRun);
        }
        Self {
            id: permission_item_id(&permission.permission_id),
            kind: AttentionKind::Permission,
            group: AttentionGroup::of(relation),
            relation,
            session_id: Some(permission.session_id),
            session_name: None,
            workflow,
            summary,
            detail: detail.join("\n"),
            since_ms: None,
            actions,
            source: AttentionSource::Permission {
                permission_id: permission.permission_id.clone(),
                tool_call_id: permission.tool_call_id.clone(),
                tool_name: permission.tool_name.clone(),
                agent_id: permission.agent_id.clone(),
                can_remember: permission.can_remember_policy,
            },
        }
    }

    /// The item for a pending tool exchange (a question or form), in `workflow` when known,
    /// related to the viewing session by `relation`.
    #[must_use]
    pub fn from_question(
        question: &PendingToolExchangeSummary,
        workflow: Option<WorkflowContext>,
        relation: Option<AttentionRelation>,
    ) -> Self {
        let request = &question.request;
        let summary = question_text(&request.payload).map_or_else(
            || {
                clip_summary(&format!(
                    "{} asks ({})",
                    request.producer_id, request.schema
                ))
            },
            |text| clip_summary(&text),
        );
        let mut detail = vec![format!("From: {}", request.producer_id)];
        detail.extend(workflow_lines(workflow.as_ref()));
        if question.native_request.is_some() {
            detail.push(
                "Payload: {\"choice\": \"<id of a choice>\"}, {\"text\": \"<answer>\"}, or both"
                    .to_owned(),
            );
        }
        detail.extend([
            format!("Schema: {} v{}", request.schema, request.schema_version),
            format!(
                "Respond: open the session, or `bcode interaction respond {} --payload <file>`",
                request.exchange_id
            ),
            "Request:".to_owned(),
            serde_json::to_string_pretty(&request.payload).unwrap_or_default(),
        ]);
        let mut actions = vec![
            AttentionAction::RespondInSession,
            AttentionAction::OpenSession,
        ];
        if workflow.is_some() {
            actions.push(AttentionAction::OpenRun);
        }
        Self {
            id: question_item_id(&request.exchange_id),
            kind: AttentionKind::Question,
            group: AttentionGroup::of(relation),
            relation,
            session_id: Some(question.session_id),
            session_name: None,
            workflow,
            summary,
            detail: detail.join("\n"),
            since_ms: None,
            actions,
            source: AttentionSource::Question {
                exchange_id: request.exchange_id.clone(),
                producer_id: request.producer_id.clone(),
                schema: request.schema.clone(),
                schema_version: request.schema_version,
            },
        }
    }

    /// The `bcode` commands that act on this item, one per applicable action, in the order of
    /// [`Self::actions`].
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        let id = &self.id;
        self.actions
            .iter()
            .map(|action| match action {
                AttentionAction::Approve => format!("bcode inbox approve {id}"),
                AttentionAction::ApproveAndRemember => {
                    format!("bcode inbox approve {id} --remember")
                }
                AttentionAction::Deny => format!("bcode inbox deny {id}"),
                AttentionAction::Answer => format!("bcode inbox answer {id} <text>"),
                AttentionAction::OpenSession => format!("bcode inbox open {id}"),
                AttentionAction::OpenRun => format!("bcode inbox open {id} --run"),
                AttentionAction::RespondInSession => match &self.source {
                    AttentionSource::Question { exchange_id, .. } => {
                        format!("bcode interaction respond {exchange_id} --payload <file>")
                    }
                    _ => format!("bcode inbox open {id}"),
                },
            })
            .collect()
    }
}

/// The detail lines naming the workflow run and step an item belongs to.
fn workflow_lines(workflow: Option<&WorkflowContext>) -> Vec<String> {
    let Some(workflow) = workflow else {
        return Vec::new();
    };
    let mut lines = vec![format!(
        "Workflow: {} (run {})",
        workflow.definition.as_deref().unwrap_or("?"),
        workflow.run_id
    )];
    if let Some(step) = &workflow.step_key {
        lines.push(format!("Step: {step}"));
    }
    lines
}

/// A short description of tool arguments: the most telling string field, else compact JSON
/// (nothing for an empty object).
fn argument_brief(arguments: &Value) -> String {
    if let Value::Object(fields) = arguments {
        for name in SALIENT_ARGUMENTS {
            if let Some(Value::String(text)) = fields.get(name)
                && !text.trim().is_empty()
            {
                return one_line(text);
            }
        }
        if fields.is_empty() {
            return String::new();
        }
    }
    one_line(&arguments.to_string())
}

/// The question text of an exchange payload, when it carries one in a common field.
fn question_text(payload: &Value) -> Option<String> {
    let text_of = |object: &serde_json::Map<String, Value>| {
        QUESTION_TEXT_FIELDS
            .iter()
            .find_map(|name| match object.get(*name) {
                Some(Value::String(text)) if !text.trim().is_empty() => Some(one_line(text)),
                _ => None,
            })
    };
    let Value::Object(object) = payload else {
        return None;
    };
    text_of(object).or_else(|| {
        let questions = object.get("questions")?.as_array()?;
        let first = text_of(questions.first()?.as_object()?)?;
        Some(if questions.len() > 1 {
            format!("{first} (+{} more)", questions.len() - 1)
        } else {
            first
        })
    })
}

/// `text` on one line: whitespace runs (including newlines) become single spaces, and leading
/// and trailing whitespace is dropped.
#[must_use]
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` cut after [`MAX_SUMMARY_CHARS`] characters, with an ellipsis appended when cut.
#[must_use]
pub fn clip_summary(text: &str) -> String {
    let mut chars = text.char_indices();
    match chars.nth(MAX_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
