//! Who owned the input in a committed frame.
//!
//! Input waits for its turn behind presentations and requests, and a dialog may appear, resolve or
//! be replaced meanwhile. The platform captures the context of the frame the reader saw with every
//! event and hands it back unread, so that an event never answers a dialog that was not shown.
use serde::{Deserialize, Serialize};

/// What receives keyboard input.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "owner", rename_all = "snake_case")]
pub enum InputOwner {
    Composer,
    /// A permission dialog, identified by everything it asks for.
    Permission {
        digest: u64,
        /// Whether it asks to confirm a denial.
        confirming: bool,
    },
    Question {
        interaction_id: String,
    },
}

impl InputOwner {
    /// Whether both are one permission dialog, at whichever step.
    pub fn same_permission(&self, other: &Self) -> bool {
        matches!((self, other),
            (Self::Permission { digest, .. }, Self::Permission { digest: other, .. })
                if digest == other)
    }
}

/// The input owner and the active turn of one committed frame.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct InputContext {
    #[serde(flatten)]
    pub owner: InputOwner,
    pub turn: Option<String>,
}

impl InputContext {
    pub fn parse(json: &str) -> Result<Self, &'static str> {
        serde_json::from_str(json).map_err(|_| "invalid input context")
    }
}
