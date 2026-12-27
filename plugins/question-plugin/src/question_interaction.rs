//! Renderer-neutral question interaction controller.

use std::collections::BTreeSet;

#[cfg(feature = "native")]
use bcode_plugin_sdk::interaction::PluginInteraction;
use bcode_tool::{
    InteractionControlId, InteractionInput, InteractionNavigation, InteractionOutput,
    InteractionValue,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    NormalizedQuestionRequest, QuestionAnswerPayload, QuestionCustomMode, QuestionSelectionMode,
};

/// Renderer-neutral question focus target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum QuestionFocusTarget {
    /// Focus one selectable option.
    Option {
        /// Question index.
        question_index: usize,
        /// Option index within the question.
        option_index: usize,
    },
    /// Focus a custom text answer.
    Custom {
        /// Question index.
        question_index: usize,
    },
    /// Focus submit.
    Submit,
    /// Focus cancel.
    Cancel,
}

impl QuestionFocusTarget {
    /// Return a stable control id for this focus target.
    #[must_use]
    pub fn control_id(self) -> InteractionControlId {
        match self {
            Self::Option {
                question_index,
                option_index,
            } => option_control_id(question_index, option_index),
            Self::Custom { question_index } => custom_control_id(question_index),
            Self::Submit => InteractionControlId::new("submit"),
            Self::Cancel => InteractionControlId::new("cancel"),
        }
    }
}

/// Renderer-neutral question snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionSnapshot {
    /// Whether the producer has already proposed completion; hosts commit resolution.
    #[serde(default)]
    pub closed: bool,
    /// Controller presentation revision.
    ///
    /// It only grows within one controller, but restoring a durable checkpoint starts it over, so
    /// different committed snapshots of a durable interaction can have the same revision.
    pub revision: u64,
    /// Revision that renderers remeasure on.
    ///
    /// It advances when an `Activate`, `Change` or `Submit` input has an effect, and starts over
    /// with `revision`.
    pub layout_revision: u64,
    /// Original normalized request.
    pub request: NormalizedQuestionRequest,
    /// Current answers in submitted-value form.
    pub answers: Vec<QuestionAnswerPayload>,
    /// Selected option indices for unambiguous renderer presentation.
    #[serde(default)]
    pub selected_option_indices: Vec<Vec<usize>>,
    /// Current validation error, from a refused submission or an oversized custom answer.
    ///
    /// An oversized answer does not block submission, which then uses the last accepted text.
    #[serde(default)]
    pub validation_error: Option<String>,
    /// Current focus target.
    pub focus: QuestionFocusTarget,
    /// Current focused control id.
    pub focused_control_id: InteractionControlId,
    /// Question the validation error is about: the first unanswered required one at a refused
    /// submission, or one given a custom answer over the size limit.
    pub invalid_question_index: Option<usize>,
}

/// Renderer-neutral question controller.
#[derive(Debug, Serialize, Deserialize)]
pub struct QuestionInteractionController {
    request: NormalizedQuestionRequest,
    revision: u64,
    layout_revision: u64,
    #[serde(default)]
    closed: bool,
    answers: Vec<QuestionAnswerPayload>,
    selected_option_indices: Vec<BTreeSet<usize>>,
    focus: QuestionFocusTarget,
    invalid_question_index: Option<usize>,
    validation_error: Option<String>,
}

/// Invalid producer snapshot. Interaction ownership and freshness are checked by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuestionSnapshotError;
impl std::fmt::Display for QuestionSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid question snapshot")
    }
}
impl std::error::Error for QuestionSnapshotError {}

