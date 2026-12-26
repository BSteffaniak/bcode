//! Answering pending interactions from the terminal.
//!
//! The question plugin owns its exchange schema; Atlas adapts its request payload into a
//! terminal prompt and builds the plugin's documented response payload, as a renderer may for a
//! plugin-owned schema. Exchanges of any other schema keep a generic fallback: the typed answer
//! is sent as the response (JSON when it parses, else a string), or the exchange is cancelled.

use std::collections::BTreeSet;

use bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability;
use bcode_session_models::ToolExchangeResolution;
use bcode_session_view_models::InteractionViewSummary;
use serde_json::{Value, json};

/// Exchange schema of the question plugin's requests.
pub const QUESTION_SCHEMA: &str = "bcode.question.request";

/// One choice of a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What the choice shows.
    pub label: String,
    /// What answering with it sends.
    pub value: String,
    /// Optional explanation.
    pub description: Option<String>,
}

/// One question of a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// Optional short header.
    pub header: Option<String>,
    /// The question.
    pub text: String,
    /// Its choices.
    pub choices: Vec<Choice>,
    /// Whether several choices may be selected.
    pub multiple: bool,
    /// Whether the question allows a typed answer; neither [`Answer`] nor the panel enforces it.
    pub custom: bool,
}

/// A pending interaction as the dock presents it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    /// Question-plugin questions.
    Questions(Vec<Question>),
    /// Any other exchange: a title and the request payload as text.
    Generic {
        /// What is asked.
        title: String,
        /// The request payload, pretty-printed.
        detail: String,
    },
}

impl Prompt {
    /// The prompt of `interaction`.
    #[must_use]
    pub fn of(interaction: &InteractionViewSummary) -> Self {
        if interaction.exchange_schema.as_deref() == Some(QUESTION_SCHEMA)
            && let Some(questions) = interaction.snapshot.as_ref().and_then(parse_questions)
            && !questions.is_empty()
        {
            return Self::Questions(questions);
        }
        Self::Generic {
            title: interaction
                .title
                .clone()
                .unwrap_or_else(|| interaction.kind.clone()),
            detail: interaction
                .snapshot
                .as_ref()
                .and_then(|value| serde_json::to_string_pretty(value).ok())
                .unwrap_or_default(),
        }
    }
}

fn parse_questions(payload: &Value) -> Option<Vec<Question>> {
    let questions = payload.get("questions")?.as_array()?;
    Some(
        questions
            .iter()
            .filter_map(|question| {
                let text = question.get("question")?.as_str()?.to_owned();
                let choices = question
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|options| {
                        options
                            .iter()
                            .filter_map(|option| {
                                let label = option.get("label")?.as_str()?.to_owned();
                                let value = option
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .map_or_else(|| label.clone(), str::to_owned);
                                Some(Choice {
                                    label,
                                    value,
                                    description: option
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Some(Question {
                    header: question
                        .get("header")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    text,
                    choices,
                    multiple: question.get("selection_mode").and_then(Value::as_str)
                        == Some("multiple"),
                    custom: question
                        .get("custom")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                })
            })
            .collect(),
    )
}

/// The user's answer in progress for one question prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The question being answered.
    pub question: usize,
    /// The highlighted choice.
    pub cursor: usize,
    /// Selected choices, per question.
    pub selected: Vec<BTreeSet<usize>>,
    /// Typed answers, per question.
    pub custom: Vec<Option<String>>,
}

impl Answer {
    /// A fresh answer to `questions`.
    #[must_use]
    pub fn new(questions: &[Question]) -> Self {
        Self {
            question: 0,
            cursor: 0,
            selected: vec![BTreeSet::new(); questions.len()],
            custom: vec![None; questions.len()],
        }
    }

    /// Select choice `index` of the current question (toggling it for multiple choice). An
    /// `index` without a choice is ignored.
    ///
    /// # Panics
    /// When the choice exists but this answer has no entry for the current question (it was
    /// made for fewer questions).
    pub fn choose(&mut self, questions: &[Question], index: usize) {
        let Some(question) = questions.get(self.question) else {
            return;
        };
        if index >= question.choices.len() {
            return;
        }
        self.cursor = index;
        let selected = &mut self.selected[self.question];
        if question.multiple {
            if !selected.remove(&index) {
                selected.insert(index);
            }
        } else {
            selected.clear();
            selected.insert(index);
        }
    }

    /// Whether every question has a choice or a typed answer.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.selected
            .iter()
            .zip(&self.custom)
            .all(|(selected, custom)| !selected.is_empty() || custom.is_some())
    }

    /// The question plugin's response payload for this answer.
    ///
    /// # Panics
    /// When this answer has fewer entries than there are `questions`.
    #[must_use]
    pub fn payload(&self, questions: &[Question]) -> Value {
        let answers: Vec<Value> = questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let selected: Vec<&str> = self.selected[index]
                    .iter()
                    .filter_map(|choice| question.choices.get(*choice))
                    .map(|choice| choice.value.as_str())
                    .collect();
                json!({
                    "question_index": index,
                    "selected": selected,
                    "custom": self.custom[index],
                })
            })
            .collect();
        json!({ "status": "answered", "questions": answers })
    }
}

/// The resolution sending a question prompt's answer.
///
/// # Panics
/// When `answer` has fewer entries than there are `questions`.
#[must_use]
pub fn answered(questions: &[Question], answer: &Answer) -> ToolExchangeResolution {
    ToolExchangeResolution::Responded {
        payload: answer.payload(questions),
    }
}

/// The resolution dismissing a question prompt.
#[must_use]
pub fn dismissed() -> ToolExchangeResolution {
    ToolExchangeResolution::Responded {
        payload: json!({ "status": "dismissed" }),
    }
}

/// The generic resolution of a typed answer: JSON when it parses, else a string.
#[must_use]
pub fn generic_response(text: &str) -> ToolExchangeResolution {
    ToolExchangeResolution::Responded {
        payload: serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())),
    }
}

