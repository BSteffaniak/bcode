//! A glance at an agent step's child session: what it is doing and its latest messages.

use serde::{Deserialize, Serialize};

/// Messages a glance carries at most.
pub const MAX_GLANCE_MESSAGES: usize = 6;

/// Characters of one message a glance keeps at most; longer text is cut and marked.
pub const MAX_GLANCE_TEXT: usize = 480;

/// What a session is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivity {
    /// No turn is running.
    #[default]
    Idle,
    /// A turn waits to run.
    Queued,
    /// A turn is running.
    Running,
    /// A turn waits for a permission decision.
    WaitingForPermission,
    /// A turn waits for the user's input.
    WaitingForInput,
}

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

/// Who a message is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    /// The prompt or a user message.
    User,
    /// The agent's text.
    Assistant,
    /// A tool the agent called; the text names it.
    Tool,
}

/// One message of a glance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessage {
    /// Who it is from.
    pub role: SessionRole,
    /// Its text, at most [`MAX_GLANCE_TEXT`] characters.
    pub text: String,
    /// The agent is still writing it.
    #[serde(default)]
    pub streaming: bool,
}

/// What an agent step's session is doing and its latest messages, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionGlance {
    /// The session.
    pub session: String,
    /// What it is doing now.
    pub activity: SessionActivity,
    /// Its latest messages, at most [`MAX_GLANCE_MESSAGES`], oldest first.
    #[serde(default)]
    pub messages: Vec<SessionMessage>,
}

/// `text` cut to [`MAX_GLANCE_TEXT`] characters, marked with an ellipsis when cut.
#[must_use]
pub fn glance_text(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_GLANCE_TEXT) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}
