//! Sub-agents of the review assistant's conversation, and the pages they write.
//!
//! The conversation delegates research (and pages) to child sessions with the harness tools.
//! Their pages join the conversation's guide (see `docs/agent-authored-guides.md`), so the
//! panel follows every child the conversation's feed names (`harness.delegate` results and the
//! `session_id`/`session_ids` of `harness.continue`, `harness.wait` and `harness.result`
//! calls) and, transitively, the children those children delegate to. Each child is linked to
//! the conversation turn that last started or continued it: its pages join that turn's guide
//! version.

use crate::agent::feed::{Feed, FeedItem, ToolLine, ToolState};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Children followed per conversation at most.
pub const MAX_CHILDREN: usize = 64;

/// Harness tools whose result (`harness.delegate`) or arguments name children.
const HARNESS_TOOLS: [&str; 4] = [
    "harness.delegate",
    "harness.continue",
    "harness.wait",
    "harness.result",
];

/// A page a finished page tool call wrote, with where it belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedPage {
    /// The session that wrote it (the conversation or one of its sub-agents).
    pub writer: String,
    /// The review assistant's conversation whose guide it joins.
    pub conversation: String,
    /// The conversation turn it belongs to (the transcript id of the message that started it).
    pub turn: Option<String>,
    /// The page.
    pub page: Arc<bcode_page_models::PageRef>,
}

/// The conversation turn a child belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildLink {
    /// The turn (of the conversation) that last started or continued it.
    pub turn: Option<String>,
}

/// The child session ids a finished harness call names.
fn named_children(tool: &ToolLine) -> Vec<String> {
    if tool.state != ToolState::Done || !HARNESS_TOOLS.contains(&tool.name.as_str()) {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut take = |value: &serde_json::Value| {
        if let Some(id) = value.get("session_id").and_then(serde_json::Value::as_str) {
            found.push(id.to_owned());
        }
        if let Some(ids) = value
            .get("session_ids")
            .and_then(serde_json::Value::as_array)
        {
            found.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_owned)));
        }
    };
    if tool.name == "harness.delegate" {
        // The result names the child (`{"child": {"session_id": ...}}` for a Bcode child) and
        // its feed lines are bounded, so the id is read from the text rather than parsed.
        found.extend(session_ids_in(&tool.output.join("\n")).into_iter().take(1));
    } else if let Ok(value) = serde_json::from_str(&tool.arguments) {
        take(&value);
    }
    found.retain(|id| !id.trim().is_empty());
    found
}

/// The `"session_id": "<id>"` values in `text`, in order.
fn session_ids_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"session_id\"") {
        rest = &rest[at + "\"session_id\"".len()..];
        let value = rest.trim_start().strip_prefix(':').map(str::trim_start);
        if let Some(value) = value.and_then(|value| value.strip_prefix('"'))
            && let Some(end) = value.find('"')
        {
            found.push(value[..end].to_owned());
        }
    }
    found
}

/// The children `feed` names, each with the turn key it links to: the feed's own turn for the
/// conversation (`inherited` is `None`), else the turn its parent child is linked to.
///
/// Later turns win, so a child continued in a later turn links to it.
#[must_use]
pub fn children_of(feed: &Feed, inherited: Option<&ChildLink>) -> Vec<(String, ChildLink)> {
    let mut found = Vec::new();
    for turn in &feed.turns {
        let link = inherited.cloned().unwrap_or_else(|| ChildLink {
            turn: turn.message.as_ref().map(|id| id.get().to_owned()),
        });
        for item in &turn.items {
            if let FeedItem::Tool(tool) = item {
                for child in named_children(tool) {
                    found.push((child, link.clone()));
                }
            }
        }
    }
    found
}

/// Gather the children of `conversation` from the feeds `feed_of` returns (the conversation's
/// and each known child's), into `children`, at most [`MAX_CHILDREN`]. Returns whether
/// `children` changed.
pub fn gather<'a>(
    conversation: &str,
    feed_of: impl Fn(&str) -> Option<&'a Feed>,
    children: &mut BTreeMap<String, ChildLink>,
) -> bool {
    let before = children.clone();
    let mut pending: Vec<(String, Option<ChildLink>)> = vec![(conversation.to_owned(), None)];
    pending.extend(
        children
            .iter()
            .map(|(child, link)| (child.clone(), Some(link.clone()))),
    );
    let mut visited = std::collections::BTreeSet::new();
    while let Some((session, inherited)) = pending.pop() {
        if !visited.insert(session.clone()) {
            continue;
        }
        let Some(feed) = feed_of(&session) else {
            continue;
        };
        for (child, link) in children_of(feed, inherited.as_ref()) {
            if child == conversation {
                continue;
            }
            if !children.contains_key(&child) && children.len() >= MAX_CHILDREN {
                continue;
            }
            // The conversation's own record of a child decides its turn; a grandchild keeps
            // the turn of the child that delegated it.
            if inherited.is_none() || !children.contains_key(&child) {
                children.insert(child.clone(), link.clone());
            }
            pending.push((child, Some(link)));
        }
    }
    *children != before
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::feed::Turn;
    use bcode_session_view_models::TranscriptViewItemId;

    fn tool(name: &str, arguments: &str, output: &str) -> FeedItem {
        FeedItem::Tool(ToolLine {
            id: format!("{name}-{arguments}-{output}"),
            name: name.to_owned(),
            summary: String::new(),
            arguments: arguments.to_owned(),
            state: ToolState::Done,
            output: vec![output.to_owned()],
            total_lines: 1,
            page: None,
            draft: None,
        })
    }

    fn turn(message: &str, items: Vec<FeedItem>) -> Turn {
        Turn {
            message: Some(TranscriptViewItemId::new(message)),
            items,
            ..Turn::default()
        }
    }

    fn feed(turns: Vec<Turn>) -> Feed {
        Feed {
            turns,
            ..Feed::default()
        }
    }

    #[test]
    fn children_are_found_from_delegations_and_follow_ups_and_link_to_the_latest_turn() {
        let conversation = feed(vec![
            turn(
                "event:1",
                vec![
                    tool(
                        "harness.delegate",
                        "{}",
                        r#"{"session_id":"a","status":"running"}"#,
                    ),
                    tool(
                        "harness.delegate",
                        "{}",
                        r#"{"child":{"session_id":"b","status":"running"}}"#,
                    ),
                    tool("harness.wait", r#"{"session_ids":["a","b"]}"#, "{}"),
                    tool("shell.run", r#"{"session_id":"nope"}"#, "{}"),
                ],
            ),
            turn(
                "event:9",
                vec![tool(
                    "harness.continue",
                    r#"{"session_id":"b","prompt":"more"}"#,
                    "{}",
                )],
            ),
        ]);
        let child_a = feed(vec![turn(
            "event:2",
            vec![tool(
                "harness.delegate",
                "{}",
                r#"{"session_id":"a1","status":"running"}"#,
            )],
        )]);
        let mut children = BTreeMap::new();
        let feeds = |session: &str| match session {
            "conversation" => Some(&conversation),
            "a" => Some(&child_a),
            _ => None,
        };
        assert!(gather("conversation", feeds, &mut children));
        let turn_of = |child: &str| children.get(child).and_then(|link| link.turn.clone());
        assert_eq!(turn_of("a").as_deref(), Some("event:1"));
        assert_eq!(turn_of("b").as_deref(), Some("event:9"));
        // A grandchild joins the turn of the child that delegated it.
        assert_eq!(turn_of("a1").as_deref(), Some("event:1"));
        assert!(!children.contains_key("nope"));
        assert!(!gather("conversation", feeds, &mut children));
    }
}