impl QuestionInteractionController {
    /// Reconstruct a controller from an exact producer checkpoint without replaying inputs.
    /// The caller must first verify interaction identity, canonical freshness and resolution.
    /// Reuse the presentation for the same identity to preserve editor history/selection.
    ///
    /// # Errors
    /// Rejects malformed requests, answers, selection identities, focus or revisions.
    pub fn from_snapshot(snapshot: QuestionSnapshot) -> Result<Self, QuestionSnapshotError> {
        let request = super::parse_question_request(
            serde_json::to_value(&snapshot.request).map_err(|_| QuestionSnapshotError)?,
        )
        .map_err(|_| QuestionSnapshotError)?;
        if request != snapshot.request
            || snapshot.layout_revision > snapshot.revision
            || snapshot.focused_control_id != snapshot.focus.control_id()
            || snapshot
                .invalid_question_index
                .is_some_and(|index| index >= request.questions.len())
            || snapshot
                .validation_error
                .as_ref()
                .is_some_and(|error| error.len() > super::MAX_QUESTION_TEXT_BYTES)
        {
            return Err(QuestionSnapshotError);
        }
        let selected_option_indices: Vec<BTreeSet<usize>> = snapshot
            .selected_option_indices
            .iter()
            .map(|indices| indices.iter().copied().collect())
            .collect();
        if selected_option_indices
            .iter()
            .zip(&snapshot.selected_option_indices)
            .any(|(unique, indices)| unique.len() != indices.len())
        {
            return Err(QuestionSnapshotError);
        }
        let controller = Self {
            request,
            revision: snapshot.revision,
            layout_revision: snapshot.layout_revision,
            closed: snapshot.closed,
            answers: snapshot.answers,
            selected_option_indices,
            focus: snapshot.focus,
            invalid_question_index: snapshot.invalid_question_index,
            validation_error: snapshot.validation_error,
        };
        controller
            .validate_ephemeral_state()
            .map_err(|()| QuestionSnapshotError)?;
        for (index, question) in controller.request.questions.iter().enumerate() {
            let answer = &controller.answers[index];
            let selected = &controller.selected_option_indices[index];
            let values: BTreeSet<_> = selected
                .iter()
                .map(|option_index| {
                    let option = &question.options[*option_index];
                    option.value.as_ref().unwrap_or(&option.label)
                })
                .collect();
            if (question.selection_mode == QuestionSelectionMode::Single && selected.len() > 1)
                || answer.selected.iter().collect::<BTreeSet<_>>() != values
                || answer.selected.len() != values.len()
                || (answer.custom.is_some() && !question.custom && !question.options.is_empty())
                || (question.custom_mode == QuestionCustomMode::Exclusive
                    && !selected.is_empty()
                    && answer
                        .custom
                        .as_deref()
                        .is_some_and(|text| !text.is_empty()))
            {
                return Err(QuestionSnapshotError);
            }
        }
        Ok(controller)
    }

    /// Create a question interaction controller.
    #[must_use]
    pub fn new(request: NormalizedQuestionRequest) -> Self {
        let answers = request
            .questions
            .iter()
            .enumerate()
            .map(|(question_index, _)| QuestionAnswerPayload {
                question_index,
                selected: Vec::new(),
                custom: None,
            })
            .collect();
        let selected_option_indices = request.questions.iter().map(|_| BTreeSet::new()).collect();
        let focus = first_focus_target(&request);
        Self {
            request,
            revision: 0,
            layout_revision: 0,
            closed: false,
            answers,
            selected_option_indices,
            focus,
            invalid_question_index: None,
            validation_error: None,
        }
    }

    /// Export only semantic answers. Focus, validation prose and layout revisions
    /// deliberately do not belong to the durable producer representation.
    #[cfg(any(feature = "native", feature = "presentation"))]
    pub(super) fn durable_answers(
        &self,
    ) -> (
        NormalizedQuestionRequest,
        Vec<super::question_controller::QuestionCheckpointAnswerV1>,
    ) {
        let answers = self
            .answers
            .iter()
            .zip(&self.selected_option_indices)
            .map(
                |(answer, indices)| super::question_controller::QuestionCheckpointAnswerV1 {
                    selected_option_indices: indices.iter().copied().collect(),
                    selected: answer.selected.clone(),
                    custom: answer.custom.clone(),
                },
            )
            .collect();
        (self.request.clone(), answers)
    }

    /// Restore semantic answers with deterministic first-control focus. The caller
    /// validates terminal outcome separately; no ephemeral state is deserialized.
    #[cfg(any(feature = "native", feature = "presentation"))]
    pub(super) fn restore_durable_answers(
        request: NormalizedQuestionRequest,
        answers: &[super::question_controller::QuestionCheckpointAnswerV1],
    ) -> Result<Self, ()> {
        if request.questions.len() != answers.len() {
            return Err(());
        }
        let mut controller = Self::new(request);
        for (index, answer) in answers.iter().enumerate() {
            let question = &controller.request.questions[index];
            let indices: BTreeSet<_> = answer.selected_option_indices.iter().copied().collect();
            if indices.len() != answer.selected_option_indices.len()
                || indices.iter().any(|i| *i >= question.options.len())
                || (question.selection_mode == QuestionSelectionMode::Single && indices.len() > 1)
                || answer.custom.as_ref().is_some_and(|text| {
                    !question.custom && !question.options.is_empty()
                        || text.len() > super::MAX_CUSTOM_ANSWER_BYTES
                })
                || (question.custom_mode == QuestionCustomMode::Exclusive
                    && answer.custom.as_ref().is_some_and(|text| !text.is_empty())
                    && !indices.is_empty())
            {
                return Err(());
            }
            let expected: BTreeSet<_> = indices
                .iter()
                .map(|i| {
                    let option = &question.options[*i];
                    option.value.clone().unwrap_or_else(|| option.label.clone())
                })
                .collect();
            let selected: BTreeSet<_> = answer.selected.iter().cloned().collect();
            if selected != expected || selected.len() != answer.selected.len() {
                return Err(());
            }
            controller.answers[index]
                .selected
                .clone_from(&answer.selected);
            controller.answers[index].custom.clone_from(&answer.custom);
            controller.selected_option_indices[index] = indices;
        }
        controller.validate_ephemeral_state()?;
        Ok(controller)
    }

