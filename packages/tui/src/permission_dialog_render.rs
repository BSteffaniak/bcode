//! TUI permission dialog rendering.

use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::TextBlock;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;
use bmux_tui::text_width::display_width;
use bmux_tui_components::action_row::{
    ActionButton, ActionRow, ActionRowComponent, ActionRowState, ActionRowStyles,
};
use bmux_tui_components::labeled_details::{
    DetailItem, LabeledDetailsComponent, LabeledDetailsStyles,
};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent};

use super::permission_dialog::{
    PermissionChoice, PermissionChoiceScope, PermissionDialogState, PermissionOrigin,
};
use super::permission_present::{PermissionDetail, permission_presentation};
use super::render::TuiTheme;

const ACTION_BUTTON_SPACING: u16 = 2;
const CONFIRM_DENY_HIT_ID: &str = "permission-confirm:deny";
const CONFIRM_CANCEL_HIT_ID: &str = "permission-confirm:cancel";

/// Render a permission approval dialog.
pub fn render_permission_dialog(
    state: &PermissionDialogState,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    let root = Rect::new(0, 0, frame.area().width, frame.area().height);
    if root.width == 0 || root.height == 0 {
        return;
    }
    let modal = modal_frame(theme);
    let content = modal.content_area(root);
    let shell = ModalFrameComponent::new("permission", modal, TextBlock::new(""));
    let layout = shell.layout(Constraints::tight(root.size()), &mut LayoutCx::new());
    shell.paint(&layout, frame);

    if content.width == 0 || content.height == 0 {
        return;
    }

    let footer = ModalFooterLayout::compute(state, content, theme);
    let footer_height = footer.height();
    let visible_body_rows = content.height.saturating_sub(footer_height);

    if visible_body_rows > 0 {
        let permission = state.permission();
        let presentation =
            permission_presentation(&permission.tool_name, &permission.arguments_json);
        let rows = permission_rows(&PermissionRowsInput {
            state,
            tool_name: &permission.tool_name,
            batch: permission.batch.as_ref(),
            agent_id: &permission.agent_id,
            risk: &presentation.risk,
            headline: permission.owner_headline(),
            owner_subject: permission
                .owner
                .as_ref()
                .map(bcode_session_models::PermissionOwner::subject),
            policy_source: permission.policy_source.as_deref(),
            policy_reason: permission.detail.as_deref(),
            resources: &permission.resources,
            details: &presentation.details,
            raw_details: presentation.raw_details.as_deref(),
            width: content.width,
            theme: *theme,
        });
        for (row_index, line) in rows.iter().take(usize::from(visible_body_rows)).enumerate() {
            let Ok(row_offset) = u16::try_from(row_index) else {
                break;
            };
            frame.write_line(
                LocalRect::terminal(Rect::new(
                    content.x,
                    content.y.saturating_add(row_offset),
                    content.width,
                    1,
                )),
                line,
            );
        }
    }

    footer.paint(frame, theme);
}

#[derive(Debug, Clone)]
struct ActionButtonEntry {
    button: ActionButton,
    hit_id: String,
    focused: bool,
}

#[derive(Debug, Clone)]
struct ActionButtonRow {
    component_id: String,
    buttons: Vec<ActionButton>,
    hit_ids: Vec<String>,
    focused: Option<usize>,
}

#[derive(Debug, Clone)]
enum FooterRow {
    Text(Line),
    Buttons(ActionButtonRow),
}

struct ModalFooterLayout {
    bounds: Rect,
    rows: Vec<FooterRow>,
    origin_y: u16,
}

impl ModalFooterLayout {
    fn compute(state: &PermissionDialogState, content: Rect, theme: &TuiTheme) -> Self {
        if content.width == 0 || content.height == 0 {
            return Self {
                bounds: content,
                rows: Vec::new(),
                origin_y: content.y,
            };
        }

        let mut rows = state.pending_decline().map_or_else(
            || Self::selection_rows(state, content.width, theme),
            |pending| Self::confirmation_rows(state, pending.confirm_focused, content.width, theme),
        );

        // If the terminal is extremely short, keep interactive rows visible by trimming
        // non-interactive trailing hint lines first, then leading lines.
        let max_rows = usize::from(content.height);
        while rows.len() > max_rows {
            if matches!(rows.last(), Some(FooterRow::Text(_))) {
                rows.pop();
            } else if let Some(pos) = rows
                .iter()
                .position(|row| matches!(row, FooterRow::Text(_)))
            {
                rows.remove(pos);
            } else {
                rows.pop();
            }
        }

        let footer_height = u16::try_from(rows.len()).unwrap_or(content.height);
        let origin_y = content.bottom().saturating_sub(footer_height);
        Self {
            bounds: content,
            rows,
            origin_y,
        }
    }

    fn confirmation_rows(
        state: &PermissionDialogState,
        confirm_focused: bool,
        width: u16,
        theme: &TuiTheme,
    ) -> Vec<FooterRow> {
        let mut rows = Vec::new();
        let prompt = state
            .confirmation_prompt()
            .unwrap_or_else(|| "Confirm decline?".to_owned());
        for line in wrap_styled_text(&prompt, width, theme.warning.add_modifier(Modifier::BOLD)) {
            rows.push(FooterRow::Text(line));
        }
        let confirm_label = state.confirmation_confirm_label().unwrap_or("confirm deny");
        let cancel_label = state.confirmation_cancel_label().unwrap_or("cancel");
        let entries = vec![
            ActionButtonEntry {
                button: ActionButton::new("confirm_deny", capitalized(confirm_label)),
                hit_id: CONFIRM_DENY_HIT_ID.to_owned(),
                focused: confirm_focused,
            },
            ActionButtonEntry {
                button: ActionButton::new("cancel_deny", capitalized(cancel_label)),
                hit_id: CONFIRM_CANCEL_HIT_ID.to_owned(),
                focused: !confirm_focused,
            },
        ];
        for button_row in
            pack_button_rows("permission.confirm", entries, width, ACTION_BUTTON_SPACING)
        {
            rows.push(FooterRow::Buttons(button_row));
        }
        let hint = if confirm_focused {
            format!("enter {confirm_label} · ←/→ switch · esc cancel")
        } else {
            "enter cancel · ←/→ switch · esc cancel".to_owned()
        };
        for line in wrap_styled_text(&hint, width, theme.muted) {
            rows.push(FooterRow::Text(line));
        }
        rows
    }

