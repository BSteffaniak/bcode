//! The terminal surface that selects the prompt a fork starts before.

use crate::{FORK_COMMAND_ID, PLUGIN_ID};
use bcode_command::CommandAction;
use bcode_plugin_sdk::session_derivation::contract::PromptCandidate;
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiAction, PluginTuiHost, PluginTuiRegistry, PluginTuiSurface,
    PluginTuiSurfaceFactory, PluginTuiSurfaceFuture, PluginTuiSurfaceOpenRequest,
    PluginTuiSurfaceOutcome, PluginTuiTheme, keymap::KeymapAction,
};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::uniform_list::{UniformList, UniformListOutcome, UniformListState};
use std::collections::BTreeMap;

const SURFACE_KIND: &str = "session-derivation.fork-select";
const KEYMAP_SCOPE: &str = "session-derivation";

pub fn registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    for (action, keys) in [
        ("close", vec!["esc", "q"]),
        ("previous", vec!["up"]),
        ("next", vec!["down"]),
        ("select", vec!["enter"]),
    ] {
        registry.register_keymap_action(KeymapAction {
            id: format!("{KEYMAP_SCOPE}.{action}"),
            scope: KEYMAP_SCOPE.into(),
            description: action.into(),
            defaults: keys.into_iter().map(str::to_owned).collect(),
        });
    }
    registry.register_factory(Box::new(ForkSelectSurfaceFactory));
    registry
}

struct ForkSelectSurfaceFactory;

impl PluginTuiSurfaceFactory for ForkSelectSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let option = |key| request.options.get(key).cloned().unwrap_or_default();
            Ok(Box::new(ForkSelectSurface::new(
                serde_json::from_value(option("candidates"))?,
                serde_json::from_value(option("name"))?,
            )) as BoxedPluginTuiSurface)
        })
    }
}

/// Newest-first prompts, opened on the newest.
struct ForkSelectSurface {
    hint: String,
    candidates: Vec<PromptCandidate>,
    /// Name requested for the fork, passed on with the selection.
    name: Option<String>,
    list: UniformListState,
    /// Rows the list was last painted into; events are routed against them.
    list_area: Rect,
}

impl ForkSelectSurface {
    const fn new(candidates: Vec<PromptCandidate>, name: Option<String>) -> Self {
        Self {
            hint: String::new(),
            candidates,
            name,
            list: UniformListState::new(),
            list_area: Rect::new(0, 0, 0, 0),
        }
    }

    fn rows(&self) -> UniformList {
        UniformList::new(SURFACE_KIND, self.candidates.len())
    }

    fn move_by(&mut self, delta: isize) -> PluginTuiAction {
        self.list.move_by(
            delta,
            self.candidates.len(),
            usize::from(self.list_area.height),
        );
        PluginTuiAction::Redraw
    }

    fn selected_outcome(&self) -> Option<serde_json::Value> {
        let candidate = self.candidates.get(self.list.selected)?;
        let mut command_args =
            BTreeMap::from([("sequence".to_owned(), candidate.sequence.to_string())]);
        if let Some(name) = &self.name {
            command_args.insert("name".to_owned(), name.clone());
        }
        serde_json::to_value(PluginTuiSurfaceOutcome {
            status: Some("creating fork…".to_owned()),
            append_text: None,
            invoke_command: Some(CommandAction::Plugin {
                plugin_id: PLUGIN_ID.to_owned(),
                command_id: FORK_COMMAND_ID.to_owned(),
            }),
            command_args,
            set_session_working_directory: None,
            open_session: None,
        })
        .ok()
    }

