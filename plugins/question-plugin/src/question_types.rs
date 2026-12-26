//! Domain types for the question tool.

use serde::{Deserialize, Serialize};

/// Renderer-neutral question interaction kind.
pub const QUESTION_INTERACTION_KIND: &str = "bcode.question";

/// Native inline TUI surface kind for question requests.
pub const QUESTION_INLINE_SURFACE: &str = "bcode.question.inline";

/// The questions of one request. [`parse_question_request`](crate::parse_question_request)
/// builds a validated one; deserializing does not validate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedQuestionRequest {
    pub(crate) questions: Vec<Question>,
    /// Choosing an option of the only, single-choice question submits it at once.
    #[serde(default)]
    pub(crate) submit_on_choice: bool,
}

#[cfg(all(test, feature = "tui"))]
impl NormalizedQuestionRequest {
    /// A request for `questions`, answered with an explicit submit.
    #[must_use]
    pub(crate) const fn new(questions: Vec<Question>) -> Self {
        Self {
            questions,
            submit_on_choice: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub(crate) header: Option<String>,
    #[serde(rename = "question")]
    pub(crate) text: String,
    pub(crate) options: Vec<QuestionOption>,
    pub(crate) control: QuestionControl,
    pub(crate) selection_mode: QuestionSelectionMode,
    pub(crate) custom: bool,
    pub(crate) custom_mode: QuestionCustomMode,
    pub(crate) required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) description: Option<String>,
}

/// Kind of control requested for a question's options. The built-in form chooses its option
/// markers from [`QuestionSelectionMode`], not from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionControl {
    Radio,
    Checkbox,
}

/// How many of a question's options can be selected at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionSelectionMode {
    Single,
    Multiple,
}

/// How a custom text answer combines with selected options in the interactive form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionCustomMode {
    /// Entering text clears the selection, and choosing an option clears the text.
    Exclusive,
    /// Text and selected options are kept together.
    Additional,
}

/// Result of a question request: its overall status and one entry per question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionToolOutcome {
    pub(crate) status: QuestionRequestStatus,
    pub(crate) questions: Vec<QuestionOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionRequestStatus {
    /// Answers were submitted.
    Answered,
    /// No answers were submitted; this includes a dismissed request.
    Unanswered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOutcome {
    pub(crate) question_index: usize,
    pub(crate) header: Option<String>,
    pub(crate) question: String,
    pub(crate) status: QuestionStatus,
    pub(crate) selected: Vec<SelectedAnswer>,
    pub(crate) custom: Option<String>,
    pub(crate) required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionStatus {
    /// The submission had an entry for this question, which may be empty if it is optional.
    Answered,
    /// There is no answer for this question.
    Unanswered,
    /// The request was dismissed.
    Dismissed,
    /// Not produced by this crate.
    Aborted,
}

/// Response that resolves a question exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum QuestionResolutionPayload {
    /// Answers were submitted.
    Answered {
        /// Answers, each naming its question by index.
        questions: Vec<QuestionAnswerPayload>,
    },
    /// No answer was given. Durable interaction operations reject this.
    Unanswered,
    /// The request was dismissed without answering.
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswerPayload {
    pub(crate) question_index: usize,
    #[serde(default)]
    pub(crate) selected: Vec<String>,
    #[serde(default)]
    pub(crate) custom: Option<String>,
}

/// A selected choice as reported in an outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedAnswer {
    /// The matching option's label, or the submitted string if no option matches it.
    pub label: String,
    /// The matching option's value, or the submitted string if it has none or nothing matches.
    pub value: String,
}