    fn selection_rows(
        state: &PermissionDialogState,
        width: u16,
        theme: &TuiTheme,
    ) -> Vec<FooterRow> {
        let mut rows = Vec::new();
        let groups = state.choice_groups();
        let show_group_headings = groups.len() > 1;
        let focused = state.focused_action_index();
        for (group_index, group) in groups.into_iter().enumerate() {
            if show_group_headings {
                let heading_style = match group.scope {
                    PermissionChoiceScope::ThisRequest => theme.muted.add_modifier(Modifier::BOLD),
                    PermissionChoiceScope::Batch => theme.focused.add_modifier(Modifier::BOLD),
                };
                let heading = state.group_heading(group.scope);
                for line in wrap_styled_text(&heading, width, heading_style) {
                    rows.push(FooterRow::Text(line));
                }
            }
            let entries = group
                .choices
                .into_iter()
                .map(|(index, choice)| ActionButtonEntry {
                    button: choice_button(state, choice),
                    hit_id: format!("permission-action:{index}"),
                    focused: index == focused,
                })
                .collect();
            for button_row in pack_button_rows(
                &format!("permission.actions.g{group_index}"),
                entries,
                width,
                ACTION_BUTTON_SPACING,
            ) {
                rows.push(FooterRow::Buttons(button_row));
            }
        }
        let hint = modal_selection_hint(state);
        for line in wrap_styled_text(&hint, width, theme.muted) {
            rows.push(FooterRow::Text(line));
        }
        rows
    }

    fn height(&self) -> u16 {
        u16::try_from(self.rows.len()).unwrap_or(self.bounds.height)
    }

    fn paint(&self, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
        for (index, row) in self.rows.iter().enumerate() {
            let Ok(offset) = u16::try_from(index) else {
                break;
            };
            let y = self.origin_y.saturating_add(offset);
            if y >= self.bounds.bottom() {
                break;
            }
            let row_rect = Rect::new(self.bounds.x, y, self.bounds.width, 1);
            match row {
                FooterRow::Text(line) => {
                    frame.write_line(LocalRect::terminal(row_rect), line);
                }
                FooterRow::Buttons(button_row) => {
                    paint_action_button_row(
                        button_row,
                        row_rect,
                        self.bounds,
                        ACTION_BUTTON_SPACING,
                        frame,
                        theme,
                    );
                }
            }
        }
    }
}

/// Most rows the reason of a request takes in a docked dialog.
const DOCKED_REASON_ROWS: usize = 3;
/// Most lines of details or raw arguments a docked dialog shows, before wrapping.
const DOCKED_SUBJECT_ROWS: usize = 8;

#[derive(Debug, Clone)]
enum DockedRow {
    Text(Line),
    NumberedAction { line: Line, hit_id: String },
    Buttons(ActionButtonRow),
}

/// A docked permission dialog laid out at one width: its rows and interactive action geometry.
///
/// Painting, hit regions, and the dock height all come from this one layout.
pub struct DockedDialog {
    rows: Vec<DockedRow>,
}

impl DockedDialog {
    /// Lay out `state` at `width`: an accent rule, the title (and batch position when batched),
    /// the request's reason and subject between light rules, the question or decline confirmation, the
    /// scope-grouped actions (numbered rows or button rows), and a bounded hint row.
    #[must_use]
    pub fn new(
        state: &PermissionDialogState,
        width: u16,
        theme: &TuiTheme,
        numbered: bool,
    ) -> Self {
        if width == 0 {
            return Self { rows: Vec::new() };
        }
        let permission = state.permission();
        let presentation =
            permission_presentation(&permission.tool_name, &permission.arguments_json);
        let cells = usize::from(width);
        let rule = |glyph: &str, style: Style| {
            DockedRow::Text(Line::from_spans(vec![Span::styled(
                glyph.repeat(cells),
                style,
            )]))
        };

        let mut rows = vec![rule("─", theme.focused)];
        let headline = permission.owner_headline().unwrap_or_else(|| {
            permission
                .title
                .clone()
                .unwrap_or_else(|| presentation.title.clone())
        });
        for line in wrap_indented_text(&headline, width, theme.focused.add_modifier(Modifier::BOLD))
        {
            rows.push(DockedRow::Text(line));
        }

        if let Some((index, total)) = state.batch_position() {
            let batch_label = match state.batch_remaining_count() {
                Some(remaining) if remaining < total => {
                    format!("Batch: request {index} of {total} ({remaining} remaining)")
                }
                _ => format!("Batch: request {index} of {total}"),
            };
            for line in
                wrap_indented_text(&batch_label, width, theme.info.add_modifier(Modifier::BOLD))
            {
                rows.push(DockedRow::Text(line));
            }
        }

        rows.push(rule("╌", theme.border));
        // What the call does and why it asks: the arguments alone may not say it (a page can
        // open in the browser because it was stored that way).
        if let Some(reason) = permission
            .detail
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
        {
            for line in wrap_indented_text(reason, width, theme.muted)
                .into_iter()
                .take(DOCKED_REASON_ROWS)
            {
                rows.push(DockedRow::Text(line));
            }
        }
        for subject_line in docked_subject(permission, &presentation, width) {
            for line in wrap_indented_text(&subject_line, width, theme.text) {
                rows.push(DockedRow::Text(line));
            }
        }
        rows.push(rule("╌", theme.border));

        if let Some(pending) = state.pending_decline() {
            Self::push_confirmation_rows(
                &mut rows,
                state,
                pending.confirm_focused,
                width,
                theme,
                numbered,
            );
        } else {
            Self::push_selection_rows(&mut rows, state, width, theme, numbered);
        }

        Self { rows }
    }

