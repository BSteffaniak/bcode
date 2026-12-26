//! Rendering for the onboarding setup-map shell.

use bcode_settings::{SettingsDbHealth, SetupReadinessReport};
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;

use super::onboarding::{OnboardingSectionDetail, OnboardingShell};
use super::theme::PresentedTheme;

const HERO_HEIGHT: u16 = 4;

/// Return the board viewport area for a terminal area.
#[must_use]
pub const fn onboarding_board_area(area: Rect) -> Rect {
    let content_y = area.y.saturating_add(HERO_HEIGHT).saturating_add(1);
    let footer_height = 3;
    let content_height = area
        .height
        .saturating_sub(HERO_HEIGHT)
        .saturating_sub(footer_height)
        .saturating_sub(2);
    let map_width = area.width.saturating_mul(45) / 100;
    Rect::new(
        area.x.saturating_add(3),
        content_y.saturating_add(1),
        map_width.saturating_sub(5),
        content_height.saturating_sub(2),
    )
}

/// Render the onboarding shell into a terminal frame.
#[cfg(test)]
pub fn render_onboarding(
    shell: &OnboardingShell,
    frame: &mut PaintCx<'_, '_>,
    health: &SettingsDbHealth,
    readiness: Option<SetupReadinessReport>,
    theme: &PresentedTheme,
) {
    render_onboarding_with_keymap(
        shell,
        frame,
        health,
        readiness,
        theme,
        &super::keymap::BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
    );
}

/// Render setup shortcuts from effective terminal bindings.
pub fn render_onboarding_with_keymap(
    shell: &OnboardingShell,
    frame: &mut PaintCx<'_, '_>,
    health: &SettingsDbHealth,
    readiness: Option<SetupReadinessReport>,
    theme: &PresentedTheme,
    keymap: &super::keymap::BmuxKeyMap,
) {
    let area = Rect::new(0, 0, frame.area().width, frame.area().height);
    let model = shell.render_model(health, readiness);
    render_hero_panel(area, frame, theme);

    let content_y = area.y.saturating_add(HERO_HEIGHT).saturating_add(1);
    let footer_height = 3;
    let content_height = area
        .height
        .saturating_sub(HERO_HEIGHT)
        .saturating_sub(footer_height)
        .saturating_sub(2);
    let map_width = area.width.saturating_mul(45) / 100;
    let map_area = Rect::new(
        area.x.saturating_add(2),
        content_y,
        map_width.saturating_sub(3),
        content_height,
    );
    let detail_area = Rect::new(
        area.x.saturating_add(map_width).saturating_add(1),
        content_y,
        area.width.saturating_sub(map_width).saturating_sub(3),
        content_height,
    );

    let board_area = onboarding_board_area(area);
    render_setup_map_panel(shell, board_area, map_area, frame, theme);
    render_detail_panel(&model.focused_detail, detail_area, frame, theme);

    if let Some(panel) = model.degraded_panel {
        let degraded_y = area.y.saturating_add(area.height).saturating_sub(5);
        render_status_line(&panel.message, degraded_y, area, theme.warning, frame);
    }

    let footer_y = area.y.saturating_add(area.height).saturating_sub(3);
    let footer_lines = [
        format!(
            "{} navigate · {} select · {} cancel",
            keymap.hint("onboarding", "tui.control.down"),
            keymap.hint("onboarding", "tui.control.submit"),
            keymap.hint("onboarding", "tui.control.cancel")
        ),
        format!(
            "{} provider · {} account · {} model · {} launch",
            keymap.hint("onboarding", "tui.onboarding.provider"),
            keymap.hint("onboarding", "tui.onboarding.auth"),
            keymap.hint("onboarding", "tui.onboarding.model"),
            keymap.hint("onboarding", "tui.onboarding.launch")
        ),
    ];
    for (offset, footer) in footer_lines.iter().enumerate() {
        render_status_line(
            footer,
            footer_y.saturating_add(u16::try_from(offset).unwrap_or(0)),
            area,
            theme.muted,
            frame,
        );
    }
    if let Some(status) = shell.status_message() {
        render_status_line(
            status,
            area.bottom().saturating_sub(1),
            area,
            theme.muted,
            frame,
        );
    }
    if let Some(confirmation) = model.pending_confirmation {
        render_confirmation_modal(
            &confirmation.title,
            &confirmation.body,
            area,
            frame,
            theme,
            keymap,
        );
    }
}

fn render_hero_panel(area: Rect, frame: &mut PaintCx<'_, '_>, theme: &PresentedTheme) {
    let hero = Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        HERO_HEIGHT,
    );
    render_box(hero, "Welcome to Bcode", theme.focused, frame);
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            hero.x.saturating_add(2),
            hero.y.saturating_add(1),
            hero.width.saturating_sub(4),
            1,
        )),
        &Line::from_spans(vec![
            Span::styled(
                "Set up your workspace",
                theme.focused.add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  · secure vaults, clear choices, clean launch",
                theme.muted,
            ),
        ]),
        Style::new(),
    );
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            hero.x.saturating_add(2),
            hero.y.saturating_add(2),
            hero.width.saturating_sub(4),
            1,
        )),
        &Line::from_spans(vec![Span::styled(
            "Connect a provider, choose a model, and review permissions. Optional settings can wait.",
            theme.text,
        )]),
        Style::new(),
    );
}

