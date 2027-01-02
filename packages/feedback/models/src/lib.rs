#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable feedback records and the `feedback/v1` service contract.
//!
//! A feedback item is something a person said about an application, recorded with the
//! application's own key/value facets, or a problem filed from an agent's or detector's report
//! ([`AgentReport`]). Items are triaged by an agent (title, category,
//! severity, tags, open questions), linked to related items, and resolved. An agent may
//! resolve an item, but only a person verifies it: [`FeedbackStatus::AgentResolved`] and
//! [`FeedbackStatus::Verified`] are distinct states.
//!
//! Every request is validated whole. Out-of-bounds values are rejected, never truncated.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

mod history;
mod reports;

pub use history::{
    AnswerFeedbackRequest, DetachFeedbackRequest, EditFeedbackRequest, FeedbackAnswer,
    FeedbackChange, FeedbackEvent, MAX_EVENTS, NoteFeedbackRequest, TriageField, TriageOverrides,
    UpdateFeedbackRequest, unanswered,
};
pub use reports::*;

pub mod wire;

/// The feedback contract generated from `bpdl/feedback.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/feedback.rs"));
}

/// Interface identity, operations and endpoints of `feedback/v1`, the feedback store's
/// service. Its generated wire types mirror the domain types below, which convert at the
/// boundary ([`wire`]).
pub use bpdl::feedback as contract;

/// Plugin that owns the feedback store.
pub const FEEDBACK_PLUGIN_ID: &str = "bcode.feedback";
/// Session origin application id of the feedback intake session.
pub const FEEDBACK_INTAKE_APP_ID: &str = "bcode.feedback";

/// Plugin configuration table mapping application ids to repository directories, such as
/// `[plugins.config."bcode.feedback".repos] bmux = "~/src/bmux"`.
pub const REPOS_CONFIG_KEY: &str = "repos";
/// Plugin configuration key choosing [`IncompatibleIntake`], such as
/// `[plugins.config."bcode.feedback"] incompatible_intake = "block"`. An unrecognized value
/// keeps the default.
pub const INCOMPATIBLE_INTAKE_CONFIG_KEY: &str = "incompatible_intake";
/// Plugin configuration table naming a remote feedback service (`url`, `device`, `token_file`).
pub const REMOTE_CONFIG_KEY: &str = "remote";
/// Plugin configuration key naming this machine on reports and occurrences.
pub const MACHINE_CONFIG_KEY: &str = "machine";
/// Plugin configuration key enabling bounded session transcript capture on reports.
///
/// A session transcript can contain anything the agent has read, including code and file contents.
pub const INCLUDE_TRANSCRIPT_CONFIG_KEY: &str = "include_transcript";
/// Plugin configuration key capping captured transcript size in bytes.
pub const MAX_TRANSCRIPT_BYTES_CONFIG_KEY: &str = "max_transcript_bytes";
/// Broker credential name that grants a machine access to report and search feedback.
pub const FEEDBACK_CREDENTIAL_NAME: &str = "feedback";
/// Most items one agent session works on.
pub const MAX_WORK_ITEMS: usize = 8;

/// Maximum UTF-8 bytes of feedback text.
pub const MAX_TEXT_BYTES: usize = 32 * 1024;
/// Maximum UTF-8 bytes of an application id.
pub const MAX_APP_ID_BYTES: usize = 64;
/// Maximum facets on one item.
pub const MAX_FACETS: usize = 32;
/// Maximum UTF-8 bytes of a facet key.
pub const MAX_FACET_KEY_BYTES: usize = 64;
/// Maximum UTF-8 bytes of a facet value.
pub const MAX_FACET_VALUE_BYTES: usize = 256;
/// Maximum UTF-8 bytes of a triage title.
pub const MAX_TITLE_BYTES: usize = 200;
/// Maximum UTF-8 bytes of a triage summary or a status note.
pub const MAX_NOTE_BYTES: usize = 4 * 1024;
/// Maximum UTF-8 bytes of a category or tag.
pub const MAX_LABEL_BYTES: usize = 64;
/// Maximum tags on one item.
pub const MAX_TAGS: usize = 16;
/// Maximum open questions on one item.
pub const MAX_OPEN_QUESTIONS: usize = 8;
/// Maximum UTF-8 bytes of one open question.
pub const MAX_QUESTION_BYTES: usize = 1024;
/// Maximum commit references on one resolution.
pub const MAX_COMMITS: usize = 16;
/// Maximum UTF-8 bytes of a commit or session reference.
pub const MAX_REFERENCE_BYTES: usize = 128;
/// Maximum items in one listed page.
pub const MAX_PAGE_LIMIT: usize = 100;
/// Value shown to models in place of a sensitive facet value or attachment path.
pub const REDACTED_VALUE: &str = "[sensitive]";
/// Maximum attachments on one item.
pub const MAX_ATTACHMENTS: usize = 16;
/// Maximum total bytes of one attachment, counting every file of a directory.
pub const MAX_ATTACHMENT_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum files in one directory attachment.
pub const MAX_ATTACHMENT_FILES: usize = 1024;
/// Maximum UTF-8 bytes of an attachment name or media type.
pub const MAX_ATTACHMENT_NAME_BYTES: usize = 128;
/// Maximum UTF-8 bytes of a dispatch lease holder.
pub const MAX_HOLDER_BYTES: usize = 128;
/// Longest dispatch lease, in milliseconds.
pub const MAX_LEASE_MS: u64 = 10 * 60 * 1000;
/// Maximum leases, started items, stored reports or notices returned by one call.
pub const MAX_DISPATCH_BATCH: usize = 64;
/// Maximum UTF-8 bytes of an application's own triage instructions.
pub const MAX_APP_INSTRUCTIONS_BYTES: usize = 4 * 1024;

