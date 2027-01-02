#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Wire models of the Bcode session bridge.
//!
//! An application built outside the Bcode workspace cannot speak the daemon's internal
//! protocol, which must match the daemon's build exactly. It starts `bcode session-bridge
//! --stdio` from the installed Bcode instead and exchanges JSON lines with it:
//!
//! * The application writes one [`ClientFrame`] per line: a request id and a [`BridgeRequest`].
//! * The bridge writes one [`BridgeFrame`] per line: a response to a request id, or an
//!   unsolicited [`BridgeEvent`] (observation updates, tool invocations).
//!
//! Requests after `hello` are handled concurrently and responses may arrive out of order, so
//! await a response before sending a request that depends on it.
//!
//! The first request must be [`BridgeRequest::Hello`], which negotiates the protocol version
//! both sides support ([`negotiate`]). Within one version, a frame and its request reject unknown
//! fields of their own (some objects nested in them, such as [`Origin`], ignore theirs), while
//! responses and events may gain optional fields that older applications ignore; transcript
//! items of kinds an application does not know decode as [`ViewItemKind::Other`] with display
//! text. Changing the meaning of a field requires a new version.

use std::collections::BTreeMap;

pub use bcode_feedback_models;
use serde::{Deserialize, Serialize};

/// Bridge protocol version this build speaks natively.
pub const BRIDGE_PROTOCOL_VERSION: u32 = 7;

/// First protocol version with the `feedback_*` requests.
pub const FEEDBACK_PROTOCOL_VERSION: u32 = 2;

/// First protocol version with the requests that change feedback after it was recorded.
pub const FEEDBACK_EDITING_PROTOCOL_VERSION: u32 = 3;

/// First protocol version with the requests an application's agent uses to record its own
/// work on feedback: agent notes and agent resolution.
pub const FEEDBACK_AGENT_PROTOCOL_VERSION: u32 = 4;

/// First protocol version with agent and detector reports, occurrences and merged items.
///
/// Feedback items gain `reporter`, `fingerprint`,
/// `occurrence_summary`, `merged_into`, `suspected_regression` and `occurrences`, and may have
/// the `merged` status, which earlier versions cannot decode: sessions negotiated below this
/// version never receive statuses they do not know. Lists leave items with such a status out,
/// reading one fails, and a request that changed one returns it as `dismissed`.
pub const FEEDBACK_REPORT_PROTOCOL_VERSION: u32 = 5;

/// First protocol version with [`ToolPolicy::HostConfirmed`]; an application must not
/// declare it to a bridge that negotiated an earlier version.
pub const HOST_CONFIRMED_PROTOCOL_VERSION: u32 = 6;

/// First protocol version with [`BridgeRequest::EventPage`] and [`BridgeRequest::FollowEvents`].
pub const SESSION_EVENTS_PROTOCOL_VERSION: u32 = 7;

/// How many earlier protocol versions a bridge keeps accepting.
pub const BRIDGE_COMPATIBILITY_WINDOW: u32 = 4;

/// Inclusive range of protocol versions one side supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionRange {
    /// Oldest supported version.
    pub min: u32,
    /// Newest supported version.
    pub max: u32,
}

impl VersionRange {
    /// The versions this build supports: the current one and up to
    /// [`BRIDGE_COMPATIBILITY_WINDOW`] earlier ones.
    #[must_use]
    pub const fn supported() -> Self {
        Self {
            min: BRIDGE_PROTOCOL_VERSION.saturating_sub(BRIDGE_COMPATIBILITY_WINDOW),
            max: BRIDGE_PROTOCOL_VERSION,
        }
        .clamped()
    }

    /// A range of one version.
    #[must_use]
    pub const fn exactly(version: u32) -> Self {
        Self {
            min: version,
            max: version,
        }
    }

    const fn clamped(self) -> Self {
        Self {
            min: if self.min == 0 { 1 } else { self.min },
            max: self.max,
        }
    }

    /// Whether the range is non-empty and starts at version 1 or later.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.min >= 1 && self.min <= self.max
    }
}

/// Why two sides share no protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionMismatch {
    /// The application only speaks versions older than the bridge accepts: update the app.
    ApplicationTooOld,
    /// The application only speaks versions newer than the bridge knows: update Bcode.
    BcodeTooOld,
    /// The application sent an empty range or one starting at 0.
    InvalidRange,
}

impl VersionMismatch {
    /// What to tell the user, naming both ranges and which side to update.
    #[must_use]
    pub fn message(self, application: VersionRange, bridge: VersionRange) -> String {
        let ranges = format!(
            "the application speaks session bridge protocol {}-{}, the installed Bcode {}-{}",
            application.min, application.max, bridge.min, bridge.max
        );
        match self {
            Self::ApplicationTooOld => format!("{ranges}: update the application"),
            Self::BcodeTooOld => format!("{ranges}: update Bcode"),
            Self::InvalidRange => format!("{ranges}: the application's range is invalid"),
        }
    }
}