    fn render_with_presentation(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        let canvas = theme.map_or_else(Style::new, |theme| theme.canvas);
        let text = theme.map_or_else(Style::new, |theme| theme.text);
        let focused = theme.map_or_else(
            || Style::new().add_modifier(Modifier::BOLD),
            |theme| theme.focused.add_modifier(Modifier::BOLD),
        );
        let selection = theme.map_or_else(
            || Style::new().add_modifier(Modifier::REVERSED),
            |theme| theme.selection,
        );
        frame.fill(LocalRect::terminal(area), " ", canvas);
        let header = [
            Line::from_spans(vec![Span::styled(
                "Select the prompt to edit in the fork",
                focused,
            )]),
            Line::from(self.hint.clone()),
        ];
        // The prompts come first: a short window drops the hint, then the title.
        let header_rows = match area.height {
            0..=2 => 0,
            3..=4 => 1,
            _ => 2,
        };
        for (line, y) in header.iter().take(usize::from(header_rows)).zip(area.y..) {
            frame.write_line(
                LocalRect::terminal(Rect::new(area.x, y, area.width, 1)),
                line,
            );
        }
        self.list_area = Rect::new(
            area.x,
            area.y.saturating_add(header_rows),
            area.width,
            area.height - header_rows,
        );
        let candidates = &self.candidates;
        self.rows().paint(
            self.list_area,
            &mut self.list,
            frame,
            |index, row, selected, frame| {
                let candidate = &candidates[index];
                let preview = candidate.preview.split_whitespace().collect::<Vec<_>>();
                frame.write_line(
                    LocalRect::terminal(row),
                    &Line::from_spans(vec![Span::styled(
                        format!("{}  {}", candidate.sequence, preview.join(" ")),
                        if selected { selection } else { text },
                    )]),
                );
            },
        );
    }
}

