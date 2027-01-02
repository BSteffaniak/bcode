//! Session controls panel (model, agent, effort, rename, compact) and slash-command helpers.

use super::components::Moved;
use super::regions::PageRegion;
use super::theme::{accent, color, radius, space, surface, typeface};
use crate::context::{PresentationAction, PresentationContext};
use bcode_session_models::SessionId;
use bcode_session_view_models::controls::SessionControlsCatalog;
use bcode_session_view_models::{PromptPlacementView, SessionViewSnapshot};
use hyperchad::actions::logic::if_responsive;
use hyperchad::template::{Containers, container};
use hyperchad::transformer::models::LayoutDirection;

/// Render the session controls region (model, agent, effort, rename, compact, and commands).
#[must_use]
pub fn session_controls_region(
    snapshot: &SessionViewSnapshot,
    controls: Option<&SessionControlsCatalog>,
    context: &impl PresentationContext,
) -> Containers {
    let Some((session_id, controls)) = snapshot.session_id.zip(controls) else {
        return PageRegion::SessionControls.wrap(snapshot.session_id, Vec::new());
    };
    let current_title = snapshot.title.as_deref().unwrap_or("");
    let panel = container! {
        section #session-controls-panel background=(surface::PANEL) border=((1, surface::BORDER)) border-radius=((radius::PANEL)) padding=((space::MD)) margin-bottom=((space::S18)) {
            div direction=(if_responsive("narrow").then::<LayoutDirection>(LayoutDirection::Column).or_else(LayoutDirection::Row)) gap=((space::MD)) {
                (Moved::new(model_control(session_id, controls, context)))
                (Moved::new(agent_control(session_id, controls, context)))
                (Moved::new(effort_control(session_id, controls, context)))
            }
            div direction=(if_responsive("narrow").then::<LayoutDirection>(LayoutDirection::Column).or_else(LayoutDirection::Row)) gap=((space::MD)) margin-top=((space::MD)) {
                (Moved::new(rename_control(session_id, current_title, controls, context)))
                (Moved::new(compact_control(session_id, controls, context)))
            }
            @if !controls.unavailable_providers.is_empty() {
                div margin-top=((space::SM)) color=(color::MUTED) font-size=((typeface::DETAIL)) {
                    @for source in &controls.unavailable_providers {
                        div { (source.name) ": " (source.reason) }
                    }
                }
            }
            @if !controls.commands.is_empty() {
                details #web-commands-list margin-top=((space::SM)) {
                    summary color=(color::MUTED) font-size=((typeface::DETAIL)) {
                        "Slash commands available here (" (controls.commands.len().to_string()) ")"
                    }
                    div margin-top=((space::XS)) font-size=((typeface::DETAIL)) {
                        @for command in &controls.commands {
                            div margin-bottom=((space::S3)) {
                                button type=button data-slash-command=(command.name.clone()) data-slash-aliases=(command.aliases.join(",")) data-slash-takes-args=(if command.takes_arguments { "true" } else { "false" }) data-slash-usage=(command.usage.clone()) data-slash-description=(command.description.clone()) background=(surface::INSET) color=(color::TEXT) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) padding="4, 8" {
                                    span color=(color::STRONG) { (command.usage) }
                                    @if !command.description.is_empty() {
                                        span color=(color::MUTED) { " — " (command.description) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    PageRegion::SessionControls.wrap(Some(session_id), panel)
}

fn model_control(
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    context: &impl PresentationContext,
) -> Containers {
    let selected = controls
        .models
        .iter()
        .find(|choice| choice.current)
        .or_else(|| controls.models.iter().find(|choice| choice.available))
        .map_or_default(bcode_session_view_models::controls::ModelChoiceView::choice_key);
    let has_available = controls.model_unavailable_reason.is_none()
        && controls.models.iter().any(|choice| choice.available);
    container! {
        div {
            div #session-model-label color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::XS)) { "Model" }
            @if let Some(reason) = &controls.model_unavailable_reason {
                div #session-model-unavailable color=(color::MUTED) font-size=((typeface::DETAIL)) { (reason) }
            } @else {
                form #session-model-form hx-post=(context.action_target(PresentationAction::SetModel)) hx-target="#bcode-web-shell" hx-swap=this {
                    input type=hidden name="session_id" value=(session_id.to_string());
                    select #session-model-select name="selection" selected=(selected) data-label-id="session-model-label" padding=((space::S7)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        @for choice in &controls.models {
                            option value=(choice.choice_key()) disabled=(!choice.available) { (choice.label()) }
                        }
                    }
                    button #session-model-submit type=submit disabled=[!has_available] background=(if has_available { accent::POSITIVE } else { surface::DISABLED }) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" margin-top=((space::XS)) {
                        "Set model"
                    }
                }
            }
        }
    }
}

fn agent_control(
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    context: &impl PresentationContext,
) -> Containers {
    let selected = controls
        .agents
        .iter()
        .find(|choice| choice.current)
        .or_else(|| controls.agents.iter().find(|choice| choice.available))
        .map_or_default(|choice| choice.agent_id.clone());
    let has_available = controls.agent_unavailable_reason.is_none()
        && controls.agents.iter().any(|choice| choice.available);
    container! {
        div {
            div #session-agent-label color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::XS)) { "Agent" }
            @if let Some(reason) = &controls.agent_unavailable_reason {
                div #session-agent-unavailable color=(color::MUTED) font-size=((typeface::DETAIL)) { (reason) }
            } @else {
                form #session-agent-form hx-post=(context.action_target(PresentationAction::SetAgent)) hx-target="#bcode-web-shell" hx-swap=this {
                    input type=hidden name="session_id" value=(session_id.to_string());
                    select #session-agent-select name="agent_id" selected=(selected) data-label-id="session-agent-label" padding=((space::S7)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        @for choice in &controls.agents {
                            @let label = if let Some(reason) = &choice.unavailable_reason {
                                format!("{} — {reason}", choice.name)
                            } else if choice.read_only {
                                format!("{} (read-only)", choice.name)
                            } else {
                                choice.name.clone()
                            };
                            option value=(choice.agent_id.clone()) disabled=(!choice.available) { (label) }
                        }
                    }
                    button #session-agent-submit type=submit disabled=[!has_available] background=(if has_available { accent::POSITIVE } else { surface::DISABLED }) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" margin-top=((space::XS)) {
                        "Set agent"
                    }
                }
            }
        }
    }
}