/// The highest version both ranges contain.
///
/// # Errors
///
/// * [`VersionMismatch::InvalidRange`] when the application's range is empty or starts at 0.
/// * [`VersionMismatch::ApplicationTooOld`] when every application version predates the bridge's.
/// * [`VersionMismatch::BcodeTooOld`] when every application version is newer than the bridge's.
pub const fn negotiate(
    application: VersionRange,
    bridge: VersionRange,
) -> Result<u32, VersionMismatch> {
    if !application.is_valid() {
        return Err(VersionMismatch::InvalidRange);
    }
    if application.max < bridge.min {
        return Err(VersionMismatch::ApplicationTooOld);
    }
    if application.min > bridge.max {
        return Err(VersionMismatch::BcodeTooOld);
    }
    Ok(if application.max < bridge.max {
        application.max
    } else {
        bridge.max
    })
}

/// One line the application writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientFrame {
    /// Application-chosen id echoed by the response.
    pub id: u64,
    /// The request.
    pub request: BridgeRequest,
}

/// Requests an application sends to the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeRequest {
    /// Negotiate the protocol version; must be the first request.
    Hello {
        /// The application's name, such as `bdata`; the bridge currently ignores it.
        client_name: String,
        /// Versions the application speaks.
        versions: VersionRange,
    },
    /// Create a session in the user's canonical store.
    ///
    /// `agent` and `model` are selected after creation: if either fails, the request fails but
    /// the session remains.
    CreateSession {
        /// Optional session name.
        #[serde(default)]
        name: Option<String>,
        /// Absolute working directory; the session's workspace scope.
        working_directory: String,
        /// The application that creates it. When its `app_id` is the `provider_id` this bridge
        /// registered tools as, the new session is also claimed for those tools.
        #[serde(default)]
        origin: Option<Origin>,
        /// Agent to select for the session.
        #[serde(default)]
        agent: Option<String>,
        /// Model to select for the session.
        #[serde(default)]
        model: Option<ModelChoice>,
    },
    /// List a bounded page of sessions, newest activity first.
    ListSessions {
        /// Case-insensitive title or directory substring.
        #[serde(default)]
        text: Option<String>,
        /// Only sessions created by this application (and context).
        #[serde(default)]
        origin: Option<OriginFilter>,
        /// Only sessions of this working directory; all directories when absent.
        #[serde(default)]
        working_directory: Option<String>,
        /// Continuation from a previous page with the same `text`, `origin` and
        /// `working_directory`.
        #[serde(default)]
        cursor: Option<String>,
        /// Page size, at most [`MAX_LIST_LIMIT`].
        limit: u32,
    },
    /// One session's summary.
    Summary {
        /// The session.
        session_id: String,
    },
    /// A bounded transcript page ending before `before_sequence` (the newest when absent).
    HistoryPage {
        /// The session.
        session_id: String,
        /// Source sequence the page ends before.
        #[serde(default)]
        before_sequence: Option<u64>,
        /// Items wanted, at most [`MAX_VIEW_ITEMS`].
        max_items: u32,
    },
    /// Start observing a session: a snapshot now, a new snapshot whenever it changes.
    Observe {
        /// The session.
        session_id: String,
        /// Newest transcript items per snapshot, at most [`MAX_VIEW_ITEMS`].
        max_items: u32,
    },
    /// A bounded page of the session's canonical events (protocol 7), for a frontend that shows a
    /// session with Bcode's own transcript.
    EventPage {
        /// The session.
        session_id: String,
        /// Sequence of the first event to read, inclusive; from the end (backward) or the
        /// beginning when absent.
        #[serde(default)]
        from_sequence: Option<u64>,
        /// Read towards older events.
        backward: bool,
        /// Events wanted, at most [`MAX_PAGE_EVENTS`]. Fewer are returned when they reach
        /// [`MAX_EVENTS_BYTES`].
        max_events: u32,
    },
    /// Follow a session's events as they happen (protocol 7): they arrive as
    /// [`BridgeEvent::SessionEvents`]. Stop with [`BridgeRequest::StopObserving`].
    FollowEvents {
        /// The session.
        session_id: String,
    },
    /// Stop an observation, or following events.
    StopObserving {
        /// The observation.
        observation_id: String,
    },
    /// Submit a message as a new turn.
    Submit {
        /// The session.
        session_id: String,
        /// The message.
        text: String,
        /// Context blocks sent with the message.
        #[serde(default)]
        context: Vec<ContextBlock>,
        /// Model for this turn.
        #[serde(default)]
        model: Option<ModelChoice>,
        /// Reasoning effort for this turn.
        #[serde(default)]
        effort: Option<String>,
        /// Agent for this turn.
        #[serde(default)]
        agent: Option<String>,
    },
    /// Cancel the session's running turn.
    CancelTurn {
        /// The session.
        session_id: String,
    },
    /// Rename a session.
    Rename {
        /// The session.
        session_id: String,
        /// New name.
        name: String,
    },
    /// Delete a session.
    Delete {
        /// The session.
        session_id: String,
    },
    /// Permission requests waiting for an answer.
    PendingPermissions {
        /// Only the requests this session's view shows: its own, and those of its children that
        /// are routed to it.
        #[serde(default)]
        session_id: Option<String>,
    },
    /// Answer a permission request.
    ResolvePermission {
        /// The request.
        permission_id: String,
        /// Allow or deny.
        approve: bool,
        /// Remember the answer for later calls. Only works for a request that an active skill's
        /// policy caused; no other answer is remembered, and the response does not say so.
        #[serde(default)]
        remember: bool,
    },
    /// Register the application's tools and agent profiles, replacing earlier ones.
    ///
    /// Tools are registered first, so rejected `profiles` leave the new `tools` registered.
    RegisterTools {
        /// The application's namespace; tool names and profile ids start with `<provider_id>.`.
        /// 1 to 64 bytes of `[a-z0-9._-]`.
        provider_id: String,
        /// Tools the application runs, at most 128.
        tools: Vec<ToolDescriptor>,
        /// Agent profiles the application contributes, at most 16.
        #[serde(default)]
        profiles: Vec<AgentProfile>,
    },
    /// Offer the application's tools in a session from its next turn on.
    ClaimSession {
        /// The session.
        session_id: String,
    },
    /// Stop offering the application's tools in a session.
    ReleaseSession {
        /// The session.
        session_id: String,
    },
    /// Answer a [`BridgeEvent::ToolInvoke`].
    ToolResult {
        /// The invocation.
        invocation_id: String,
        /// What the tool produced.
        outcome: ToolOutcome,
    },
    /// Agents that can be selected.
    ListAgents,
    /// The default provider's selectable models, with pricing and effort values.
    ListModels,
    /// A session's token and cost totals.
    Usage {
        /// The session.
        session_id: String,
    },
    /// Import one JSON conversation file the application kept with the in-process SDK.
    ImportSdkSession {
        /// Absolute path of the file.
        path: String,
        /// Absolute working directory for imported history without its own.
        working_directory: String,
        /// Application recorded as the imported session's origin.
        #[serde(default)]
        origin: Option<Origin>,
    },
    /// The command that opens a session in `bcode tui` with the installed executable.
    OpenCommand {
        /// The session.
        session_id: String,
    },
    /// Record feedback, then hand it to the feedback intake session (protocol 2).
    ///
    /// The item is recorded together with the decision to triage it, before triage starts.
    /// When triage cannot start now, the response still carries the item, its
    /// `triage_dispatch` saying whether delivery is queued for retry or blocked, and
    /// `triage_error` saying why; queued items are delivered by the daemon without the
    /// application.
    FeedbackSubmit {
        /// The feedback.
        item: bcode_feedback_models::RecordFeedbackRequest,
        /// What this application offers the intake agent, such as its own tools for capturing
        /// context around the feedback.
        #[serde(default)]
        instructions: Option<String>,
        /// Claim the intake session for this bridge's registered tools before triage starts.
        /// A failed claim, such as without registered tools, is not reported.
        #[serde(default)]
        claim: bool,
        /// Record only; do not triage, now or later, unless a person asks.
        #[serde(default)]
        skip_triage: bool,
    },
    /// Read one feedback item (protocol 2).
    FeedbackGet {
        /// The item.
        id: bcode_feedback_models::FeedbackId,
    },
    /// List feedback items, by default newest first (protocol 2).
    FeedbackList {
        /// Filters and page.
        query: bcode_feedback_models::FeedbackQuery,
    },
    /// Copy a file or directory into a feedback item (protocol 2).
    FeedbackAttach {
        /// What to attach.
        attachment: bcode_feedback_models::AttachFeedbackRequest,
    },
    /// Replace a feedback item's text as the person, keeping the previous wording (protocol 3).
    FeedbackEdit {
        /// The edit.
        edit: bcode_feedback_models::EditFeedbackRequest,
    },
    /// Add a note to a feedback item as the person (protocol 3).
    FeedbackNote {
        /// The note; its author is always the person.
        note: bcode_feedback_models::NoteFeedbackRequest,
    },
    /// Answer one of a feedback item's triage questions (protocol 3).
    FeedbackAnswer {
        /// The answer.
        answer: bcode_feedback_models::AnswerFeedbackRequest,
    },
    /// Set fields and facets of a feedback item as the person (protocol 3).
    FeedbackUpdate {
        /// The changes.
        update: bcode_feedback_models::UpdateFeedbackRequest,
    },
    /// Remove an attachment from a feedback item as the person (protocol 3).
    FeedbackDetach {
        /// The attachment; its remover is always the person.
        detach: bcode_feedback_models::DetachFeedbackRequest,
    },
    /// Triage a feedback item again, or for the first time (protocol 3). The daemon delivers it
    /// to the intake session.
    FeedbackTriage {
        /// The item.
        id: bcode_feedback_models::FeedbackId,
    },
    /// Add a note written by an agent (protocol 4).
    FeedbackAgentNote {
        /// The note; its author is always an agent.
        note: bcode_feedback_models::NoteFeedbackRequest,
    },
    /// Mark a feedback item resolved by an agent, with how, the session and commits, for the
    /// person to verify (protocol 4). Only the person can verify or dismiss.
    FeedbackResolve {
        /// The resolution.
        resolve: bcode_feedback_models::ResolveFeedbackRequest,
    },
    /// File a report from the application's agent or its own detector about a problem with
    /// the application (protocol 5). It is saved at once; the receipt says whether it became an
    /// occurrence of a known item or a new item, is held by a cap on new items, or waits for
    /// the intake agent.
    FeedbackReport {
        /// The report; its reporter is an agent or a detector, never a person.
        report: Box<bcode_feedback_models::ReportFeedbackRequest>,
    },
}

