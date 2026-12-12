//! Presentation styles derived from the host's component theme.
//!
//! Every style the UI paints with comes from one [`ComponentTheme`]: BMUX converts it into each
//! component's styles and the plane's, and the workflow-specific inks (one per node status)
//! map onto its semantic state roles. Restyling happens only when the host's theme
//! generation changes.

use bcode_workflow_models::{CatalogEntry, NodeStatus, Readiness, RunStatus, Severity};
use bcode_workflow_ui_models::FeedState;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::empty_state::EmptyStateStyles;
use bmux_tui_components::key_hint_bar::KeyHintBarStyles;
use bmux_tui_components::panel_group::PanelGroupStyles;
use bmux_tui_components::plane::{ClusterStyle, PlaneEditorStyles, PlaneStyles, blend};
use bmux_tui_components::selectable_list::SelectableListStyles;
use bmux_tui_components::tab_bar::TabBarStyles;
use bmux_tui_components::text_input_box::TextInputBoxStyles;
use bmux_tui_components::theme::ComponentTheme;

/// Everything the UI paints with, for one theme.
#[derive(Debug, Clone)]
pub struct Styles {
    /// The theme everything below derives from.
    pub theme: ComponentTheme,
    /// The plane: items, zones, overview and zoom control.
    pub plane: PlaneStyles,
    /// Folded cluster cards.
    pub cluster: ClusterStyle,
    /// The editor's ports and connection band.
    pub editor: PlaneEditorStyles,
    /// Lists.
    pub list: SelectableListStyles,
    /// Tab bars.
    pub tabs: TabBarStyles,
    /// The key hint bar.
    pub hints: KeyHintBarStyles,
    /// Empty and loading states.
    pub empty: EmptyStateStyles,
    /// Text fields.
    pub input: TextInputBoxStyles,
    /// Panel dividers.
    pub dividers: PanelGroupStyles,
}

impl Styles {
    /// Styles for `theme`.
    #[must_use]
    pub fn new(theme: ComponentTheme) -> Self {
        let plane = PlaneStyles::from(theme);
        Self {
            cluster: ClusterStyle::from_palette(&plane.palette),
            editor: PlaneEditorStyles::from_palette(&plane.palette),
            plane,
            list: theme.selectable_list_styles(),
            tabs: theme.tab_bar_styles(),
            hints: theme.key_hint_bar_styles(),
            empty: theme.empty_state_styles(),
            input: theme.text_input_box_styles(),
            dividers: theme.panel_group_styles(),
            theme,
        }
    }

    /// The canvas background.
    #[must_use]
    pub const fn canvas(&self) -> Color {
        self.plane.palette.canvas
    }

    /// Ordinary text.
    #[must_use]
    pub const fn text(&self) -> Style {
        self.theme.text
    }

    /// Secondary text.
    #[must_use]
    pub const fn muted(&self) -> Style {
        self.theme.muted
    }

    /// Titles.
    #[must_use]
    pub const fn title(&self) -> Style {
        self.theme.title
    }

    /// Keys in hints and help.
    #[must_use]
    pub const fn accent(&self) -> Style {
        self.theme.accent
    }

    /// The colour of a style's foreground, or the text colour.
    fn fg(&self, style: Style) -> Color {
        style.fg.or(self.theme.text.fg).unwrap_or(Color::Default)
    }

    /// The ink of a node status: running in the info colour, waiting and sleeping in the
    /// warning colour (sleeping dimmer), failures in the error colour (aborted and orphaned
    /// dimmer), completed in the success colour, and what has not run yet muted.
    #[must_use]
    pub fn status_ink(&self, status: NodeStatus) -> Color {
        let canvas = self.canvas();
        match status {
            NodeStatus::Running | NodeStatus::Completing => self.fg(self.theme.info),
            NodeStatus::Waiting => self.fg(self.theme.warning),
            NodeStatus::Sleeping => blend(self.fg(self.theme.warning), canvas, 0.35),
            NodeStatus::Failed | NodeStatus::Faulted => self.fg(self.theme.error),
            NodeStatus::Aborted | NodeStatus::Orphaned => {
                blend(self.fg(self.theme.error), canvas, 0.4)
            }
            NodeStatus::Completed => self.fg(self.theme.success),
            NodeStatus::Pending => self.fg(self.theme.muted),
            NodeStatus::Planned | NodeStatus::Skipped => {
                blend(self.fg(self.theme.muted), canvas, 0.35)
            }
        }
    }

