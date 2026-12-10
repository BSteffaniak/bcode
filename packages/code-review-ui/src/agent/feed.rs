//! A bounded live feed of one linked session, derived from its semantic view.
//!
//! A [`Feed`] keeps only what an AI card shows: per turn (one question sent to the session), the
//! reasoning as a word count with bounded text, tool lines with their state and the tail of
//! their output, the streamed answer, notices, and errors. Session-wide it keeps the first
//! pending permission request and the token and cost totals. Everything is bounded: the turns,
//! the items per turn, output lines per tool, and the bytes of every text, so a long session
//! costs the same memory as a short one; the full transcript stays in Bcode (`o` opens it).

use bcode_session_view_models::{
    SessionViewSnapshot, ToolInvocationView, ToolInvocationViewStatus, ToolResultView,
    TranscriptViewItem, TranscriptViewItemKind,
};

/// Turns kept per session (the newest).
pub const MAX_TURNS: usize = 8;
/// Items kept per turn (the newest).
pub const MAX_TURN_ITEMS: usize = 24;
/// Output lines kept per tool (the last).
pub const MAX_OUTPUT_LINES: usize = 200;
/// Output lines a collapsed tool line shows.
pub const TOOL_TAIL_LINES: usize = 3;
/// Bytes kept of an answer (its start; an answer is read from the top). The only bound on an
/// answer's text: it shows in full up to here, and a marker says when the rest was cut.
pub const MAX_ANSWER_BYTES: usize = 64 * 1024;
/// Bytes kept of reasoning, a notice, or an error.
const MAX_TEXT_BYTES: usize = 8 * 1024;
/// Bytes kept of a question: the reviewer's message shows in full up to here.
const MAX_QUESTION_BYTES: usize = 64 * 1024;
/// Bytes kept of a tool call's JSON arguments.
pub const MAX_ARGUMENTS_BYTES: usize = 4 * 1024;
/// Bytes kept of one output line or a tool summary.
const MAX_LINE_BYTES: usize = 512;

/// Prefix of the code review plugin's tools.
pub const REVIEW_TOOL_PREFIX: &str = "code_review.";

/// Where the review assistant's context block starts after a message's text; feeds show the
/// text before it.
pub const CONTEXT_MARKER: &str = "\n\n[Review context: ";

/// Where the question starts in the prompts the review sends.
const QUESTION_MARKER: &str = "\nQuestion:\n";

/// What precedes the id of the thread a review prompt's question was asked from (on a line of
/// its own).
pub const THREAD_ID_LABEL: &str = "Thread id: ";

/// What follows that thread id on its line.
pub const THREAD_ID_END: &str = " (code_review.get_thread reads it in full)";

/// State of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// Requested or running.
    Running,
    /// Finished successfully.
    Done,
    /// Failed or cancelled.
    Failed,
}

/// One tool call of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLine {
    /// Stable id within the session (the provider's tool call id).
    pub id: String,
    /// Tool name.
    pub name: String,
    /// One-line summary of its arguments.
    pub summary: String,
    /// Its JSON arguments as requested (the first [`MAX_ARGUMENTS_BYTES`]).
    pub arguments: String,
    /// State.
    pub state: ToolState,
    /// The last [`MAX_OUTPUT_LINES`] lines of its output.
    pub output: Vec<String>,
    /// Lines of the whole output.
    pub total_lines: usize,
    /// The page a finished page tool call wrote (its `bcode.page` artifact).
    pub page: Option<std::sync::Arc<bcode_page_models::PageRef>>,
    /// The arguments written so far of a page tool call whose arguments are still streaming.
    pub draft: Option<String>,
}

/// The page tools whose drafts are pages being written.
const PAGE_TOOLS: [&str; 2] = ["page_create", "page_update"];

/// One item of a turn, in session order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedItem {
    /// Model reasoning, shown collapsed as a word count.
    Reasoning {
        /// Stable id within the session.
        id: String,
        /// Words of the whole reasoning.
        words: usize,
        /// The reasoning (bounded).
        text: String,
    },
    /// A tool call.
    Tool(ToolLine),
    /// Answer text, markdown.
    Answer {
        /// The text (bounded).
        text: String,
        /// Whether it is still streaming.
        streaming: bool,
        /// Whether the text was cut at the byte bound (the rest is only in the session).
        clipped: bool,
    },
    /// A neutral notice (a system message, a compaction).
    Notice(String),
    /// An error.
    Error(String),
}