    /// Validate reconstructed state before applying semantic input. State is ephemeral,
    /// but serialized service input must not permit malformed vector/index combinations.
    pub(super) fn validate_ephemeral_state(&self) -> Result<(), ()> {
        if self.request.questions.is_empty()
            || self.request.questions.len() > super::MAX_QUESTIONS
            || self.answers.len() != self.request.questions.len()
            || self.selected_option_indices.len() != self.request.questions.len()
            || focus_target_index(&self.request, self.focus).is_none()
        {
            return Err(());
        }
        for (index, question) in self.request.questions.iter().enumerate() {
            if question.options.len() > super::MAX_OPTIONS_PER_QUESTION
                || question.text.len() > super::MAX_QUESTION_TEXT_BYTES
                || self.answers[index].question_index != index
                || self.selected_option_indices[index]
                    .iter()
                    .any(|selected| *selected >= question.options.len())
                || self.answers[index]
                    .custom
                    .as_ref()
                    .is_some_and(|text| text.len() > super::MAX_CUSTOM_ANSWER_BYTES)
            {
                return Err(());
            }
        }
        Ok(())
    }

    fn navigate(&mut self, direction: InteractionNavigation) {
        let count = focus_target_count(&self.request);
        if count == 0 {
            self.focus = QuestionFocusTarget::Submit;
            return;
        }
        let index = focus_target_index(&self.request, self.focus).unwrap_or(0);
        let next = match direction {
            InteractionNavigation::Next => (index + 1) % count,
            InteractionNavigation::Previous => (index + count - 1) % count,
        };
        self.focus = focus_target_at(&self.request, next).unwrap_or(QuestionFocusTarget::Submit);
    }

    fn focus_control(&mut self, control_id: &InteractionControlId) -> InteractionOutput {
        let Some(target) = parse_focus_target(control_id.as_str()) else {
            return InteractionOutput::None;
        };
        if focus_target_index(&self.request, target).is_none() {
            return InteractionOutput::None;
        }
        self.focus = target;
        InteractionOutput::Redraw
    }

    fn activate_control(&mut self, control_id: &InteractionControlId) -> InteractionOutput {
        match control_id.as_str() {
            "submit" => self.submit(),
            "cancel" => dismissed(),
            value => {
                let Some(target) = parse_focus_target(value) else {
                    return InteractionOutput::None;
                };
                if focus_target_index(&self.request, target).is_none() {
                    return InteractionOutput::None;
                }
                self.focus = target;
                match target {
                    QuestionFocusTarget::Option {
                        question_index,
                        option_index,
                    } => {
                        self.toggle_option(question_index, option_index);
                        self.invalid_question_index = None;
                        self.validation_error = None;
                        if self.submits_on_choice() {
                            return self.submit();
                        }
                    }
                    QuestionFocusTarget::Custom { .. }
                    | QuestionFocusTarget::Submit
                    | QuestionFocusTarget::Cancel => {}
                }
                InteractionOutput::Redraw
            }
        }
    }

    /// Whether choosing an option answers the request at once: requested, and the request is
    /// one single-choice question.
    fn submits_on_choice(&self) -> bool {
        self.request.submit_on_choice
            && matches!(
                self.request.questions.as_slice(),
                [question] if question.selection_mode == QuestionSelectionMode::Single
            )
    }

    fn change_control(
        &mut self,
        control_id: &InteractionControlId,
        value: &InteractionValue,
    ) -> InteractionOutput {
        let Some(question_index) = parse_custom_control_id(control_id.as_str()) else {
            return InteractionOutput::None;
        };
        let Some(text) = value.as_str() else {
            return InteractionOutput::None;
        };
        if !self
            .request
            .questions
            .get(question_index)
            .is_some_and(|question| question.custom || question.options.is_empty())
        {
            return InteractionOutput::None;
        }
        self.focus = QuestionFocusTarget::Custom { question_index };
        self.set_custom(question_index, text.to_owned());
        InteractionOutput::Redraw
    }