    fn push_confirmation_rows(
        rows: &mut Vec<DockedRow>,
        state: &PermissionDialogState,
        confirm_focused: bool,
        width: u16,
        theme: &TuiTheme,
        numbered: bool,
    ) {
        let prompt = state
            .confirmation_prompt()
            .unwrap_or_else(|| "Confirm decline?".to_owned());
        for line in wrap_indented_text(&prompt, width, theme.warning.add_modifier(Modifier::BOLD)) {
            rows.push(DockedRow::Text(line));
        }
        let confirm_label = state.confirmation_confirm_label().unwrap_or("confirm deny");
        let cancel_label = state.confirmation_cancel_label().unwrap_or("cancel");
        if numbered {
            for (selected, label, hit_id) in [
                (confirm_focused, confirm_label, CONFIRM_DENY_HIT_ID),
                (!confirm_focused, cancel_label, CONFIRM_CANCEL_HIT_ID),
            ] {
                let cursor = if selected { "❯" } else { " " };
                let line = clip_line_to_width(
                    &Line::from_spans(vec![
                        Span::styled(format!(" {cursor} "), theme.focused),
                        Span::styled(
                            capitalized(label),
                            if selected {
                                theme.warning.add_modifier(Modifier::BOLD)
                            } else {
                                theme.text
                            },
                        ),
                    ]),
                    width,
                );
                rows.push(DockedRow::NumberedAction {
                    line,
                    hit_id: hit_id.to_owned(),
                });
            }
        } else {
            let entries = vec![
                ActionButtonEntry {
                    button: ActionButton::new("confirm_deny", capitalized(confirm_label)),
                    hit_id: CONFIRM_DENY_HIT_ID.to_owned(),
                    focused: confirm_focused,
                },
                ActionButtonEntry {
                    button: ActionButton::new("cancel_deny", capitalized(cancel_label)),
                    hit_id: CONFIRM_CANCEL_HIT_ID.to_owned(),
                    focused: !confirm_focused,
                },
            ];
            let inner_width = width.saturating_sub(2).max(1);
            for button_row in pack_button_rows(
                "docked.permission.confirm",
                entries,
                inner_width,
                ACTION_BUTTON_SPACING,
            ) {
                rows.push(DockedRow::Buttons(button_row));
            }
        }
        rows.push(DockedRow::Text(Line::default()));
        let hint = if confirm_focused {
            format!("Enter to {confirm_label} · ←/→ or ↑/↓ to switch · Esc to cancel")
        } else {
            "Enter to cancel · ←/→ or ↑/↓ to switch · Esc to cancel".to_owned()
        };
        for line in wrap_indented_text(&hint, width, theme.muted) {
            rows.push(DockedRow::Text(line));
        }
    }

    fn push_selection_rows(
        rows: &mut Vec<DockedRow>,
        state: &PermissionDialogState,
        width: u16,
        theme: &TuiTheme,
        numbered: bool,
    ) {
        for line in wrap_indented_text("Do you want to proceed?", width, theme.text) {
            rows.push(DockedRow::Text(line));
        }
        let groups = state.choice_groups();
        let show_group_headings = groups.len() > 1;
        let focused = state.focused_action_index();
        for (group_index, group) in groups.into_iter().enumerate() {
            if show_group_headings {
                let heading_style = match group.scope {
                    PermissionChoiceScope::ThisRequest => theme.muted.add_modifier(Modifier::BOLD),
                    PermissionChoiceScope::Batch => theme.focused.add_modifier(Modifier::BOLD),
                };
                let heading = state.group_heading(group.scope);
                for line in wrap_indented_text(&heading, width, heading_style) {
                    rows.push(DockedRow::Text(line));
                }
            }
            if numbered {
                for (index, choice) in group.choices {
                    let selected = index == focused;
                    let cursor = if selected { "❯" } else { " " };
                    let label = capitalized(state.choice_label(choice));
                    let line = clip_line_to_width(
                        &Line::from_spans(vec![
                            Span::styled(format!(" {cursor} "), theme.focused),
                            Span::styled(format!("{}. ", index + 1), theme.muted),
                            Span::styled(label, if selected { theme.focused } else { theme.text }),
                        ]),
                        width,
                    );
                    rows.push(DockedRow::NumberedAction {
                        line,
                        hit_id: format!("permission-action:{index}"),
                    });
                }
            } else {
                let entries = group
                    .choices
                    .into_iter()
                    .map(|(index, choice)| ActionButtonEntry {
                        button: choice_button(state, choice),
                        hit_id: format!("permission-action:{index}"),
                        focused: index == focused,
                    })
                    .collect();
                let inner_width = width.saturating_sub(2).max(1);
                for button_row in pack_button_rows(
                    &format!("docked.permission.g{group_index}"),
                    entries,
                    inner_width,
                    ACTION_BUTTON_SPACING,
                ) {
                    rows.push(DockedRow::Buttons(button_row));
                }
            }
        }
        rows.push(DockedRow::Text(Line::default()));
        let hint = if numbered {
            "↑/↓ to choose · Enter or number to select · d/n/Esc to deny (confirms)"
        } else {
            "Tab/←/→ to choose · Enter to select · d/n/Esc to deny (confirms)"
        };
        for line in wrap_indented_text(hint, width, theme.muted) {
            rows.push(DockedRow::Text(line));
        }
    }

    /// Rows the dialog occupies.
    #[must_use]
    pub fn height(&self) -> u16 {
        u16::try_from(self.rows.len()).unwrap_or(u16::MAX)
    }

    /// Paint the dialog into `dock` and register one hit region per visible action or
    /// confirmation control, clipped to `dock`.
    pub fn paint(
        &self,
        dock: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: &TuiTheme,
        _numbered: bool,
    ) {
        if dock.width == 0 || dock.height == 0 {
            return;
        }
        frame.fill(
            LocalRect::terminal(dock),
            " ",
            theme.text.patch(Style::new()),
        );
        for (index, row) in self.rows.iter().enumerate() {
            let Ok(offset) = u16::try_from(index) else {
                return;
            };
            if offset >= dock.height {
                return;
            }
            let y = dock.y.saturating_add(offset);
            let full_row = Rect::new(dock.x, y, dock.width, 1);
            match row {
                DockedRow::Text(line) => {
                    frame.write_line(LocalRect::terminal(full_row), line);
                }
                DockedRow::NumberedAction { line, hit_id } => {
                    frame.write_line(LocalRect::terminal(full_row), line);
                    frame.push_hit(
                        HitRegion::new(hit_id.clone(), full_row)
                            .role(HitRole::Action)
                            .layer(20),
                    );
                }
                DockedRow::Buttons(button_row) => {
                    let indent = u16::from(dock.width > 2) * 2;
                    let button_rect = Rect::new(
                        dock.x.saturating_add(indent),
                        y,
                        dock.width.saturating_sub(indent),
                        1,
                    );
                    if button_rect.width > 0 {
                        paint_action_button_row(
                            button_row,
                            button_rect,
                            dock,
                            ACTION_BUTTON_SPACING,
                            frame,
                            theme,
                        );
                    }
                }
            }
        }
    }
}

