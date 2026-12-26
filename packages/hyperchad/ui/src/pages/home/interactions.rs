//! Interactive-tool presentation.

use super::theme::{accent, color, radius, space, surface, typeface};
use crate::context::{PresentationAction, PresentationContext};
use bcode_session_view_models::{InteractionViewSummary, SessionViewSnapshot};
use hyperchad::template::{Containers, container};
use serde::Deserialize;

use super::adapters::json_panel;
use super::components::{StatusTone, interaction_card};
use super::semantic_dom_id;

#[derive(Debug, Deserialize)]
struct QuestionSnapshot {
    request: QuestionRequest,
    validation_error: Option<String>,
    answers: Vec<QuestionAnswer>,
    #[serde(default)]
    selected_option_indices: Vec<Vec<usize>>,
}

#[derive(Debug, Deserialize)]
struct QuestionRequest {
    questions: Vec<Question>,
}

#[derive(Debug, Deserialize)]
struct Question {
    header: Option<String>,
    #[serde(rename = "question")]
    text: String,
    options: Vec<QuestionOption>,
    control: QuestionControl,
    selection_mode: QuestionSelectionMode,
    custom: bool,
    custom_mode: QuestionCustomMode,
    required: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QuestionControl {
    Radio,
    Checkbox,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QuestionSelectionMode {
    Single,
    Multiple,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QuestionCustomMode {
    Exclusive,
    Additional,
}

#[derive(Debug, Deserialize)]
struct QuestionOption {
    label: String,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QuestionAnswer {
    question_index: usize,
    custom: Option<String>,
}

/// The kind of the interactions that show questions with their options.
pub(super) const QUESTION_KIND: &str = "bcode.question";

fn question_snapshot(interaction: &InteractionViewSummary) -> Option<QuestionSnapshot> {
    serde_json::from_value(interaction.snapshot.clone()?).ok()
}

fn custom_answer(snapshot: &QuestionSnapshot, question_index: usize) -> Option<&str> {
    snapshot
        .answers
        .iter()
        .find(|answer| answer.question_index == question_index)
        .and_then(|answer| answer.custom.as_deref())
}

/// Whether the user can answer `interaction`, which is a question.
fn is_open_question(interaction: &InteractionViewSummary) -> bool {
    interaction.kind == QUESTION_KIND
        && matches!(
            effective_interaction_state(interaction),
            bcode_session_view_models::InteractionViewState::Pending
                | bcode_session_view_models::InteractionViewState::ValidationError
        )
}

/// Render the parts of every open question that an answer to it changes: what is wrong, and which
/// options are chosen.
///
/// Each replaces its counterpart in a page, so that the fields which people type in stay.
#[must_use]
pub fn question_updates(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    let mut updates = Vec::new();
    let Some(session_id) = snapshot.session_id else {
        return updates;
    };
    for interaction in snapshot
        .interactions
        .iter()
        .filter(|it| is_open_question(it))
    {
        let Some(question) = question_snapshot(interaction) else {
            continue;
        };
        updates.extend(question_error(&question, interaction));
        for (question_index, asked) in question.request.questions.iter().enumerate() {
            for (option_index, option) in asked.options.iter().enumerate() {
                updates.extend(question_option(
                    &question,
                    interaction,
                    session_id,
                    context,
                    question_index,
                    option_index,
                    asked.control,
                    option,
                ));
            }
        }
    }
    updates
}

/// Render the custom answer that choosing the option `control_id` has emptied, if it did.
#[must_use]
pub fn emptied_custom_answer(
    snapshot: &SessionViewSnapshot,
    interaction_id: &str,
    control_id: &str,
    context: &impl PresentationContext,
) -> Containers {
    let emptied = || {
        let session_id = snapshot.session_id?;
        let interaction = snapshot
            .interactions
            .iter()
            .find(|it| it.interaction_id == interaction_id && is_open_question(it))?;
        let question_index = control_id
            .strip_prefix("question-")?
            .split_once(".option-")?
            .0
            .parse()
            .ok()?;
        let question = question_snapshot(interaction)?;
        let asked: &Question = question.request.questions.get(question_index)?;
        (asked.custom && matches!(asked.custom_mode, QuestionCustomMode::Exclusive))
            .then(|| question_custom_answer(interaction, session_id, context, question_index, None))
    };
    emptied().unwrap_or_default()
}

const fn effective_interaction_state(
    interaction: &InteractionViewSummary,
) -> bcode_session_view_models::InteractionViewState {
    if interaction.resolved
        && !matches!(
            interaction.state,
            bcode_session_view_models::InteractionViewState::Resolved
                | bcode_session_view_models::InteractionViewState::Cancelled
        )
    {
        let cancelled = matches!(
            interaction.resolution,
            Some(bcode_session_models::ToolExchangeResolution::Cancelled)
        );
        if cancelled {
            bcode_session_view_models::InteractionViewState::Cancelled
        } else {
            bcode_session_view_models::InteractionViewState::Resolved
        }
    } else {
        interaction.state
    }
}

pub(super) fn interaction_request(
    interaction: &InteractionViewSummary,
    session_id: Option<bcode_session_models::SessionId>,
    context: &impl PresentationContext,
) -> Containers {
    let item_id = semantic_dom_id("interaction", &interaction.interaction_id);
    let state = match effective_interaction_state(interaction) {
        // The question says itself what is wrong, in a part that changes on its own.
        bcode_session_view_models::InteractionViewState::ValidationError
            if interaction.kind == QUESTION_KIND =>
        {
            bcode_session_view_models::InteractionViewState::Pending
        }
        state => state,
    };
    let detail = (state == interaction.state)
        .then_some(interaction.status_detail.as_deref())
        .flatten();
    let input_session_id =
        session_id.filter(|_| state != bcode_session_view_models::InteractionViewState::Submitting);
    let (status, status_detail) = match state {
        bcode_session_view_models::InteractionViewState::Pending => ("pending response", None),
        bcode_session_view_models::InteractionViewState::Submitting => {
            ("submitting", interaction.status_detail.as_deref())
        }
        bcode_session_view_models::InteractionViewState::ValidationError => {
            ("validation error", interaction.status_detail.as_deref())
        }
        bcode_session_view_models::InteractionViewState::ActionError => {
            ("action error", interaction.status_detail.as_deref())
        }
        bcode_session_view_models::InteractionViewState::Resolved => ("resolved", detail),
        bcode_session_view_models::InteractionViewState::Cancelled => ("cancelled", detail),
    };
    let status_color = match state {
        bcode_session_view_models::InteractionViewState::Resolved => color::SUCCESS,
        bcode_session_view_models::InteractionViewState::ValidationError
        | bcode_session_view_models::InteractionViewState::ActionError
        | bcode_session_view_models::InteractionViewState::Cancelled => color::ERROR,
        bcode_session_view_models::InteractionViewState::Pending
        | bcode_session_view_models::InteractionViewState::Submitting => color::WARNING,
    };
    let tone = match state {
        bcode_session_view_models::InteractionViewState::Resolved => StatusTone::Success,
        bcode_session_view_models::InteractionViewState::ValidationError
        | bcode_session_view_models::InteractionViewState::ActionError
        | bcode_session_view_models::InteractionViewState::Cancelled => StatusTone::Error,
        bcode_session_view_models::InteractionViewState::Pending
        | bcode_session_view_models::InteractionViewState::Submitting => StatusTone::Warning,
    };
    let body = container! {
        @if let Some(detail) = status_detail {
            div color=(status_color) font-size=((typeface::DETAIL)) margin-bottom=((space::S6)) { (detail) }
        }
        @if interaction.resolved || matches!(state, bcode_session_view_models::InteractionViewState::Resolved | bcode_session_view_models::InteractionViewState::Cancelled) {
            @if let Some(resolution) = &interaction.resolution {
                (json_panel(
                    "resolution",
                    &serde_json::to_value(resolution).unwrap_or(serde_json::Value::Null),
                ))
            }
        } @else {
            @if interaction.kind == QUESTION_KIND {
                @if let Some(snapshot) = question_snapshot(interaction) {
                    (question_interaction(&snapshot, interaction, input_session_id, context))
                } @else if let Some(snapshot) = &interaction.snapshot {
                    (json_panel("controller snapshot", snapshot))
                }
            } @else if let Some(snapshot) = &interaction.snapshot {
                (json_panel("controller snapshot", snapshot))
            }
            @if let Some(session_id) = input_session_id {
                (generic_interaction_controls(interaction, session_id, context))
            }
        }
    };
    let mut card = interaction_card(
        interaction
            .title
            .as_deref()
            .unwrap_or("Interactive request"),
        status,
        tone,
        &body,
    );
    if let Some(container) = card.first_mut() {
        container.str_id = Some(item_id);
    }
    card
}

fn generic_interaction_controls(
    interaction: &InteractionViewSummary,
    session_id: bcode_session_models::SessionId,
    context: &impl PresentationContext,
) -> Containers {
    container! {
        details margin-top=((space::S10)) {
            summary color=(color::MUTED) { "generic semantic controls" }
            form hx-post=(context.action_target(PresentationAction::ResolveInteraction)) hx-target="#bcode-web-shell" hx-swap=this margin-top=((space::SM)) {
                input type=hidden name="session_id" value=(session_id.to_string());
                input type=hidden name="interaction_id" value=(interaction.interaction_id.clone());
                div gap=((space::SM)) {
                    div id=(semantic_dom_id("generic-interaction-kind-label", &interaction.interaction_id)) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Interaction operation" }
                    select id=(semantic_dom_id("generic-interaction-kind", &interaction.interaction_id)) name="kind" selected="submit" data-label-id=(semantic_dom_id("generic-interaction-kind-label", &interaction.interaction_id)) padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        option value="activate" { "activate control" }
                        option value="change" { "change control value" }
                        option value="focus" { "focus control" }
                        option value="blur" { "blur control" }
                        option value="navigate" { "navigate focus" }
                        option value="submit" { "submit interaction" }
                        option value="cancel" { "cancel interaction" }
                    }
                    div id=(semantic_dom_id("generic-interaction-control-label", &interaction.interaction_id)) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Control identifier" }
                    input id=(semantic_dom_id("generic-interaction-control", &interaction.interaction_id)) name="control_id" type=text data-label-id=(semantic_dom_id("generic-interaction-control-label", &interaction.interaction_id)) placeholder="control id (activate/change/focus/blur)" padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT);
                    div id=(semantic_dom_id("generic-interaction-value-label", &interaction.interaction_id)) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Response value" }
                    input id=(semantic_dom_id("generic-interaction-value", &interaction.interaction_id)) name="value" type=text data-label-id=(semantic_dom_id("generic-interaction-value-label", &interaction.interaction_id)) placeholder="response value or JSON (submit/change)" padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT);
                    div id=(semantic_dom_id("generic-interaction-format-label", &interaction.interaction_id)) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Response format" }
                    select id=(semantic_dom_id("generic-interaction-format", &interaction.interaction_id)) name="value_is_json" selected="true" data-label-id=(semantic_dom_id("generic-interaction-format-label", &interaction.interaction_id)) padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        option value="true" { "JSON" }
                        option value="false" { "Plain text" }
                    }
                    div id=(semantic_dom_id("generic-interaction-direction-label", &interaction.interaction_id)) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Focus direction" }
                    select id=(semantic_dom_id("generic-interaction-direction", &interaction.interaction_id)) name="direction" selected="next" data-label-id=(semantic_dom_id("generic-interaction-direction-label", &interaction.interaction_id)) padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        option value="next" { "next" }
                        option value="previous" { "previous" }
                    }
                }
                button type=submit background=(surface::ACTIVE) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="10, 14" margin-top=((space::SM)) {
                    "send interaction input"
                }
            }
        }
    }
}