/// Reason a feedback value or request is rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FeedbackValidationError {
    /// Feedback text is blank or longer than [`MAX_TEXT_BYTES`].
    #[error("feedback text must be 1-{MAX_TEXT_BYTES} bytes")]
    InvalidText,
    /// The application id is empty, too long, or outside `[a-z0-9._-]`.
    #[error("app id must be 1-{MAX_APP_ID_BYTES} bytes of [a-z0-9._-]")]
    InvalidAppId,
    /// More than [`MAX_FACETS`] facets.
    #[error("at most {MAX_FACETS} facets")]
    TooManyFacets,
    /// A facet key is empty, too long, or outside `[a-z0-9._-]`.
    #[error("facet key {0:?} must be 1-{MAX_FACET_KEY_BYTES} bytes of [a-z0-9._-]")]
    InvalidFacetKey(String),
    /// A facet key appears twice.
    #[error("facet key {0:?} appears more than once")]
    DuplicateFacetKey(String),
    /// A facet value is blank, too long, or contains control characters.
    #[error(
        "facet value for {0:?} must be 1-{MAX_FACET_VALUE_BYTES} bytes without control characters"
    )]
    InvalidFacetValue(String),
    /// A triage title is blank, too long, or spans lines.
    #[error("title must be 1-{MAX_TITLE_BYTES} bytes on one line")]
    InvalidTitle,
    /// A summary, note, reason or other report text is blank or longer than [`MAX_NOTE_BYTES`],
    /// or a report's area or a signal list is out of bounds.
    #[error("summaries and notes must be 1-{MAX_NOTE_BYTES} bytes")]
    InvalidNote,
    /// A category or tag is empty, too long, or outside `[a-z0-9._-]`.
    #[error("category or tag {0:?} must be 1-{MAX_LABEL_BYTES} bytes of [a-z0-9._-]")]
    InvalidLabel(String),
    /// More than [`MAX_TAGS`] tags.
    #[error("at most {MAX_TAGS} tags")]
    TooManyTags,
    /// More than [`MAX_OPEN_QUESTIONS`] questions, or one is blank or too long.
    #[error("at most {MAX_OPEN_QUESTIONS} open questions of 1-{MAX_QUESTION_BYTES} bytes")]
    InvalidOpenQuestions,
    /// More than [`MAX_COMMITS`] commits, or a commit or session reference is malformed.
    #[error("at most {MAX_COMMITS} references of 1-{MAX_REFERENCE_BYTES} bytes without whitespace")]
    InvalidReference,
    /// An item cannot link to itself.
    #[error("an item cannot link to itself")]
    SelfLink,
    /// A page limit is zero or larger than [`MAX_PAGE_LIMIT`], or a batch limit is zero or larger
    /// than [`MAX_DISPATCH_BATCH`] ([`MAX_ADJUDICATION_BATCH`] for report leases).
    #[error("page limit must be 1-{MAX_PAGE_LIMIT}")]
    InvalidLimit,
    /// A report list limit is zero or larger than [`MAX_DISPATCH_BATCH`].
    #[error("report limit must be 1-{MAX_DISPATCH_BATCH}")]
    InvalidReportLimit,
    /// An attachment name is empty, too long, or not a plain file name.
    #[error(
        "attachment names must be 1-{MAX_ATTACHMENT_NAME_BYTES} bytes of [A-Za-z0-9._-], not starting with a dot"
    )]
    InvalidAttachmentName,
    /// An attachment media type is empty, too long, or malformed.
    #[error(
        "attachment media types look like text/plain and are at most {MAX_ATTACHMENT_NAME_BYTES} bytes"
    )]
    InvalidMediaType,
    /// An attachment source is not an absolute path.
    #[error("attachment sources must be absolute paths")]
    RelativeAttachmentSource,
    /// A feedback id does not parse.
    #[error("feedback ids look like fb-12")]
    InvalidId,
    /// Application triage instructions are blank or longer than
    /// [`MAX_APP_INSTRUCTIONS_BYTES`].
    #[error("application instructions must be 1-{MAX_APP_INSTRUCTIONS_BYTES} bytes")]
    InvalidInstructions,
    /// A dispatch lease holder is malformed, or a lease is empty or longer than
    /// [`MAX_LEASE_MS`].
    #[error(
        "lease holders are 1-{MAX_HOLDER_BYTES} bytes without whitespace, and leases last 1-{MAX_LEASE_MS} ms"
    )]
    InvalidLease,
    /// The item already has [`MAX_EVENTS`] changes in its history.
    #[error("this item's history is full ({MAX_EVENTS} changes)")]
    HistoryFull,
    /// A reporter claims to be a person, or its model, profile or version is malformed.
    #[error(
        "reports come from agents or detectors; model, profile and version are 1-{MAX_REPORTER_FIELD_BYTES} bytes on one line"
    )]
    InvalidReporter,
    /// A fingerprint is malformed.
    #[error(
        "fingerprints look like kind:subject with a known kind and a subject of [a-z0-9._:/-], at most {MAX_FINGERPRINT_BYTES} bytes"
    )]
    InvalidFingerprint,
    /// A related-items list is empty or longer than [`MAX_RELATED`].
    #[error("related decisions name 1-{MAX_RELATED} items")]
    InvalidRelated,
    /// Report thresholds are out of order or range, or the audit sample is out of range.
    #[error("thresholds are thousandths with review_threshold <= attach_threshold <= 1000")]
    InvalidPolicy,
    /// The item's status is not known to this build, so it cannot be changed here.
    #[error("this item's status is not known to this build; update Bcode to change it")]
    UnrecognizedStatus,
    /// A transcript snapshot is blank or exceeds [`MAX_TRANSCRIPT_BYTES_LIMIT`].
    #[error("transcript must be 1-{MAX_TRANSCRIPT_BYTES_LIMIT} bytes")]
    InvalidTranscript,
    /// A delivery id is empty, too long, or contains whitespace or control characters.
    #[error("delivery ids are 1-{MAX_DELIVERY_ID_BYTES} bytes without whitespace")]
    InvalidDeliveryId,
}

/// Stable, human-friendly identity of a feedback item, written `fb-<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FeedbackId(pub u64);

impl fmt::Display for FeedbackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fb-{}", self.0)
    }
}

impl FromStr for FeedbackId {
    type Err = FeedbackValidationError;

    /// Parse `fb-12`, `FB-12` or `12`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let trimmed = value.trim();
        let digits = trimmed
            .get(..3)
            .filter(|prefix| prefix.eq_ignore_ascii_case("fb-"))
            .map_or(trimmed, |_| &trimmed[3..]);
        digits
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .map(Self)
            .ok_or(FeedbackValidationError::InvalidId)
    }
}

/// Application-provided key/value context, such as `bcode.model` or `bdata.connection`.
///
/// Sensitive values are stored but replaced by [`REDACTED_VALUE`] wherever a model reads them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facet {
    /// Namespaced key in `[a-z0-9._-]`, such as `bdata.connection`.
    pub key: String,
    /// Single-line display value.
    pub value: String,
    /// Withhold the value from models.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sensitive: bool,
}

impl Facet {
    /// Create a non-sensitive facet.
    #[must_use]
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            sensitive: false,
        }
    }

    /// Return the value a model may read: the value itself, or [`REDACTED_VALUE`].
    #[must_use]
    pub fn model_value(&self) -> &str {
        if self.sensitive {
            REDACTED_VALUE
        } else {
            &self.value
        }
    }
}