/// Return the permission dialog panel area for a terminal area.
#[must_use]
#[cfg(test)]
pub fn dialog_area(area: Rect, theme: &TuiTheme) -> Rect {
    modal_frame(theme).panel_area(area)
}

fn modal_frame(theme: &TuiTheme) -> ModalFrame {
    bcode_tui_components::permission::permission_modal(theme.modal_theme())
}

#[derive(Debug, Clone)]
struct PermissionRowsInput<'a> {
    state: &'a PermissionDialogState,
    tool_name: &'a str,
    batch: Option<&'a bcode_session_view_models::PermissionBatchView>,
    agent_id: &'a str,
    risk: &'a str,
    /// What a non-tool owner asks, replacing the tool wording.
    headline: Option<String>,
    /// The non-tool owner, named in place of the tool.
    owner_subject: Option<String>,
    policy_source: Option<&'a str>,
    policy_reason: Option<&'a str>,
    resources: &'a [String],
    details: &'a [PermissionDetail],
    raw_details: Option<&'a str>,
    width: u16,
    theme: TuiTheme,
}

/// The request's opening rows: what it asks (the owner's words, or the tool wording) and who
/// asks.
fn push_request_heading(rows: &mut Vec<Line>, input: &PermissionRowsInput<'_>) {
    let heading = input
        .headline
        .clone()
        .unwrap_or_else(|| "Review this tool request before it runs.".to_owned());
    rows.extend(wrap_styled_text(&heading, input.width, input.theme.text));
    rows.push(Line::default());
    if let Some(subject) = &input.owner_subject {
        push_metadata_row(rows, "from", subject, input.width, &input.theme);
    } else {
        push_metadata_row(rows, "tool", input.tool_name, input.width, &input.theme);
    }
}

fn permission_rows(input: &PermissionRowsInput<'_>) -> Vec<Line> {
    let mut rows = Vec::new();
    push_request_heading(&mut rows, input);
    if let Some(batch) = input.batch {
        let index = batch.call_index.saturating_add(1);
        let total = batch.call_count;
        let value = match input.state.batch_remaining_count() {
            Some(remaining) if remaining < total => {
                format!("{index} of {total} ({remaining} remaining)")
            }
            _ => format!("{index} of {total}"),
        };
        push_metadata_row(&mut rows, "batch", &value, input.width, &input.theme);
    }
    push_metadata_row(
        &mut rows,
        "agent",
        input.agent_id,
        input.width,
        &input.theme,
    );
    if input.owner_subject.is_none() {
        push_metadata_row(&mut rows, "risk", input.risk, input.width, &input.theme);
    }
    if let Some(source) = input
        .policy_source
        .filter(|source| !source.trim().is_empty())
    {
        push_metadata_row(&mut rows, "policy", source, input.width, &input.theme);
    }
    if let Some(reason) = input
        .policy_reason
        .filter(|reason| !reason.trim().is_empty())
    {
        push_metadata_row(&mut rows, "reason", reason, input.width, &input.theme);
    }
    for url in input.resources {
        push_metadata_row(&mut rows, "fetch", url, input.width, &input.theme);
    }
    rows.push(Line::default());

    let detail_items = input
        .details
        .iter()
        .map(|detail| DetailItem::new(detail.label.clone(), detail.value.clone()))
        .collect::<Vec<_>>();
    rows.extend(
        LabeledDetailsComponent::new("permission.details", &detail_items)
            .styles(LabeledDetailsStyles {
                label: input.theme.muted.add_modifier(Modifier::BOLD),
                value: input.theme.text,
                continuation: input.theme.muted,
            })
            .lines(input.width),
    );

    if let Some(raw_details) = input.raw_details.filter(|raw| !raw.trim().is_empty()) {
        rows.push(Line::default());
        rows.push(clip_line_to_width(
            &Line::from_spans(vec![Span::styled(
                "raw details",
                input.theme.muted.add_modifier(Modifier::BOLD),
            )]),
            input.width,
        ));
        for line in raw_details.lines().take(8) {
            push_wrapped_rows(
                &mut rows,
                &[Span::styled("  ", input.theme.muted)],
                line,
                input.width,
                input.theme.muted,
            );
        }
    }

    rows
}

fn modal_selection_hint(state: &PermissionDialogState) -> String {
    format!(
        "tab/←/→ choose · enter {} · d/n/esc deny (confirms){}",
        state.focused_label(),
        if matches!(state.origin(), PermissionOrigin::Managed { .. }) {
            " · ctrl+c deny and stop"
        } else {
            ""
        }
    )
}

