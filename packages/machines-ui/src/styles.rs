//! Colors and symbols. All colors come from the host's theme, and every state also has a symbol
//! and a word of its own.
use bcode_machines_ui_models::Standing;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::{
    button::ButtonStyles,
    chart::ChartStyles,
    empty_state::EmptyStateStyles,
    key_hint_bar::KeyHintBarStyles,
    labeled_details::LabeledDetailsStyles,
    modal_frame::ModalTheme,
    selectable_list::SelectableListStyles,
    sparkline::SparklineStyles,
    tab_bar::TabBarStyles,
    table::TableStyles,
    text_input_box::TextInputBoxStyles,
    theme::{ComponentSurfaceDepth, ComponentTheme},
};

/// The button that has the keyboard, in every theme.
const BOLD_REVERSED: Modifier = Modifier::BOLD.union(Modifier::REVERSED);

/// Everything the panel draws with, for one theme.
#[derive(Clone, Copy, Debug)]
pub struct Styles {
    pub theme: ComponentTheme,
    pub table: TableStyles,
    pub list: SelectableListStyles,
    pub tabs: TabBarStyles,
    pub hints: KeyHintBarStyles,
    pub empty: EmptyStateStyles,
    pub input: TextInputBoxStyles,
    pub button: ButtonStyles,
    pub chart: ChartStyles,
    pub sparkline: SparklineStyles,
    pub details: LabeledDetailsStyles,
    pub modal: ModalTheme,
    /// The theme on the surface of modals.
    pub overlay: ComponentTheme,
}

impl Styles {
    pub fn new(canvas: &ComponentTheme) -> Self {
        let canvas = &with_edges(*canvas);
        // What is in the panes has their surface behind it, not the canvas.
        let theme = &canvas.for_surface(ComponentSurfaceDepth::Raised);
        Self {
            table: theme.table_styles(),
            list: theme.selectable_list_styles(),
            tabs: theme.tab_bar_styles(),
            hints: canvas.key_hint_bar_styles(),
            empty: theme.empty_state_styles(),
            input: theme.text_input_box_styles(),
            button: ButtonStyles {
                normal: standing_out(theme),
                focused: theme.accent.add_modifier(BOLD_REVERSED),
                ..theme.button_styles()
            },
            chart: theme.chart_styles(),
            sparkline: SparklineStyles {
                latest: theme.accent,
                ..theme.sparkline_styles()
            },
            details: theme.labeled_details_styles(),
            modal: canvas.modal_theme(),
            overlay: canvas.for_surface(ComponentSurfaceDepth::Overlay),
            theme: *canvas,
        }
    }

    /// The color of a state. `None` leaves the background as it is.
    pub const fn standing(&self, standing: Standing) -> Style {
        let theme = &self.theme;
        let style = match standing {
            Standing::NeedsAnswer => theme.warning.add_modifier(Modifier::BOLD),
            Standing::Failed | Standing::Unreachable => theme.error,
            Standing::Limited | Standing::Silent => theme.warning,
            Standing::Finished => theme.success,
            Standing::Working | Standing::Changing => theme.info,
            Standing::Unknown
            | Standing::Interrupted
            | Standing::Idle
            | Standing::Asleep
            | Standing::Stopped => theme.muted,
        };
        ink(style)
    }

    pub const fn text(&self) -> Style {
        ink(self.theme.text)
    }

    pub const fn strong(&self) -> Style {
        ink(self.theme.text).add_modifier(Modifier::BOLD)
    }

    pub const fn muted(&self) -> Style {
        ink(self.theme.muted)
    }

    /// A note in the border of a pane.
    pub const fn pane_note(&self) -> Style {
        self.theme.surfaces.raised.patch(self.muted())
    }

    pub const fn accent(&self) -> Style {
        ink(self.theme.accent)
    }

    pub const fn error(&self) -> Style {
        ink(self.theme.error)
    }

    pub const fn success(&self) -> Style {
        ink(self.theme.success)
    }

    pub const fn warning(&self) -> Style {
        ink(self.theme.warning)
    }

    /// A share of something that runs out.
    pub const fn level(&self, percent: u32) -> Style {
        match percent {
            0..80 => self.muted(),
            80..92 => self.warning(),
            _ => self.error().add_modifier(Modifier::BOLD),
        }
    }
}