    fn toggle_option(&mut self, question_index: usize, option_index: usize) {
        let Some(question) = self.request.questions.get(question_index) else {
            return;
        };
        let Some(option) = question.options.get(option_index) else {
            return;
        };
        let Some(answer) = self.answers.get_mut(question_index) else {
            return;
        };
        let Some(selected_option_indices) = self.selected_option_indices.get_mut(question_index)
        else {
            return;
        };
        let value = option.value.clone().unwrap_or_else(|| option.label.clone());
        if question.selection_mode == QuestionSelectionMode::Multiple {
            if selected_option_indices.remove(&option_index) {
                if !selected_option_indices.iter().any(|selected_index| {
                    question.options[*selected_index]
                        .value
                        .as_ref()
                        .unwrap_or(&question.options[*selected_index].label)
                        == &value
                }) {
                    answer.selected.retain(|selected| selected != &value);
                }
            } else {
                selected_option_indices.insert(option_index);
                if !answer.selected.contains(&value) {
                    answer.selected.push(value);
                }
            }
        } else {
            selected_option_indices.clear();
            selected_option_indices.insert(option_index);
            answer.selected = vec![value];
        }
        if question.custom_mode == QuestionCustomMode::Exclusive {
            answer.custom = None;
        }
    }

    fn set_custom(&mut self, question_index: usize, text: String) {
        let Some(question) = self.request.questions.get(question_index) else {
            return;
        };
        if text.len() > super::MAX_CUSTOM_ANSWER_BYTES {
            self.invalid_question_index = Some(question_index);
            self.validation_error = Some(format!(
                "Custom answer exceeds the {} byte limit.",
                super::MAX_CUSTOM_ANSWER_BYTES
            ));
            return;
        }
        let Some(answer) = self.answers.get_mut(question_index) else {
            return;
        };
        answer.custom = (!text.is_empty()).then_some(text);
        self.invalid_question_index = None;
        self.validation_error = None;
        if question.custom_mode == QuestionCustomMode::Exclusive {
            answer.selected.clear();
            if let Some(selected_option_indices) =
                self.selected_option_indices.get_mut(question_index)
            {
                selected_option_indices.clear();
            }
        }
    }

    fn first_invalid_required_question(&self) -> Option<usize> {
        self.request
            .questions
            .iter()
            .zip(&self.answers)
            .position(|(question, answer)| question.required && !answer_is_meaningful(answer))
    }

    fn submit(&mut self) -> InteractionOutput {
        if let Some(question_index) = self.first_invalid_required_question() {
            self.invalid_question_index = Some(question_index);
            self.validation_error = Some(format!(
                "Please answer required question {} before submitting.",
                question_index.saturating_add(1)
            ));
            self.focus = first_question_focus_target(&self.request, question_index)
                .unwrap_or(QuestionFocusTarget::Submit);
            return InteractionOutput::Redraw;
        }
        self.invalid_question_index = None;
        self.validation_error = None;
        let answers = self
            .answers
            .iter()
            .filter(|answer| answer_is_meaningful(answer))
            .cloned()
            .collect::<Vec<_>>();
        InteractionOutput::Submitted {
            payload: json!({
                "status": "answered",
                "questions": answers,
            }),
        }
    }

    /// Read the current portable presentation snapshot.
    #[must_use]
    pub fn snapshot(&self) -> QuestionSnapshot {
        QuestionSnapshot {
            closed: self.closed,
            revision: self.revision,
            layout_revision: self.layout_revision,
            request: self.request.clone(),
            answers: self.answers.clone(),
            selected_option_indices: self
                .selected_option_indices
                .iter()
                .map(|selected| selected.iter().copied().collect())
                .collect(),
            validation_error: self.validation_error.clone(),
            focus: self.focus,
            focused_control_id: self.focus.control_id(),
            invalid_question_index: self.invalid_question_index,
        }
    }

    /// Apply input only when it was translated from the current snapshot.
    /// Stale input and input after a producer completion proposal are ignored.
    /// The host still owns committing the authoritative exchange resolution.
    ///
    /// # Panics
    /// As [`Self::handle_input`].
    pub fn handle_input_at_revision(
        &mut self,
        revision: u64,
        input: InteractionInput,
    ) -> InteractionOutput {
        if revision != self.revision {
            return InteractionOutput::None;
        }
        self.handle_input(input)
    }

    /// Close the form because its original invocation was cancelled. Unlike a person's
    /// dismissal (`InteractionInput::Cancel`), this is not an answer: the output is
    /// `Cancelled`. A closed form is left as it is.
    #[cfg(any(feature = "native", feature = "presentation"))]
    pub(super) const fn cancel_invocation(&mut self) -> InteractionOutput {
        if self.closed {
            return InteractionOutput::None;
        }
        self.closed = true;
        self.revision = self.revision.saturating_add(1);
        InteractionOutput::Cancelled
    }