fn effort_control(
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    context: &impl PresentationContext,
) -> Containers {
    let selected = controls
        .efforts
        .iter()
        .find(|choice| choice.current)
        .map_or_default(|choice| choice.value.clone());
    let has_available = controls.effort_unavailable_reason.is_none()
        && controls.efforts.iter().any(|choice| choice.available);
    container! {
        div {
            div #session-effort-label color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::XS)) { "Reasoning effort" }
            @if let Some(reason) = &controls.effort_unavailable_reason {
                div #session-effort-unavailable color=(color::MUTED) font-size=((typeface::DETAIL)) { (reason) }
            } @else {
                form #session-effort-form hx-post=(context.action_target(PresentationAction::SetReasoning)) hx-target="#bcode-web-shell" hx-swap=this {
                    input type=hidden name="session_id" value=(session_id.to_string());
                    select #session-effort-select name="effort" selected=(selected) data-label-id="session-effort-label" padding=((space::S7)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT) {
                        @for choice in &controls.efforts {
                            @let label = if let Some(reason) = &choice.unavailable_reason {
                                format!("{} — {reason}", choice.value)
                            } else if choice.is_default {
                                format!("{} (default)", choice.value)
                            } else {
                                choice.value.clone()
                            };
                            option value=(choice.value.clone()) disabled=(!choice.available) { (label) }
                        }
                    }
                    button #session-effort-submit type=submit disabled=[!has_available] background=(if has_available { accent::POSITIVE } else { surface::DISABLED }) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" margin-top=((space::XS)) {
                        "Set effort"
                    }
                }
            }
        }
    }
}