/// The interaction adapter capability Atlas declares while resolving `interaction`.
///
/// With it the daemon routes the resolution to a consumer that supports its schema and version.
/// `None` when it lacks a schema, a schema version or a producer.
#[must_use]
pub fn adapter_for(
    interaction: &InteractionViewSummary,
) -> Option<PluginInteractionAdapterCapability> {
    let schema = interaction.exchange_schema.clone()?;
    let version = interaction.exchange_schema_version?;
    Some(PluginInteractionAdapterCapability {
        producer_id: interaction.producer_id.clone()?,
        exchange_schema: schema,
        min_schema_version: version,
        max_schema_version: version,
        platform_id: "atlas-terminal".to_owned(),
        priority: 0,
        interaction_kind: interaction.kind.clone(),
        tui_surface_kind: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn questions() -> Vec<Question> {
        let payload = json!({
            "questions": [{
                "header": "Pick",
                "question": "Which color?",
                "options": [{"label": "Red", "value": "red"}, {"label": "Blue"}],
                "control": "radio",
                "selection_mode": "single",
                "custom": true,
                "custom_mode": "exclusive",
                "required": true
            }],
            "submit_on_choice": false
        });
        parse_questions(&payload).expect("questions")
    }

    #[test]
    fn a_choice_answers_with_its_value_or_label() {
        let questions = questions();
        assert_eq!(questions[0].choices[1].value, "Blue");
        let mut answer = Answer::new(&questions);
        assert!(!answer.complete());
        answer.choose(&questions, 0);
        answer.choose(&questions, 1);
        assert!(answer.complete());
        assert_eq!(
            answer.payload(&questions),
            json!({"status": "answered", "questions": [
                {"question_index": 0, "selected": ["Blue"], "custom": null}
            ]})
        );
    }

    #[test]
    fn a_typed_answer_completes_a_question() {
        let questions = questions();
        let mut answer = Answer::new(&questions);
        answer.custom[0] = Some("green".to_owned());
        assert!(answer.complete());
        assert_eq!(
            answer.payload(&questions)["questions"][0]["custom"],
            "green"
        );
    }

    #[test]
    fn unknown_schemas_fall_back_to_generic_responses() {
        assert_eq!(
            generic_response("{\"ok\":true}"),
            ToolExchangeResolution::Responded {
                payload: json!({"ok": true})
            }
        );
        assert_eq!(
            generic_response("plain"),
            ToolExchangeResolution::Responded {
                payload: json!("plain")
            }
        );
    }
}