/// How much an item matters, as judged during triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Cosmetic or nice-to-have.
    Low,
    /// Noticeable friction with a workaround.
    Medium,
    /// Blocks a workflow or loses work.
    High,
    /// Data loss, security, or unusable application.
    Critical,
}

/// Lifecycle of an item.
///
/// Compatibility: statuses added by newer builds read as [`Self::Unrecognized`]. Such items
/// stay listed and readable and keep their stored status: this build cannot change their status
/// or merge them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackStatus {
    /// Not yet resolved.
    Open,
    /// An agent considers it resolved; a person has not verified that.
    AgentResolved,
    /// A person verified the resolution.
    Verified,
    /// A person decided not to act on it.
    Dismissed,
    /// Merged into another item ([`FeedbackItem::merged_into`]), which carries its occurrences
    /// and notes. Hidden from lists unless asked for.
    Merged,
    /// A status a newer build wrote. Never written by this build.
    #[serde(other)]
    Unrecognized,
}

impl FeedbackStatus {
    /// Stable name; `unrecognized` for [`Self::Unrecognized`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::AgentResolved => "agent_resolved",
            Self::Verified => "verified",
            Self::Dismissed => "dismissed",
            Self::Merged => "merged",
            Self::Unrecognized => "unrecognized",
        }
    }

    /// Parse a stored name. Names this build does not know are [`Self::Unrecognized`].
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "open" => Self::Open,
            "agent_resolved" => Self::AgentResolved,
            "verified" => Self::Verified,
            "dismissed" => Self::Dismissed,
            "merged" => Self::Merged,
            _ => Self::Unrecognized,
        }
    }
}

/// Whether an agent has triaged an item yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageState {
    /// Not yet triaged, or queued to be triaged again.
    Pending,
    /// Title, category and the rest have been set.
    Triaged,
}

/// Who made a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// The person giving feedback, through a CLI or application.
    User,
    /// A model, through feedback tools, or the store's automatic handling of reports.
    Agent,
}

/// Relationship between two items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// Reports the same problem as the target.
    Duplicate,
    /// Shares a cause, area or likely fix with the target.
    Related,
    /// Is a consequence of the target.
    CausedBy,
}

/// A directed link to another item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FeedbackLink {
    /// Relationship from this item to the target.
    pub kind: LinkKind,
    /// The linked item.
    pub target: FeedbackId,
}

/// Agent-assigned interpretation of an item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Triage {
    /// One-line title.
    pub title: String,
    /// Restated problem and expectation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Broad kind, such as `bug`, `ux` or `performance`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// How much it matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<Severity>,
    /// Free-form labels in `[a-z0-9._-]`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<String>,
    /// Questions only the person can answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_questions: Vec<String>,
}

/// The latest status change, with who made it and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusChange {
    /// Who changed the status.
    pub by: Actor,
    /// When, in Unix milliseconds.
    pub at_ms: u64,
    /// Explanation, such as how it was fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Session that did the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Commits that fixed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
}

/// One recorded feedback item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackItem {
    /// Stable identity.
    pub id: FeedbackId,
    /// Application the feedback is about.
    pub app: String,
    /// What the person said, verbatim, or [`AgentReport::item_text`] when a report filed the item.
    pub text: String,
    /// Application-provided context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facets: Vec<Facet>,
    /// When it was recorded, in Unix milliseconds.
    pub created_at_ms: u64,
    /// When it last changed, in Unix milliseconds.
    pub updated_at_ms: u64,
    /// Whether it has been triaged.
    pub triage_state: TriageState,
    /// Agent interpretation, with the person's fields applied. Before the first triage it is
    /// present only when the person set fields, or when a report filed the item (provisionally,
    /// from the report's title and description).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<Triage>,
    /// Lifecycle state.
    pub status: FeedbackStatus,
    /// Latest status change, absent while it has always been open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_change: Option<StatusChange>,
    /// Outgoing links.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<FeedbackLink>,
    /// Files and directories attached to the item, such as a recording clip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<FeedbackAttachment>,
    /// Automatic triage: whether it was asked for and how far it got. Absent when the item
    /// was recorded without a decision, such as by an agent or an older client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_dispatch: Option<TriageDispatch>,
    /// Triage fields the person set. [`Self::triage`] already shows them; these say which
    /// fields are the person's, which triage cannot change.
    #[serde(default, skip_serializing_if = "TriageOverrides::is_empty")]
    pub overrides: TriageOverrides,
    /// Answers to triage questions, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<FeedbackAnswer>,
    /// Every change since it was recorded, oldest first. Filled when one item is read, empty
    /// in lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<FeedbackEvent>,
    /// Who filed it; absent for items a person recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<Reporter>,
    /// Canonical fingerprint of the problem, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Fingerprint>,
    /// How often the problem was reported; absent until a report attaches or files it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence_summary: Option<OccurrenceSummary>,
    /// While [`FeedbackStatus::Merged`]: the item it was merged into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into: Option<FeedbackId>,
    /// A person verified it fixed, and it was reported again since; awaiting their decision.
    /// A status change does not clear it; [`ClearRegressionRequest`] does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suspected_regression: bool,
    /// Latest occurrences, newest first, at most [`MAX_ITEM_OCCURRENCES`]. Filled when one
    /// item is read, empty in lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occurrences: Vec<Occurrence>,
}

impl FeedbackItem {
    /// Return a copy safe for model context: sensitive facet values, in the item and in its
    /// history, and the locations of sensitive attachments are redacted.
    #[must_use]
    pub fn redacted(&self) -> Self {
        let mut item = self.clone();
        for facet in &mut item.facets {
            if facet.sensitive {
                REDACTED_VALUE.clone_into(&mut facet.value);
            }
        }
        for event in &mut item.history {
            if let FeedbackChange::FacetSet { facet } = &mut event.change
                && facet.sensitive
            {
                REDACTED_VALUE.clone_into(&mut facet.value);
            }
        }
        for attachment in &mut item.attachments {
            if attachment.sensitive {
                REDACTED_VALUE.clone_into(&mut attachment.path);
            }
        }
        item
    }

    /// Triage questions not answered yet.
    #[must_use]
    pub fn unanswered_questions(&self) -> Vec<&str> {
        unanswered(self.triage.as_ref(), &self.answers)
    }

    /// Who filed it: the reporter kind, [`ReporterKind::Person`] when absent.
    #[must_use]
    pub fn reporter_kind(&self) -> ReporterKind {
        self.reporter
            .as_ref()
            .map_or(ReporterKind::Person, |reporter| reporter.kind)
    }

    /// Return the title, or the first line with text when the item has none, such as an
    /// untriaged item with other fields the person set.
    #[must_use]
    pub fn headline(&self) -> &str {
        headline_of(self.triage.as_ref(), &self.text)
    }
}