/// One question sent to the session and what followed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    /// The question: the review prompt's question, or the whole user message otherwise.
    /// Empty for items before the first question inside the observed window.
    pub question: String,
    /// The id the review tools give the thread the question was asked from, when the review
    /// prompt names one.
    pub thread: Option<String>,
    /// The transcript id of the user message that started the turn; `None` for items before
    /// the first question inside the observed window.
    pub message: Option<bcode_session_view_models::TranscriptViewItemId>,
    /// Items, oldest first (the newest [`MAX_TURN_ITEMS`]).
    pub items: Vec<FeedItem>,
    /// Items dropped before the first kept one.
    pub earlier: usize,
}

impl Turn {
    /// The latest finished answer of the turn, trimmed; empty without one.
    #[must_use]
    pub fn answer(&self) -> &str {
        self.items
            .iter()
            .rev()
            .find_map(|item| match item {
                FeedItem::Answer {
                    text,
                    streaming: false,
                    ..
                } if !text.trim().is_empty() => Some(text.trim()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn push(&mut self, item: FeedItem) {
        self.items.push(item);
        if self.items.len() > MAX_TURN_ITEMS {
            self.items.remove(0);
            self.earlier += 1;
        }
    }
}

/// A pending permission request of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPermission {
    /// Permission id, to answer it.
    pub permission_id: String,
    /// Requested tool.
    pub tool: String,
    /// What the request asks in its owner's words, for a request that is not a tool call
    /// (`This page wants to load …`).
    pub headline: Option<String>,
    /// One-line summary of the tool's arguments.
    pub summary: String,
    /// Why the policy asks, when it says.
    pub detail: Option<String>,
    /// Whether the answer can be remembered as a rule (Always, Never).
    pub can_remember: bool,
    /// Resources the request reaches (URLs it fetches).
    pub resources: Vec<String>,
    /// Remember choices the permission policy proposed (always allow these URLs or hosts).
    pub remember_options: Vec<bcode_session_models::PermissionRememberOption>,
    /// Further pending requests behind this one.
    pub more: usize,
}

/// How a permission prompt is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionAnswer {
    /// Allowed.
    pub approved: bool,
    /// Remembered as the policy owner's rule.
    pub remember: bool,
    /// Allowed with the remember choice of this scope.
    pub remember_scope: Option<bcode_session_models::PermissionRememberScope>,
}

impl PendingPermission {
    /// The remember choice of `scope`, when the policy proposed one.
    #[must_use]
    pub fn remember_option(
        &self,
        scope: bcode_session_models::PermissionRememberScope,
    ) -> Option<&bcode_session_models::PermissionRememberOption> {
        self.remember_options
            .iter()
            .find(|option| option.scope == scope)
    }

    /// The answer `action` gives this prompt, when it offers it. `rememberable` says whether
    /// the surface lets this tool's decisions be remembered as policy rules (Always, Never).
    /// Proposed remember choices take Always (exact URLs) and Always for hosts.
    #[must_use]
    pub fn answer(
        &self,
        action: crate::rows::AgentAction,
        rememberable: bool,
    ) -> Option<PermissionAnswer> {
        use crate::rows::AgentAction;
        use bcode_session_models::PermissionRememberScope;
        let plain = |approved, remember| PermissionAnswer {
            approved,
            remember,
            remember_scope: None,
        };
        let remembers = self.can_remember && rememberable;
        let choice = |scope| {
            self.remember_option(scope).map(|_| PermissionAnswer {
                approved: true,
                remember: false,
                remember_scope: Some(scope),
            })
        };
        match action {
            AgentAction::Allow => Some(plain(true, false)),
            AgentAction::Decline => Some(plain(false, false)),
            AgentAction::Always if remembers => Some(plain(true, true)),
            AgentAction::Always => choice(PermissionRememberScope::ExactUrls),
            AgentAction::AlwaysHosts => choice(PermissionRememberScope::Hosts),
            AgentAction::Never if remembers => Some(plain(false, true)),
            _ => None,
        }
    }

    /// Every answer this prompt offers, in order, with its label: allow, the remembered
    /// allows, decline and the remembered decline.
    #[must_use]
    pub fn choices(&self, rememberable: bool) -> Vec<(crate::rows::AgentAction, &'static str)> {
        use crate::rows::AgentAction;
        let mut choices = vec![(AgentAction::Allow, "allow")];
        choices.extend(self.remember_choices(rememberable));
        choices.push((AgentAction::Decline, "decline"));
        if self.can_remember && rememberable {
            choices.push((AgentAction::Never, "never"));
        }
        choices
    }

    /// The remembered allows this prompt offers, with their labels.
    #[must_use]
    pub fn remember_choices(
        &self,
        rememberable: bool,
    ) -> Vec<(crate::rows::AgentAction, &'static str)> {
        use crate::rows::AgentAction;
        use bcode_session_models::PermissionRememberScope;
        if self.can_remember && rememberable {
            return vec![(AgentAction::Always, "always")];
        }
        [
            (AgentAction::Always, PermissionRememberScope::ExactUrls),
            (AgentAction::AlwaysHosts, PermissionRememberScope::Hosts),
        ]
        .into_iter()
        .filter_map(|(action, scope)| {
            self.remember_option(scope)
                .map(|option| (action, option.label()))
        })
        .collect()
    }
}

/// The bounded feed of one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Feed {
    /// Turns, oldest first (the newest [`MAX_TURNS`]).
    pub turns: Vec<Turn>,
    /// The first pending permission request.
    pub permission: Option<PendingPermission>,
    /// Metered tokens of the session.
    pub tokens: u64,
    /// Those tokens split into uncached input, cached input and output, when known.
    pub usage: Option<bcode_session_models::SessionTokenBreakdown>,
    /// Estimated cost of the session, formatted (`$0.0123`), when known.
    pub cost: Option<String>,
}

impl Feed {
    /// The feed of a session view.
    #[must_use]
    pub fn from_snapshot(snapshot: &SessionViewSnapshot) -> Self {
        let mut turns: Vec<Turn> = Vec::new();
        for item in &snapshot.transcript.items {
            if let TranscriptViewItemKind::UserMessage { message } = &item.kind {
                turns.push(Turn {
                    question: question_of(&message.text),
                    thread: thread_of(&message.text),
                    message: Some(item.id.clone()),
                    ..Turn::default()
                });
                if turns.len() > MAX_TURNS {
                    turns.remove(0);
                }
                continue;
            }
            let Some(converted) = feed_item(item) else {
                continue;
            };
            if turns.is_empty() {
                turns.push(Turn::default());
            }
            if let Some(turn) = turns.last_mut() {
                turn.push(converted);
            }
        }
        let permission = snapshot
            .permissions
            .iter()
            .find(|permission| !permission.resolved)
            .map(|permission| PendingPermission {
                permission_id: permission.permission_id.clone(),
                tool: permission.tool_name.clone(),
                headline: permission.owner_headline(),
                summary: arguments_summary(Some(&permission.arguments_json)),
                detail: permission
                    .detail
                    .as_deref()
                    .map(|detail| bounded(detail.trim(), MAX_LINE_BYTES)),
                can_remember: permission.can_remember,
                resources: permission.resources.clone(),
                remember_options: permission.remember_options.clone(),
                more: snapshot
                    .permissions
                    .iter()
                    .filter(|permission| !permission.resolved)
                    .count()
                    .saturating_sub(1),
            });
        Self {
            turns,
            permission,
            tokens: snapshot.runtime.cumulative_metered_tokens,
            usage: snapshot.runtime.token_breakdown,
            cost: cost_label(&snapshot.runtime.cost.totals_micros),
        }
    }

