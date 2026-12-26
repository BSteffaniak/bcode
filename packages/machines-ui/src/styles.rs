//! Colors and symbols. All colors come from the host's theme, and every state also has a symbol
//! and a word of its own.
use bcode_machines_ui_models::Standing;
use bmux_tui::style::{Modifier, Style};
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
    /// The same on the surface of modals.
    pub overlay: ComponentTheme,
}

impl Styles {
    pub fn new(theme: &ComponentTheme) -> Self {
        Self {
            table: theme.table_styles(),
            list: theme.selectable_list_styles(),
            tabs: theme.tab_bar_styles(),
            hints: theme.key_hint_bar_styles(),
            empty: theme.empty_state_styles(),
            input: theme.text_input_box_styles(),
            button: ButtonStyles {
                normal: raised(theme),
                ..theme.button_styles()
            },
            chart: theme.chart_styles(),
            sparkline: SparklineStyles {
                latest: theme.accent,
                ..theme.sparkline_styles()
            },
            details: theme.labeled_details_styles(),
            modal: theme.modal_theme(),
            overlay: theme.for_surface(ComponentSurfaceDepth::Overlay),
            theme: *theme,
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
            Standing::Unknown | Standing::Interrupted | Standing::Idle | Standing::Stopped => {
                theme.muted
            }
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

/// A button that stands out from the canvas without being pointed at.
const fn raised(theme: &ComponentTheme) -> Style {
    theme.text.patch(Style {
        fg: None,
        ..theme.surfaces.raised
    })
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
        Standing::Stopped => "■",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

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