impl BridgeRequest {
    /// The oldest protocol version that has this request.
    #[must_use]
    pub const fn min_version(&self) -> u32 {
        match self {
            Self::FeedbackSubmit { .. }
            | Self::FeedbackGet { .. }
            | Self::FeedbackList { .. }
            | Self::FeedbackAttach { .. } => FEEDBACK_PROTOCOL_VERSION,
            Self::FeedbackEdit { .. }
            | Self::FeedbackNote { .. }
            | Self::FeedbackAnswer { .. }
            | Self::FeedbackUpdate { .. }
            | Self::FeedbackDetach { .. }
            | Self::FeedbackTriage { .. } => FEEDBACK_EDITING_PROTOCOL_VERSION,
            Self::FeedbackAgentNote { .. } | Self::FeedbackResolve { .. } => {
                FEEDBACK_AGENT_PROTOCOL_VERSION
            }
            Self::FeedbackReport { .. } => FEEDBACK_REPORT_PROTOCOL_VERSION,
            Self::EventPage { .. } | Self::FollowEvents { .. } => SESSION_EVENTS_PROTOCOL_VERSION,
            _ => 1,
        }
    }
}

/// Largest page [`BridgeRequest::ListSessions`] returns.
pub const MAX_LIST_LIMIT: u32 = 200;
/// Most events one [`BridgeRequest::EventPage`] or [`BridgeEvent::SessionEvents`] carries.
pub const MAX_PAGE_EVENTS: u32 = 512;
/// Serialized bytes of the events one page or batch carries. A page with one larger event carries
/// that event alone.
pub const MAX_EVENTS_BYTES: usize = 2 * 1024 * 1024;
/// Most transcript items one snapshot or history page carries.
pub const MAX_VIEW_ITEMS: u32 = 200;
/// Bytes of text kept per transcript item; longer text ends with an ellipsis.
pub const MAX_ITEM_TEXT_BYTES: usize = 64 * 1024;
/// Bytes kept of a tool call's arguments or result.
pub const MAX_TOOL_TEXT_BYTES: usize = 16 * 1024;

