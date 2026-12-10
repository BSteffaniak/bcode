//! Terminal rendering for the streaming presentation configurator.

use bcode_session_view_models::StreamingKind;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::{Surface, TextBlock};
use bmux_tui::geometry::{Insets, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Border, Line, Span, TextWrap};
use bmux_tui::style::Modifier;
use bmux_tui_components::button::ButtonStyles;
use bmux_tui_components::modal_frame::{
    ModalFrame, ModalFrameComponent, ModalPlacement, ModalSizing,
};

use super::render::TuiTheme;
use super::streaming_configurator::{
    StreamingConfiguratorFocus, StreamingConfiguratorGeometry, StreamingConfiguratorState,
    kind_name, numeric_action_buttons, outcome_action_buttons, source_preset_buttons,
};
use super::streaming_source_scenario::sample_bytes;

const STACK_BREAKPOINT: u16 = 86;
const MIN_USEFUL_WIDTH: u16 = 54;
const MIN_USEFUL_HEIGHT: u16 = 31;
/// Rows of the controls block under the previews.
const CONTROLS_HEIGHT: u16 = 16;
/// Column the choice rows with short labels (kind, curve) start their buttons at.
const SHORT_LABEL_COLUMN: u16 = 22;
/// Column the choice rows with long labels (live, smoothing, preset) start their buttons at.
const LONG_LABEL_COLUMN: u16 = 34;
/// Column the numeric −/+ rows start their buttons at.
const NUMERIC_COLUMN: u16 = 42;

/// The controls block's row of each control.
mod rows {
    pub const KIND: u16 = 0;
    pub const LIVE: u16 = 1;
    pub const SMOOTH: u16 = 2;
    pub const CURVE: u16 = 3;
    pub const RATE: u16 = 4;
    pub const LAG: u16 = 5;
    pub const PRESET: u16 = 6;
    pub const CHUNK_SIZE: u16 = 7;
    pub const SIZE_VARIATION: u16 = 8;
    pub const INTERVAL: u16 = 9;
    pub const INTERVAL_VARIATION: u16 = 10;
    pub const OUTCOMES: u16 = 11;
    pub const SOURCE: u16 = 13;
    pub const HINTS: u16 = 14;
}

pub fn streaming_configurator_geometry(
    _state: &StreamingConfiguratorState,
    frame_area: Rect,
    theme: &TuiTheme,
) -> Option<StreamingConfiguratorGeometry> {
    let modal = configurator_modal(theme);
    let content = modal.content_area(frame_area);
    if content.width < MIN_USEFUL_WIDTH || content.height < MIN_USEFUL_HEIGHT {
        return None;
    }
    let area = controls_area(content);
    let from = |column: u16, row: u16| {
        Rect::new(
            area.x.saturating_add(column),
            area.y + row,
            area.width.saturating_sub(column),
            1,
        )
    };
    let numeric = |row: u16| {
        Rect::new(
            area.x.saturating_add(NUMERIC_COLUMN),
            area.y + row,
            area.width.saturating_sub(NUMERIC_COLUMN).min(14),
            1,
        )
    };
    Some(StreamingConfiguratorGeometry {
        kind: from(SHORT_LABEL_COLUMN, rows::KIND),
        live: from(LONG_LABEL_COLUMN, rows::LIVE),
        smooth: from(LONG_LABEL_COLUMN, rows::SMOOTH),
        curve: from(SHORT_LABEL_COLUMN, rows::CURVE),
        rate: numeric(rows::RATE),
        lag: numeric(rows::LAG),
        source_preset: from(LONG_LABEL_COLUMN, rows::PRESET),
        source_chunk_size: numeric(rows::CHUNK_SIZE),
        source_size_variation: numeric(rows::SIZE_VARIATION),
        source_interval: numeric(rows::INTERVAL),
        source_interval_variation: numeric(rows::INTERVAL_VARIATION),
        outcomes: Rect::new(area.x, area.y + rows::OUTCOMES, area.width.min(72), 1),
        surface: frame_area,
    })
}

const fn controls_area(content: Rect) -> Rect {
    let preview_height = content.height.saturating_sub(CONTROLS_HEIGHT);
    Rect::new(
        content.x,
        content.y.saturating_add(preview_height),
        content.width,
        CONTROLS_HEIGHT,
    )
}

