//! Painting of the background jobs view.
//!
//! One modal shows the jobs, the log of the selected one, a line for the question or a notice,
//! and the actions. [`regions`] places these parts once; painting and hit regions both use it.
//! Wrapping, clipping and scrolling of the log are those of the BMUX text view.

use std::cell::Cell;

use bcode_session_models::{BackgroundJob, BackgroundJobState};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutId};
use bmux_tui::composition::Stack;
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;
use bmux_tui_components::action_row::{
    ActionButton, ActionRowComponent, ActionRowState, ActionRowStyles,
};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing};
use bmux_tui_components::scroll_view::{ScrollView, ScrollViewState};
use bmux_tui_components::scrollbar_layout::ScrollbarAxisLayoutMode;
use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy, TextViewStyles};

use super::jobs_dialog::{JobsDialogState, KEYMAP_SCOPE, PaintedLog, row_hit_id};
use super::keymap::BmuxKeyMap;
use super::render::TuiTheme;

/// Identity of the action buttons; a button's hit region adds `.` and its action.
pub const ACTIONS_ID: &str = "jobs.actions";
const LOG_ID: &str = "jobs.log";
const LOG_HIT_ID: &str = "jobs-log";
const MIN_SIZE: Size = Size::new(40, 10);
const MAX_SIZE: Size = Size::new(140, 44);
/// Job rows shown at most before the list scrolls.
const MAX_LIST_ROWS: u16 = 8;
/// Below this width the state and run time are not aligned in columns.
const MIN_COLUMNS_WIDTH: u16 = 48;

/// Where the parts of the view are, from top to bottom. Parts that do not fit are empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Regions {
    list: Rect,
    title: Rect,
    log: Rect,
    message: Rect,
    actions: Rect,
}

/// Place the parts in `content` for `jobs` jobs. What asks or acts comes first when rows are
/// scarce: the actions, the message, the list, then the log.
fn regions(content: Rect, jobs: usize) -> Regions {
    let mut left = content.height;
    let mut take = |rows: u16| {
        let rows = rows.min(left);
        left -= rows;
        rows
    };
    let actions = take(1);
    let message = take(1);
    let wanted = u16::try_from(jobs.max(1))
        .unwrap_or(u16::MAX)
        .min(MAX_LIST_ROWS)
        // The log keeps at least half of the room once there is more than a row of each.
        .min((content.height / 2).max(1));
    let list = take(wanted);
    let title = take(1);
    let log = left;
    let mut y = content.y;
    let mut next = |rows: u16| {
        let area = Rect::new(content.x, y, content.width, rows);
        y = y.saturating_add(rows);
        area
    };
    Regions {
        list: next(list),
        title: next(title),
        log: next(log),
        message: next(message),
        actions: next(actions),
    }
}

/// The log's text view. Painting adds styles only, so scrolling sees the painted geometry.
pub fn log_view<'a, 'state>(
    lines: &'a [Line],
    scroll: &'state Cell<ScrollViewState>,
) -> TextViewComponent<'a, 'state> {
    TextViewComponent::new(LOG_ID, lines, scroll)
        .policy(
            TextViewPolicy::scrollable()
                .vertical_scrollbar(ScrollbarAxisLayoutMode::OverlayOnOverflow),
        )
        .empty("No output yet")
}

/// Paint the view over `frame`.
pub fn render_jobs_dialog(
    state: &mut JobsDialogState,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
    keymap: &BmuxKeyMap,
) {
    state.set_painted_log(None);
    let parent = Rect::new(0, 0, frame.area().width, frame.area().height);
    let modal = ModalFrame::new(
        ModalSizing::new(MIN_SIZE, MAX_SIZE, Insets::all(2)),
        theme.modal_theme(),
    )
    .title(" Background jobs ")
    .padding(Insets::new(0, 1, 0, 1));
    let content = modal.content_area(parent);
    let content_size = content.size();
    // The modal owns border, title and opacity; its parts are painted into its content area.
    let filler = bmux_tui::composition::SizeBox::new(Stack::new())
        .min_width(content_size.width.into())
        .min_height(content_size.height.into());
    let component = ModalFrameComponent::new("jobs", modal, filler);
    let layout = component.layout(Constraints::tight(parent.size()), &mut LayoutCx::new());
    component.paint(&layout, frame);
    if content.is_empty() {
        return;
    }
    let regions = regions(content, state.jobs().len());
    paint_list(state, regions.list, frame, theme);
    write(regions.title, &log_title(state, theme), frame, theme);
    paint_log(state, regions.log, frame, theme);
    if let Some(message) = message_line(state, theme) {
        write(regions.message, &message, frame, theme);
    }
    paint_actions(state, regions.actions, frame, theme, keymap);
}