fn push_metadata_row(rows: &mut Vec<Line>, label: &str, value: &str, width: u16, theme: &TuiTheme) {
    push_wrapped_rows(
        rows,
        &[
            Span::styled(
                format_label(label),
                theme.muted.add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", theme.muted),
        ],
        value,
        width,
        theme.text,
    );
}

fn push_wrapped_rows(rows: &mut Vec<Line>, prefix: &[Span], text: &str, width: u16, style: Style) {
    let max_width = usize::from(width.max(1));
    let prefix_width: usize = prefix.iter().map(|span| display_width(&span.content)).sum();
    if prefix_width >= max_width || max_width <= 2 {
        let mut spans = prefix.to_owned();
        spans.push(Span::styled(text, style));
        rows.extend(bmux_tui::text::wrap_line_bounded(
            &Line::from_spans(spans),
            bmux_tui::text::TextWrapGeometry::uniform(max_width),
            bmux_tui::text::TextWrap::Word,
        ));
        return;
    }
    let first_width = max_width.saturating_sub(prefix_width).max(1);
    let next_width = max_width.saturating_sub(2).max(1);
    for (index, chunk) in bmux_tui::text::wrap_line_bounded(
        &Line::raw(text),
        bmux_tui::text::TextWrapGeometry::with_continuation(first_width, next_width),
        bmux_tui::text::TextWrap::Word,
    )
    .into_iter()
    .enumerate()
    {
        let chunk = chunk.plain_text();
        if index == 0 {
            let mut spans = prefix.to_owned();
            spans.push(Span::styled(chunk, style));
            rows.push(Line::from_spans(spans));
        } else {
            rows.push(Line::from_spans(vec![
                Span::styled("  ", style),
                Span::styled(chunk, style),
            ]));
        }
    }
}

fn wrap_styled_text(text: &str, width: u16, style: Style) -> Vec<Line> {
    let max_width = usize::from(width.max(1));
    bmux_tui::text::wrap_line_bounded(
        &Line::from_spans(vec![Span::styled(text.to_owned(), style)]),
        bmux_tui::text::TextWrapGeometry::uniform(max_width),
        bmux_tui::text::TextWrap::Word,
    )
}

fn wrap_indented_text(text: &str, width: u16, style: Style) -> Vec<Line> {
    let max_width = usize::from(width.max(1));
    if max_width <= 1 {
        return wrap_styled_text(text, width, style);
    }
    let body_width = max_width.saturating_sub(1);
    bmux_tui::text::wrap_line_bounded(
        &Line::from_spans(vec![Span::styled(text.to_owned(), style)]),
        bmux_tui::text::TextWrapGeometry::uniform(body_width),
        bmux_tui::text::TextWrap::Word,
    )
    .into_iter()
    .map(|line| {
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(Span::raw(" "));
        spans.extend(line.spans);
        Line::from_spans(spans)
    })
    .collect()
}

fn clip_line_to_width(line: &Line, width: u16) -> Line {
    line.viewport(0, usize::from(width))
}

fn clip_rect(area: Rect, bounds: Rect) -> Option<Rect> {
    let x0 = area.x.max(bounds.x);
    let y0 = area.y.max(bounds.y);
    let x1 = area.right().min(bounds.right());
    let y1 = area.bottom().min(bounds.bottom());
    let width = x1.saturating_sub(x0);
    let height = y1.saturating_sub(y0);
    (width > 0 && height > 0).then(|| Rect::new(x0, y0, width, height))
}

fn measure_action_row_width(buttons: &[ActionButton], spacing: u16) -> u16 {
    ActionRow::new(buttons)
        .spacing(spacing)
        .action_areas(Rect::new(0, 0, u16::MAX, 1))
        .last()
        .map_or(0, |area| area.right())
}

fn pack_button_rows(
    id_prefix: &str,
    entries: Vec<ActionButtonEntry>,
    max_width: u16,
    spacing: u16,
) -> Vec<ActionButtonRow> {
    let mut packed = Vec::new();
    let mut current_buttons = Vec::new();
    let mut current_hit_ids = Vec::new();
    let mut current_focused = None;

    for entry in entries {
        if !current_buttons.is_empty() {
            let mut candidate = current_buttons.clone();
            candidate.push(entry.button.clone());
            if measure_action_row_width(&candidate, spacing) > max_width {
                let row_index = packed.len();
                packed.push(ActionButtonRow {
                    component_id: format!("{id_prefix}.{row_index}"),
                    buttons: std::mem::take(&mut current_buttons),
                    hit_ids: std::mem::take(&mut current_hit_ids),
                    focused: current_focused.take(),
                });
            }
        }
        if entry.focused {
            current_focused = Some(current_buttons.len());
        }
        current_buttons.push(entry.button);
        current_hit_ids.push(entry.hit_id);
    }

    if !current_buttons.is_empty() {
        let row_index = packed.len();
        packed.push(ActionButtonRow {
            component_id: format!("{id_prefix}.{row_index}"),
            buttons: current_buttons,
            hit_ids: current_hit_ids,
            focused: current_focused,
        });
    }
    packed
}

fn paint_action_button_row(
    row: &ActionButtonRow,
    row_rect: Rect,
    clip_bounds: Rect,
    spacing: u16,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    if row_rect.width == 0 || row_rect.height == 0 {
        return;
    }
    let mut actions = ActionRowState::new();
    actions.set_focused(row.focused);
    let actions = std::cell::Cell::new(actions);
    let component = ActionRowComponent::new(row.component_id.clone(), &row.buttons, &actions)
        .spacing(spacing)
        .styles(action_styles(theme));
    let layout = component.layout(Constraints::tight(row_rect.size()), &mut LayoutCx::new());
    frame.with_child(
        i32::from(row_rect.x),
        i64::from(row_rect.y),
        LocalRect::new(0, 0, row_rect.width, row_rect.height),
        |cx| component.paint(&layout, cx),
    );
    let areas = ActionRow::new(&row.buttons)
        .spacing(spacing)
        .action_areas(row_rect);
    for (hit_id, area) in row.hit_ids.iter().zip(areas) {
        if let Some(clipped) = clip_rect(area, clip_bounds) {
            frame.push_hit(
                HitRegion::new(hit_id.clone(), clipped)
                    .role(HitRole::Action)
                    .layer(20),
            );
        }
    }
}

fn choice_button(state: &PermissionDialogState, choice: PermissionChoice) -> ActionButton {
    let id = match choice {
        PermissionChoice::Approve => "approve".to_owned(),
        PermissionChoice::ApproveBatch => "approve_batch".to_owned(),
        PermissionChoice::RememberAllow => "remember_allow".to_owned(),
        PermissionChoice::RememberOption(index) => format!("remember_option_{index}"),
        PermissionChoice::Deny => "deny".to_owned(),
        PermissionChoice::DenyBatch => "deny_batch".to_owned(),
        PermissionChoice::RememberDeny => "remember_deny".to_owned(),
    };
    ActionButton::new(id, capitalized(state.choice_label(choice)))
}

fn capitalized(label: &str) -> String {
    let mut chars = label.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The subject rows of a docked dialog: the URLs a request fetches, else its details (or raw
/// arguments), bounded.
fn docked_subject(
    permission: &bcode_session_view_models::PermissionView,
    presentation: &super::permission_present::PermissionPresentation,
    width: u16,
) -> Vec<String> {
    let subject = if !permission.resources.is_empty() {
        resource_rows(
            &permission.resources,
            width.saturating_sub(1),
            DOCKED_RESOURCE_ROWS,
        )
    } else if presentation.details.is_empty() {
        presentation
            .raw_details
            .as_deref()
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    } else {
        presentation
            .details
            .iter()
            .flat_map(|detail| detail.value.lines().map(str::to_owned).collect::<Vec<_>>())
            .collect()
    };
    let subject_rows = if permission.resources.is_empty() {
        DOCKED_SUBJECT_ROWS
    } else {
        DOCKED_RESOURCE_ROWS
    };
    subject.into_iter().take(subject_rows).collect()
}

/// Most rows the resources of a request take in a docked dialog.
const DOCKED_RESOURCE_ROWS: usize = 16;

/// The rows listing the resources a request reaches (URLs it fetches), wrapped to `width`
/// and bounded to `max_rows` (the last row then counts what is not shown).
fn resource_rows(resources: &[String], width: u16, max_rows: usize) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut rows = vec![format!(
        "Fetches {} URL{}:",
        resources.len(),
        if resources.len() == 1 { "" } else { "s" }
    )];
    for (index, url) in resources.iter().enumerate() {
        let wrapped = bmux_tui::text::wrap_line_bounded(
            &Line::raw(url.clone()),
            bmux_tui::text::TextWrapGeometry::uniform(width.saturating_sub(2).max(1)),
            bmux_tui::text::TextWrap::Word,
        );
        if rows.len() + wrapped.len() > max_rows.saturating_sub(1) {
            rows.push(format!("… and {} more", resources.len() - index));
            break;
        }
        rows.extend(
            wrapped
                .into_iter()
                .map(|line| format!("  {}", line.plain_text())),
        );
    }
    rows
}

const fn action_styles(theme: &TuiTheme) -> ActionRowStyles {
    ActionRowStyles {
        normal: theme.text,
        focused: theme.selection.add_modifier(Modifier::BOLD),
        hovered: theme.text.add_modifier(Modifier::UNDERLINE),
        pressed: theme.selection.add_modifier(Modifier::BOLD),
        disabled: theme.muted,
    }
}

fn format_label(label: &str) -> String {
    format!("{label:>5}:")
}

#[cfg(test)]
mod tests {
    use bcode_session_models::SessionId;
    use bcode_session_view_models::{PermissionBatchView, PermissionView};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::geometry::Point;
    use uuid::Uuid;

    use super::{
        CONFIRM_CANCEL_HIT_ID, CONFIRM_DENY_HIT_ID, DockedDialog, dialog_area,
        render_permission_dialog,
    };
    use crate::keymap::BmuxAction;
    use crate::permission_dialog::PermissionDialogState;
    use crate::render::TuiTheme;

    fn render_modal_text_and_hits(
        state: &PermissionDialogState,
        width: u16,
        height: u16,
    ) -> (String, Vec<bmux_tui::hit::HitRegion>) {
        let mut buffer = Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, width, height));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        render_permission_dialog(
            state,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            &TuiTheme::for_agent("test", None, false),
        );
        let hits = frame.hits().regions().to_vec();
        let rendered = (0..height)
            .filter_map(|row| frame.buffer().row_symbols(row))
            .collect::<Vec<_>>()
            .join("\n");
        (rendered, hits)
    }

    #[test]
    fn dialog_area_scales_beyond_old_tiny_modal() {
        let area = dialog_area(
            bmux_tui::geometry::Rect::new(0, 0, 140, 50),
            &TuiTheme::for_agent("test", None, false),
        );

        assert!(area.width > 76);
        assert!(area.height > 14);
    }

    #[test]
    fn rendered_actions_register_exact_hit_regions_for_every_variant() {
        let state = PermissionDialogState::new(PermissionView {
            permission_id: "perm-actions".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-actions".to_owned(),
            tool_name: "shell.run".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"command":"cargo check"}"#.to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-actions".to_owned(),
                call_index: 0,
                call_count: 2,
            }),
            agent_id: "build".to_owned(),
            title: Some("Permission requested: shell.run".to_owned()),
            policy_source: Some("skill".to_owned()),
            detail: None,
            resolved: false,
            approved: None,
            can_remember: true,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        });
        let mut buffer = Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, 120, 35));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);

        render_permission_dialog(
            &state,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            &TuiTheme::for_agent("test", None, false),
        );

        let action_hits = frame
            .hits()
            .regions()
            .iter()
            .filter(|hit| hit.id.as_str().starts_with("permission-action:"))
            .collect::<Vec<_>>();
        assert_eq!(action_hits.len(), 6);
        for (index, hit) in action_hits.into_iter().enumerate() {
            let event = MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(hit.area.x, hit.area.y),
            );
            let expected = format!("permission-action:{index}");
            assert_eq!(
                frame
                    .hits()
                    .hit_mouse(event)
                    .map(|resolved| resolved.id().as_str().to_owned()),
                Some(expected)
            );
        }
    }

    #[test]
    fn shell_permission_renders_semantic_fields_not_raw_json() {
        let state = PermissionDialogState::new(PermissionView {
            permission_id: "perm-1".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-1".to_owned(),
            tool_name: "shell.run".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"command":"cargo check --workspace","cwd":"/repo"}"#.to_owned(),
            batch: None,
            agent_id: "build".to_owned(),
            title: Some("Permission requested: shell.run".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        });
        let (rendered, _) = render_modal_text_and_hits(&state, 100, 30);

        assert!(rendered.contains("cargo check --workspace"));
        assert!(!rendered.contains("{\"command\""));
    }

    #[test]
    fn batched_permission_renders_grouped_per_item_and_batch_actions_with_remaining_count() {
        let state = PermissionDialogState::new(PermissionView {
            permission_id: "perm-batch".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-2".to_owned(),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"task":"audit"}"#.to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-1".to_owned(),
                call_index: 1,
                call_count: 5,
            }),
            agent_id: "build".to_owned(),
            title: Some("Permission requested: harness.delegate".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        })
        .with_batch_remaining(4);
        let (rendered, hits) = render_modal_text_and_hits(&state, 110, 34);

        assert!(rendered.contains("2 of 5 (4 remaining)"), "{rendered}");
        assert!(rendered.contains("This request (2 of 5)"), "{rendered}");
        assert!(
            rendered.contains("Remaining batch (4 of 5 requests)"),
            "{rendered}"
        );
        assert!(rendered.contains("Approve once"), "{rendered}");
        assert!(rendered.contains("Deny once"), "{rendered}");
        assert!(rendered.contains("Approve batch"), "{rendered}");
        assert!(rendered.contains("Deny batch"), "{rendered}");

        let per_item_y = hits
            .iter()
            .find(|hit| hit.id.as_str() == "permission-action:0")
            .expect("approve once hit")
            .area
            .y;
        let batch_y = hits
            .iter()
            .find(|hit| hit.id.as_str() == "permission-action:2")
            .expect("approve batch hit")
            .area
            .y;
        assert!(
            batch_y > per_item_y,
            "batch actions must appear on a distinct row below per-item actions"
        );
    }

    #[test]
    fn decline_confirmation_renders_visible_prompt_and_confirm_cancel_hits_in_modal_and_docked() {
        let mut state = PermissionDialogState::new(PermissionView {
            permission_id: "perm-batch".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-1".to_owned(),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"task":"audit"}"#.to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-1".to_owned(),
                call_index: 0,
                call_count: 5,
            }),
            agent_id: "build".to_owned(),
            title: Some("Delegate task".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        });
        let _ = state.handle_action(BmuxAction::PermissionDeny);

        let (modal_rendered, modal_hits) = render_modal_text_and_hits(&state, 100, 30);
        assert!(
            modal_rendered.contains("Confirm decline: deny ONLY this request (1 of 5)?"),
            "{modal_rendered}"
        );
        assert!(
            modal_rendered.contains("Confirm deny once"),
            "{modal_rendered}"
        );
        assert!(modal_rendered.contains("Cancel"), "{modal_rendered}");
        let modal_ids: Vec<_> = modal_hits
            .iter()
            .filter(|hit| hit.id.as_str().starts_with("permission-confirm:"))
            .map(|hit| hit.id.as_str())
            .collect();
        assert_eq!(modal_ids, vec![CONFIRM_DENY_HIT_ID, CONFIRM_CANCEL_HIT_ID]);

        for numbered in [true, false] {
            let theme = TuiTheme::for_agent("test", None, false);
            let dialog = DockedDialog::new(&state, 70, &theme, numbered);
            let height = dialog.height();
            let dock = bmux_tui::geometry::Rect::new(0, 0, 70, height);
            let mut buffer = Buffer::empty(dock);
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            dialog.paint(
                dock,
                &mut bmux_tui::paint::PaintCx::new(&mut frame),
                &theme,
                numbered,
            );
            let text = (0..height)
                .filter_map(|row| frame.buffer().row_symbols(row))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.contains("Confirm decline: deny ONLY this request (1 of 5)?"),
                "{text}"
            );
            let confirm_hits: Vec<_> = frame
                .hits()
                .regions()
                .iter()
                .filter(|hit| hit.id.as_str().starts_with("permission-confirm:"))
                .collect();
            let hit_ids: Vec<_> = confirm_hits.iter().map(|hit| hit.id.as_str()).collect();
            assert_eq!(hit_ids, vec![CONFIRM_DENY_HIT_ID, CONFIRM_CANCEL_HIT_ID]);
            for hit in confirm_hits {
                let event = MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    Point::new(hit.area.x, hit.area.y),
                );
                assert_eq!(
                    frame
                        .hits()
                        .hit_mouse(event)
                        .map(|resolved| resolved.id().as_str().to_owned()),
                    Some(hit.id.as_str().to_owned())
                );
            }
        }
    }

    fn page_state(owned: bool) -> PermissionDialogState {
        PermissionDialogState::new(PermissionView {
            permission_id: "perm-page".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: String::new(),
            tool_name: "page".to_owned(),
            producer_plugin_id: Some("bcode.page".to_owned()),
            arguments_json:
                r#"{"page_id":"chart","urls":["https://cdn.jsdelivr.net/npm/chart.js"]}"#.to_owned(),
            batch: None,
            agent_id: "build".to_owned(),
            title: Some("Permission requested: page".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: true,
            resources: vec!["https://cdn.jsdelivr.net/npm/chart.js".to_owned()],
            remember_options: Vec::new(),
            owner: owned.then(|| bcode_session_models::PermissionOwner::Page {
                page_id: "chart".to_owned(),
                source_digest: "digest".to_owned(),
                message_sequence: 1,
            }),
            settlement: None,
        })
    }

    #[test]
    fn page_requests_are_worded_for_the_page_and_tool_requests_keep_their_wording() {
        let theme = TuiTheme::for_agent("test", None, false);
        let modal = |state: &PermissionDialogState| render_modal_text_and_hits(state, 110, 32).0;
        let docked = |state: &PermissionDialogState| {
            let dialog = DockedDialog::new(state, 90, &theme, true);
            let dock = bmux_tui::geometry::Rect::new(0, 0, 90, dialog.height());
            let mut buffer = Buffer::empty(dock);
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            dialog.paint(
                dock,
                &mut bmux_tui::paint::PaintCx::new(&mut frame),
                &theme,
                true,
            );
            (0..dock.height)
                .filter_map(|row| frame.buffer().row_symbols(row))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let headline = "This page wants to load 1 external resource from cdn.jsdelivr.net";
        let page = page_state(true);
        for rendered in [modal(&page), docked(&page)] {
            assert!(rendered.contains(headline), "{rendered}");
            assert!(!rendered.contains("tool request"), "{rendered}");
        }
        assert!(modal(&page).contains("page chart"));
        let tool = page_state(false);
        assert!(modal(&tool).contains("Review this tool request before it runs."));
        assert!(!modal(&tool).contains(headline));
        assert!(docked(&tool).contains("Permission requested: page"));
        // What the call does, which its arguments do not tell, shows in both.
        let mut view = shell_state().permission().clone();
        view.tool_name = "page_open".to_owned();
        view.arguments_json = r#"{"page_id":"report"}"#.to_owned();
        view.detail = Some("Opens page `report` in your browser (the policy asks)".to_owned());
        let open = PermissionDialogState::new(view);
        for rendered in [modal(&open), docked(&open)] {
            assert!(
                rendered.contains("Opens page `report` in your browser"),
                "{rendered}"
            );
        }
    }

    fn shell_state() -> PermissionDialogState {
        PermissionDialogState::new(PermissionView {
            permission_id: "perm-1".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-1".to_owned(),
            tool_name: "shell.run".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"command":"cargo check --workspace"}"#.to_owned(),
            batch: None,
            agent_id: "build".to_owned(),
            title: Some("Bash command".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        })
    }

    fn docked_for(
        state: &PermissionDialogState,
        numbered: bool,
        width: u16,
    ) -> (Vec<String>, Vec<bmux_tui::hit::HitRegion>, u16) {
        let theme = TuiTheme::for_agent("test", None, false);
        let dialog = DockedDialog::new(state, width, &theme, numbered);
        let height = dialog.height();
        let dock = bmux_tui::geometry::Rect::new(0, 2, width, height);
        let mut buffer = Buffer::empty(bmux_tui::geometry::Rect::new(0, 0, width, height + 2));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        dialog.paint(
            dock,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            &theme,
            numbered,
        );
        let hits = frame.hits().regions().to_vec();
        let rows = (2..height + 2)
            .filter_map(|row| frame.buffer().row_symbols(row))
            .map(|row| row.trim_end().to_owned())
            .collect();
        (rows, hits, height)
    }

    #[test]
    fn docked_numbered_dialog_lists_one_action_per_row_with_matching_hits() {
        let (rows, hits, height) = docked_for(&shell_state(), true, 60);
        assert_eq!(rows.len(), usize::from(height));
        assert_eq!(rows[0], "─".repeat(60));
        assert_eq!(rows[1], " Bash command");
        assert!(
            rows.contains(&" cargo check --workspace".to_owned()),
            "{rows:?}"
        );
        let approve = rows
            .iter()
            .position(|row| row == " ❯ 1. Approve")
            .expect("first action");
        assert_eq!(rows[approve + 1], "   2. Deny");
        assert_eq!(hits.len(), 2);
        for (index, hit) in hits.iter().enumerate() {
            assert_eq!(hit.id.as_str(), format!("permission-action:{index}"));
            assert_eq!(hit.area.y, 2 + u16::try_from(approve + index).expect("row"));
        }
    }

    #[test]
    fn docked_buttons_register_one_hit_per_button_on_their_row() {
        let (rows, hits, _) = docked_for(&shell_state(), false, 60);
        let row = rows
            .iter()
            .position(|row| row.contains("[ Approve ]"))
            .expect("buttons");
        let action_hits: Vec<_> = hits
            .iter()
            .filter(|hit| hit.id.as_str().starts_with("permission-action:"))
            .collect();
        assert_eq!(action_hits.len(), 2);
        for hit in &action_hits {
            let y = usize::from(hit.area.y - 2);
            assert_eq!(y, row);
            let text: String = rows[row]
                .chars()
                .skip(usize::from(hit.area.x))
                .take(usize::from(hit.area.width))
                .collect();
            assert!(text.starts_with("[ ") && text.ends_with(" ]"), "{text:?}");
        }
    }

    #[test]
    fn docked_dialogs_stay_inside_narrow_and_zero_docks_with_unicode_and_batches() {
        let unicode_batch = PermissionDialogState::new(PermissionView {
            permission_id: "perm-unicode".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-u".to_owned(),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"task":"日本語テスト 🚀 cafe\u0301"}"#.to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-u".to_owned(),
                call_index: 1,
                call_count: 5,
            }),
            agent_id: "build".to_owned(),
            title: Some("日本語 🚀 cafe\u{0301}".to_owned()),
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: true,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        });

        for numbered in [true, false] {
            for width in [0_u16, 1, 4, 12, 24] {
                let (rows, hits, _) = docked_for(&unicode_batch, numbered, width);
                for row in &rows {
                    assert!(
                        bmux_tui::text_width::display_width(row) <= usize::from(width),
                        "numbered={numbered} width={width} row={row:?}"
                    );
                }
                for hit in hits {
                    assert!(hit.area.width > 0 && hit.area.height > 0);
                    assert!(hit.area.right() <= width);
                }
            }
        }
    }

    #[test]
    fn modal_dialogs_stay_bounded_at_zero_tiny_and_resized_dimensions() {
        let mut batched = PermissionDialogState::new(PermissionView {
            permission_id: "perm-resize".to_owned(),
            session_id: Some(SessionId(Uuid::nil())),
            tool_call_id: "call-r".to_owned(),
            tool_name: "harness.delegate".to_owned(),
            producer_plugin_id: None,
            arguments_json: r#"{"task":"世界 🌍 e\u0301"}"#.to_owned(),
            batch: Some(PermissionBatchView {
                batch_id: "batch-r".to_owned(),
                call_index: 0,
                call_count: 5,
            }),
            agent_id: "build".to_owned(),
            title: Some("世界 🌍 e\u{0301}".to_owned()),
            policy_source: Some("policy".to_owned()),
            detail: Some("requires approval".to_owned()),
            resolved: false,
            approved: None,
            can_remember: true,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        });

        for confirming in [false, true] {
            if confirming {
                let _ = batched.handle_action(BmuxAction::PermissionDeny);
            }
            for (width, height) in [(0, 0), (1, 1), (8, 4), (24, 10), (48, 14), (120, 35)] {
                let (_, hits) = render_modal_text_and_hits(&batched, width, height);
                for hit in hits {
                    assert!(hit.area.width > 0 && hit.area.height > 0);
                    assert!(hit.area.right() <= width, "{hit:?} exceeds width {width}");
                    assert!(
                        hit.area.bottom() <= height,
                        "{hit:?} exceeds height {height}"
                    );
                }
            }
        }
    }
}
