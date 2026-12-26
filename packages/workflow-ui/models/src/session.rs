//! A glance at an agent step's child session: what it is doing and its latest messages.

use crate::SessionActivity;

/// Messages a glance carries at most.
pub const MAX_GLANCE_MESSAGES: usize = 6;

/// Characters of one message a glance keeps at most; longer text is cut and marked.
pub const MAX_GLANCE_TEXT: usize = 480;

impl SessionActivity {
    /// How the inspector names it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::WaitingForPermission => "waiting for permission",
            Self::WaitingForInput => "waiting for input",
        }
    }
}

/// `text` trimmed and cut to [`MAX_GLANCE_TEXT`] characters, with an ellipsis appended when
/// cut.
#[must_use]
pub fn glance_text(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_GLANCE_TEXT) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}
