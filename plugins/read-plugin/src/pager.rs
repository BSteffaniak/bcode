use bcode_markdown_render::{
    MarkdownHtmlMode, MarkdownRenderOptions, MarkdownTheme, render_markdown_lines,
};
#[cfg(test)]
use bmux_keyboard::KeyCode;
use bmux_keyboard::KeyStroke;
#[cfg(test)]
use bmux_keyboard::Modifiers;
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::LocalRect;
use bmux_tui::prelude::{Color, Line, Style, Terminal};
use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent, KeyHintBarStyles};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy, TextViewStyles};
use std::cell::{Cell, RefCell};

const FOOTER_HEIGHT: u16 = 1;

/// Contributor-owned actions for the standalone Markdown pager.
pub(crate) fn keymap_actions() -> Vec<bcode_plugin_sdk::tui::keymap::KeymapAction> {
    [
        ("close", "Close", &["escape", "q"] as &[&str]),
        ("line_down", "Scroll down", &["down", "j"] as &[&str]),
        ("line_up", "Scroll up", &["up", "k"] as &[&str]),
        ("page_down", "Next page", &["pagedown", "space"] as &[&str]),
        ("page_up", "Previous page", &["pageup", "b"] as &[&str]),
        ("first", "Start", &["home", "g"] as &[&str]),
        ("last", "End", &["end", "shift+g"] as &[&str]),
    ]
    .into_iter()
    .map(
        |(id, description, defaults)| bcode_plugin_sdk::tui::keymap::KeymapAction {
            id: format!("bcode.read.{id}"),
            scope: "read-pager".into(),
            description: description.into(),
            defaults: defaults.iter().map(|key| (*key).into()).collect(),
        },
    )
    .collect()
}

#[derive(Debug)]
pub(crate) struct Pager {
    keymap: Option<bcode_plugin_sdk::tui::keymap::KeymapRegistry>,
    markdown: String,
    lines: Vec<Line>,
    width: u16,
    height: u16,
    view_state: Cell<ScrollViewState>,
    presented_layout: RefCell<Option<LayoutNode>>,
    styled: bool,
    html: MarkdownHtmlMode,
}

