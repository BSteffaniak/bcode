//! The end of an agent's conversation.
use serde::{Deserialize, Serialize};

/// The newest part of a conversation.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Conversation {
    /// What was said and done, oldest first.
    pub entries: Vec<Entry>,
    /// Whether there is more before the first entry.
    pub earlier: bool,
}

/// One thing that was said or done.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Entry {
    /// When.
    pub at: Option<u64>,
    /// Who said or did it.
    pub speaker: Speaker,
    /// What. May have several lines.
    pub text: String,
}

/// Who said or did something.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    /// The user.
    Person,
    /// The agent.
    Agent,
    /// A tool that the agent used.
    Tool,
    /// Something that went wrong.
    Problem,
}
