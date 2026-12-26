#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What an application's panel shows of its Bcode assistant.
//!
//! The application draws conversations from [`Transcript`]s and answers its own tools'
//! [`HostRequest`]s, so its interface never depends on Bcode's wire types and builds without
//! the assistant.

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// A question an application's tool asks the application, with its reply channel. The
/// application always replies: JSON on success, or a message the model can act on.
#[derive(Debug)]
pub struct HostRequest<Q> {
    /// The question, in the application's own terms.
    pub query: Q,
    /// Where to send the answer.
    pub reply: oneshot::Sender<Result<serde_json::Value, String>>,
}

/// One item of a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptItem {
    /// The user's message.
    User {
        /// Text.
        text: String,
    },
    /// The assistant's reply (Markdown).
    Assistant {
        /// Text.
        text: String,
        /// Still streaming.
        streaming: bool,
    },
    /// Model reasoning.
    Reasoning {
        /// Text.
        text: String,
    },
    /// A tool call.
    Tool {
        /// Tool name (`myapp.get_order`, `filesystem.read`).
        name: String,
        /// `running`, `waiting`, `done`, `error` or `denied`.
        status: String,
        /// One-line summary of the arguments.
        summary: String,
        /// Bounded excerpt of the result.
        result: Option<String>,
    },
    /// A permission prompt waiting for the user.
    Permission {
        /// The request to answer.
        request_id: String,
        /// The tool asking.
        tool: String,
        /// What it wants to do.
        summary: String,
    },
    /// A status note or error.
    Notice {
        /// Text.
        text: String,
        /// Whether it reports an error.
        error: bool,
    },
}

/// A conversation as the panel shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transcript {
    /// Session id.
    pub session_id: String,
    /// Title.
    pub title: Option<String>,
    /// Items, oldest first, except that pending permission prompts come last. A long
    /// conversation shows only its newest part, and very long texts are cut.
    pub items: Vec<TranscriptItem>,
    /// Whether a turn is running.
    pub turn_active: bool,
    /// Latest fragment of streaming reasoning, if reported.
    ///
    /// It can be `None` while reasoning streams; the text so far is in the
    /// [`TranscriptItem::Reasoning`] items.
    pub thinking: Option<String>,
    /// Model in use: its id, without the provider.
    pub model: Option<String>,
    /// Pending permission request ids (also present as items).
    pub pending_permissions: Vec<String>,
    /// Cost so far, formatted (`$0.12`), when known.
    pub cost: Option<String>,
    /// Session-level error.
    pub error: Option<String>,
}

/// A saved conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationSummary {
    /// Session id.
    pub session_id: String,
    /// Title.
    pub title: String,
    /// Latest activity, Unix seconds.
    pub updated: f64,
}

/// A model the user can pick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// Provider id.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Display label.
    pub label: String,
    /// Reasoning efforts it accepts (such as `low`, `medium` or `high`), if any.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// US dollars per million input tokens, when priced.
    #[serde(default)]
    pub input_usd_per_million: Option<f64>,
    /// US dollars per million output tokens, when priced.
    #[serde(default)]
    pub output_usd_per_million: Option<f64>,
}

impl ModelChoice {
    /// `provider/model`, how a choice is remembered; only the model id when the provider is
    /// empty.
    #[must_use]
    pub fn id(&self) -> String {
        if self.provider.is_empty() {
            self.model.clone()
        } else {
            format!("{}/{}", self.provider, self.model)
        }
    }
}

/// What the assistant reports to the application. `Q` is what the application's tools ask it.
#[derive(Debug)]
pub enum AssistantEvent<Q> {
    /// Connected to Bcode.
    Ready {
        /// Which Bcode serves, for display.
        runtime: String,
        /// Models to choose from; empty also when listing them failed.
        models: Vec<ModelChoice>,
    },
    /// There is no assistant (any more), and why.
    Unavailable(String),
    /// The open conversation changed: a complete snapshot replacing the previous one.
    Transcript(Transcript),
    /// Saved conversations, newest first and at most 100.
    Conversations(Vec<ConversationSummary>),
    /// A tool needs the application.
    Host(HostRequest<Q>),
    /// Another instance of the application took the conversation with this session id.
    ClaimLost(String),
    /// Something failed, and the assistant goes on.
    Error(String),
}