impl PluginTuiSurface for ForkSelectSurface {
    fn id(&self) -> &'static str {
        SURFACE_KIND
    }

    fn title(&self) -> &'static str {
        "Fork Session"
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_with_presentation(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        self.render_with_presentation(area, frame, theme);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.hint = ["previous", "next", "select", "close"]
            .map(|action| {
                let keys = host
                    .keymap_keys(KEYMAP_SCOPE, &format!("{KEYMAP_SCOPE}.{action}"))
                    .join("/");
                if keys.is_empty() {
                    format!("{action} (unbound)")
                } else {
                    format!("{keys}: {action}")
                }
            })
            .join("  ");
        self.render_with_presentation(area, frame, theme);
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let Event::Key(key) = event else {
            let rows = self.rows();
            return match rows.handle_event(self.list_area, &mut self.list, event) {
                UniformListOutcome::Ignored => PluginTuiAction::None,
                _ => PluginTuiAction::Redraw,
            };
        };
        match host.keymap_action(KEYMAP_SCOPE, *key).as_deref() {
            Some("session-derivation.close") => PluginTuiAction::Close { outcome: None },
            Some("session-derivation.previous") => self.move_by(-1),
            Some("session-derivation.next") => self.move_by(1),
            Some("session-derivation.select") => {
                self.selected_outcome()
                    .map_or(PluginTuiAction::None, |outcome| PluginTuiAction::Close {
                        outcome: Some(outcome),
                    })
            }
            _ => PluginTuiAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::tui::keymap::KeymapRegistry;
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;

    struct Host(KeymapRegistry);

    impl PluginTuiHost for Host {
        fn spawn(&self, _task: bcode_plugin_sdk::tui::PluginTask) {}
        fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
        fn request_redraw(&self) {}
        fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
            self.0.action_for_key(scope, stroke).map(str::to_owned)
        }
    }

    fn host() -> Host {
        let mut keymap = KeymapRegistry::default();
        keymap
            .register_all(registry().keymap_actions().iter().cloned())
            .unwrap();
        Host(keymap)
    }

    /// `count` prompts, newest (highest sequence) first.
    fn prompts(count: u64, preview: &str) -> Vec<PromptCandidate> {
        (1..=count)
            .rev()
            .map(|sequence| PromptCandidate {
                sequence: 1000 + sequence,
                timestamp_ms: sequence,
                preview: preview.to_owned(),
                truncated: false,
            })
            .collect()
    }

    fn render(surface: &mut ForkSelectSurface, area: Rect) -> Vec<String> {
        let mut buffer = Buffer::empty(area);
        surface.render(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        let cells = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.to_string())
            .collect::<Vec<_>>();
        cells
            .chunks(usize::from(area.width).max(1))
            .map(<[String]>::concat)
            .collect()
    }

    fn press(surface: &mut ForkSelectSurface, host: &Host, key: &str) -> PluginTuiAction {
        surface.handle_event(
            &Event::Key(bmux_keyboard::parse_key_stroke(key).unwrap()),
            host,
        )
    }

    fn selected_sequence(surface: &ForkSelectSurface) -> u64 {
        surface.candidates[surface.list.selected].sequence
    }

    #[test]
    fn the_selected_prompt_stays_visible_at_every_height() {
        let host = host();
        for height in 1..=9 {
            let area = Rect::new(0, 0, 30, height);
            let mut surface = ForkSelectSurface::new(prompts(20, "prompt"), None);
            assert!(render(&mut surface, area).concat().contains("1020"));
            for key in ["down", "up"] {
                for _ in 0..25 {
                    press(&mut surface, &host, key);
                    let selected = selected_sequence(&surface).to_string();
                    let rows = render(&mut surface, area);
                    assert!(
                        rows.iter().any(|row| row.contains(&selected)),
                        "height {height}: {selected} missing in {rows:?}"
                    );
                }
                let end = if key == "down" { 1001 } else { 1020 };
                assert_eq!(selected_sequence(&surface), end);
            }
        }
    }

    #[test]
    fn a_resize_keeps_the_selection_visible() {
        let host = host();
        let mut surface = ForkSelectSurface::new(prompts(20, "prompt"), None);
        render(&mut surface, Rect::new(0, 0, 30, 20));
        for _ in 0..15 {
            press(&mut surface, &host, "down");
        }
        let rows = render(&mut surface, Rect::new(0, 0, 30, 4));
        assert!(rows.iter().any(|row| row.contains("1005")), "{rows:?}");
    }

    #[test]
    fn tiny_windows_and_wide_text_render_without_a_panic() {
        let host = host();
        let area = |width, height| Rect::new(0, 0, width, height);
        for preview in [
            "日本語の長い依頼",
            "👩‍👩‍👧 family",
            "e\u{301}e\u{301}",
            "a\tb\nc",
        ] {
            for (width, height) in [(0, 0), (0, 3), (3, 0), (1, 1), (2, 2), (7, 3), (8, 6)] {
                let mut surface = ForkSelectSurface::new(prompts(12, preview), None);
                render(&mut surface, area(width, height));
                press(&mut surface, &host, "down");
                render(&mut surface, area(width, height));
            }
        }
        let mut empty = ForkSelectSurface::new(Vec::new(), None);
        render(&mut empty, area(10, 5));
        press(&mut empty, &host, "down");
        assert!(matches!(
            press(&mut empty, &host, "enter"),
            PluginTuiAction::None
        ));
    }

    #[test]
    fn a_selection_continues_the_command_with_its_name() {
        let host = host();
        for name in [None, Some("my branch".to_owned())] {
            let mut surface = ForkSelectSurface::new(prompts(3, "prompt"), name.clone());
            render(&mut surface, Rect::new(0, 0, 30, 6));
            press(&mut surface, &host, "down");
            let PluginTuiAction::Close {
                outcome: Some(outcome),
            } = press(&mut surface, &host, "enter")
            else {
                panic!("a selection closes the surface");
            };
            let outcome: PluginTuiSurfaceOutcome = serde_json::from_value(outcome).unwrap();
            assert_eq!(outcome.command_args.get("sequence").unwrap(), "1002");
            assert_eq!(outcome.command_args.get("name"), name.as_ref());
            assert!(matches!(
                outcome.invoke_command,
                Some(CommandAction::Plugin { plugin_id, command_id })
                    if plugin_id == PLUGIN_ID && command_id == FORK_COMMAND_ID
            ));
        }
    }
}