/// What is wrong with the answers. This part is always there, so that it can be replaced.
fn question_error(snapshot: &QuestionSnapshot, interaction: &InteractionViewSummary) -> Containers {
    let error = snapshot
        .validation_error
        .as_ref()
        .filter(|_| is_open_question(interaction));
    container! {
        div id=(semantic_dom_id("question-error", &interaction.interaction_id)) {
            @if let Some(error) = error {
                div color=(color::ERROR) background=(surface::ERROR_INSET) border=((1, color::ERROR_BORDER)) border-radius=((radius::CONTROL)) padding=((space::SM)) {
                    "Validation error: " (error)
                }
            }
        }
    }
}

fn question_interaction(
    snapshot: &QuestionSnapshot,
    interaction: &InteractionViewSummary,
    session_id: Option<bcode_session_models::SessionId>,
    context: &impl PresentationContext,
) -> Containers {
    container! {
        div gap=((space::MD)) {
            (question_error(snapshot, interaction))
            @for (question_index, question) in snapshot.request.questions.iter().enumerate() {
                div background=(surface::APP) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) padding=((space::S10)) {
                    @if let Some(header) = &question.header {
                        div color=(color::INFO) font-size=((typeface::LABEL)) margin-bottom=((space::XS)) { (header) }
                    }
                    div color=(color::STRONG) margin-bottom=((space::SM)) {
                        (question.text.clone())
                        @if question.required { span color=(color::ERROR) { " *" } }
                    }
                    div color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::SM)) {
                        (match (question.control, question.selection_mode) {
                            (QuestionControl::Radio, QuestionSelectionMode::Single) => "Choose one option",
                            (QuestionControl::Checkbox, QuestionSelectionMode::Multiple) => "Choose one or more options",
                            (_, QuestionSelectionMode::Single) => "Choose one option",
                            (_, QuestionSelectionMode::Multiple) => "Choose one or more options",
                        })
                        @if question.custom {
                            (match question.custom_mode {
                                QuestionCustomMode::Exclusive => " or provide a custom answer",
                                QuestionCustomMode::Additional => "; you may also provide a custom answer",
                            })
                        }
                    }
                    @if let Some(session_id) = session_id {
                        div gap=((space::S6)) {
                            @for (option_index, option) in question.options.iter().enumerate() {
                                (question_option(
                                    snapshot,
                                    interaction,
                                    session_id,
                                    context,
                                    question_index,
                                    option_index,
                                    question.control,
                                    option,
                                ))
                            }
                            @if question.custom || question.options.is_empty() {
                                (question_custom_answer(
                                    interaction,
                                    session_id,
                                    context,
                                    question_index,
                                    custom_answer(snapshot, question_index),
                                ))
                            }
                        }
                    } @else {
                        (question_read_only_answers(snapshot, question, question_index))
                    }
                }
            }
            @if let Some(session_id) = session_id {
                div direction=row gap=((space::SM)) {
                    (question_terminal_action(interaction, session_id, context, "submit", "submit answers", accent::POSITIVE))
                    (question_terminal_action(interaction, session_id, context, "cancel", "cancel", accent::DESTRUCTIVE))
                }
            }
        }
    }
}