impl Pager {
    pub(crate) fn new(markdown: String, width: u16, height: u16, styled: bool) -> Self {
        let mut pager = Self {
            keymap: None,
            markdown,
            lines: Vec::new(),
            width: width.max(1),
            height: height.max(1),
            view_state: Cell::new({
                let mut state = ScrollViewState::new();
                state.interaction.focused = true;
                state
            }),
            presented_layout: RefCell::new(None),
            styled,
            html: MarkdownHtmlMode::default(),
        };
        pager.render_markdown();
        pager
    }

    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.render_markdown();
        let mut state = self.view_state.get();
        state.set_vertical_offset(state.vertical_offset().min(self.max_offset()));
        self.view_state.set(state);
        self.presented_layout.replace(None);
    }

    /// Show raw HTML in the document as `html`.
    pub(crate) fn with_html(mut self, html: MarkdownHtmlMode) -> Self {
        if self.html != html {
            self.html = html;
            self.render_markdown();
        }
        self
    }

    pub(crate) fn with_keymap(
        mut self,
        keymap: bcode_plugin_sdk::tui::keymap::KeymapRegistry,
    ) -> Self {
        self.keymap = Some(keymap);
        self
    }

    pub(crate) fn handle_key(&self, stroke: KeyStroke) -> bool {
        use bcode_plugin_sdk::tui::keymap::controls::ControlAction;
        let Some(registry) = &self.keymap else {
            return false;
        };
        let Some(action) = registry.action_for_key("read-pager", stroke) else {
            return false;
        };
        let control = match action {
            "bcode.read.close" => return true,
            "bcode.read.line_down" => ControlAction::Down,
            "bcode.read.line_up" => ControlAction::Up,
            "bcode.read.page_down" => ControlAction::PageDown,
            "bcode.read.page_up" => ControlAction::PageUp,
            "bcode.read.first" => ControlAction::Home,
            "bcode.read.last" => ControlAction::End,
            _ => return false,
        };
        let event = Event::Key(control.native_stroke());
        let area = Rect::new(0, 0, self.width, self.content_height());
        let view = TextViewComponent::new("read.body", &self.lines, &self.view_state)
            .policy(TextViewPolicy::scrollable());
        let retained = self.presented_layout.borrow();
        let layout = retained.as_ref().map_or_else(
            || {
                std::borrow::Cow::Owned(
                    view.layout(Constraints::tight(area.size()), &mut LayoutCx::new()),
                )
            },
            std::borrow::Cow::Borrowed,
        );
        let _ = view.handle_event(area, &layout, &event);
        false
    }

    pub(crate) fn draw<W: std::io::Write>(
        &self,
        terminal: &mut Terminal<W>,
    ) -> std::io::Result<()> {
        let mut candidate = None;
        let result = terminal
            .draw(|frame| {
                let area = frame.area();
                frame.fill(area, " ", Style::new());
                let content_area = Rect::new(0, 0, self.width, self.content_height());
                let view = TextViewComponent::new("read.body", &self.lines, &self.view_state)
                    .policy(TextViewPolicy::scrollable())
                    .styles(TextViewStyles {
                        text: Style::new(),
                        empty: Style::new(),
                        background: Style::new(),
                        scrollbar: bmux_tui_components::scrollbar::ScrollbarStyles::default(),
                    });
                let layout = view.layout(
                    Constraints::tight(content_area.size()),
                    &mut LayoutCx::new(),
                );
                view.paint(&layout, frame);
                candidate = Some(layout);
                if self.height > 1 {
                    let labels = self.keymap.as_ref().map_or_else(Vec::new, |registry| {
                        keymap_actions()
                            .into_iter()
                            .filter_map(|action| {
                                let keys = registry.keys_for_action(&action.scope, &action.id);
                                (!keys.is_empty()).then(|| (keys.join("/"), action.description))
                            })
                            .collect::<Vec<_>>()
                    });
                    let hints = labels
                        .iter()
                        .map(|(keys, description)| KeyHint::new(keys, description))
                        .collect::<Vec<_>>();
                    let styles = pager_hint_styles(self.styled);
                    let footer_area = Rect::new(0, self.height - 1, self.width, 1);
                    let hints = KeyHintBarComponent::new("read.hints", &hints).styles(styles);
                    let layout =
                        hints.layout(Constraints::tight(footer_area.size()), &mut LayoutCx::new());
                    frame.with_child(
                        0,
                        i64::from(footer_area.y),
                        LocalRect::new(0, 0, footer_area.width, 1),
                        |cx| hints.paint(&layout, cx),
                    );
                    let position = self.position_label();
                    let x = self
                        .width
                        .saturating_sub(u16::try_from(position.len()).unwrap_or(u16::MAX));
                    frame.write_line(
                        LocalRect::new(
                            i32::from(x),
                            i64::from(self.height - 1),
                            self.width.saturating_sub(x),
                            1,
                        ),
                        &Line::from(position),
                    );
                }
            })
            .map(|_| ());
        if result.is_ok() {
            self.presented_layout.replace(candidate);
        }
        result
    }

    fn render_markdown(&mut self) {
        let theme = if self.styled {
            MarkdownTheme::default()
        } else {
            monochrome_theme()
        };
        self.lines = render_markdown_lines(
            &self.markdown,
            MarkdownRenderOptions::new(self.width)
                .with_theme(theme)
                .with_html(self.html),
        );
    }

    const fn content_height(&self) -> u16 {
        if self.height > FOOTER_HEIGHT {
            self.height - FOOTER_HEIGHT
        } else {
            self.height
        }
    }

    fn page_size(&self) -> usize {
        usize::from(self.content_height().max(1))
    }

    fn max_offset(&self) -> u64 {
        u64::try_from(self.lines.len().saturating_sub(self.page_size())).unwrap_or(u64::MAX)
    }

    fn position_label(&self) -> String {
        let total = self.lines.len();
        let position = if total == 0 {
            0
        } else {
            self.view_state
                .get()
                .vertical_offset()
                .saturating_add(1)
                .min(u64::try_from(total).unwrap_or(u64::MAX))
        };
        format!(" {position}/{total} ")
    }
}

