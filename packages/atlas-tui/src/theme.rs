//! Atlas presentation styles.
//!
//! Atlas owns its semantic roles here and resolves them to BMUX styles. Nothing outside the
//! terminal boundary sees these values.

use bmux_markdown::MarkdownTheme;
use bmux_tui::style::{Color, Modifier, Style};

/// Semantic styles of the Atlas terminal frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AtlasTheme {
    /// Ordinary text.
    pub text: Style,
    /// Secondary text: timestamps, hints, metadata.
    pub muted: Style,
    /// The user's own messages' marker.
    pub user_marker: Style,
    /// The assistant's messages' marker.
    pub assistant_marker: Style,
    /// Reasoning text.
    pub reasoning: Style,
    /// A tool invocation header.
    pub tool: Style,
    /// A finished tool invocation's status mark.
    pub tool_ok: Style,
    /// A failed or cancelled tool invocation's status mark.
    pub tool_failed: Style,
    /// A running tool invocation's status mark.
    pub tool_running: Style,
    /// Permission requests and other attention items.
    pub attention: Style,
    /// System notes (compaction, skills, status).
    pub note: Style,
    /// The status bar.
    pub status: Style,
    /// The composer's prompt marker.
    pub prompt: Style,
    /// The composer placeholder.
    pub placeholder: Style,
    /// Highlighted (selected) choice in the dock.
    pub choice_selected: Style,
}

impl Default for AtlasTheme {
    fn default() -> Self {
        let muted = Style::new().fg(Color::BrightBlack);
        Self {
            text: Style::new(),
            muted,
            user_marker: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            assistant_marker: Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
            reasoning: muted.add_modifier(Modifier::ITALIC),
            tool: Style::new().fg(Color::Blue),
            tool_ok: Style::new().fg(Color::Green),
            tool_failed: Style::new().fg(Color::Red),
            tool_running: Style::new().fg(Color::Yellow),
            attention: Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            note: muted,
            status: Style::new().fg(Color::BrightBlack),
            prompt: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            placeholder: muted,
            choice_selected: Style::new().add_modifier(Modifier::REVERSED),
        }
    }
}

impl AtlasTheme {
    /// The Markdown styles matching this theme.
    #[must_use]
    pub fn markdown(&self) -> MarkdownTheme {
        MarkdownTheme {
            text: self.text,
            ..MarkdownTheme::default()
        }
    }
}