    /// Apply one producer-owned semantic transition.
    ///
    /// Dismissing the form yields `Submitted` with a
    /// [`Dismissed`](crate::QuestionResolutionPayload::Dismissed) payload, not `Cancelled`.
    ///
    /// # Panics
    /// Deserializing a controller does not validate it: deselecting an option of a multiple
    /// choice question can panic if the state holds out-of-range selected option indices.
    pub fn handle_input(&mut self, input: InteractionInput) -> InteractionOutput {
        if self.closed {
            return InteractionOutput::None;
        }
        // Each of these can add or clear an error row or change a custom answer's height.
        let layout_may_change = matches!(
            input,
            InteractionInput::Activate { .. }
                | InteractionInput::Change { .. }
                | InteractionInput::Submit
        );
        let output = match input {
            InteractionInput::Activate { control_id } => self.activate_control(&control_id),
            InteractionInput::Change { control_id, value } => {
                self.change_control(&control_id, &value)
            }
            InteractionInput::Focus { control_id } => self.focus_control(&control_id),
            InteractionInput::Blur { .. } | InteractionInput::Tick => InteractionOutput::None,
            InteractionInput::Navigate { direction } => {
                self.navigate(direction);
                InteractionOutput::Redraw
            }
            InteractionInput::Submit => self.submit(),
            InteractionInput::Cancel => dismissed(),
        };
        if matches!(
            output,
            InteractionOutput::Submitted { .. } | InteractionOutput::Cancelled
        ) {
            self.closed = true;
        }
        if !matches!(output, InteractionOutput::None) {
            self.revision = self.revision.saturating_add(1);
            if layout_may_change {
                self.layout_revision = self.layout_revision.saturating_add(1);
            }
        }
        output
    }
}

fn answer_is_meaningful(answer: &QuestionAnswerPayload) -> bool {
    !answer.selected.is_empty()
        || answer
            .custom
            .as_deref()
            .is_some_and(|custom| !custom.trim().is_empty())
}

fn focus_target_count(request: &NormalizedQuestionRequest) -> usize {
    request
        .questions
        .iter()
        .map(|question| {
            question
                .options
                .len()
                .saturating_add(usize::from(question.custom || question.options.is_empty()))
        })
        .sum::<usize>()
        .saturating_add(2)
}

fn focus_target_at(
    request: &NormalizedQuestionRequest,
    mut index: usize,
) -> Option<QuestionFocusTarget> {
    for (question_index, question) in request.questions.iter().enumerate() {
        if index < question.options.len() {
            return Some(QuestionFocusTarget::Option {
                question_index,
                option_index: index,
            });
        }
        index = index.saturating_sub(question.options.len());
        if question.custom || question.options.is_empty() {
            if index == 0 {
                return Some(QuestionFocusTarget::Custom { question_index });
            }
            index = index.saturating_sub(1);
        }
    }
    match index {
        0 => Some(QuestionFocusTarget::Submit),
        1 => Some(QuestionFocusTarget::Cancel),
        _ => None,
    }
}

fn focus_target_index(
    request: &NormalizedQuestionRequest,
    target: QuestionFocusTarget,
) -> Option<usize> {
    let mut index = 0_usize;
    for (question_index, question) in request.questions.iter().enumerate() {
        if let QuestionFocusTarget::Option {
            question_index: target_question,
            option_index,
        } = target
            && target_question == question_index
            && option_index < question.options.len()
        {
            return Some(index.saturating_add(option_index));
        }
        index = index.saturating_add(question.options.len());
        if question.custom || question.options.is_empty() {
            if target == (QuestionFocusTarget::Custom { question_index }) {
                return Some(index);
            }
            index = index.saturating_add(1);
        }
    }
    match target {
        QuestionFocusTarget::Submit => Some(index),
        QuestionFocusTarget::Cancel => Some(index.saturating_add(1)),
        QuestionFocusTarget::Option { .. } | QuestionFocusTarget::Custom { .. } => None,
    }
}

fn first_focus_target(request: &NormalizedQuestionRequest) -> QuestionFocusTarget {
    focus_target_at(request, 0).unwrap_or(QuestionFocusTarget::Submit)
}

fn first_question_focus_target(
    request: &NormalizedQuestionRequest,
    question_index: usize,
) -> Option<QuestionFocusTarget> {
    let question = request.questions.get(question_index)?;
    if question.options.is_empty() {
        (question.custom || question.options.is_empty())
            .then_some(QuestionFocusTarget::Custom { question_index })
    } else {
        Some(QuestionFocusTarget::Option {
            question_index,
            option_index: 0,
        })
    }
}

fn dismissed() -> InteractionOutput {
    InteractionOutput::Submitted {
        payload: json!({"status": "dismissed"}),
    }
}

#[cfg(feature = "native")]
impl PluginInteraction for QuestionInteractionController {
    const KIND: &'static str = super::QUESTION_INTERACTION_KIND;

    type Request = NormalizedQuestionRequest;
    type Snapshot = QuestionSnapshot;