    /// The style of a run status in lists.
    #[must_use]
    pub fn run_status(&self, status: RunStatus) -> Style {
        let ink = match status {
            RunStatus::Active => self.theme.info,
            RunStatus::Completed => self.theme.success,
            RunStatus::Failed | RunStatus::Faulted => self.theme.error,
            RunStatus::Aborted | RunStatus::Orphaned => self.theme.warning,
        };
        Style::new().fg(self.fg(ink))
    }

    /// The style of a readiness mark.
    #[must_use]
    pub fn readiness(&self, readiness: Readiness) -> Style {
        let ink = match readiness {
            Readiness::Ready => self.theme.success,
            Readiness::Ambiguous => self.theme.warning,
            Readiness::Invalid => self.theme.error,
            Readiness::Shadowed => self.theme.muted,
        };
        Style::new().fg(self.fg(ink))
    }

    /// The style of a catalog entry's mark ([`entry_glyph`]).
    #[must_use]
    pub fn entry(&self, entry: &CatalogEntry) -> Style {
        if has_warnings(entry) {
            self.warning()
        } else {
            self.readiness(entry.readiness)
        }
    }

    /// The style of a diagnostic's severity.
    #[must_use]
    pub fn severity(&self, severity: Severity) -> Style {
        let ink = match severity {
            Severity::Info => self.theme.info,
            Severity::Warning => self.theme.warning,
            Severity::Error => self.theme.error,
        };
        Style::new().fg(self.fg(ink)).add_modifier(Modifier::BOLD)
    }

    /// The style of a feed state badge.
    #[must_use]
    pub fn feed(&self, state: &FeedState) -> Style {
        let ink = match state {
            FeedState::Live => self.theme.success,
            FeedState::Stale { .. } | FeedState::Resynchronizing => self.theme.warning,
            FeedState::Disconnected { .. } => self.theme.error,
        };
        Style::new().fg(self.fg(ink))
    }

    /// Error text.
    #[must_use]
    pub fn error(&self) -> Style {
        Style::new().fg(self.fg(self.theme.error))
    }

    /// Warning text.
    #[must_use]
    pub fn warning(&self) -> Style {
        Style::new().fg(self.fg(self.theme.warning))
    }
}

/// The glyph of a node status (distinct for every status, so status reads without colour).
#[must_use]
pub const fn status_glyph(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Planned => "○",
        NodeStatus::Skipped => "⊘",
        NodeStatus::Pending => "◌",
        NodeStatus::Running => "●",
        NodeStatus::Waiting => "◐",
        NodeStatus::Sleeping => "◑",
        NodeStatus::Completing => "◕",
        NodeStatus::Completed => "✓",
        NodeStatus::Failed => "✗",
        NodeStatus::Aborted => "■",
        NodeStatus::Orphaned => "◇",
        NodeStatus::Faulted => "⚠",
    }
}

/// The stable name of a node status.
#[must_use]
pub const fn status_name(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Planned => "planned",
        NodeStatus::Skipped => "skipped",
        NodeStatus::Pending => "pending",
        NodeStatus::Running => "running",
        NodeStatus::Waiting => "waiting",
        NodeStatus::Sleeping => "sleeping",
        NodeStatus::Completing => "completing",
        NodeStatus::Completed => "completed",
        NodeStatus::Failed => "failed",
        NodeStatus::Aborted => "aborted",
        NodeStatus::Orphaned => "orphaned",
        NodeStatus::Faulted => "faulted",
    }
}

/// The glyph of a run status.
#[must_use]
pub const fn run_glyph(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Active => "●",
        RunStatus::Completed => "✓",
        RunStatus::Failed => "✗",
        RunStatus::Aborted => "■",
        RunStatus::Orphaned => "◇",
        RunStatus::Faulted => "⚠",
    }
}

/// The glyph of a readiness (distinct for every readiness, so it reads without colour).
#[must_use]
pub const fn readiness_glyph(readiness: Readiness) -> &'static str {
    match readiness {
        Readiness::Ready => "✓",
        Readiness::Invalid => "✗",
        Readiness::Ambiguous => "?",
        Readiness::Shadowed => "↓",
    }
}

/// Whether `entry` can run but carries warnings.
fn has_warnings(entry: &CatalogEntry) -> bool {
    entry.readiness.is_runnable()
        && entry
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Warning)
}

/// The glyph of a catalog entry: its readiness, or `!` for a runnable entry with warnings.
#[must_use]
pub fn entry_glyph(entry: &CatalogEntry) -> &'static str {
    if has_warnings(entry) {
        "!"
    } else {
        readiness_glyph(entry.readiness)
    }
}