const fn pager_hint_styles(styled: bool) -> KeyHintBarStyles {
    let muted = if styled {
        Style::new().fg(Color::BrightBlack)
    } else {
        Style::new()
    };
    KeyHintBarStyles {
        key: muted,
        label: muted,
        separator: muted,
        disabled: muted,
        background: Style::new(),
    }
}

/// The raw HTML presentation configured by `[tui.markdown] html`.
pub(crate) const fn html_mode(mode: bcode_config::TuiMarkdownHtmlMode) -> MarkdownHtmlMode {
    match mode {
        bcode_config::TuiMarkdownHtmlMode::Render => MarkdownHtmlMode::Render,
        bcode_config::TuiMarkdownHtmlMode::Strip => MarkdownHtmlMode::Strip,
        bcode_config::TuiMarkdownHtmlMode::Raw => MarkdownHtmlMode::Raw,
    }
}

const fn monochrome_theme() -> MarkdownTheme {
    let plain = Style::new();
    MarkdownTheme {
        text: plain,
        heading: plain,
        link: plain,
        strong: plain,
        emphasis: plain,
        strikethrough: plain,
        inline_code: plain,
        code_block_text: plain,
        code_block_border: plain,
        blockquote_bar: plain,
        alert_note: plain,
        alert_tip: plain,
        alert_important: plain,
        alert_warning: plain,
        alert_caution: plain,
        list_marker: plain,
        task_checked: plain,
        task_unchecked: plain,
        table_border: plain,
        horizontal_rule: plain,
        keyboard: plain,
        highlight: plain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_pager() -> Pager {
        use std::fmt::Write as _;

        let markdown = (0..20).fold(String::new(), |mut output, line| {
            write!(output, "{line}\n\n").expect("writing to a string cannot fail");
            output
        });
        Pager::new(markdown, 40, 6, true).with_keymap(
            bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
                keymap_actions(),
                std::collections::BTreeMap::new(),
            )
            .unwrap(),
        )
    }

    fn key(key: KeyCode) -> KeyStroke {
        match key {
            // The runtime delivers shifted letters in typed notation: `G` with Shift held.
            KeyCode::Char(ch) if ch.is_ascii_uppercase() => KeyStroke::with_modifiers(
                key,
                Modifiers {
                    shift: true,
                    ..Modifiers::NONE
                },
            ),
            _ => KeyStroke::simple(key),
        }
    }

    #[test]
    fn remapped_and_unbound_pager_keys_do_not_fall_back() {
        let registry = bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
            keymap_actions(),
            std::collections::BTreeMap::from([(
                "read-pager".into(),
                std::collections::BTreeMap::from([
                    ("ctrl+n".into(), "bcode.read.line_down".into()),
                    ("q".into(), String::new()),
                ]),
            )]),
        )
        .unwrap();
        assert_eq!(
            registry.keys_for_action("read-pager", "bcode.read.line_down"),
            ["ctrl+n"]
        );
        let pager = long_pager().with_keymap(registry);
        pager.handle_key(key(KeyCode::Down));
        pager.handle_key(key(KeyCode::Char('j')));
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
        pager.handle_key(bmux_keyboard::parse_key_stroke("ctrl+n").unwrap());
        assert_eq!(pager.view_state.get().vertical_offset(), 1);
        assert!(!pager.handle_key(key(KeyCode::Char('q'))));
        assert!(pager.handle_key(key(KeyCode::Escape)));
    }

    #[test]
    fn navigation_saturates_at_document_bounds() {
        let pager = long_pager();
        pager.handle_key(key(KeyCode::Up));
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
        pager.handle_key(key(KeyCode::End));
        assert_eq!(pager.view_state.get().vertical_offset(), pager.max_offset());
        pager.handle_key(key(KeyCode::Down));
        assert_eq!(pager.view_state.get().vertical_offset(), pager.max_offset());
        pager.handle_key(key(KeyCode::Home));
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
    }

    #[test]
    fn page_navigation_uses_content_height() {
        let pager = long_pager();
        pager.handle_key(key(KeyCode::Space));
        assert_eq!(pager.view_state.get().vertical_offset(), 5);
        pager.handle_key(key(KeyCode::Char('b')));
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
    }

    #[test]
    fn resize_reflows_and_clamps_offset() {
        let mut pager = Pager::new("word ".repeat(100), 10, 4, true).with_keymap(
            bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
                keymap_actions(),
                std::collections::BTreeMap::new(),
            )
            .unwrap(),
        );
        pager.handle_key(key(KeyCode::End));
        assert!(pager.view_state.get().vertical_offset() > 0);
        pager.resize(200, 50);
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
    }

    #[test]
    fn quit_keys_exit() {
        let pager = long_pager();
        assert!(pager.handle_key(key(KeyCode::Escape)));
        assert!(pager.handle_key(key(KeyCode::Char('q'))));
        assert!(!pager.handle_key(key(KeyCode::Char('x'))));
    }

    #[test]
    fn empty_short_and_tiny_viewports_stay_in_bounds() {
        for (markdown, width, height) in [
            (String::new(), 0, 0),
            ("short".to_owned(), 80, 24),
            ("word ".repeat(20), 1, 1),
        ] {
            let pager = Pager::new(markdown, width, height, true).with_keymap(
                bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
                    keymap_actions(),
                    std::collections::BTreeMap::new(),
                )
                .unwrap(),
            );
            pager.handle_key(key(KeyCode::Down));
            pager.handle_key(key(KeyCode::PageDown));
            assert!(pager.view_state.get().vertical_offset() <= pager.max_offset());
            pager.handle_key(key(KeyCode::End));
            assert_eq!(pager.view_state.get().vertical_offset(), pager.max_offset());
            pager.handle_key(key(KeyCode::Home));
            assert_eq!(pager.view_state.get().vertical_offset(), 0);
        }
    }

    #[test]
    fn arrow_page_and_character_aliases_are_equivalent() {
        for (first, second) in [
            (KeyCode::Down, KeyCode::Char('j')),
            (KeyCode::Up, KeyCode::Char('k')),
            (KeyCode::PageDown, KeyCode::Space),
            (KeyCode::PageUp, KeyCode::Char('b')),
            (KeyCode::Home, KeyCode::Char('g')),
            (KeyCode::End, KeyCode::Char('G')),
        ] {
            let left = long_pager();
            let right = long_pager();
            left.handle_key(key(KeyCode::End));
            right.handle_key(key(KeyCode::End));
            left.handle_key(key(first));
            right.handle_key(key(second));
            assert_eq!(
                left.view_state.get().vertical_offset(),
                right.view_state.get().vertical_offset()
            );
        }
    }

    #[test]
    fn modified_keys_are_ignored() {
        let pager = long_pager();
        let stroke = KeyStroke::with_modifiers(
            KeyCode::Char('q'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        );
        assert!(!pager.handle_key(stroke));
        assert_eq!(pager.view_state.get().vertical_offset(), 0);
    }

    #[test]
    fn monochrome_theme_has_no_styles() {
        let theme = monochrome_theme();
        assert_eq!(theme.text, Style::new());
        assert_eq!(theme.heading, Style::new());
        assert_eq!(theme.inline_code, Style::new());
    }
}