/// The headline of an item with this triage and text: the title, or the first line with text
/// when there is no title.
#[must_use]
pub fn headline_of<'a>(triage: Option<&'a Triage>, text: &'a str) -> &'a str {
    triage
        .map(|triage| triage.title.trim())
        .filter(|title| !title.is_empty())
        .or_else(|| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or_default()
}

/// Whether an attachment is one file or a directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    /// A regular file.
    File,
    /// A directory of regular files, such as a recording in its native format.
    Directory,
}

/// A file or directory copied into the feedback store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackAttachment {
    /// Number on the item, from 1. Removals can leave gaps, so it is not a list index.
    pub ordinal: u32,
    /// Plain name, such as `recording.gif`.
    pub name: String,
    /// File or directory.
    pub kind: AttachmentKind,
    /// Media type, such as `image/gif` or `application/x-bmux-recording`.
    pub media_type: String,
    /// Total bytes.
    pub bytes: u64,
    /// What it shows and why it was attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Withhold its location from models.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sensitive: bool,
    /// Absolute path of the stored copy, or [`REDACTED_VALUE`] for models.
    pub path: String,
    /// When it was attached, in Unix milliseconds.
    pub created_at_ms: u64,
}

/// Copy a file or directory into an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachFeedbackRequest {
    /// Item to attach to.
    pub id: FeedbackId,
    /// Absolute path of the file or directory to copy. Symbolic links are refused.
    pub source: String,
    /// Plain name for the stored copy.
    pub name: String,
    /// Media type, such as `text/plain`.
    pub media_type: String,
    /// What it shows and why it was attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Withhold its location from models.
    #[serde(default)]
    pub sensitive: bool,
}

impl AttachFeedbackRequest {
    /// Check the name, media type, description and that the source is absolute.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidAttachmentName`], `InvalidMediaType`, `InvalidNote` or
    /// `RelativeAttachmentSource`.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        let name_ok = !self.name.is_empty()
            && self.name.len() <= MAX_ATTACHMENT_NAME_BYTES
            && !self.name.starts_with('.')
            && self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if !name_ok {
            return Err(FeedbackValidationError::InvalidAttachmentName);
        }
        let media_ok = self.media_type.len() <= MAX_ATTACHMENT_NAME_BYTES
            && self
                .media_type
                .split_once('/')
                .is_some_and(|(kind, subtype)| {
                    !kind.is_empty()
                        && !subtype.is_empty()
                        && self.media_type.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'/' | b'.' | b'+' | b'-')
                        })
                });
        if !media_ok {
            return Err(FeedbackValidationError::InvalidMediaType);
        }
        if let Some(description) = &self.description {
            validate_note(description)?;
        }
        if !std::path::Path::new(&self.source).is_absolute() {
            return Err(FeedbackValidationError::RelativeAttachmentSource);
        }
        Ok(())
    }
}

/// Record a new item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordFeedbackRequest {
    /// Application the feedback is about.
    pub app: String,
    /// What the person said.
    pub text: String,
    /// Application-provided context.
    #[serde(default)]
    pub facets: Vec<Facet>,
}

impl RecordFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// * [`FeedbackValidationError::InvalidAppId`] for a malformed app id.
    /// * [`FeedbackValidationError::InvalidText`] for empty or oversized text.
    /// * A facet error for too many, duplicate, or malformed facets.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_app_id(&self.app)?;
        history::validate_text(&self.text)?;
        validate_facets(&self.facets)
    }
}

/// Read one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetFeedbackRequest {
    /// Item to read.
    pub id: FeedbackId,
}

/// Filters for listing items. Every filter that is set must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackQuery {
    /// Exact application id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Any of these statuses; when empty, all but [`FeedbackStatus::Merged`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub statuses: BTreeSet<FeedbackStatus>,
    /// Triage state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_state: Option<TriageState>,
    /// Exact category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Every one of these tags.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<String>,
    /// Every one of these exact facet key/value pairs. A sensitive value never matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facets: Vec<(String, String)>,
    /// Case-insensitive substring of the text, title or summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Continue after this id (exclusive), from a previous page's `next_before`. Used only in
    /// [`ListOrder::Newest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<FeedbackId>,
    /// Maximum items returned.
    pub limit: usize,
    /// Who filed the items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<ReporterKind>,
    /// Order of the page.
    #[serde(default, skip_serializing_if = "ListOrder::is_newest")]
    pub order: ListOrder,
    /// For orders other than newest: skip this many matches, from a previous page's
    /// `next_offset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

/// Order of a listed page.
///
/// Orders other than newest consider a bounded number of rows, so their pages can end before
/// every match was listed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListOrder {
    /// Newest first.
    #[default]
    Newest,
    /// Most reported first.
    Occurrences,
    /// Most recently reported first.
    LastSeen,
}

impl ListOrder {
    /// Whether this is the default order.
    #[must_use]
    pub const fn is_newest(&self) -> bool {
        matches!(self, Self::Newest)
    }
}

impl Default for FeedbackQuery {
    fn default() -> Self {
        Self {
            app: None,
            statuses: BTreeSet::new(),
            triage_state: None,
            category: None,
            tags: BTreeSet::new(),
            facets: Vec::new(),
            text: None,
            before: None,
            limit: 25,
            reporter: None,
            order: ListOrder::Newest,
            offset: None,
        }
    }
}

impl FeedbackQuery {
    /// Check the page limit.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLimit`] when the limit is zero or above
    /// [`MAX_PAGE_LIMIT`].
    pub const fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.limit == 0 || self.limit > MAX_PAGE_LIMIT {
            return Err(FeedbackValidationError::InvalidLimit);
        }
        Ok(())
    }
}

/// One page of matching items, in the query's [`ListOrder`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackPage {
    /// Matching items.
    pub items: Vec<FeedbackItem>,
    /// For newest order: pass as [`FeedbackQuery::before`] to continue; absent once the end was
    /// reached. It may be present when no older item matches, and a page that has it may hold
    /// fewer items than the limit, even none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<FeedbackId>,
    /// For orders other than newest: pass as [`FeedbackQuery::offset`] to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Replace an item's triage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageFeedbackRequest {
    /// Item to triage.
    pub id: FeedbackId,
    /// New triage.
    pub triage: Triage,
}