fn render_setup_map_panel(
    shell: &OnboardingShell,
    board_area: Rect,
    panel_area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &PresentedTheme,
) {
    render_box(panel_area, "Setup", theme.border, frame);
    for (index, section) in shell.sections().iter().enumerate() {
        let Ok(offset) = u16::try_from(index) else {
            break;
        };
        if offset >= board_area.height {
            break;
        }
        let selected = section.section_id == shell.focused_section();
        let label = section.section_id.as_str().replace('_', " ");
        let text = format!("{} {}", if selected { ">" } else { " " }, label);
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                board_area.x,
                board_area.y.saturating_add(offset),
                board_area.width,
                1,
            )),
            &Line::from_spans(vec![Span::styled(
                text,
                if selected { theme.focused } else { theme.text },
            )]),
            Style::new(),
        );
    }
}

fn render_confirmation_modal(
    title: &str,
    body: &str,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &PresentedTheme,
    keymap: &super::keymap::BmuxKeyMap,
) {
    let modal_width = area.width.saturating_mul(2) / 3;
    let modal_height = 6;
    let modal_x = area
        .x
        .saturating_add(area.width.saturating_sub(modal_width) / 2);
    let modal_y = area
        .y
        .saturating_add(area.height.saturating_sub(modal_height) / 2);
    let modal = Rect::new(modal_x, modal_y, modal_width, modal_height);
    render_box(modal, title, theme.warning, frame);
    let hints = format!(
        "{} confirms · {} cancels",
        keymap.hint("onboarding", "tui.onboarding.confirm"),
        keymap.hint("onboarding", "tui.control.cancel")
    );
    let lines = [body, hints.as_str()];
    for (offset, line) in lines.iter().enumerate() {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                modal.x.saturating_add(2),
                modal
                    .y
                    .saturating_add(1)
                    .saturating_add(u16::try_from(offset).unwrap_or(0)),
                modal.width.saturating_sub(4),
                1,
            )),
            &Line::from_spans(vec![Span::styled(
                (*line).to_owned(),
                theme.warning.add_modifier(Modifier::BOLD),
            )]),
            Style::new(),
        );
    }
}

fn render_detail_panel(
    detail: &OnboardingSectionDetail,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &PresentedTheme,
) {
    render_box(area, "Story Card", theme.border, frame);
    let lines = [
        format!("◇ {}", detail.title),
        format!("status: {}", status_badge(&detail.status)),
        detail.story.clone(),
        "actions:".to_owned(),
    ];
    let mut y = area.y.saturating_add(1);
    for line in lines {
        if y >= area.y.saturating_add(area.height).saturating_sub(1) {
            return;
        }
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                area.x.saturating_add(2),
                y,
                area.width.saturating_sub(4),
                1,
            )),
            &Line::from_spans(vec![Span::styled(line, theme.text)]),
            Style::new(),
        );
        y = y.saturating_add(1);
    }
    for action in &detail.actions {
        if y >= area.y.saturating_add(area.height).saturating_sub(1) {
            return;
        }
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                area.x.saturating_add(4),
                y,
                area.width.saturating_sub(6),
                1,
            )),
            &Line::from_spans(vec![Span::styled(format!("• {action}"), theme.info)]),
            Style::new(),
        );
        y = y.saturating_add(1);
    }
    let y = y.saturating_add(1);
    let bottom = area.bottom().saturating_sub(1);
    render_notes(
        &detail.notes,
        Rect::new(
            area.x.saturating_add(2),
            y,
            area.width.saturating_sub(4),
            bottom.saturating_sub(y),
        ),
        frame,
        theme,
    );
}

/// Wrap `notes` into `area`; what does not fit is cut off.
fn render_notes(notes: &[String], area: Rect, frame: &mut PaintCx<'_, '_>, theme: &PresentedTheme) {
    use bmux_tui::component::{Component, Constraints, LayoutCx};
    use bmux_tui::composition::TextBlock;
    use bmux_tui::prelude::{Text, TextWrap};
    if notes.is_empty() || area.width == 0 || area.height == 0 {
        return;
    }
    let lines: Vec<Line> = notes
        .iter()
        .map(|note| Line::from_spans(vec![Span::styled(note.clone(), theme.text)]))
        .collect();
    let block = TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::Word);
    let layout = block.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    frame.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| block.paint(&layout, cx),
    );
}

fn render_status_line(text: &str, y: u16, area: Rect, style: Style, frame: &mut PaintCx<'_, '_>) {
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            area.x.saturating_add(2),
            y,
            area.width.saturating_sub(4),
            1,
        )),
        &Line::from_spans(vec![Span::styled(text.to_owned(), style)]),
        Style::new(),
    );
}