    fn new(request: Self::Request) -> Self {
        Self::new(request)
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.snapshot()
    }

    fn handle_input(&mut self, input: InteractionInput) -> InteractionOutput {
        self.handle_input(input)
    }

    fn restore_snapshot(snapshot: serde_json::Value) -> Option<Self> {
        Self::from_snapshot(serde_json::from_value(snapshot).ok()?).ok()
    }

    fn focused_control(snapshot: &Self::Snapshot) -> Option<InteractionControlId> {
        Some(snapshot.focused_control_id.clone())
    }
}

/// Return a stable question option control id.
#[must_use]
pub fn option_control_id(question_index: usize, option_index: usize) -> InteractionControlId {
    InteractionControlId::new(format!("question-{question_index}.option-{option_index}"))
}

/// Return a stable custom answer control id.
#[must_use]
pub fn custom_control_id(question_index: usize) -> InteractionControlId {
    InteractionControlId::new(format!("question-{question_index}.custom"))
}

fn parse_focus_target(value: &str) -> Option<QuestionFocusTarget> {
    match value {
        "submit" => Some(QuestionFocusTarget::Submit),
        "cancel" => Some(QuestionFocusTarget::Cancel),
        _ => parse_option_control_id(value)
            .map(
                |(question_index, option_index)| QuestionFocusTarget::Option {
                    question_index,
                    option_index,
                },
            )
            .or_else(|| {
                parse_custom_control_id(value)
                    .map(|question_index| QuestionFocusTarget::Custom { question_index })
            }),
    }
}

fn parse_option_control_id(value: &str) -> Option<(usize, usize)> {
    let (question, option) = value.strip_prefix("question-")?.split_once(".option-")?;
    Some((question.parse().ok()?, option.parse().ok()?))
}