impl TriageFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// A title, summary, label, tag-count or open-question error for out-of-bounds values.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        let triage = &self.triage;
        history::validate_title(&triage.title)?;
        if let Some(summary) = &triage.summary {
            validate_note(summary)?;
        }
        if let Some(category) = &triage.category {
            validate_label(category)?;
        }
        if triage.tags.len() > MAX_TAGS {
            return Err(FeedbackValidationError::TooManyTags);
        }
        for tag in &triage.tags {
            validate_label(tag)?;
        }
        if triage.open_questions.len() > MAX_OPEN_QUESTIONS
            || triage
                .open_questions
                .iter()
                .any(|question| question.trim().is_empty() || question.len() > MAX_QUESTION_BYTES)
        {
            return Err(FeedbackValidationError::InvalidOpenQuestions);
        }
        Ok(())
    }
}

/// Change an item's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFeedbackStatusRequest {
    /// Item to change.
    pub id: FeedbackId,
    /// New status.
    pub status: FeedbackStatus,
    /// Who is changing it. The `set-status` service operation ignores this and uses
    /// [`Actor::User`].
    pub actor: Actor,
    /// Explanation, such as how it was fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Session that did the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Commits that fixed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
}

impl SetFeedbackStatusRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidNote`] or
    /// [`FeedbackValidationError::InvalidReference`] for out-of-bounds values.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if let Some(note) = &self.note {
            validate_note(note)?;
        }
        if self.commits.len() > MAX_COMMITS {
            return Err(FeedbackValidationError::InvalidReference);
        }
        self.session_id
            .iter()
            .chain(&self.commits)
            .try_for_each(|reference| validate_reference(reference))
    }
}

/// Mark an item resolved by an agent, for the person to verify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// How it was resolved and how to verify it.
    pub note: String,
    /// Session that did the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Commits that fixed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
}

impl ResolveFeedbackRequest {
    /// The status change this resolution makes: `agent_resolved`, by an agent.
    #[must_use]
    pub fn status_request(&self) -> SetFeedbackStatusRequest {
        SetFeedbackStatusRequest {
            id: self.id,
            status: FeedbackStatus::AgentResolved,
            actor: Actor::Agent,
            note: Some(self.note.clone()),
            session_id: self.session_id.clone(),
            commits: self.commits.clone(),
        }
    }

    /// Check every bound.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidNote`] for an empty or oversized note, or
    /// [`FeedbackValidationError::InvalidReference`] for out-of-bounds references.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        self.status_request().validate()
    }
}

/// Link one item to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkFeedbackRequest {
    /// Source item.
    pub from: FeedbackId,
    /// Target item.
    pub to: FeedbackId,
    /// Relationship from source to target.
    pub kind: LinkKind,
}

/// Ask for the repository configured for an application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRepositoryRequest {
    /// Application id, such as `bmux`.
    pub app: String,
}

/// What a Bcode does when the intake session uses storage features it cannot write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompatibleIntake {
    /// Start a fresh intake session this Bcode can write and deliver there.
    #[default]
    NewSession,
    /// Block the item with the reason; once a person asks again, a Bcode that can write the
    /// session delivers it.
    Block,
}

impl IncompatibleIntake {
    /// Parse a configured value; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "new_session" => Some(Self::NewSession),
            "block" => Some(Self::Block),
            _ => None,
        }
    }
}

/// The configured intake policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakePolicy {
    /// What to do when this Bcode cannot write the intake session.
    #[serde(default)]
    pub incompatible_intake: IncompatibleIntake,
}

/// The repository configured for an application.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRepository {
    /// Directory as configured, absent when none is configured for the application. A
    /// leading `~/` is left for the caller to expand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// The single long-lived session that triages new feedback.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeSession {
    /// Session id, absent until one has been claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Set the intake session when the current one still equals `expected`.
///
/// Concurrent submitters each create a candidate session; exactly one claim wins and the
/// others adopt the winner from the response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimIntakeSessionRequest {
    /// The intake session the caller observed, absent when there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// The session to install.
    pub session_id: String,
}

impl ClaimIntakeSessionRequest {
    /// Check the session references.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`] for a malformed session id.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        self.expected
            .iter()
            .chain(std::iter::once(&self.session_id))
            .try_for_each(|reference| validate_reference(reference))
    }
}

/// Whether an item recorded with `record-for-triage` goes to the intake agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriageIntent {
    /// Queue the item for the intake agent; it is delivered until a turn triages it or delivery
    /// is blocked.
    Requested {
        /// What the reporting application offers the intake agent, such as its own tools for
        /// capturing context around the feedback.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Record only. Nothing sends the item to the intake agent unless a person asks.
    Skipped,
}

/// Record an item together with its triage decision, in one write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordForTriageRequest {
    /// The item.
    pub item: RecordFeedbackRequest,
    /// Whether it goes to the intake agent.
    pub triage: TriageIntent,
}

impl RecordForTriageRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// * [`RecordFeedbackRequest::validate`]'s errors.
    /// * [`FeedbackValidationError::InvalidInstructions`] for empty or oversized application
    ///   instructions.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        self.item.validate()?;
        if let TriageIntent::Requested {
            instructions: Some(instructions),
        } = &self.triage
        {
            validate_instructions(instructions)?;
        }
        Ok(())
    }
}

/// How far an item's automatic triage got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageDispatchState {
    /// Waiting to be delivered to the intake agent, now or after a retry delay.
    Queued,
    /// An intake turn was admitted and has not triaged the item yet.
    Started,
    /// Delivery stopped; a person must ask again (`feedback triage <id>`).
    Blocked,
    /// The person asked not to triage it.
    Skipped,
    /// The item was triaged.
    Completed,
}

/// Automatic triage of one item: the durable request and its delivery progress.
///
/// Delivery is at-least-once per generation and deduplicated by the intake session: every
/// attempt of a generation submits the same idempotent turn, so a retry after a lost
/// acknowledgement finds the turn already admitted instead of starting another. A new
/// generation, and so a new turn, begins only when a turn ended without triaging the item or a
/// person asked again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageDispatch {
    /// Where delivery stands.
    pub state: TriageDispatchState,
    /// Intake turn generation, from 1.
    pub generation: u32,
    /// Failed delivery attempts since the request or the last admitted turn. When a turn ends
    /// without triaging the item, it becomes the number of started turns in the current triage
    /// round, or of never started ones if that turn never started.
    pub attempts: u32,
    /// When triage was first requested, in Unix milliseconds.
    pub requested_at_ms: u64,
    /// When the delivery state last changed, in Unix milliseconds.
    pub updated_at_ms: u64,
    /// While queued: the earliest next attempt, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_at_ms: Option<u64>,
    /// Why the last attempt failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// While blocked: why delivery stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// The intake session of the latest admitted turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The latest admitted intake turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

impl TriageDispatch {
    /// Whether delivery is waiting on a retry, after a failed delivery or a turn that did not
    /// triage the item.
    #[must_use]
    pub const fn is_retrying(&self) -> bool {
        matches!(self.state, TriageDispatchState::Queued) && self.attempts > 0
    }
}