fn rename_control(
    session_id: SessionId,
    current_title: &str,
    controls: &SessionControlsCatalog,
    context: &impl PresentationContext,
) -> Containers {
    container! {
        div {
            div #session-rename-label color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::XS)) { "Session name" }
            @if !controls.can_rename {
                div #session-rename-unavailable color=(color::MUTED) font-size=((typeface::DETAIL)) {
                    (controls.rename_unavailable_reason.as_deref().unwrap_or("Renaming is unavailable."))
                }
            } @else {
                form #session-rename-form hx-post=(context.action_target(PresentationAction::RenameSession)) hx-target="#bcode-web-shell" hx-swap=this {
                    input type=hidden name="session_id" value=(session_id.to_string());
                    input #session-rename-input type=text name="name" value=(current_title) data-label-id="session-rename-label" placeholder="Session name" padding=((space::S7)) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) background=(surface::INSET) color=(color::TEXT);
                    button #session-rename-submit type=submit background=(accent::POSITIVE) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" margin-top=((space::XS)) {
                        "Rename session"
                    }
                }
            }
        }
    }
}

fn compact_control(
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    context: &impl PresentationContext,
) -> Containers {
    container! {
        div {
            div color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::XS)) { "Context" }
            form #session-compact-form hx-post=(context.action_target(PresentationAction::CompactContext)) hx-target="#bcode-web-shell" hx-swap=this {
                input type=hidden name="session_id" value=(session_id.to_string());
                button #session-compact-submit type=submit disabled=[!controls.can_compact] background=(if controls.can_compact { accent::POSITIVE } else { surface::DISABLED }) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" {
                    "Compact context"
                }
            }
            @if let Some(reason) = &controls.compact_unavailable_reason {
                div #session-compact-unavailable color=(color::MUTED) font-size=((typeface::DETAIL)) margin-top=((space::XS)) { (reason) }
            }
        }
    }
}

/// Render an explicit confirmation panel before sending unrecognized `/...` text as a message.
#[must_use]
pub fn slash_confirmation_region(
    session_id: Option<SessionId>,
    pending: Option<(&str, &str, &str, PromptPlacementView)>,
    context: &impl PresentationContext,
) -> Containers {
    let Some((command, submission_id, text, placement)) = pending else {
        return PageRegion::SlashConfirmation.wrap(session_id, Vec::new());
    };
    let placement_value = match placement {
        PromptPlacementView::Steering => "steering",
        PromptPlacementView::FollowUp => "follow_up",
    };
    let target = context.action_target(PresentationAction::SubmitMessage);
    let panel = container! {
        section #slash-confirmation-panel background=(surface::INSET) border=((1, surface::BORDER)) border-radius=((radius::CARD)) padding=((space::MD)) margin-bottom=((space::MD)) {
            h3 color=(color::STRONG) font-size=((typeface::LABEL)) margin-bottom=((space::XS)) {
                "Unknown slash command: " (command)
            }
            div color=(color::TEXT) font-size=((typeface::DETAIL)) margin-bottom=((space::SM)) {
                (command) " is not a recognized command. Send this text to the model as a normal message?"
            }
            div white-space="preserve-wrap" color=(color::MUTED) font-size=((typeface::DETAIL)) margin-bottom=((space::SM)) {
                (text)
            }
            div direction=row gap=((space::SM)) {
                form #slash-confirm-send hx-post=(target.clone()) hx-target="#bcode-web-shell" hx-swap=this {
                    @if let Some(session_id) = session_id {
                        input type=hidden name="session_id" value=(session_id.to_string());
                    }
                    input type=hidden name="submission_id" value=(submission_id);
                    input type=hidden name="text" value=(text);
                    input type=hidden name="placement" value=(placement_value);
                    input type=hidden name="confirm_unknown_slash" value="true";
                    button #slash-confirm-send-button type=submit background=(accent::POSITIVE) color=(color::ON_ACCENT) border-radius=((radius::CONTROL)) padding="6, 12" {
                        "Send as message"
                    }
                }
                form #slash-confirm-dismiss hx-post=(target) hx-target="#bcode-web-shell" hx-swap=this {
                    @if let Some(session_id) = session_id {
                        input type=hidden name="session_id" value=(session_id.to_string());
                    }
                    input type=hidden name="submission_id" value=(submission_id);
                    input type=hidden name="text" value="";
                    input type=hidden name="dismiss_unknown_slash" value="true";
                    button #slash-confirm-dismiss-button type=submit background=(surface::PANEL) color=(color::TEXT) border=((1, surface::BORDER)) border-radius=((radius::CONTROL)) padding="6, 12" {
                        "Cancel"
                    }
                }
            }
        }
    };
    PageRegion::SlashConfirmation.wrap(session_id, panel)
}
