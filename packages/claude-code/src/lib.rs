//! Rust-native Claude Code CLI protocol. No Bcode session or scheduling dependencies.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod attribution;
mod auth;
mod discovery;
pub use discovery::{
    TESTED_VERSIONS, inspect_installed_account, installed_version, is_tested_version, parse_version,
};
mod launch;
mod models;
pub use models::{NativeModel, NativeModelSelection, available_models, is_full_model_id};
mod protocol;
mod setup_token;
pub use setup_token::{SETUP_TOKEN_LENGTH, SETUP_TOKEN_PREFIX, parse_setup_token};
mod transport;

/// Notice type of a native frame the adapter skipped, refused or could not fully use; see the
/// notice's `code`.
pub const ADAPTER_NOTICE_TYPE: &str = "bcode_adapter_notice";

pub use attribution::{AttributionStage, SubmissionAttribution, SubmissionUuid};
pub use auth::{
    AuthMethod, AuthStatus, NativeAuthSupport, NativeLoginHandoff, auth_status, bounded_output,
    login_handoff,
};
pub use launch::{
    BillingRoute, LaunchOptions, Limits, NativeEnvironment, SettingsInheritance,
    is_default_config_directory, validate_session_uuid,
};
pub use protocol::{
    CallbackRequest, CallbackResponse, ControlRequest, Event, HookMatcher, NativeMessage,
    PermissionMode, SessionState, Settlement, SettlementSupport, begins_turn,
};
pub use transport::{
    ClaudeClient, ClaudeSession, ControlTicket, DeliveryReceipt, IdentityState, InitializedSession,
    PhysicalReap,
};

/// Why the native tool refused a control request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// There is no model of that name.
    UnknownModel,
    /// Anything else, such as a rate limit, a server error or a check that got no answer. The same
    /// request may succeed later.
    Other,
}

/// Transport errors deliberately omit native output and credential-bearing payloads.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Local status failed to confirm the explicitly selected subscription.
    #[error("Claude Code subscription authentication failed")]
    SubscriptionAuthentication,
    /// The launch configuration is unsupported, or an operation is not allowed with it or in the
    /// current state.
    #[error("invalid Claude Code launch: {0}")]
    InvalidConfiguration(&'static str),
    /// The agent works, possibly on a turn that it began by itself, or waits for an answer.
    /// Nothing was sent; the same may be sent later.
    #[error("Claude Code is busy")]
    Busy,
    /// A native I/O operation failed. Delivery may already have happened.
    #[error("Claude Code I/O failed")]
    Io(#[from] std::io::Error),
    /// The native tool answered a control request with an error. Its text is not kept.
    #[error("Claude Code refused the request")]
    Refused(Refusal),
    /// Native data or an identifier is malformed or unsupported, or a submission UUID was reused.
    #[error("unsupported or malformed Claude Code protocol")]
    Protocol,
    /// A configured or fixed memory/concurrency bound was exceeded.
    #[error("Claude Code transport bound exceeded")]
    Capacity,
    /// Native process or observation stream ended without a delivery guarantee.
    #[error("Claude Code connection closed; reconcile before retrying")]
    Closed,
    /// No answer arrived; this is not evidence of non-execution.
    #[error("Claude Code request outcome uncertain; do not replay automatically")]
    Uncertain,
    /// Callback identity is no longer active.
    #[error("Claude Code callback was cancelled, answered, or is unknown")]
    StaleCallback,
    /// No native-confirmed identity arrived, or it contradicted the requested association.
    #[error("Claude Code session identity is missing or mismatched")]
    SessionIdentity,
    /// The `--version` probe exited unsuccessfully, or its output is neither the expected version
    /// nor a well-formed `X.Y.Z (Claude Code)`.
    #[error("Claude Code executable version mismatch")]
    VersionMismatch,
}