/// One line the bridge writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum BridgeFrame {
    /// The answer to the request with `id`.
    Response {
        /// The request's id; 0 when a line could not be decoded and no id could be read from it.
        id: u64,
        /// The result.
        #[serde(flatten)]
        result: BridgeResult,
    },
    /// An unsolicited event.
    Event {
        /// The event.
        event: BridgeEvent,
    },
}

/// The outcome of one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeResult {
    /// The request succeeded.
    Ok(Box<BridgeResponse>),
    /// The request failed.
    Error(BridgeError),
}

/// A failed request: a stable code and a message for the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeError {
    /// Stable code, such as `hello_required`, `version_mismatch`, `session_not_found` or a
    /// daemon error code like `agent_profile_unavailable`.
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for BridgeError {}

/// Successful responses, one kind per request family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeResponse {
    /// Answer to [`BridgeRequest::Hello`].
    Hello(Hello),
    /// One session.
    Session {
        /// The session.
        session: SessionSummary,
    },
    /// A page of sessions.
    Sessions(SessionPage),
    /// A transcript page.
    History {
        /// The page.
        view: SessionView,
    },
    /// A page of canonical events (protocol 7).
    Events(EventPage),
    /// An observation started; its snapshots arrive as [`BridgeEvent::Observation`], or its
    /// events as [`BridgeEvent::SessionEvents`].
    Observing {
        /// The observation.
        observation_id: String,
    },
    /// A submitted turn.
    Submitted {
        /// The turn.
        turn_id: String,
        /// Currently always `false`, even when the turn waits behind another one.
        queued: bool,
    },
    /// Permission requests waiting for an answer.
    Permissions {
        /// The requests.
        permissions: Vec<PendingPermission>,
    },
    /// The application's tools are registered.
    ToolsRegistered {
        /// Registered tools.
        tool_count: usize,
        /// Registered profiles.
        profile_count: usize,
    },
    /// Selectable agents.
    Agents {
        /// The agents.
        agents: Vec<AgentInfo>,
    },
    /// Selectable models.
    Models {
        /// The models.
        models: Vec<ModelInfo>,
    },
    /// Token and cost totals.
    Usage(Usage),
    /// An imported session; importing identical content again returns the same session.
    Imported {
        /// The session.
        session: SessionSummary,
        /// What the import could not carry over; not repeated when identical content is imported
        /// again.
        warnings: Vec<String>,
    },
    /// A command line.
    Command {
        /// Program and arguments.
        argv: Vec<String>,
    },
    /// A recorded feedback item and how its triage started.
    FeedbackSubmitted {
        /// The item, recorded whether or not triage started.
        item: bcode_feedback_models::FeedbackItem,
        /// The intake turn triaging it, when triage started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intake: Option<FeedbackIntake>,
        /// Why triage did not start, when it was asked for and failed:
        /// `feedback_triage_queued` (retried) or `feedback_triage_blocked`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        triage_error: Option<BridgeError>,
    },
    /// One feedback item.
    Feedback {
        /// The item.
        item: bcode_feedback_models::FeedbackItem,
    },
    /// A page of feedback items.
    FeedbackPage(bcode_feedback_models::FeedbackPage),
    /// What filing a report did (protocol 5).
    FeedbackReported {
        /// Where the report stands.
        receipt: bcode_feedback_models::ReportReceipt,
    },
    /// The request succeeded and has nothing to report.
    Done,
}