    /// Append `item` (an error or a notice about the session) to the newest turn.
    pub fn push(&mut self, item: FeedItem) {
        let item = match item {
            FeedItem::Error(text) => FeedItem::Error(bounded(&text, MAX_TEXT_BYTES)),
            FeedItem::Notice(text) => FeedItem::Notice(bounded(&text, MAX_TEXT_BYTES)),
            item => item,
        };
        if self.turns.is_empty() {
            self.turns.push(Turn::default());
        }
        if let Some(turn) = self.turns.last_mut() {
            turn.push(item);
        }
    }

    /// The newest turn asking `question` (trimmed), with its index.
    #[must_use]
    pub fn turn_for(&self, question: &str) -> Option<(usize, &Turn)> {
        let question = asked_question(question);
        self.turns
            .iter()
            .enumerate()
            .rev()
            .find(|(_, turn)| turn.question == question)
    }
}

/// A question as a turn records it ([`question_of`] of the message that sent it): trimmed and
/// bounded.
#[must_use]
pub fn asked_question(question: &str) -> String {
    bounded(question.trim(), MAX_QUESTION_BYTES)
}

/// The question of a user message: the text after the review prompt's `Question:` marker, else
/// the whole message, without an assistant context block, trimmed and bounded.
#[must_use]
pub fn question_of(text: &str) -> String {
    let question = text
        .rfind(QUESTION_MARKER)
        .map_or(text, |at| &text[at + QUESTION_MARKER.len()..]);
    let question = question
        .rfind(CONTEXT_MARKER)
        .map_or(question, |at| &question[..at]);
    bounded(question.trim(), MAX_QUESTION_BYTES)
}

/// The id of the thread a review prompt's question was asked from (as the review tools name
/// it), read from the prompt's context before the question; `None` for other messages.
#[must_use]
pub fn thread_of(text: &str) -> Option<String> {
    let context = &text[..text.rfind(QUESTION_MARKER)?];
    let label = format!("\n{THREAD_ID_LABEL}");
    let start = context.find(&label)? + label.len();
    let line = context[start..].lines().next()?;
    let id = line.strip_suffix(THREAD_ID_END)?.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

fn feed_item(item: &TranscriptViewItem) -> Option<FeedItem> {
    match &item.kind {
        TranscriptViewItemKind::AssistantMessage { message } => (!message.text.trim().is_empty())
            .then(|| FeedItem::Answer {
                text: bounded(&message.text, MAX_ANSWER_BYTES),
                streaming: item.streaming,
                clipped: message.text.len() > MAX_ANSWER_BYTES,
            }),
        TranscriptViewItemKind::ReasoningMessage { message } => Some(reasoning(
            format!("reasoning:{}", item.sequence.unwrap_or_default()),
            &message.text,
        )),
        TranscriptViewItemKind::ReasoningActivity { activity } => Some(reasoning(
            format!("reasoning:{}:{}", activity.turn_id, activity.activity_id),
            &activity.text(),
        )),
        // A call without a name is the rest of one requested before the history window starts:
        // a success is left out, a failure stays as a compact line so it is not lost.
        TranscriptViewItemKind::ToolInvocation { tool } => {
            let line = tool_line(tool);
            if tool.tool_name.is_some() {
                Some(FeedItem::Tool(line))
            } else {
                (line.state == ToolState::Failed).then(|| {
                    FeedItem::Tool(ToolLine {
                        name: EARLIER_TOOL_RESULT.to_owned(),
                        summary: String::new(),
                        arguments: String::new(),
                        ..line
                    })
                })
            }
        }
        TranscriptViewItemKind::ToolRequestDraft { draft } => Some(FeedItem::Tool(ToolLine {
            id: draft.tool_call_id.clone(),
            name: draft.tool_name.clone(),
            summary: String::new(),
            arguments: String::new(),
            state: ToolState::Running,
            output: Vec::new(),
            total_lines: 0,
            page: None,
            draft: PAGE_TOOLS
                .contains(&draft.tool_name.as_str())
                .then(|| draft.preview.clone()),
        })),
        TranscriptViewItemKind::SystemMessage { message } => (!message.text.trim().is_empty())
            .then(|| FeedItem::Notice(bounded(message.text.trim(), MAX_TEXT_BYTES))),
        TranscriptViewItemKind::Compaction { compaction } => Some(FeedItem::Notice(bounded(
            compaction.text.trim(),
            MAX_TEXT_BYTES,
        ))),
        TranscriptViewItemKind::Interaction { interaction } if !interaction.resolved => {
            Some(FeedItem::Notice(format!(
                "{} is waiting for input in Bcode",
                interaction.title.as_deref().unwrap_or("a tool")
            )))
        }
        _ => None,
    }
}

fn reasoning(id: String, text: &str) -> FeedItem {
    FeedItem::Reasoning {
        id,
        words: text.split_whitespace().count(),
        text: bounded(text.trim(), MAX_TEXT_BYTES),
    }
}

/// The name a failed tool result shows when its call precedes the history window.
pub const EARLIER_TOOL_RESULT: &str = "earlier tool result";

fn tool_line(tool: &ToolInvocationView) -> ToolLine {
    let state = match tool.status {
        ToolInvocationViewStatus::Requested
        | ToolInvocationViewStatus::Running
        | ToolInvocationViewStatus::Waiting => ToolState::Running,
        ToolInvocationViewStatus::Finished if tool.is_error == Some(true) => ToolState::Failed,
        ToolInvocationViewStatus::Finished => ToolState::Done,
        ToolInvocationViewStatus::Cancelled | ToolInvocationViewStatus::Failed => ToolState::Failed,
    };
    let output = tool.result_text.as_deref().or(match &tool.result {
        Some(ToolResultView::Text { text }) => Some(text.as_str()),
        Some(ToolResultView::Json { value }) => Some(value.as_str()),
        _ => None,
    });
    let (output, total_lines) = output.map_or_else(|| (Vec::new(), 0), output_tail);
    ToolLine {
        id: tool.tool_call_id.clone(),
        name: tool.tool_name.clone().unwrap_or_else(|| "tool".to_owned()),
        summary: arguments_summary(tool.arguments_json.as_deref()),
        arguments: bounded(
            tool.arguments_json.as_deref().unwrap_or_default(),
            MAX_ARGUMENTS_BYTES,
        ),
        state,
        output,
        total_lines,
        page: page_of(tool),
        draft: tool
            .request_draft
            .as_ref()
            .filter(|draft| {
                state == ToolState::Running && PAGE_TOOLS.contains(&draft.tool_name.as_str())
            })
            .map(|draft| draft.preview.clone()),
    }
}

/// The page a finished tool call's `bcode.page` artifact carries.
fn page_of(tool: &ToolInvocationView) -> Option<std::sync::Arc<bcode_page_models::PageRef>> {
    let Some(ToolResultView::Artifact { artifact }) = &tool.result else {
        return None;
    };
    let artifact = &artifact.artifact;
    (artifact.schema == bcode_page_models::PAGE_ARTIFACT_SCHEMA
        && artifact.schema_version == bcode_page_models::PAGE_ARTIFACT_SCHEMA_VERSION)
        .then(|| serde_json::from_value(artifact.metadata.clone()).ok())
        .flatten()
        .map(std::sync::Arc::new)
}

/// The last [`MAX_OUTPUT_LINES`] non-trailing-blank lines of `output`, and the line count.
fn output_tail(output: &str) -> (Vec<String>, usize) {
    let lines: Vec<&str> = output.trim_end().lines().collect();
    let total = lines.len();
    let kept = lines[total.saturating_sub(MAX_OUTPUT_LINES)..]
        .iter()
        .map(|line| plain(line))
        .collect();
    (kept, total)
}

/// Argument keys that best summarize a call, in order of preference.
const SUMMARY_KEYS: &[&str] = &[
    "command",
    "cmd",
    "path",
    "file_path",
    "pattern",
    "query",
    "url",
    "description",
];

/// One line summarizing JSON tool arguments: the first preferred string argument, else the
/// first string argument, else nothing.
fn arguments_summary(arguments: Option<&str>) -> String {
    let Some(serde_json::Value::Object(map)) =
        arguments.and_then(|arguments| serde_json::from_str::<serde_json::Value>(arguments).ok())
    else {
        return String::new();
    };
    let preferred = SUMMARY_KEYS
        .iter()
        .find_map(|key| map.get(*key).and_then(serde_json::Value::as_str));
    let text = preferred
        .or_else(|| map.values().find_map(serde_json::Value::as_str))
        .unwrap_or_default();
    plain(
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .as_str(),
    )
}

/// `text` as one plain line: tabs become spaces, other control characters are dropped, and
/// it is bounded to [`MAX_LINE_BYTES`].
fn plain(text: &str) -> String {
    let text: String = text
        .chars()
        .filter_map(|character| match character {
            '\t' => Some(' '),
            character if character.is_control() => None,
            character => Some(character),
        })
        .collect();
    bounded(&text, MAX_LINE_BYTES)
}

/// `text` cut to at most `max` bytes on a character boundary.
fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Estimated cost as `$0.0123` (US dollars) or `0.0123 EUR`, the largest total first.
fn cost_label(totals: &std::collections::BTreeMap<String, u64>) -> Option<String> {
    let (currency, micros) = totals
        .iter()
        .filter(|(_, micros)| **micros > 0)
        .max_by_key(|(_, micros)| **micros)?;
    let whole = micros / 1_000_000;
    let fraction = micros % 1_000_000 / 100;
    Some(if currency == "USD" {
        format!("${whole}.{fraction:04}")
    } else {
        format!("{whole}.{fraction:04} {currency}")
    })
}

/// Tokens as `950 tokens`, `12.3k tokens` or `1.2M tokens`.
#[must_use]
pub fn tokens_label(tokens: u64) -> String {
    match tokens {
        0..1_000 => format!("{tokens} tokens"),
        1_000..1_000_000 => format!("{}.{}k tokens", tokens / 1_000, tokens % 1_000 / 100),
        _ => format!(
            "{}.{}M tokens",
            tokens / 1_000_000,
            tokens % 1_000_000 / 100_000
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_view_models::{ChatMessageView, TranscriptViewItemId};

    fn item(id: &str, kind: TranscriptViewItemKind) -> TranscriptViewItem {
        TranscriptViewItem {
            id: TranscriptViewItemId::new(id),
            revision: 1,
            sequence: Some(1),
            timestamp_ms: Some(1),
            output_location: None,
            streaming: false,
            kind,
        }
    }

    #[test]
    fn turns_split_at_questions_and_stay_bounded() {
        let mut snapshot = SessionViewSnapshot::empty();
        for turn in 0..(MAX_TURNS + 3) {
            snapshot.transcript.items.push(item(
                "user",
                TranscriptViewItemKind::UserMessage {
                    message: ChatMessageView::markdown(format!(
                        "You are helping…\n\nQuestion:\nquestion {turn}\n"
                    )),
                },
            ));
            for answer in 0..(MAX_TURN_ITEMS + 2) {
                snapshot.transcript.items.push(item(
                    "answer",
                    TranscriptViewItemKind::AssistantMessage {
                        message: ChatMessageView::markdown(format!("answer {turn}.{answer}")),
                    },
                ));
            }
        }
        let feed = Feed::from_snapshot(&snapshot);
        assert_eq!(feed.turns.len(), MAX_TURNS);
        assert_eq!(feed.turns[0].question, "question 3");
        let (index, turn) = feed.turn_for("  question 10 ").expect("the newest turn");
        assert_eq!(index, MAX_TURNS - 1);
        assert_eq!(turn.items.len(), MAX_TURN_ITEMS);
        assert_eq!(turn.earlier, 2);
        assert_eq!(turn.answer(), format!("answer 10.{}", MAX_TURN_ITEMS + 1));
        assert!(feed.turn_for("question 1").is_none(), "dropped turns");
    }

    /// A history window that starts after a tool call was requested holds only its result;
    /// a successful one is left out instead of shown as a nameless tool line, and a failed
    /// one shows as a compact earlier tool result.
    #[test]
    fn a_tool_result_without_its_call_in_the_window_is_left_out_unless_it_failed() {
        let session_id = bcode_session_models::SessionId::new();
        let event = |sequence, kind| bcode_session_models::SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 1,
            session_id,
            provenance: None,
            kind,
        };
        let result =
            |id: &str| bcode_session_models::SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: id.to_owned(),
                    model_output: "{\"done\":\"opened the review\"}".to_owned(),
                    is_error: false,
                    content: Vec::new(),
                    presentation: None,
                    result: None,
                },
            };
        let mut view = bcode_session_view::SessionView::new();
        view.apply_history(&[
            event(10, result("cut-off")),
            event(
                11,
                bcode_session_models::SessionEventKind::ToolCallRequested {
                    tool_call_id: "whole".to_owned(),
                    producer_plugin_id: None,
                    tool_name: "code_review.summary".to_owned(),
                    arguments_json: "{}".to_owned(),
                    working_directory: None,
                },
            ),
            event(12, result("whole")),
            event(
                13,
                bcode_session_models::SessionEventKind::ToolInvocationResultRecorded {
                    record: bcode_session_models::ToolInvocationResultRecord {
                        invocation_id: "cut-off-failed".to_owned(),
                        model_output: "permission denied".to_owned(),
                        is_error: true,
                        content: Vec::new(),
                        presentation: None,
                        result: None,
                    },
                },
            ),
        ]);
        let feed = Feed::from_snapshot(view.snapshot());
        let names: Vec<&str> = feed
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .filter_map(|item| match item {
                FeedItem::Tool(tool) => Some(tool.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["code_review.summary", EARLIER_TOOL_RESULT]);
    }

    #[test]
    fn tool_output_keeps_a_bounded_tail_and_summaries_are_one_line() {
        let output: Vec<String> = (0..(MAX_OUTPUT_LINES + 50))
            .map(|line| format!("line\t{line}\u{7}"))
            .collect();
        let (tail, total) = output_tail(&output.join("\n"));
        assert_eq!(total, MAX_OUTPUT_LINES + 50);
        assert_eq!(tail.len(), MAX_OUTPUT_LINES);
        assert_eq!(tail.last().map(String::as_str), Some("line 249"));
        assert_eq!(
            arguments_summary(Some(r#"{"timeout": 5, "command": "cargo\n  test -p x"}"#)),
            "cargo test -p x"
        );
        assert_eq!(arguments_summary(Some(r#"{"other": "value"}"#)), "value");
        assert_eq!(arguments_summary(Some("not json")), "");
    }

    #[test]
    fn labels_format_tokens_and_cost() {
        assert_eq!(tokens_label(950), "950 tokens");
        assert_eq!(tokens_label(12_345), "12.3k tokens");
        assert_eq!(tokens_label(1_250_000), "1.2M tokens");
        let totals = std::iter::once(("USD".to_owned(), 12_345)).collect();
        assert_eq!(cost_label(&totals).as_deref(), Some("$0.0123"));
        assert_eq!(cost_label(&std::collections::BTreeMap::new()), None);
    }

    #[test]
    fn questions_come_from_review_prompts_or_whole_messages() {
        assert_eq!(question_of("context\n\nQuestion:\n  Why?  \n"), "Why?");
        assert_eq!(question_of("  typed in Bcode "), "typed in Bcode");
        assert_eq!(
            question_of("Is it safe?\n\n[Review context: \"x\"; the reviewer is at a.rs:3.]"),
            "Is it safe?"
        );
    }

    #[test]
    fn the_thread_a_review_prompt_was_asked_from_is_read_before_its_question() {
        let prompt = format!(
            "You are helping.\n\nThe question is about a thread (open).\n{THREAD_ID_LABEL}fake/repo#102:PRRT_1{THREAD_ID_END}\nShown in this review: a.rs:3\n{QUESTION_MARKER}Thread id: not-this (code_review.get_thread reads it in full)\n"
        );
        assert_eq!(thread_of(&prompt).as_deref(), Some("fake/repo#102:PRRT_1"));
        assert_eq!(
            thread_of("You are helping.\n\nFile: a.rs\n\nQuestion:\nwhy?\n"),
            None,
            "a question asked from no thread"
        );
        assert_eq!(
            thread_of("Thread id: t (code_review.get_thread reads it in full)"),
            None,
            "not a review prompt"
        );
    }
}