fn write(area: Rect, line: &Line, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
    if !area.is_empty() {
        frame.write_line_with_fallback_style(LocalRect::terminal(area), line, theme.overlay);
    }
}

fn paint_list(
    state: &mut JobsDialogState,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    if area.is_empty() {
        return;
    }
    if state.jobs().is_empty() {
        let text = if state.is_loaded() {
            "This session has no background jobs"
        } else {
            "Loading…"
        };
        write(
            area,
            &Line::from_spans([Span::styled(text, theme.muted)]),
            frame,
            theme,
        );
        return;
    }
    let first = state.first_visible_job(usize::from(area.height));
    let selected = state.selected().map(|job| job.job.clone());
    let visible = state
        .jobs()
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take(usize::from(area.height))
        .collect::<Vec<_>>();
    let columns = Columns::of(&visible, area.width);
    for (row, job) in visible.into_iter().enumerate() {
        let row = Rect::new(
            area.x,
            area.y
                .saturating_add(u16::try_from(row).unwrap_or(u16::MAX)),
            area.width,
            1,
        );
        let line = job_line(job, selected.as_ref() == Some(&job.job), columns, theme)
            .truncate(usize::from(area.width));
        write(row, &line, frame, theme);
        frame.push_hit(HitRegion::new(row_hit_id(&job.job), row).role(HitRole::Action));
    }
}

/// Widths of the state and run time columns; zero does not align them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Columns {
    state: usize,
    runtime: usize,
}

impl Columns {
    fn of(jobs: &[&BackgroundJob], width: u16) -> Self {
        if width < MIN_COLUMNS_WIDTH {
            return Self {
                state: 0,
                runtime: 0,
            };
        }
        let widest = |text: fn(&BackgroundJob) -> String| {
            jobs.iter()
                .map(|job| Line::from(text(job)).width())
                .max()
                .unwrap_or(0)
        };
        Self {
            state: widest(BackgroundJob::state_text),
            runtime: widest(runtime_text),
        }
    }
}

fn runtime_text(job: &BackgroundJob) -> String {
    job.runtime_text().unwrap_or_else(|| "?".to_owned())
}