fn parse_custom_control_id(value: &str) -> Option<usize> {
    value
        .strip_prefix("question-")?
        .strip_suffix(".custom")?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use bcode_tool::{InteractionInput, InteractionOutput};

    use super::*;
    use crate::{Question, QuestionControl, QuestionCustomMode, QuestionOption};

    fn question(
        options: &[(&str, &str)],
        selection_mode: QuestionSelectionMode,
        custom: bool,
        custom_mode: QuestionCustomMode,
        required: bool,
    ) -> Question {
        Question {
            header: None,
            text: "Proceed?".to_owned(),
            options: options
                .iter()
                .map(|(label, value)| QuestionOption {
                    label: (*label).to_owned(),
                    value: Some((*value).to_owned()),
                    description: None,
                })
                .collect(),
            control: if selection_mode == QuestionSelectionMode::Multiple {
                QuestionControl::Checkbox
            } else {
                QuestionControl::Radio
            },
            selection_mode,
            custom,
            custom_mode,
            required,
        }
    }

    fn question_with_labels(labels: &[&str], selection_mode: QuestionSelectionMode) -> Question {
        let mut question = question(
            &[],
            selection_mode,
            false,
            QuestionCustomMode::Additional,
            false,
        );
        question.options = labels
            .iter()
            .map(|label| QuestionOption {
                label: (*label).to_owned(),
                value: None,
                description: None,
            })
            .collect();
        question
    }

    fn request(question: Question) -> NormalizedQuestionRequest {
        NormalizedQuestionRequest {
            questions: vec![question],
            submit_on_choice: false,
        }
    }

    #[test]
    fn initially_focuses_first_option_and_navigates_each_control() {
        let controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes"), ("No", "no")],
            QuestionSelectionMode::Single,
            true,
            QuestionCustomMode::Additional,
            false,
        )));
        assert_eq!(
            controller.snapshot().focus,
            QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 0,
            }
        );

        let mut controller = controller;
        controller.handle_input(InteractionInput::Navigate {
            direction: InteractionNavigation::Next,
        });
        assert_eq!(
            controller.snapshot().focus,
            QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 1,
            }
        );
        controller.handle_input(InteractionInput::Navigate {
            direction: InteractionNavigation::Previous,
        });
        assert_eq!(
            controller.snapshot().focus,
            QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 0,
            }
        );
    }

    #[test]
    fn focus_indexing_round_trips_without_materializing_target_lists() {
        let request = NormalizedQuestionRequest {
            questions: vec![
                question(
                    &[("One", "one"), ("Two", "two")],
                    QuestionSelectionMode::Single,
                    true,
                    QuestionCustomMode::Additional,
                    false,
                ),
                question(
                    &[],
                    QuestionSelectionMode::Single,
                    true,
                    QuestionCustomMode::Additional,
                    false,
                ),
            ],
            submit_on_choice: false,
        };
        let count = focus_target_count(&request);
        assert_eq!(count, 6);
        for index in 0..count {
            let target = focus_target_at(&request, index).expect("target");
            assert_eq!(focus_target_index(&request, target), Some(index));
        }
        assert_eq!(focus_target_at(&request, count), None);
    }

    #[test]
    fn cancel_submits_plugin_owned_dismissed_response() {
        let request = request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            false,
            QuestionCustomMode::Additional,
            false,
        ));
        let mut controller = QuestionInteractionController::new(request.clone());
        assert_eq!(
            controller.handle_input(InteractionInput::Cancel),
            InteractionOutput::Submitted {
                payload: json!({"status": "dismissed"}),
            }
        );
        // Exercise the equivalent control activation on an independently open form.
        let mut controller = QuestionInteractionController::new(request);
        assert_eq!(
            controller.handle_input(InteractionInput::Activate {
                control_id: InteractionControlId::new("cancel"),
            }),
            InteractionOutput::Submitted {
                payload: json!({"status": "dismissed"}),
            }
        );
    }

    #[test]
    fn string_only_single_selection_submits_the_option_label() {
        let mut controller = QuestionInteractionController::new(request(question_with_labels(
            &["Use SQLite", "Use Postgres"],
            QuestionSelectionMode::Single,
        )));
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 1),
        });

        let InteractionOutput::Submitted { payload } =
            controller.handle_input(InteractionInput::Submit)
        else {
            panic!("expected submitted output");
        };
        assert_eq!(payload["questions"][0]["selected"], json!(["Use Postgres"]));
    }

    #[test]
    fn a_form_restored_from_its_snapshot_still_submits_on_choice() {
        let request = crate::parse_question_request(json!({
            "submit_on_choice": true,
            "questions": [{"question": "Proceed?", "options": ["Yes", "No"]}],
        }))
        .expect("request");
        let snapshot = QuestionInteractionController::new(request).snapshot();
        let mut restored = QuestionInteractionController::from_snapshot(snapshot).expect("form");
        assert!(matches!(
            restored.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, 0),
            }),
            InteractionOutput::Submitted { .. }
        ));
    }

    #[test]
    fn choosing_submits_only_when_requested_for_one_single_choice_question() {
        let mut eager = request(question_with_labels(
            &["Use SQLite", "Use Postgres"],
            QuestionSelectionMode::Single,
        ));
        eager.submit_on_choice = true;
        let mut controller = QuestionInteractionController::new(eager);
        let InteractionOutput::Submitted { payload } =
            controller.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, 1),
            })
        else {
            panic!("choosing an option submits it");
        };
        assert_eq!(payload["questions"][0]["selected"], json!(["Use Postgres"]));

        let mut ordinary = QuestionInteractionController::new(request(question_with_labels(
            &["Use SQLite", "Use Postgres"],
            QuestionSelectionMode::Single,
        )));
        assert_eq!(
            ordinary.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, 1),
            }),
            InteractionOutput::Redraw
        );

        let mut multiple = request(question_with_labels(
            &["Tests", "Docs"],
            QuestionSelectionMode::Multiple,
        ));
        multiple.submit_on_choice = true;
        let mut multiple = QuestionInteractionController::new(multiple);
        assert_eq!(
            multiple.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, 0),
            }),
            InteractionOutput::Redraw
        );
    }

    #[test]
    fn string_only_multiple_selection_submits_each_option_label() {
        let mut controller = QuestionInteractionController::new(request(question_with_labels(
            &["Tests", "Documentation", "Release notes"],
            QuestionSelectionMode::Multiple,
        )));
        for option_index in [0, 2] {
            controller.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, option_index),
            });
        }

        let InteractionOutput::Submitted { payload } =
            controller.handle_input(InteractionInput::Submit)
        else {
            panic!("expected submitted output");
        };
        assert_eq!(
            payload["questions"][0]["selected"],
            json!(["Tests", "Release notes"])
        );
    }

    #[test]
    fn duplicate_option_values_keep_each_checkbox_identity() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("First", "same"), ("Second", "same")],
            QuestionSelectionMode::Multiple,
            false,
            QuestionCustomMode::Additional,
            false,
        )));
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 1),
        });
        let snapshot = controller.snapshot();
        assert_eq!(snapshot.selected_option_indices[0], [0, 1]);
        assert_eq!(snapshot.answers[0].selected, ["same"]);

        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        let snapshot = controller.snapshot();
        assert_eq!(snapshot.selected_option_indices[0], [1]);
        assert_eq!(snapshot.answers[0].selected, ["same"]);
    }

    #[test]
    fn single_selection_replaces_previous_option() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes"), ("No", "no")],
            QuestionSelectionMode::Single,
            false,
            QuestionCustomMode::Additional,
            false,
        )));
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 1),
        });
        assert_eq!(controller.snapshot().answers[0].selected, ["no"]);
        assert_eq!(
            controller.snapshot().focus,
            QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 1,
            }
        );
    }

    #[test]
    fn multiple_selection_toggles_each_option() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("One", "one"), ("Two", "two")],
            QuestionSelectionMode::Multiple,
            false,
            QuestionCustomMode::Additional,
            false,
        )));
        for option_index in [0, 1, 0] {
            controller.handle_input(InteractionInput::Activate {
                control_id: option_control_id(0, option_index),
            });
        }
        assert_eq!(controller.snapshot().answers[0].selected, ["two"]);
    }

    #[test]
    fn exclusive_custom_and_option_answers_clear_each_other() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            true,
            QuestionCustomMode::Exclusive,
            false,
        )));
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        controller.handle_input(InteractionInput::Change {
            control_id: custom_control_id(0),
            value: InteractionValue::String("something else".to_owned()),
        });
        assert_eq!(
            controller.snapshot().answers[0].selected,
            [] as [std::string::String; 0]
        );
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        assert_eq!(controller.snapshot().answers[0].custom, None);
    }

    #[test]
    fn oversized_custom_answer_is_rejected_without_replacing_valid_state() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[],
            QuestionSelectionMode::Single,
            true,
            QuestionCustomMode::Additional,
            true,
        )));
        controller.handle_input(InteractionInput::Change {
            control_id: custom_control_id(0),
            value: InteractionValue::String("valid".to_owned()),
        });
        controller.handle_input(InteractionInput::Change {
            control_id: custom_control_id(0),
            value: InteractionValue::String("x".repeat(crate::MAX_CUSTOM_ANSWER_BYTES + 1)),
        });

        let snapshot = controller.snapshot();
        assert_eq!(snapshot.answers[0].custom.as_deref(), Some("valid"));
        assert!(
            snapshot
                .validation_error
                .as_deref()
                .is_some_and(|error| error.contains("byte limit"))
        );
    }

    #[test]
    fn required_validation_keeps_surface_open_and_focuses_question() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            false,
            QuestionCustomMode::Additional,
            true,
        )));
        assert_eq!(
            controller.handle_input(InteractionInput::Submit),
            InteractionOutput::Redraw
        );
        let snapshot = controller.snapshot();
        assert_eq!(snapshot.invalid_question_index, Some(0));
        assert_eq!(
            snapshot.focus,
            QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 0,
            }
        );
    }

    #[test]
    fn optional_unanswered_questions_are_omitted_from_submission() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            false,
            QuestionCustomMode::Additional,
            false,
        )));
        let InteractionOutput::Submitted { payload } =
            controller.handle_input(InteractionInput::Submit)
        else {
            panic!("expected submitted output");
        };
        assert_eq!(payload["questions"], json!([]));
    }

    #[test]
    fn text_only_question_starts_on_custom_and_submits_text() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[],
            QuestionSelectionMode::Single,
            true,
            QuestionCustomMode::Additional,
            true,
        )));
        assert_eq!(
            controller.snapshot().focus,
            QuestionFocusTarget::Custom { question_index: 0 }
        );
        controller.handle_input(InteractionInput::Change {
            control_id: custom_control_id(0),
            value: InteractionValue::String("because".to_owned()),
        });
        let InteractionOutput::Submitted { payload } =
            controller.handle_input(InteractionInput::Submit)
        else {
            panic!("expected submitted output");
        };
        assert_eq!(payload["questions"][0]["custom"], "because");
    }

    #[test]
    fn additional_custom_answer_preserves_selected_options() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            true,
            QuestionCustomMode::Additional,
            false,
        )));
        controller.handle_input(InteractionInput::Activate {
            control_id: option_control_id(0, 0),
        });
        controller.handle_input(InteractionInput::Change {
            control_id: custom_control_id(0),
            value: InteractionValue::String("with caveats".to_owned()),
        });
        let snapshot = controller.snapshot();
        assert_eq!(snapshot.answers[0].selected, ["yes"]);
        assert_eq!(snapshot.answers[0].custom.as_deref(), Some("with caveats"));
    }

    #[test]
    fn malformed_and_out_of_range_control_ids_are_ignored() {
        let mut controller = QuestionInteractionController::new(request(question(
            &[("Yes", "yes")],
            QuestionSelectionMode::Single,
            false,
            QuestionCustomMode::Additional,
            false,
        )));
        for control_id in [
            "question",
            "question-0",
            "question-0.option-x",
            "question-0.option-9",
            "question-9.custom",
        ] {
            assert_eq!(
                controller.handle_input(InteractionInput::Activate {
                    control_id: InteractionControlId::new(control_id),
                }),
                InteractionOutput::None
            );
        }
        assert_eq!(
            controller.snapshot().answers[0].selected,
            [] as [std::string::String; 0]
        );
    }
}