/// Render the opaque streaming configurator surface.
#[cfg(test)]
pub fn render_streaming_configurator(
    state: &StreamingConfiguratorState,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    render_streaming_configurator_with_keymap(
        state,
        frame,
        theme,
        &super::keymap::BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
    );
}

/// Render effective hints.
pub fn render_streaming_configurator_with_keymap(
    state: &StreamingConfiguratorState,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
    keymap: &super::keymap::BmuxKeyMap,
) {
    let modal = configurator_modal(theme);
    let root = Rect::new(0, 0, frame.area().width, frame.area().height);
    let content = modal.content_area(root);
    let shell = ModalFrameComponent::new("streaming.modal", modal, TextBlock::new(""));
    paint_component(&shell, root, frame);
    if content.width < MIN_USEFUL_WIDTH || content.height < MIN_USEFUL_HEIGHT {
        let notice = TextBlock::new(
            "The terminal is too small for the streaming comparison. Resize to at least 54 × 31.",
        )
        .style(theme.selection)
        .wrap(TextWrap::Word);
        paint_component(&notice, content, frame);
        return;
    }

    let controls_area = controls_area(content);
    let preview_area = Rect::new(
        content.x,
        content.y,
        content.width,
        content.height.saturating_sub(CONTROLS_HEIGHT),
    );
    let (raw_area, selected_area) = preview_areas(preview_area);
    for (raw, title, area) in [
        (true, "Immediate, rendered", raw_area),
        (false, "Selected settings", selected_area),
    ] {
        render_preview(
            title,
            |width| state.preview_layout(raw, width),
            (state.preview_scroll_rows(), state.follows_latest()),
            area,
            frame,
            theme,
        );
    }
    render_controls(state, controls_area, frame, theme, keymap);
}

fn configurator_modal(theme: &TuiTheme) -> ModalFrame {
    ModalFrame::new(
        ModalSizing::new(
            Size::new(54, MIN_USEFUL_HEIGHT),
            Size::new(140, 56),
            Insets::all(1),
        ),
        theme.modal_theme(),
    )
    .chrome(crate::render::dialog_chrome())
    .title(" Streaming presentation configurator ")
    .padding(Insets::new(1, 1, 1, 1))
    .placement(ModalPlacement::Centered)
}

const fn preview_areas(area: Rect) -> (Rect, Rect) {
    if area.width >= STACK_BREAKPOINT {
        let left_width = area.width.saturating_sub(1) / 2;
        (
            Rect::new(area.x, area.y, left_width, area.height),
            Rect::new(
                area.x.saturating_add(left_width).saturating_add(1),
                area.y,
                area.width.saturating_sub(left_width).saturating_sub(1),
                area.height,
            ),
        )
    } else {
        let top_height = area.height.saturating_sub(1) / 2;
        (
            Rect::new(area.x, area.y, area.width, top_height),
            Rect::new(
                area.x,
                area.y.saturating_add(top_height).saturating_add(1),
                area.width,
                area.height.saturating_sub(top_height).saturating_sub(1),
            ),
        )
    }
}