/// Answer to [`BridgeRequest::EventPage`].
///
/// Events are in the form in which the installed Bcode records them. An application built from
/// another version decodes each by itself and passes over those it does not know.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPage {
    /// The events, oldest first.
    pub events: Vec<serde_json::Value>,
    /// Where to continue in the same direction, inclusive; absent at the end.
    #[serde(default)]
    pub next_sequence: Option<u64>,
}

/// One event of a followed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowedEvent {
    /// Whether the event exists only while it happens, such as a part of an answer that is being
    /// written. Others are recorded and in event pages too.
    pub live: bool,
    /// The event, in the form of the installed Bcode (see [`EventPage`]).
    pub event: serde_json::Value,
}

/// The intake turn triaging a submitted feedback item. Observe the session to follow it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackIntake {
    /// The intake session.
    pub session_id: String,
    /// The turn.
    pub turn_id: String,
}

/// Answer to [`BridgeRequest::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The negotiated protocol version.
    pub version: u32,
    /// Versions the bridge accepts.
    pub bridge_versions: VersionRange,
    /// The installed Bcode's version.
    pub bcode_version: String,
}

/// Events the bridge sends without a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BridgeEvent {
    /// A complete snapshot of an observed session; it replaces earlier ones.
    Observation {
        /// The observation.
        observation_id: String,
        /// Increases by one per snapshot of this observation.
        sequence: u64,
        /// The snapshot.
        view: Box<SessionView>,
    },
    /// What happened in a session followed with [`BridgeRequest::FollowEvents`] (protocol 7).
    ///
    /// The first one arrives when following began, with `gap` set and usually without events. A
    /// frontend then reads the newest [`EventPage`]; nothing that is recorded falls in between.
    SessionEvents {
        /// The observation.
        observation_id: String,
        /// Whether events before these may be missing, so that the newest page is to be read
        /// again. Recorded events may then be both in that page and here.
        gap: bool,
        /// The events in the order in which they happened.
        events: Vec<FollowedEvent>,
    },
    /// An observation ended; observe again to continue.
    ObservationEnded {
        /// The observation.
        observation_id: String,
        /// Why it ended.
        reason: String,
    },
    /// Run one of the application's tools. The call already passed Bcode's permission policy.
    ToolInvoke(ToolInvocation),
    /// Stop an invocation; a later result is dropped.
    ToolCancel {
        /// The invocation.
        invocation_id: String,
    },
    /// Another connection of the same application claimed the session.
    ClaimLost {
        /// The session.
        session_id: String,
    },
    /// The bridge lost the application's tool registration, for example when the daemon
    /// restarted; register again and re-claim sessions.
    ToolsLost {
        /// Why.
        reason: String,
    },
}