fn question_read_only_answers(
    snapshot: &QuestionSnapshot,
    question: &Question,
    question_index: usize,
) -> Containers {
    let selected = snapshot.selected_option_indices.get(question_index);
    let custom = custom_answer(snapshot, question_index);
    container! {
        div gap=((space::S6)) {
            @for (option_index, option) in question.options.iter().enumerate() {
                div color=(color::STRONG) {
                    (if selected.is_some_and(|indices| indices.contains(&option_index)) { "✓ " } else { "○ " })
                    (option.label.clone())
                    @if let Some(description) = &option.description {
                        div color=(color::MUTED) { (description) }
                    }
                }
            }
            @if let Some(custom) = custom {
                div color=(color::STRONG) { "Custom answer: " (custom) }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn question_option(
    snapshot: &QuestionSnapshot,
    interaction: &InteractionViewSummary,
    session_id: bcode_session_models::SessionId,
    context: &impl PresentationContext,
    question_index: usize,
    option_index: usize,
    control: QuestionControl,
    option: &QuestionOption,
) -> Containers {
    let selected = snapshot
        .selected_option_indices
        .get(question_index)
        .is_some_and(|selected| selected.contains(&option_index));
    let option_label_id = semantic_dom_id(
        &format!("question-{question_index}-option-{option_index}-label"),
        &interaction.interaction_id,
    );
    let row_id = semantic_dom_id(
        &format!("question-{question_index}-option-{option_index}"),
        &interaction.interaction_id,
    );
    container! {
        form id=(row_id) hx-post=(context.action_target(PresentationAction::ResolveInteraction)) hx-target="#bcode-web-shell" hx-swap=this {
            input type=hidden name="session_id" value=(session_id.to_string());
            input type=hidden name="interaction_id" value=(interaction.interaction_id.clone());
            input type=hidden name="kind" value="activate";
            input type=hidden name="control_id" value=(format!("question-{question_index}.option-{option_index}"));
            button type=submit data-control-role=(match control { QuestionControl::Radio => "radio", QuestionControl::Checkbox => "checkbox" }) data-control-selected=(selected.to_string()) data-label-id=(option_label_id.clone()) width=100% background=(if selected { surface::ACTIVE } else { surface::PANEL }) color=(color::STRONG) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) padding=((space::SM)) {
                span id=(option_label_id) {
                    (match (control, selected) {
                        (QuestionControl::Radio, true) => "◉ ",
                        (QuestionControl::Radio, false) => "○ ",
                        (QuestionControl::Checkbox, true) => "☑ ",
                        (QuestionControl::Checkbox, false) => "☐ ",
                    })
                    (option.label.clone())
                }
                @if let Some(description) = &option.description {
                    div color=(color::MUTED) font-size=((typeface::DETAIL)) margin-top=((space::S3)) { (description) }
                }
            }
        }
    }
}

fn question_custom_answer(
    interaction: &InteractionViewSummary,
    session_id: bcode_session_models::SessionId,
    context: &impl PresentationContext,
    question_index: usize,
    custom: Option<&str>,
) -> Containers {
    let value = custom.unwrap_or_default();
    let control_id = format!("question-{question_index}.custom");
    // What was typed counts without "set" too, when the answers are submitted or an option of
    // another question is chosen.
    let save =
        context.interaction_value_target(session_id, &interaction.interaction_id, &control_id);
    let custom_label_id = semantic_dom_id(
        &format!("question-{question_index}-custom-label"),
        &interaction.interaction_id,
    );
    let field_id = semantic_dom_id(
        &format!("question-{question_index}-custom"),
        &interaction.interaction_id,
    );
    container! {
        form id=(field_id) hx-post=(context.action_target(PresentationAction::ResolveInteraction)) hx-target="#bcode-web-shell" hx-swap=this direction=row gap=((space::S6)) {
            input type=hidden name="session_id" value=(session_id.to_string());
            input type=hidden name="interaction_id" value=(interaction.interaction_id.clone());
            input type=hidden name="kind" value="change";
            input type=hidden name="control_id" value=(control_id);
            div id=(custom_label_id.clone()) color=(color::MUTED) font-size=((typeface::DETAIL)) { "Custom answer" }
            input name="value" type=text value=(value) placeholder="custom answer" hx-post=(save) hx-trigger="change" hx-target="#bcode-web-shell" hx-swap=this data-label-id=(custom_label_id) flex=1 padding=((space::SM)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT);
            button type=submit background=(surface::ACTIVE) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="10, 14" { "set" }
        }
    }
}

fn question_terminal_action(
    interaction: &InteractionViewSummary,
    session_id: bcode_session_models::SessionId,
    context: &impl PresentationContext,
    kind: &str,
    label: &str,
    color: &str,
) -> Containers {
    container! {
        form hx-post=(context.action_target(PresentationAction::ResolveInteraction)) hx-target="#bcode-web-shell" hx-swap=this {
            input type=hidden name="session_id" value=(session_id.to_string());
            input type=hidden name="interaction_id" value=(interaction.interaction_id.clone());
            input type=hidden name="kind" value=(kind);
            button type=submit background=(color) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="10, 14" { (label) }
        }
    }
}