/// One bordered preview pane: the sample laid out at the pane's inner width, following its
/// last row unless the user scrolled `scroll_rows` back.
fn render_preview(
    title: &str,
    layout: impl FnOnce(u16) -> std::sync::Arc<bcode_tui_transcript::sample::SampleLayout>,
    (scroll_rows, follow_latest): (usize, bool),
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
) {
    let shell = Surface::new(TextBlock::new(""))
        .border(Border::rounded())
        .padding(Insets::new(0, 1, 0, 1))
        .background(theme.overlay)
        .content_style(theme.text);
    let shell_layout = shell.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    let child = &shell_layout.children[0];
    let inner = Rect::new(
        area.x
            .saturating_add(u16::try_from(child.x).unwrap_or(u16::MAX)),
        area.y + u16::try_from(child.y).unwrap_or(u16::MAX),
        u16::try_from(child.node.size.width).unwrap_or(u16::MAX),
        u16::try_from(child.node.size.height).unwrap_or(u16::MAX),
    );
    paint_component(&shell, area, frame);
    let title = Line::from_spans(vec![Span::styled(title, theme.focused)]);
    frame.write_line(
        LocalRect::new(
            i32::from(area.x.saturating_add(1)),
            i64::from(area.y),
            u16::try_from(title.width())
                .unwrap_or(u16::MAX)
                .min(area.width.saturating_sub(2)),
            1,
        ),
        &title,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let sample = layout(inner.width);
    let last_page = sample.height().saturating_sub(u64::from(inner.height));
    let first_row = if follow_latest {
        last_page
    } else {
        last_page.saturating_sub(u64::try_from(scroll_rows).unwrap_or(u64::MAX))
    };
    frame.with_child(
        i32::from(inner.x),
        i64::from(inner.y),
        LocalRect::new(0, 0, inner.width, inner.height),
        |cx| sample.paint_from(first_row, cx),
    );
}

/// The live mode label of the selected kind: its own value, with what it inherits.
fn live_label(state: &StreamingConfiguratorState) -> String {
    let settings = state.selected_settings();
    let policy = settings.policy();
    state.selected_kind().map_or_else(
        || settings.live.name().to_owned(),
        |kind| {
            let own = settings.kind_live(kind);
            if own == bcode_config::StreamingKindLiveConfig::Inherit {
                format!(
                    "inherit ({})",
                    bcode_config::StreamingLiveModeConfig::from_policy(policy.live).name()
                )
            } else {
                own.name().to_owned()
            }
        },
    )
}

/// The smoothing label of the selected kind.
fn smooth_label(state: &StreamingConfiguratorState) -> String {
    let settings = state.selected_settings();
    let on_off = |on: bool| if on { "on" } else { "off" };
    match state.selected_kind() {
        None => on_off(settings.smooth).to_owned(),
        Some(StreamingKind::Pages) => format!(
            "follows Markdown ({})",
            on_off(settings.policy().smooths(StreamingKind::Pages))
        ),
        Some(StreamingKind::ToolPreviews) => "never".to_owned(),
        Some(kind) => match settings.kind_smooth(kind) {
            Some(bcode_config::StreamingKindSmoothConfig::On) => "on".to_owned(),
            Some(bcode_config::StreamingKindSmoothConfig::Off) => "off".to_owned(),
            _ => format!("inherit ({})", on_off(settings.smooth)),
        },
    }
}

#[allow(clippy::too_many_lines)]
fn render_controls(
    state: &StreamingConfiguratorState,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
    keymap: &super::keymap::BmuxKeyMap,
) {
    let policy = state.selected_policy();
    let curve = match policy.curve {
        bcode_session_view_models::StreamingInterpolationCurve::Linear => "linear",
        bcode_session_view_models::StreamingInterpolationCurve::EaseIn => "ease in",
        bcode_session_view_models::StreamingInterpolationCurve::EaseOut => "ease out",
        bcode_session_view_models::StreamingInterpolationCurve::EaseInOut => "ease in/out",
    };
    let rate = if policy.graphemes_per_second == 0 {
        "immediate".to_owned()
    } else {
        format!("{} graphemes/s", policy.graphemes_per_second)
    };
    let playback = if state.controller().is_paused() {
        "paused"
    } else if state.controller().is_completed() {
        "completed"
    } else {
        "running"
    };
    let source = state.source_policy();
    let labels = [
        (
            rows::KIND,
            "Kind",
            kind_name(state.selected_kind()).to_owned(),
        ),
        (rows::LIVE, "Live", live_label(state)),
        (rows::SMOOTH, "Smoothing", smooth_label(state)),
        (rows::CURVE, "Curve", curve.to_owned()),
        (rows::RATE, "Rate", rate),
        (
            rows::LAG,
            "Maximum backlog age",
            format!("{} ms", policy.max_lag_ms),
        ),
        (
            rows::PRESET,
            "Provider preset",
            format!("{:?}", source.preset),
        ),
        (
            rows::CHUNK_SIZE,
            "Target chunk size",
            format!("{} chars", source.target_chunk_chars),
        ),
        (
            rows::SIZE_VARIATION,
            "Size variation",
            format!("{}%", source.chunk_size_variation_percent),
        ),
        (
            rows::INTERVAL,
            "Base interval",
            format!("{} ms", source.base_interval_ms),
        ),
        (
            rows::INTERVAL_VARIATION,
            "Interval variation",
            format!("{}%", source.interval_variation_percent),
        ),
    ];
    let mut lines = labels
        .into_iter()
        .map(|(row, label, value)| (row, label_value_line(label, &value, theme)))
        .collect::<Vec<_>>();
    lines.push((
        rows::SOURCE,
        Line::from_spans(vec![
            Span::styled("Source: deterministic provider · ", theme.muted),
            Span::styled(
                format!(
                    "{} / {} bytes · chunk {} · {playback}",
                    state.controller().accepted_bytes(),
                    sample_bytes(),
                    state.controller().delivered_chunks(),
                ),
                theme.text,
            ),
        ]),
    ));
    lines.push((
        rows::HINTS,
        Line::from_spans(vec![Span::styled(
            format!(
                "{} apply  {} cancel  {} select  {} adjust  {} coarse  {} toggle  {} scroll  {} follow  {} restart  {} pause",
                keymap.hint("streaming_configurator", "tui.control.submit"),
                keymap.hint("streaming_configurator", "tui.control.cancel"),
                keymap.hint("streaming_configurator", "tui.control.down"),
                keymap.hint("streaming_configurator", "tui.control.right"),
                keymap.hint("streaming_configurator", "tui.streaming.coarseRight"),
                keymap.hint("streaming_configurator", "tui.control.toggle"),
                keymap.hint("streaming_configurator", "tui.control.page_down"),
                keymap.hint("streaming_configurator", "tui.control.end"),
                keymap.hint("streaming_configurator", "tui.streaming.restart"),
                keymap.hint("streaming_configurator", "tui.streaming.pause")
            ),
            theme.muted,
        )]),
    ));
    for (row, line) in lines {
        if row >= area.height {
            continue;
        }
        frame.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y + row, area.width, 1)),
            &line,
        );
    }
    let Some(geometry) = streaming_configurator_geometry(
        state,
        Rect::new(0, 0, frame.area().width, frame.area().height),
        theme,
    ) else {
        return;
    };
    let button_styles = ButtonStyles {
        normal: theme.text,
        focused: theme.focused,
        hovered: theme.selection,
        pressed: theme.focused.add_modifier(Modifier::BOLD),
        disabled: theme.muted,
    };
    for (row, choice_state, id, choice_area) in [
        (
            StreamingConfiguratorFocus::Kind,
            state.kind_actions(),
            "streaming.kind",
            geometry.kind,
        ),
        (
            StreamingConfiguratorFocus::Live,
            state.live_actions(),
            "streaming.live",
            geometry.live,
        ),
        (
            StreamingConfiguratorFocus::Smooth,
            state.smooth_actions(),
            "streaming.smooth",
            geometry.smooth,
        ),
        (
            StreamingConfiguratorFocus::Curve,
            state.curve_actions(),
            "streaming.curve",
            geometry.curve,
        ),
    ] {
        let buttons = state.choice_buttons(row);
        if !buttons.is_empty() {
            paint_actions(
                &buttons,
                choice_state,
                id,
                choice_area,
                button_styles,
                frame,
            );
        }
    }
    let numeric_actions = numeric_action_buttons();
    let preset_actions = source_preset_buttons();
    paint_actions(
        &preset_actions,
        state.source_preset_actions(),
        "streaming.source.preset",
        geometry.source_preset,
        button_styles,
        frame,
    );
    for (numeric_area, action_state, id) in [
        (geometry.rate, state.rate_actions(), "streaming.rate"),
        (geometry.lag, state.lag_actions(), "streaming.lag"),
        (
            geometry.source_chunk_size,
            state.source_chunk_size_actions(),
            "streaming.source.chunk-size",
        ),
        (
            geometry.source_size_variation,
            state.source_size_variation_actions(),
            "streaming.source.size-variation",
        ),
        (
            geometry.source_interval,
            state.source_interval_actions(),
            "streaming.source.interval",
        ),
        (
            geometry.source_interval_variation,
            state.source_interval_variation_actions(),
            "streaming.source.interval-variation",
        ),
    ] {
        paint_actions(
            &numeric_actions,
            action_state,
            id,
            numeric_area,
            button_styles,
            frame,
        );
    }
    let outcome_actions = outcome_action_buttons(state.reset_pending());
    paint_actions(
        &outcome_actions,
        state.outcome_actions(),
        "streaming.outcomes",
        geometry.outcomes,
        button_styles,
        frame,
    );
}