/// The application that creates a session. Recorded for display and filtering; it grants no
/// permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// Stable application id, such as `bdata`: 1 to 64 bytes of `[a-z0-9._-]`.
    pub app_id: String,
    /// Label for pickers, 1 to 64 bytes without control characters.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Secret-free context values, such as a connection label.
    ///
    /// At most 16 entries, with keys of 1 to 64 bytes and values of at most 256, without control
    /// characters.
    #[serde(default)]
    pub context: BTreeMap<String, String>,
    /// Whether normal pickers and [`BridgeRequest::ListSessions`] hide the session.
    #[serde(default)]
    pub background: bool,
}

/// Filter on the creating application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginFilter {
    /// Required application id; any when absent, though the session must still have an origin.
    #[serde(default)]
    pub app_id: Option<String>,
    /// Context entries that must all match.
    #[serde(default)]
    pub context: BTreeMap<String, String>,
}

/// A model choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// Provider plugin; when absent, the session's selected one, or else the configured default.
    #[serde(default)]
    pub provider: Option<String>,
    /// Model id.
    pub model: String,
}

/// One context block sent with a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBlock {
    /// Short label, such as `screen`.
    pub label: String,
    /// Text the model reads after the message.
    pub text: String,
    /// Keep the block out of session history; only this turn reads it.
    #[serde(default)]
    pub request_only: bool,
}

/// A tool the application runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// `<provider_id>.<tool>` of `[a-z0-9._-]`, at most 128 bytes.
    pub name: String,
    /// Description the model reads, at most 4 KiB.
    pub description: String,
    /// JSON Schema of the arguments, an object of at most 64 KiB.
    pub input_schema: serde_json::Value,
    /// Whether calls only read (`read_only`) or may change things (`mutating`, or
    /// `host_confirmed` when the application confirms them itself); mutating calls ask for
    /// permission unless the user's rules say otherwise.
    pub policy: ToolPolicy,
    /// Longest a call may take before it fails as timed out, from 1 to 600000 (10 minutes).
    pub max_duration_ms: u32,
}

/// Permission class of an application tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicy {
    /// Calls only read.
    ReadOnly,
    /// Calls may change state.
    Mutating,
    /// Changes state, but the application confirms every call with the user itself, so
    /// Bcode does not ask again. Since [`HOST_CONFIRMED_PROTOCOL_VERSION`].
    HostConfirmed,
}

/// An agent profile the application contributes. It narrows `base_agent` and never grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    /// `<provider_id>.<name>` of `[a-z0-9._-]`, at most 128 bytes.
    pub id: String,
    /// Display name, 1 to 64 bytes.
    pub name: String,
    /// Short description, at most 1 KiB.
    #[serde(default)]
    pub description: String,
    /// Agent whose tools and permission policy the profile narrows.
    pub base_agent: String,
    /// Instructions added after the base agent's, at most 32 KiB.
    #[serde(default)]
    pub instructions: String,
    /// Tools the profile may use, at most 256 without duplicates.
    pub tools: Vec<String>,
}

/// A call to one of the application's tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocation {
    /// Answer with this id.
    pub invocation_id: String,
    /// The calling session.
    pub session_id: String,
    /// The model's call id.
    pub tool_call_id: String,
    /// The tool.
    pub tool_name: String,
    /// Arguments as JSON text.
    pub arguments_json: String,
    /// Milliseconds the application has to answer.
    pub deadline_ms: u32,
}

/// What an application tool produced.
///
/// Text beyond 1 MiB is truncated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The tool ran; `content` is what the model reads.
    Completed {
        /// The result.
        content: String,
    },
    /// The tool failed.
    Failed {
        /// Stable code.
        code: String,
        /// Message the model reads.
        message: String,
    },
}

/// A session as lists show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Session id.
    pub id: String,
    /// Display title.
    #[serde(default)]
    pub title: Option<String>,
    /// Working directory.
    pub working_directory: String,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: u64,
    /// Latest activity, Unix milliseconds.
    pub updated_at_ms: u64,
    /// Attached clients.
    pub client_count: usize,
    /// The creating application, when recorded.
    #[serde(default)]
    pub origin: Option<Origin>,
}

/// A page of sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPage {
    /// The sessions.
    pub sessions: Vec<SessionSummary>,
    /// Continue with this cursor; `None` at the end. A page can hold fewer sessions than the
    /// `limit`, even none, and still have a cursor.
    #[serde(default)]
    pub next_cursor: Option<String>,
    /// Examined sessions whose origin could not be read, so an origin filter could not
    /// classify them. Unfiltered listing leaves them out too, without counting them here, and
    /// sets `degraded`.
    #[serde(default)]
    pub unclassified: usize,
    /// Whether the page may miss sessions: metadata of some could not be read, or sessions of
    /// other applications in the requested `working_directory` were found and not imported, or
    /// looking for them failed or has not ended.
    #[serde(default)]
    pub degraded: bool,
}

