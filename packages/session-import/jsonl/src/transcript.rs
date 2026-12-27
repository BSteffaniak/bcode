//! Building an imported history whose tool calls are all closed.

use bcode_session_import::{ImportWarning, ImportableSessionEvent, ImportableSessionEventKind};
use std::collections::{BTreeMap, BTreeSet};

/// Result recorded for a call whose own result the source does not hold.
pub const NO_RESULT: &str = "No result was recorded in the source session.";

/// Name of a tool whose result the source holds without the call.
const UNKNOWN_TOOL: &str = "unknown";

/// Where an event comes from in the source.
#[derive(Debug, Clone, Default)]
pub struct Origin {
    /// The source's identity for the entry.
    pub id: Option<String>,
    /// When the source recorded the entry.
    pub timestamp_ms: Option<u64>,
}

/// An imported history under construction, with counts of what was left out or changed.
#[derive(Debug, Default)]
pub struct Transcript {
    events: Vec<ImportableSessionEvent>,
    counts: BTreeMap<&'static str, (&'static str, u64)>,
    /// Position of the latest call of each identity.
    calls: BTreeMap<String, usize>,
    /// Positions of the calls that have no result yet.
    open: BTreeSet<usize>,
    model: Option<(String, String)>,
}

impl Transcript {
    fn push(&mut self, origin: &Origin, kind: ImportableSessionEventKind) {
        self.events.push(ImportableSessionEvent {
            external_event_id: origin.id.clone(),
            timestamp_ms: origin.timestamp_ms,
            kind,
        });
    }

    /// Count something the import leaves out or changes. `what` says what, after the number.
    pub fn count(&mut self, code: &'static str, what: &'static str) {
        self.count_many(code, what, 1);
    }

    /// Count `number` things at once, like [`Self::count`].
    pub fn count_many(&mut self, code: &'static str, what: &'static str, number: usize) {
        if number > 0 {
            let (_, total) = self.counts.entry(code).or_insert((what, 0));
            *total = total.saturating_add(u64::try_from(number).unwrap_or(u64::MAX));
        }
    }

    /// Add what the user wrote. Blank text is left out.
    pub fn user(&mut self, origin: &Origin, text: impl Into<String>) {
        let text = text.into();
        if !text.trim().is_empty() {
            self.push(origin, ImportableSessionEventKind::UserMessage { text });
        }
    }

    /// Add what the assistant wrote. Blank text is left out.
    pub fn assistant(&mut self, origin: &Origin, text: impl Into<String>) {
        let text = text.into();
        if !text.trim().is_empty() {
            self.push(
                origin,
                ImportableSessionEventKind::AssistantMessage { text },
            );
        }
    }