fn label_value_line(label: &str, value: &str, theme: &TuiTheme) -> Line {
    Line::from_spans(vec![
        Span::styled(format!("{label}: "), theme.muted),
        Span::styled(value.to_owned(), theme.text),
    ])
}

fn paint_component(component: &impl Component, area: Rect, cx: &mut PaintCx<'_, '_>) {
    let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    cx.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| component.paint(&layout, cx),
    );
}

fn paint_actions(
    actions: &[bmux_tui_components::action_row::ActionButton],
    state: &bmux_tui_components::action_row::ActionRowState,
    id: &str,
    area: Rect,
    styles: ButtonStyles,
    cx: &mut PaintCx<'_, '_>,
) {
    let state = std::cell::Cell::new(*state);
    let component =
        bmux_tui_components::action_row::ActionRowComponent::new(id.to_owned(), actions, &state)
            .styles(styles);
    paint_component(&component, area, cx);
}

#[cfg(test)]
mod tests {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;

    use super::*;
    use bcode_config::PresentationStreamingConfig;
    use bmux_keyboard::{KeyCode, KeyStroke};

    fn state() -> StreamingConfiguratorState {
        let defaults = PresentationStreamingConfig::default();
        StreamingConfiguratorState::new(std::time::Instant::now(), defaults, defaults)
    }