/// A session's transcript and live state, in a form that stays stable across Bcode versions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    /// Session id.
    pub session_id: String,
    /// Display title.
    #[serde(default)]
    pub title: Option<String>,
    /// Transcript items, oldest first.
    pub items: Vec<ViewItem>,
    /// Whether older items exist before the first one.
    #[serde(default)]
    pub has_older: bool,
    /// Permission requests waiting for an answer.
    #[serde(default)]
    pub pending_permissions: Vec<PendingPermission>,
    /// Whether a turn is running.
    #[serde(default)]
    pub turn_active: bool,
    /// Whether the running turn is being cancelled.
    #[serde(default)]
    pub cancelling: bool,
    /// Reasoning text streaming right now, bounded. Currently not set for new turns; their
    /// reasoning shows in streaming [`ViewItemKind::Reasoning`] items.
    #[serde(default)]
    pub thinking: Option<String>,
    /// Selected agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Selected model.
    #[serde(default)]
    pub model: Option<String>,
    /// Attached clients.
    #[serde(default)]
    pub client_count: usize,
    /// Token and cost totals.
    #[serde(default)]
    pub usage: Usage,
    /// Error the session reports. Currently always `None`; a failed turn shows in `last_turn`.
    #[serde(default)]
    pub error: Option<String>,
    /// How the most recent finished turn ended, so an application sees a turn that failed
    /// without producing any transcript item.
    #[serde(default)]
    pub last_turn: Option<LastTurn>,
}

/// How a finished turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTurn {
    /// The outcome.
    pub outcome: TurnOutcome,
    /// What Bcode reported about it, bounded.
    #[serde(default)]
    pub message: Option<String>,
}

/// Outcome of a finished turn. Outcomes a newer Bcode adds decode as [`Self::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The model finished its answer.
    Completed,
    /// The turn was cancelled.
    Cancelled,
    /// The turn failed; see [`LastTurn::message`].
    Failed,
    /// The model stopped answering within its idle limit.
    TimedOut,
    /// The turn reached its limit of tool rounds.
    ToolRoundLimit,
    /// No model provider could serve the turn, for example because none is configured.
    ProviderUnavailable,
    /// An outcome this application does not know.
    #[serde(other)]
    Other,
}

/// Kind of a transcript item. Kinds a newer Bcode adds decode as [`Self::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewItemKind {
    /// A user message.
    User,
    /// Assistant text.
    Assistant,
    /// Model reasoning.
    Reasoning,
    /// A tool call; see [`ViewItem::tool`].
    Tool,
    /// A permission request.
    Permission,
    /// An interactive request.
    Interaction,
    /// A system or status note.
    Notice,
    /// A kind this application does not know, or content the protocol has no kind for; show
    /// [`ViewItem::text`].
    #[serde(other)]
    Other,
}

/// One transcript item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewItem {
    /// Stable id within the session.
    pub id: String,
    /// Kind.
    pub kind: ViewItemKind,
    /// Display text; every kind has one, so unknown kinds stay readable.
    #[serde(default)]
    pub text: String,
    /// Source sequence, when known.
    #[serde(default)]
    pub sequence: Option<u64>,
    /// Whether the item is still streaming.
    #[serde(default)]
    pub streaming: bool,
    /// Tool call details, for [`ViewItemKind::Tool`].
    #[serde(default)]
    pub tool: Option<ToolCallView>,
    /// Request id, for [`ViewItemKind::Permission`] and [`ViewItemKind::Interaction`].
    #[serde(default)]
    pub request_id: Option<String>,
}

/// A tool call in the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallView {
    /// The model's call id.
    pub tool_call_id: String,
    /// Tool name.
    pub name: String,
    /// Status.
    pub status: ToolCallStatus,
    /// Arguments as JSON text, bounded.
    #[serde(default)]
    pub arguments: Option<String>,
    /// Result text, bounded.
    #[serde(default)]
    pub result: Option<String>,
    /// Whether the result is an error.
    #[serde(default)]
    pub is_error: bool,
}

/// Status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    /// Requested, not started.
    Requested,
    /// Running.
    Running,
    /// Waiting for input or a resource.
    Waiting,
    /// Finished.
    Finished,
    /// Failed.
    Failed,
    /// Cancelled.
    Cancelled,
    /// A status this application does not know.
    #[serde(other)]
    Other,
}

/// A permission request waiting for an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPermission {
    /// Answer with this id.
    pub permission_id: String,
    /// The asking session.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The tool.
    pub tool_name: String,
    /// Its arguments as JSON text, bounded.
    #[serde(default)]
    pub arguments: String,
    /// Title for the prompt. In the answer to [`BridgeRequest::PendingPermissions`] this is
    /// the permission policy's reason for asking.
    #[serde(default)]
    pub title: Option<String>,
}