    /// Add readable reasoning, or count reasoning that the source keeps only encrypted.
    pub fn reasoning(&mut self, origin: &Origin, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            self.count(
                "unreadable_reasoning",
                "reasoning block(s) without readable text in the source left out",
            );
        } else {
            self.push(
                origin,
                ImportableSessionEventKind::AssistantReasoningMessage { text },
            );
        }
    }

    /// Note images that stood in a message and count them.
    pub fn message_images(&mut self, origin: &Origin, number: usize) {
        if number > 0 {
            self.note(
                origin,
                format!("{number} image(s) of the imported message were not kept."),
            );
            self.images(number);
        }
    }

    /// Count images that are not imported.
    ///
    /// The warning says that a note marks their place, so the caller must leave one there, such as
    /// [`crate::IMAGE_PLACEHOLDER`].
    pub fn images(&mut self, number: usize) {
        self.count_many(
            "omitted_images",
            "image(s) left out; a note marks their place",
            number,
        );
    }

    /// Add a note about the history itself, as a system message.
    ///
    /// Never pass text from the source: a model may later take a system message for an
    /// instruction.
    pub fn note(&mut self, origin: &Origin, text: String) {
        self.push(origin, ImportableSessionEventKind::SystemMessage { text });
    }

    /// Record the model that answers from here on, when it changed.
    pub fn model(&mut self, origin: &Origin, provider: &str, model: &str) {
        let current = (provider.to_owned(), model.to_owned());
        if self.model.as_ref() != Some(&current) {
            self.model = Some(current);
            self.push(
                origin,
                ImportableSessionEventKind::ModelChanged {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                },
            );
        }
    }

    /// Add a compaction with its summary.
    ///
    /// One without a readable summary is only counted. A compaction event replaces the history
    /// before it for the next model turn, so an empty one would lose that history.
    pub fn compacted(&mut self, origin: &Origin, summary: impl Into<String>) {
        let summary = summary.into();
        if summary.trim().is_empty() {
            self.count(
                "unreadable_compactions",
                "compaction(s) without a readable summary in the source left out; the history before them is kept",
            );
        } else {
            self.count("compactions", "compaction(s) kept as summaries");
            self.push(
                origin,
                ImportableSessionEventKind::ContextCompacted { summary },
            );
        }
    }

    /// Add a tool call.
    ///
    /// A source can give several calls one identity. Each is kept, and a result belongs to the
    /// latest of them; Bcode tells them apart when it stores the history.
    pub fn tool_call(&mut self, origin: &Origin, call_id: &str, name: &str, arguments: String) {
        self.calls.insert(call_id.to_owned(), self.events.len());
        self.open.insert(self.events.len());
        self.push(
            origin,
            ImportableSessionEventKind::ToolCallRequested {
                tool_call_id: call_id.to_owned(),
                tool_name: name.to_owned(),
                arguments_json: arguments,
            },
        );
    }

    /// Add the result of a tool call. Only the first result of a call is kept.
    pub fn tool_result(&mut self, origin: &Origin, call_id: &str, result: String, is_error: bool) {
        if !self.calls.contains_key(call_id) {
            self.count(
                "tool_results_without_call",
                "tool result(s) without a call in the source shown under an unknown tool",
            );
            self.tool_call(origin, call_id, UNKNOWN_TOOL, "{}".to_owned());
        }
        if !self
            .calls
            .get(call_id)
            .is_some_and(|call| self.open.remove(call))
        {
            self.count("repeated_tool_results", "repeated tool result(s) left out");
            return;
        }
        self.push(
            origin,
            ImportableSessionEventKind::ToolCallFinished {
                tool_call_id: call_id.to_owned(),
                result,
                is_error,
            },
        );
    }

    /// Close the calls that have no result, and return the events and warnings.
    ///
    /// The closing result follows its call directly, so the history holds no open call at any
    /// later point.
    #[must_use]
    pub fn finish(mut self) -> (Vec<ImportableSessionEvent>, Vec<ImportWarning>) {
        let open = std::mem::take(&mut self.open);
        self.count_many(
            "tool_calls_without_result",
            "tool call(s) without a result in the source closed as failed",
            open.len(),
        );
        let mut events = Vec::with_capacity(self.events.len() + open.len());
        for (index, event) in self.events.into_iter().enumerate() {
            let closing = match &event.kind {
                ImportableSessionEventKind::ToolCallRequested { tool_call_id, .. }
                    if open.contains(&index) =>
                {
                    Some(ImportableSessionEvent {
                        external_event_id: event.external_event_id.clone(),
                        timestamp_ms: event.timestamp_ms,
                        kind: ImportableSessionEventKind::ToolCallFinished {
                            tool_call_id: tool_call_id.clone(),
                            result: NO_RESULT.to_owned(),
                            is_error: true,
                        },
                    })
                }
                _ => None,
            };
            events.push(event);
            events.extend(closing);
        }
        let warnings = self
            .counts
            .into_iter()
            .map(|(code, (what, number))| {
                ImportWarning::counted(code, format!("{number} {what}"), number)
            })
            .collect();
        (events, warnings)
    }
}