fn render_box(area: Rect, title: &str, style: Style, frame: &mut PaintCx<'_, '_>) {
    if area.width < 4 || area.height < 2 {
        return;
    }
    let horizontal = "─".repeat(usize::from(area.width.saturating_sub(2)));
    let top = format!("╭{horizontal}╮");
    let bottom = format!("╰{horizontal}╯");
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
        &Line::from_spans(vec![Span::styled(top, style)]),
        Style::new(),
    );
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            area.x.saturating_add(2),
            area.y,
            area.width.saturating_sub(4),
            1,
        )),
        &Line::from_spans(vec![Span::styled(
            format!(" {title} "),
            style.add_modifier(Modifier::BOLD),
        )]),
        Style::new(),
    );
    for y in area.y.saturating_add(1)..area.y.saturating_add(area.height).saturating_sub(1) {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(area.x, y, 1, 1)),
            &Line::from_spans(vec![Span::styled("│", style)]),
            Style::new(),
        );
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                area.x.saturating_add(area.width).saturating_sub(1),
                y,
                1,
                1,
            )),
            &Line::from_spans(vec![Span::styled("│", style)]),
            Style::new(),
        );
    }
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            area.x,
            area.y.saturating_add(area.height).saturating_sub(1),
            area.width,
            1,
        )),
        &Line::from_spans(vec![Span::styled(bottom, style)]),
        Style::new(),
    );
}

fn status_badge(status: &str) -> String {
    format!("⟦{status}⟧")
}

/// The text of the whole screen, with the cells of a row joined.
#[cfg(test)]
pub fn rendered(shell: &OnboardingShell, width: u16, height: u16) -> String {
    let theme = super::theme::resolve_configured_theme(
        &bcode_config::TuiConfig::default(),
        std::path::Path::new("."),
    );
    let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, width, height));
    render_onboarding(
        shell,
        &mut PaintCx::new(&mut Frame::new(&mut buffer)),
        &SettingsDbHealth::Available,
        None,
        &theme,
    );
    (0..height)
        .filter_map(|y| buffer.row_symbols(y))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::buffer::Buffer;

    #[test]
    fn setup_selection_tracks_keyboard_focus_in_both_directions() {
        let summary = bcode_settings::SetupConfigSummary::default();
        let mut shell = OnboardingShell::from_reconciliation(&[], &summary.reconciliation_input());
        shell.focus_section_index(0);
        let theme = crate::theme::resolve_configured_theme(
            &bcode_config::TuiConfig::default(),
            std::path::Path::new("."),
        );
        let area = Rect::new(0, 0, 100, 30);
        let render_selected = |shell: &OnboardingShell| {
            let mut buffer = Buffer::empty(area);
            render_onboarding(
                shell,
                &mut PaintCx::new(&mut Frame::new(&mut buffer)),
                &SettingsDbHealth::Available,
                None,
                &theme,
            );
            let board = onboarding_board_area(area);
            (board.y..board.bottom())
                .filter_map(|y| buffer.row_symbols(y))
                .find(|row| row.contains("> "))
                .expect("selected setup row")
        };
        assert!(render_selected(&shell).contains("> welcome"));
        shell.focus_next();
        assert!(render_selected(&shell).contains("> detection"));
        shell.focus_next();
        assert!(render_selected(&shell).contains("> secure vault"));
        shell.focus_previous();
        assert!(render_selected(&shell).contains("> detection"));
    }

    #[test]
    fn notes_wrap_inside_their_panel() {
        let theme = crate::theme::resolve_configured_theme(
            &bcode_config::TuiConfig::default(),
            std::path::Path::new("."),
        );
        let notes = [
            "Selected: 模型 👩‍💻 cafe\u{301} (saved by Bcode).".to_owned(),
            "[model]".to_owned(),
        ];
        let whole = Rect::new(0, 0, 40, 12);
        for (width, height) in [(0, 5), (1, 5), (2, 1), (12, 3), (20, 8)] {
            let area = Rect::new(3, 2, width, height);
            let mut buffer = Buffer::empty(whole);
            render_notes(
                &notes,
                area,
                &mut PaintCx::new(&mut Frame::new(&mut buffer)),
                &theme,
            );
            for y in 0..whole.height {
                let row = buffer.row_symbols(y).unwrap_or_default();
                let inside = (area.y..area.bottom()).contains(&y);
                assert!(inside || row.trim().is_empty(), "{area:?} {y}: {row:?}");
                assert!(row.starts_with("   ") || row.trim().is_empty(), "{row:?}");
            }
            if (width, height) == (20, 8) {
                let text: Vec<_> = (0..whole.height)
                    .filter_map(|y| buffer.row_symbols(y))
                    .collect();
                assert!(text.iter().any(|row| row.contains("[model]")), "{text:?}");
            }
        }
    }
}