/// Queue an item for triage, or for triage again if it was triaged.
///
/// A blocked or skipped item is queued again. A request that was blocked, completed or had a
/// turn admitted gets a new generation, so a new turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTriageRequest {
    /// The item.
    pub id: FeedbackId,
}

/// Take the dispatch lease of one queued item, whether or not its retry delay has passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseTriageRequest {
    /// The item.
    pub id: FeedbackId,
    /// Who is dispatching, unique per dispatcher.
    pub holder: String,
    /// How long the lease lasts, at most [`MAX_LEASE_MS`].
    pub lease_ms: u64,
}

impl LeaseTriageRequest {
    /// Check the holder and lease length.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLease`] for a malformed holder or lease length.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_lease(&self.holder, self.lease_ms)
    }
}

/// Take the dispatch leases of queued items whose retry delay has passed, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseDueTriageRequest {
    /// Who is dispatching, unique per dispatcher.
    pub holder: String,
    /// How long each lease lasts, at most [`MAX_LEASE_MS`].
    pub lease_ms: u64,
    /// Most items, at most [`MAX_DISPATCH_BATCH`].
    pub limit: usize,
    /// Lease queued items even before their retry delay passed, as a dispatcher that just
    /// started does: the outage that delayed them may be over.
    #[serde(default)]
    pub ignore_retry_delay: bool,
}

impl LeaseDueTriageRequest {
    /// Check the holder, lease length and limit.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLease`] or [`FeedbackValidationError::InvalidLimit`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_lease(&self.holder, self.lease_ms)?;
        validate_batch(self.limit)
    }
}

/// A leased item to deliver to the intake agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageLease {
    /// The item, as stored.
    pub item: FeedbackItem,
    /// The generation to deliver; its intake turn uses [`TriageLease::idempotency_key`].
    pub generation: u32,
    /// The reporting application's instructions for the intake agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The lease holder.
    pub holder: String,
}

impl TriageLease {
    /// The idempotency key of this generation's intake turn. Every attempt of a generation
    /// uses the same key, so the intake session admits at most one turn for it.
    #[must_use]
    pub fn idempotency_key(&self) -> String {
        triage_idempotency_key(self.item.id, self.generation)
    }
}

/// The idempotency key of `generation`'s intake turn for `id`.
#[must_use]
pub fn triage_idempotency_key(id: FeedbackId, generation: u32) -> String {
    if generation <= 1 {
        format!("feedback:{id}")
    } else {
        format!("feedback:{id}:{generation}")
    }
}

/// What an intake turn was submitted for, as its idempotency key tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntakeWork {
    /// Triage of an item.
    Item {
        /// The item.
        id: FeedbackId,
        /// The delivered generation.
        generation: u32,
    },
    /// Decisions on a batch of reports.
    Batch {
        /// The batch.
        key: String,
        /// The delivered generation.
        generation: u32,
    },
}

impl IntakeWork {
    /// Read a key made by [`triage_idempotency_key`] or [`AdjudicationBatch::idempotency_key`];
    /// `None` for any other key.
    #[must_use]
    pub fn from_idempotency_key(key: &str) -> Option<Self> {
        if let Some(batch) = key.strip_prefix(reports::BATCH_KEY_PREFIX) {
            let (key, generation) = batch.rsplit_once(':')?;
            return Some(Self::Batch {
                key: key.to_owned(),
                generation: generation.parse().ok()?,
            });
        }
        let item = key.strip_prefix("feedback:")?;
        let (id, generation) = match item.split_once(':') {
            Some((id, generation)) => (id, generation.parse().ok()?),
            None => (item, 1),
        };
        Some(Self::Item {
            id: id.parse().ok()?,
            generation,
        })
    }
}

/// The leased generation's intake turn was admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageStartedRequest {
    /// The item.
    pub id: FeedbackId,
    /// The lease holder.
    pub holder: String,
    /// The leased generation.
    pub generation: u32,
    /// The intake session.
    pub session_id: String,
    /// The admitted turn.
    pub turn_id: String,
    /// Authority of the session store that owns `session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl TriageStartedRequest {
    /// Check the references.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`] or [`FeedbackValidationError::InvalidLease`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_holder(&self.holder)?;
        validate_reference(&self.session_id)?;
        validate_reference(&self.turn_id)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// The leased generation could not be delivered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageFailedRequest {
    /// The item.
    pub id: FeedbackId,
    /// The lease holder.
    pub holder: String,
    /// The leased generation.
    pub generation: u32,
    /// What went wrong.
    pub reason: String,
    /// Retry after a delay (a transient failure); otherwise delivery is blocked.
    pub retry: bool,
}

impl TriageFailedRequest {
    /// Check the holder and reason.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLease`] or [`FeedbackValidationError::InvalidNote`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_holder(&self.holder)?;
        validate_note(&self.reason)
    }
}

/// List untriaged items whose intake turn was admitted, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedTriageQuery {
    /// Most items, at most [`MAX_DISPATCH_BATCH`].
    pub limit: usize,
    /// Authority of the calling session store; only turns owned by this store match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl StartedTriageQuery {
    /// Check the limit and optional session authority.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLimit`] or [`FeedbackValidationError::InvalidReference`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_batch(self.limit)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// An admitted intake turn that has not triaged its item yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedTriage {
    /// The item.
    pub id: FeedbackId,
    /// The delivered generation.
    pub generation: u32,
    /// The intake session.
    pub session_id: String,
    /// The admitted turn.
    pub turn_id: String,
    /// Authority of the session store that owns `session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

/// How an intake turn that did not triage its item ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntakeTurnEnding {
    /// The model or its provider failed; deliver a new generation after a growing delay, up
    /// to [`MAX_FAILED_TRIAGE_TURNS`] turns.
    Failed,
    /// The turn finished without triaging; deliver a new generation, up to
    /// [`MAX_TRIAGE_GENERATIONS`] turns.
    Untriaged,
    /// A person cancelled it; delivery is blocked until they ask again.
    Cancelled,
    /// It never started; deliver a new generation after a growing delay. It counts toward no
    /// limit on turns.
    NotStarted,
}

/// Intake turns of one triage round, failed ones included, after which a turn that finishes
/// without triaging blocks delivery.
pub const MAX_TRIAGE_GENERATIONS: u32 = 3;

/// Intake turns of one triage round, untriaged ones included, after which a failed turn blocks
/// delivery.
///
/// A failure is usually transient, such as an unavailable provider, so it is retried more
/// often than a turn that finished without triaging; a failure that persists blocks delivery
/// with its reason instead of retrying forever.
pub const MAX_FAILED_TRIAGE_TURNS: u32 = 5;