/// Only the foreground, so that the row it is on keeps its background.
const fn ink(mut style: Style) -> Style {
    style.bg = None;
    style
}

/// A button that is seen to be one without being pointed at.
fn standing_out(theme: &ComponentTheme) -> Style {
    let button = theme.selected_inactive;
    if apart(button.bg, theme.surfaces.normal.bg) < EDGE {
        // The theme gives such a surface no color of its own.
        return theme.muted.add_modifier(BOLD_REVERSED);
    }
    button.add_modifier(Modifier::BOLD)
}

/// How far a line or a surface has to be from what is behind it to be seen.
const EDGE: f64 = 1.2;

/// The theme with borders that can be seen. Some themes have panes and dialogs that differ from
/// the canvas only by their surface, but a dialog also lies on panes, and a field in a dialog.
fn with_edges(mut theme: ComponentTheme) -> ComponentTheme {
    for depth in [
        ComponentSurfaceDepth::Raised,
        ComponentSurfaceDepth::Overlay,
    ] {
        let behind = theme.surfaces.resolve(depth).bg;
        if apart(theme.border.fg, behind) < EDGE {
            theme.border.fg = theme.muted.fg;
        }
        // The one that has the keyboard differs from the others too.
        if apart(theme.border_focused.fg, behind) < EDGE {
            theme.border_focused.fg = theme.accent.fg;
        }
    }
    theme
}

/// The contrast of two colors, from 1 for equal ones to 21. Colors that the terminal chooses are
/// taken to be apart, as nobody knows them.
fn apart(one: Option<Color>, other: Option<Color>) -> f64 {
    let rgb = |color: Option<Color>| color.and_then(Color::rgb);
    match (rgb(one), rgb(other)) {
        (Some(one), Some(other)) => one.contrast_ratio(other),
        _ => f64::INFINITY,
    }
}

/// The symbol of a state. Each takes one cell and is different from the others.
pub const fn glyph(standing: Standing) -> &'static str {
    match standing {
        Standing::NeedsAnswer => "?",
        Standing::Failed => "✗",
        Standing::Unreachable => "!",
        Standing::Limited => "⧗",
        Standing::Silent => "◌",
        Standing::Unknown => "~",
        Standing::Interrupted => "□",
        Standing::Finished => "✓",
        Standing::Working => "●",
        Standing::Changing => "◐",
        Standing::Idle => "○",
        Standing::Asleep => "z",
        Standing::Stopped => "■",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn edges_are_seen_in_a_theme_without_borders() {
        let surface = Style::new().bg(Color::Rgb(59, 66, 82));
        let same = Style::new().fg(Color::Rgb(59, 66, 82));
        let mut theme = ComponentTheme::opaque_dark();
        theme.surfaces.raised = surface;
        theme.surfaces.overlay = surface;
        theme.border = same;
        theme.border_focused = same;
        theme.selected_inactive = surface;
        theme.muted = Style::new().fg(Color::Rgb(150, 160, 180));
        theme.accent = Style::new().fg(Color::Rgb(136, 192, 208));
        let styles = Styles::new(&theme);
        assert_eq!(styles.modal.border.fg, theme.accent.fg);
        assert_eq!(styles.input.border.fg, theme.muted.fg);
        assert!(styles.button.normal.modifiers.contains(Modifier::REVERSED));
        assert_ne!(styles.button.normal, styles.button.focused);

        // What can be seen stays as the theme has it.
        theme.border = Style::new().fg(Color::Rgb(100, 110, 130));
        theme.border_focused = theme.accent;
        theme.selected_inactive = Style::new().bg(Color::Rgb(100, 110, 130));
        let styles = Styles::new(&theme);
        assert_eq!(styles.input.border.fg, theme.border.fg);
        assert_eq!(styles.button.normal.bg, theme.selected_inactive.bg);
    }

    #[test]
    fn states_differ_without_color() {
        let glyphs: BTreeSet<_> = Standing::ALL.map(glyph).into();
        let words: BTreeSet<_> = Standing::ALL.map(Standing::label).into();
        assert_eq!(glyphs.len(), Standing::ALL.len());
        assert_eq!(words.len(), Standing::ALL.len());
        for glyph in glyphs {
            assert_eq!(bmux_tui::text_width::display_width(glyph), 1, "{glyph}");
        }
    }
}
