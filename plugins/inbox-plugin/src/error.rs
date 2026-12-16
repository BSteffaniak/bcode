//! Inbox failures, worded as what to do next.

/// A failed inbox operation. The message says what happened and what to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxError {
    message: String,
}

impl InboxError {
    /// A failure with `message`.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The daemon's pending state could not be read.
    #[must_use]
    pub fn unavailable(cause: impl std::fmt::Display) -> Self {
        Self::new(format!(
            "could not read pending requests from the bcode daemon ({cause}); check it with \
             `bcode server status` and try again"
        ))
    }

    /// The message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for InboxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InboxError {}

impl From<InboxError> for String {
    fn from(error: InboxError) -> Self {
        error.message
    }
}