/// An item's admitted intake turn ended without triaging it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageTurnEndedRequest {
    /// The item.
    pub id: FeedbackId,
    /// The delivered generation.
    pub generation: u32,
    /// The turn that ended.
    pub turn_id: String,
    /// How it ended.
    pub ending: IntakeTurnEnding,
    /// The turn's outcome, for the person.
    pub detail: String,
    /// Authority of the session store that owns this started intake turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl TriageTurnEndedRequest {
    /// Check the references.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`] or [`FeedbackValidationError::InvalidNote`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_reference(&self.turn_id)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        validate_note(&self.detail)
    }
}

/// Check an application's triage instructions: 1-[`MAX_APP_INSTRUCTIONS_BYTES`] bytes.
///
/// # Errors
/// [`FeedbackValidationError::InvalidInstructions`] when blank or oversized.
pub fn validate_instructions(instructions: &str) -> Result<(), FeedbackValidationError> {
    if instructions.trim().is_empty() || instructions.len() > MAX_APP_INSTRUCTIONS_BYTES {
        Err(FeedbackValidationError::InvalidInstructions)
    } else {
        Ok(())
    }
}

/// Check the size of a dispatch batch: 1-[`MAX_DISPATCH_BATCH`].
///
/// # Errors
/// [`FeedbackValidationError::InvalidLimit`] when out of range.
pub const fn validate_batch(limit: usize) -> Result<(), FeedbackValidationError> {
    if limit == 0 || limit > MAX_DISPATCH_BATCH {
        Err(FeedbackValidationError::InvalidLimit)
    } else {
        Ok(())
    }
}

/// `text` trimmed and cut to at most [`MAX_NOTE_BYTES`] on a character boundary, for
/// diagnostics such as delivery errors whose length the caller does not control. Blank `text`
/// becomes `unknown failure`.
#[must_use]
pub fn bounded_note(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "unknown failure".to_owned();
    }
    let mut end = text.len().min(MAX_NOTE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn validate_holder(holder: &str) -> Result<(), FeedbackValidationError> {
    if holder.is_empty()
        || holder.len() > MAX_HOLDER_BYTES
        || holder.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        Err(FeedbackValidationError::InvalidLease)
    } else {
        Ok(())
    }
}

fn validate_lease(holder: &str, lease_ms: u64) -> Result<(), FeedbackValidationError> {
    validate_holder(holder)?;
    if lease_ms == 0 || lease_ms > MAX_LEASE_MS {
        return Err(FeedbackValidationError::InvalidLease);
    }
    Ok(())
}

/// Check an application id: 1-64 bytes of `[a-z0-9._-]`.
///
/// # Errors
/// [`FeedbackValidationError::InvalidAppId`] when malformed.
pub fn validate_app_id(app: &str) -> Result<(), FeedbackValidationError> {
    if is_identifier(app, MAX_APP_ID_BYTES) {
        Ok(())
    } else {
        Err(FeedbackValidationError::InvalidAppId)
    }
}

/// Check a facet list: count, key shape, unique keys and value shape.
///
/// # Errors
/// [`FeedbackValidationError::TooManyFacets`], `InvalidFacetKey`, `DuplicateFacetKey` or
/// `InvalidFacetValue`.
pub fn validate_facets(facets: &[Facet]) -> Result<(), FeedbackValidationError> {
    if facets.len() > MAX_FACETS {
        return Err(FeedbackValidationError::TooManyFacets);
    }
    let mut keys = BTreeSet::new();
    for facet in facets {
        if !is_identifier(&facet.key, MAX_FACET_KEY_BYTES) {
            return Err(FeedbackValidationError::InvalidFacetKey(facet.key.clone()));
        }
        if !keys.insert(facet.key.as_str()) {
            return Err(FeedbackValidationError::DuplicateFacetKey(
                facet.key.clone(),
            ));
        }
        if facet.value.trim().is_empty()
            || facet.value.len() > MAX_FACET_VALUE_BYTES
            || facet.value.chars().any(char::is_control)
        {
            return Err(FeedbackValidationError::InvalidFacetValue(
                facet.key.clone(),
            ));
        }
    }
    Ok(())
}

/// Check a category or tag: 1-64 bytes of `[a-z0-9._-]`.
///
/// # Errors
/// [`FeedbackValidationError::InvalidLabel`] when malformed.
pub fn validate_label(label: &str) -> Result<(), FeedbackValidationError> {
    if is_identifier(label, MAX_LABEL_BYTES) {
        Ok(())
    } else {
        Err(FeedbackValidationError::InvalidLabel(label.to_owned()))
    }
}

/// Check a summary, note or reason: 1-[`MAX_NOTE_BYTES`] bytes, not blank.
///
/// # Errors
/// [`FeedbackValidationError::InvalidNote`] when blank or oversized.
pub fn validate_note(note: &str) -> Result<(), FeedbackValidationError> {
    if note.trim().is_empty() || note.len() > MAX_NOTE_BYTES {
        Err(FeedbackValidationError::InvalidNote)
    } else {
        Ok(())
    }
}

fn validate_reference(reference: &str) -> Result<(), FeedbackValidationError> {
    if reference.is_empty()
        || reference.len() > MAX_REFERENCE_BYTES
        || reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        Err(FeedbackValidationError::InvalidReference)
    } else {
        Ok(())
    }
}