fn job_line(job: &BackgroundJob, selected: bool, columns: Columns, theme: &TuiTheme) -> Line {
    let emphasis = |style: Style| {
        if selected {
            theme.selection.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    };
    let state = Line::from(job.state_text());
    let runtime = Line::from(runtime_text(job));
    let state_gap = " ".repeat(columns.state.saturating_sub(state.width()) + 2);
    let runtime_gap = " ".repeat(columns.runtime.saturating_sub(runtime.width()));
    Line::from_spans([
        Span::styled(if selected { "› " } else { "  " }, emphasis(theme.border)),
        Span::styled(job.state_text(), emphasis(state_style(job, theme))),
        Span::styled(state_gap + &runtime_gap, emphasis(theme.text)),
        Span::styled(runtime_text(job), emphasis(theme.muted)),
        Span::styled("  ", emphasis(theme.text)),
        Span::styled(job.command.clone(), emphasis(theme.text)),
    ])
}

const fn state_style(job: &BackgroundJob, theme: &TuiTheme) -> Style {
    match job.state {
        BackgroundJobState::Running => theme.info,
        _ if job.can_stop() => theme.warning,
        BackgroundJobState::Exited if matches!(job.exit_code, Some(0)) => theme.success,
        BackgroundJobState::Exited if job.stop_cause.is_some() => theme.warning,
        BackgroundJobState::Exited | BackgroundJobState::Lost => theme.error,
    }
}

fn log_title(state: &JobsDialogState, theme: &TuiTheme) -> Line {
    let Some(job) = state.selected() else {
        return Line::default();
    };
    let mut notes = Vec::new();
    if state
        .log()
        .is_some_and(super::jobs_dialog::JobLog::omits_start)
    {
        notes.push("end of the log");
    }
    if job.output_truncated {
        notes.push("later output was discarded");
    }
    if job.is_running() && state.scroll().get().follows_bottom() {
        notes.push("following");
    }
    let mut spans = vec![Span::styled(
        "Log",
        theme.border.add_modifier(Modifier::BOLD),
    )];
    if !notes.is_empty() {
        spans.push(Span::styled(
            format!(" · {}", notes.join(" · ")),
            theme.muted,
        ));
    }
    if let Some(error) = &job.error {
        spans.push(Span::styled(format!(" · {error}"), theme.error));
    }
    Line::from_spans(spans)
}

fn paint_log(
    state: &mut JobsDialogState,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    let Some(log) = state.log().filter(|_| !area.is_empty()) else {
        return;
    };
    let view = log_view(log.lines(), state.scroll()).styles(TextViewStyles {
        text: theme.text.patch(theme.overlay),
        empty: theme.muted.patch(theme.overlay),
        background: theme.overlay,
        scrollbar: TextViewStyles::default().scrollbar,
    });
    let viewport_id: LayoutId = view.viewport_id();
    let layout = view.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    let Some(viewport) = layout.find(&viewport_id).cloned() else {
        return;
    };
    let mut scroll = state.scroll().get();
    ScrollView::new().reconcile(&viewport, &mut scroll);
    state.scroll().set(scroll);
    frame.push_hit(HitRegion::new(LOG_HIT_ID, area).role(HitRole::Scroll));
    frame.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| view.paint(&layout, cx),
    );
    state.set_painted_log(Some(PaintedLog {
        area,
        layout,
        viewport,
    }));
}

fn message_line(state: &JobsDialogState, theme: &TuiTheme) -> Option<Line> {
    if let Some(job) = state.question() {
        return Some(Line::from_spans([
            Span::styled(
                "Stop this job? ",
                theme.warning.add_modifier(Modifier::BOLD),
            ),
            Span::styled(job.command.clone(), theme.text),
        ]));
    }
    let notice = state.notice()?;
    Some(Line::from_spans([Span::styled(notice, theme.warning)]))
}

fn paint_actions(
    state: &JobsDialogState,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
    keymap: &BmuxKeyMap,
) {
    if area.is_empty() {
        return;
    }
    let button = |action: &str, label: &str| {
        ActionButton::new(
            action,
            format!("{label} {}", keymap.hint(KEYMAP_SCOPE, action)),
        )
    };
    let mut buttons = Vec::new();
    if state.question().is_some() {
        buttons.push(button("tui.control.submit", "Stop it"));
        buttons.push(button("tui.control.cancel", "Keep it"));
    } else {
        buttons.push(button("tui.control.cancel", "Close"));
        if let Some(job) = state.selected() {
            if job.can_stop() {
                buttons.push(button("tui.jobs.stop", "Stop"));
            }
            if job.is_running() && job.holds_turn {
                buttons.push(button("tui.jobs.leaveRunning", "Let turn end"));
            }
            if !state.scroll().get().follows_bottom() {
                buttons.push(button("tui.control.end", "To end"));
            }
        }
    }
    let row_state = Cell::new(ActionRowState::new());
    let row = ActionRowComponent::new(ACTIONS_ID, &buttons, &row_state).styles(ActionRowStyles {
        normal: theme.text.patch(theme.overlay),
        focused: theme.focused,
        hovered: theme.focused,
        pressed: theme.focused,
        disabled: theme.muted,
    });
    let layout = row.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    frame.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| row.paint(&layout, cx),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_stay_inside_and_never_overlap() {
        for height in 0..30 {
            for jobs in [0, 1, 3, 100] {
                let content = Rect::new(3, 2, 20, height);
                let parts = regions(content, jobs);
                let mut y = content.y;
                for part in [
                    parts.list,
                    parts.title,
                    parts.log,
                    parts.message,
                    parts.actions,
                ] {
                    assert_eq!((part.x, part.y, part.width), (3, y, 20));
                    y += part.height;
                }
                assert_eq!(y, content.y + height, "height {height}, {jobs} jobs");
                assert_eq!(parts.actions.height, height.min(1));
            }
        }
    }
}