    fn render_text(area: Rect, state: &StreamingConfiguratorState) -> String {
        let theme = TuiTheme::for_theme_id("bcode-dark");
        let mut buffer = Buffer::empty(area);
        render_streaming_configurator(
            state,
            &mut bmux_tui::paint::PaintCx::new(&mut Frame::new(&mut buffer)),
            &theme,
        );
        (0..area.height)
            .filter_map(|row| buffer.row_symbols(row))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn press(state: &mut StreamingConfiguratorState, code: KeyCode) {
        let _ = state.handle_key(KeyStroke::simple(code), std::time::Instant::now());
    }

    fn run_to_completion(state: &mut StreamingConfiguratorState) {
        let mut cursor = std::time::Instant::now();
        while !state.controller().is_completed() {
            let Some(deadline) = state.next_deadline(cursor) else {
                break;
            };
            cursor = deadline;
            let _ = state.advance(cursor);
        }
    }

    #[test]
    fn preview_border_remains_after_short_title_and_clips_long_title() {
        let theme = TuiTheme::for_theme_id("bcode-dark");
        let state = state();
        for (title, width, expected) in [
            ("Preview", 24, "╭Preview───────────────╮"),
            ("A very long title", 10, "╭A very l╮"),
            ("界", 4, "╭界╮"),
        ] {
            let area = Rect::new(0, 0, width, 6);
            let mut buffer = Buffer::empty(area);
            render_preview(
                title,
                |width| state.preview_layout(true, width),
                (0, true),
                area,
                &mut bmux_tui::paint::PaintCx::new(&mut Frame::new(&mut buffer)),
                &theme,
            );
            assert_eq!(
                buffer.row_symbols(0).as_deref(),
                Some(expected),
                "{title:?}"
            );
        }
    }

    #[test]
    fn preview_follows_the_latest_rows_and_scrolls_back() {
        let mut state = state();
        run_to_completion(&mut state);
        let following = render_text(Rect::new(0, 0, 120, 44), &state);
        assert!(following.contains("notes/streaming.md"), "{following}");
        press(&mut state, KeyCode::PageUp);
        press(&mut state, KeyCode::PageUp);
        let scrolled = render_text(Rect::new(0, 0, 120, 44), &state);
        assert_ne!(scrolled, following);
    }

    #[test]
    fn renderer_registers_stable_bmux_component_mouse_hits() {
        let state = state();
        let theme = TuiTheme::for_theme_id("bcode-dark");
        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        render_streaming_configurator(
            &state,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            &theme,
        );
        let ids = frame
            .hits()
            .regions()
            .iter()
            .map(|hit| hit.id.as_str())
            .collect::<Vec<_>>();
        for prefix in [
            "streaming.kind",
            "streaming.live",
            "streaming.smooth",
            "streaming.curve",
            "streaming.rate",
            "streaming.outcomes",
        ] {
            assert!(
                ids.iter().any(|id| id.starts_with(prefix)),
                "{prefix}: {ids:?}"
            );
        }
    }

    #[test]
    fn control_labels_and_components_do_not_overlap_or_clip() {
        let mut state = state();
        let text = render_text(Rect::new(0, 0, 130, 48), &state);
        for forbidden in ["Curve: l[", "char[", "ms[", "Kind: Global["] {
            assert!(
                !text.contains(forbidden),
                "overlap/clipping {forbidden}: {text}"
            );
        }
        for expected in [
            "Kind: Global",
            "[ Global ]",
            "[ Tool previews ]",
            "Live: render",
            "Smoothing: on",
            "Curve: linear",
            "[ Linear ]",
            "[ − ] [ + ]",
            "Provider preset: Balanced",
            "[ Balanced ]",
            "[ Reset kind ]",
            "[ Reset all ]",
            "[ Apply ]",
            "[ Cancel ]",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        // A kind shows what it inherits; pages have no smoothing of their own.
        for _ in 0..3 {
            press(&mut state, KeyCode::Right);
        }
        let pages = render_text(Rect::new(0, 0, 130, 48), &state);
        for expected in [
            "Kind: Pages",
            "Live: inherit (render)",
            "[ Inherit ]",
            "Smoothing: follows Markdown (on)",
        ] {
            assert!(pages.contains(expected), "missing {expected}: {pages}");
        }
    }

    #[test]
    fn renders_controls_playback_and_responsive_preview_labels() {
        let state = state();
        let wide = render_text(Rect::new(0, 0, 120, 40), &state);
        for expected in [
            "Streaming presentation configurator",
            "Immediate, rendered",
            "Selected settings",
            "300 graphemes/s",
            "chunk 0",
            "enter apply",
        ] {
            assert!(wide.contains(expected), "missing {expected}: {wide}");
        }
        let narrow = render_text(Rect::new(0, 0, 70, 40), &state);
        assert!(narrow.contains("Immediate, rendered"));
        assert!(narrow.contains("Selected settings"));
    }

    #[test]
    fn renders_minimum_size_fallback_and_reset_state() {
        let mut state = state();
        let small = render_text(Rect::new(0, 0, 40, 16), &state);
        assert!(small.contains("terminal is too small"), "{small}");
        press(&mut state, KeyCode::Up);
        press(&mut state, KeyCode::Space);
        let reset = render_text(Rect::new(0, 0, 120, 40), &state);
        assert!(reset.contains("[ Reset all pending ]"), "{reset}");
    }

    #[test]
    fn renders_pause_completion_and_identical_unicode_markdown() {
        let immediate = PresentationStreamingConfig {
            smooth: false,
            ..PresentationStreamingConfig::default()
        };
        let mut state =
            StreamingConfiguratorState::new(std::time::Instant::now(), immediate, immediate);
        press(&mut state, KeyCode::Char('p'));
        let paused = render_text(Rect::new(0, 0, 120, 40), &state);
        assert!(paused.contains("paused"), "{paused}");
        press(&mut state, KeyCode::Char('p'));
        run_to_completion(&mut state);
        let completed = render_text(Rect::new(0, 0, 120, 50), &state);
        assert!(completed.contains("completed"), "{completed}");
        assert_eq!(
            state.controller().raw_text(),
            state.controller().smoothed_text()
        );
        assert!(state.controller().raw_text().contains("cafe\u{301}"));
        assert!(state.controller().raw_text().contains("👩🏽‍💻"));
        assert!(state.controller().raw_text().contains("東京"));
    }

    #[test]
    fn preview_layout_switches_from_columns_to_stacks() {
        let wide = Rect::new(0, 0, 100, 20);
        let (raw, smooth) = preview_areas(wide);
        assert_eq!(raw.y, smooth.y);
        assert!(raw.x < smooth.x);
        let narrow = Rect::new(0, 0, 70, 20);
        let (raw, smooth) = preview_areas(narrow);
        assert_eq!(raw.x, smooth.x);
        assert!(raw.y < smooth.y);
        assert_eq!(raw.width, smooth.width);
    }
}