fn is_identifier(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idempotency_key_tells_its_work() {
        for generation in [1, 2, 12] {
            assert_eq!(
                IntakeWork::from_idempotency_key(&triage_idempotency_key(
                    FeedbackId(7),
                    generation
                )),
                Some(IntakeWork::Item {
                    id: FeedbackId(7),
                    generation
                })
            );
            let batch = AdjudicationBatch {
                key: "r-17".into(),
                generation,
                holder: "d".into(),
                cases: Vec::new(),
            };
            assert_eq!(
                IntakeWork::from_idempotency_key(&batch.idempotency_key()),
                Some(IntakeWork::Batch {
                    key: "r-17".into(),
                    generation
                })
            );
        }
        for other in [
            "",
            "feedback:",
            "feedback:fb-1:x",
            "feedback-reports:r-1",
            "work:fb-1",
        ] {
            assert_eq!(IntakeWork::from_idempotency_key(other), None, "{other}");
        }
    }

    #[test]
    fn a_blank_title_gives_way_to_the_first_line_with_text() {
        let triage = |title: &str| Triage {
            title: title.into(),
            ..Triage::default()
        };
        let text = "\n   \n  flickers \nmore";
        assert_eq!(headline_of(None, text), "flickers");
        assert_eq!(headline_of(Some(&triage(" ")), text), "flickers");
        assert_eq!(headline_of(Some(&triage("Title")), text), "Title");
    }

    #[test]
    fn ids_round_trip_through_their_display_form() {
        let id = FeedbackId(42);
        assert_eq!(id.to_string(), "fb-42");
        assert_eq!("fb-42".parse::<FeedbackId>(), Ok(id));
        assert_eq!("FB-42".parse::<FeedbackId>(), Ok(id));
        assert_eq!("42".parse::<FeedbackId>(), Ok(id));
        assert!("fb-0".parse::<FeedbackId>().is_err());
        assert!("fb-x".parse::<FeedbackId>().is_err());
        assert!("".parse::<FeedbackId>().is_err());
    }

    #[test]
    fn records_reject_out_of_bounds_values_instead_of_truncating() {
        let valid = RecordFeedbackRequest {
            app: "bdata".into(),
            text: "copy failed".into(),
            facets: vec![Facet::new("bdata.connection", "prod")],
        };
        assert_eq!(valid.validate(), Ok(()));

        let mut bad_app = valid.clone();
        bad_app.app = "BData".into();
        assert_eq!(
            bad_app.validate(),
            Err(FeedbackValidationError::InvalidAppId)
        );

        let mut empty = valid.clone();
        empty.text = "  ".into();
        assert_eq!(empty.validate(), Err(FeedbackValidationError::InvalidText));

        let mut duplicate = valid.clone();
        duplicate.facets.push(Facet::new("bdata.connection", "dev"));
        assert!(matches!(
            duplicate.validate(),
            Err(FeedbackValidationError::DuplicateFacetKey(_))
        ));

        let mut multiline = valid;
        multiline.facets = vec![Facet::new("k", "a\nb")];
        assert!(matches!(
            multiline.validate(),
            Err(FeedbackValidationError::InvalidFacetValue(_))
        ));
    }

    #[test]
    fn redaction_hides_only_sensitive_values() {
        let item = FeedbackItem {
            id: FeedbackId(1),
            app: "bdata".into(),
            text: "slow".into(),
            facets: vec![
                Facet::new("bdata.dialect", "postgres"),
                Facet {
                    key: "bdata.connection".into(),
                    value: "postgres://user:secret@db".into(),
                    sensitive: true,
                },
            ],
            created_at_ms: 1,
            updated_at_ms: 1,
            triage_state: TriageState::Pending,
            triage: None,
            status: FeedbackStatus::Open,
            status_change: None,
            links: Vec::new(),
            triage_dispatch: None,
            overrides: TriageOverrides::default(),
            answers: Vec::new(),
            history: Vec::new(),
            reporter: None,
            fingerprint: None,
            occurrence_summary: None,
            merged_into: None,
            suspected_regression: false,
            occurrences: Vec::new(),
            attachments: vec![FeedbackAttachment {
                ordinal: 1,
                name: "clip".into(),
                kind: AttachmentKind::Directory,
                media_type: "application/x-bmux-recording".into(),
                bytes: 10,
                description: None,
                sensitive: true,
                path: "/state/feedback/attachments/fb-1/1-clip".into(),
                created_at_ms: 1,
            }],
        };
        let redacted = item.redacted();
        assert_eq!(redacted.attachments[0].path, REDACTED_VALUE);
        assert_eq!(redacted.facets[0].value, "postgres");
        assert_eq!(redacted.facets[1].value, REDACTED_VALUE);
        assert!(!serde_json::to_string(&redacted).unwrap().contains("secret"));
    }

    #[test]
    fn attachments_need_plain_names_typed_media_and_absolute_sources() {
        let valid = AttachFeedbackRequest {
            id: FeedbackId(1),
            source: "/tmp/clip.gif".into(),
            name: "clip.gif".into(),
            media_type: "image/gif".into(),
            description: None,
            sensitive: false,
        };
        assert_eq!(valid.validate(), Ok(()));
        for name in ["", "../escape", ".hidden", "a/b", "spaced name"] {
            let request = AttachFeedbackRequest {
                name: name.into(),
                ..valid.clone()
            };
            assert_eq!(
                request.validate(),
                Err(FeedbackValidationError::InvalidAttachmentName),
                "{name:?}"
            );
        }
        let relative = AttachFeedbackRequest {
            source: "clip.gif".into(),
            ..valid.clone()
        };
        assert_eq!(
            relative.validate(),
            Err(FeedbackValidationError::RelativeAttachmentSource)
        );
        let untyped = AttachFeedbackRequest {
            media_type: "gif".into(),
            ..valid
        };
        assert_eq!(
            untyped.validate(),
            Err(FeedbackValidationError::InvalidMediaType)
        );
    }

    #[test]
    fn triage_rejects_multiline_titles_and_malformed_tags() {
        let mut request = TriageFeedbackRequest {
            id: FeedbackId(1),
            triage: Triage {
                title: "Copy fails on symlinks".into(),
                tags: BTreeSet::from(["clipboard".to_owned()]),
                ..Triage::default()
            },
        };
        assert_eq!(request.validate(), Ok(()));
        request.triage.title = "a\nb".into();
        assert_eq!(
            request.validate(),
            Err(FeedbackValidationError::InvalidTitle)
        );
        request.triage.title = "ok".into();
        request.triage.tags.insert("Has Space".into());
        assert!(matches!(
            request.validate(),
            Err(FeedbackValidationError::InvalidLabel(_))
        ));
    }
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;

    #[test]
    fn statuses_from_newer_builds_decode_without_failing() {
        let status: FeedbackStatus = serde_json::from_str("\"archived_later\"").unwrap();
        assert_eq!(status, FeedbackStatus::Unrecognized);
        assert_eq!(
            FeedbackStatus::parse("archived_later"),
            FeedbackStatus::Unrecognized
        );
        assert_eq!(FeedbackStatus::parse("merged"), FeedbackStatus::Merged);
        for status in [
            FeedbackStatus::Open,
            FeedbackStatus::AgentResolved,
            FeedbackStatus::Verified,
            FeedbackStatus::Dismissed,
            FeedbackStatus::Merged,
        ] {
            assert_eq!(FeedbackStatus::parse(status.as_str()), status);
            let json = serde_json::to_string(&status).unwrap();
            assert_eq!(
                serde_json::from_str::<FeedbackStatus>(&json).unwrap(),
                status
            );
        }
    }

    #[test]
    fn history_changes_from_newer_builds_decode_without_failing() {
        let event: FeedbackEvent =
            serde_json::from_str(r#"{"at_ms":1,"by":"agent","change":"something_new","x":1}"#)
                .unwrap();
        assert_eq!(event.change, FeedbackChange::Unrecognized);
    }
}