/// Token and cost totals.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Metered tokens.
    #[serde(default)]
    pub tokens: u64,
    /// Estimated cost in US dollars, when every request was priced.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// A selectable agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Id to select.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Description.
    #[serde(default)]
    pub description: String,
    /// Whether it is the default.
    #[serde(default)]
    pub is_default: bool,
}

/// A selectable model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Provider plugin.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// Display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Reasoning effort values the model accepts.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// US dollars per million input tokens, when priced.
    #[serde(default)]
    pub input_usd_per_million: Option<f64>,
    /// US dollars per million output tokens, when priced.
    #[serde(default)]
    pub output_usd_per_million: Option<f64>,
}

/// Shorten `text` to at most `max_bytes`, on a character boundary, ending with `…` when cut.
/// When text is cut and `max_bytes` is smaller than `…` (3 bytes), the result is just `…`,
/// which exceeds the limit.
#[must_use]
pub fn bounded_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let ellipsis = "…";
    let mut end = max_bytes.saturating_sub(ellipsis.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ellipsis}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_picks_the_newest_shared_version_and_names_the_side_to_update() {
        let bridge = VersionRange { min: 3, max: 5 };
        assert_eq!(negotiate(VersionRange::exactly(4), bridge), Ok(4));
        assert_eq!(negotiate(VersionRange { min: 1, max: 9 }, bridge), Ok(5));
        assert_eq!(
            negotiate(VersionRange { min: 1, max: 2 }, bridge),
            Err(VersionMismatch::ApplicationTooOld)
        );
        assert_eq!(
            negotiate(VersionRange::exactly(6), bridge),
            Err(VersionMismatch::BcodeTooOld)
        );
        assert_eq!(
            negotiate(VersionRange { min: 2, max: 1 }, bridge),
            Err(VersionMismatch::InvalidRange)
        );
        assert!(
            VersionMismatch::BcodeTooOld
                .message(VersionRange::exactly(6), bridge)
                .ends_with("update Bcode")
        );
    }

    #[test]
    fn the_supported_window_ends_at_the_current_version() {
        let supported = VersionRange::supported();
        assert!(supported.is_valid());
        assert_eq!(supported.max, BRIDGE_PROTOCOL_VERSION);
        assert!(BRIDGE_PROTOCOL_VERSION - supported.min <= BRIDGE_COMPATIBILITY_WINDOW);
    }

    #[test]
    fn requests_reject_unknown_fields() {
        let known = r#"{"id":1,"request":{"op":"summary","session_id":"s"}}"#;
        assert!(serde_json::from_str::<ClientFrame>(known).is_ok());
        let unknown = r#"{"id":1,"request":{"op":"summary","session_id":"s","extra":1}}"#;
        assert!(serde_json::from_str::<ClientFrame>(unknown).is_err());
    }

    #[test]
    fn unknown_item_kinds_and_fields_degrade_instead_of_failing() {
        let item: ViewItem =
            serde_json::from_str(r#"{"id":"7","kind":"hologram","text":"a 3D chart","depth":3}"#)
                .expect("decodes");
        assert_eq!(item.kind, ViewItemKind::Other);
        assert_eq!(item.text, "a 3D chart");
        let status: ToolCallStatus = serde_json::from_str(r#""paused""#).expect("decodes");
        assert_eq!(status, ToolCallStatus::Other);
        let outcome: TurnOutcome = serde_json::from_str(r#""handed_off""#).expect("decodes");
        assert_eq!(outcome, TurnOutcome::Other);
    }

    #[test]
    fn frames_round_trip() {
        let frame = BridgeFrame::Response {
            id: 3,
            result: BridgeResult::Ok(Box::new(BridgeResponse::Submitted {
                turn_id: "t".into(),
                queued: false,
            })),
        };
        let line = serde_json::to_string(&frame).expect("encode");
        assert_eq!(
            serde_json::from_str::<BridgeFrame>(&line).expect("decode"),
            frame
        );
        let error = BridgeFrame::Response {
            id: 4,
            result: BridgeResult::Error(BridgeError {
                code: "hello_required".into(),
                message: "say hello first".into(),
            }),
        };
        let line = serde_json::to_string(&error).expect("encode");
        assert!(
            line.contains(r#""error":{"code":"hello_required""#),
            "{line}"
        );
        assert_eq!(
            serde_json::from_str::<BridgeFrame>(&line).expect("decode"),
            error
        );
    }

    #[test]
    fn bounded_text_cuts_on_a_character_boundary() {
        assert_eq!(bounded_text("short", 10), "short");
        let cut = bounded_text("ééééé", 6);
        assert!(cut.len() <= 6, "{cut}");
        assert!(cut.ends_with('…'));
    }
}
