//! Reports agents and detectors file about an application, and the occurrences that record each
//! time a known problem happens again.
//!
//! A report is saved as received before anything decides what it is, so nothing is lost. It
//! then becomes an occurrence of an existing item, a new item, or waits for the intake agent to
//! decide; a cap on new items can hold it for later. Items keep one occurrence per session;
//! repeats in that session raise its repeat count. A merge can bring a second one.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{
    FeedbackId, FeedbackItem, FeedbackValidationError, IntakeTurnEnding, history::validate_title,
    validate_app_id, validate_batch, validate_note, validate_reference,
};

/// Version of the fingerprint vocabulary ([`FingerprintKind`]). Stored fingerprints do not
/// record it; the store ignores one that this build cannot parse.
pub const FINGERPRINT_VOCABULARY_VERSION: u32 = 1;
/// Maximum UTF-8 bytes of a fingerprint, such as `tool_unavailable:page_create`.
pub const MAX_FINGERPRINT_BYTES: usize = 200;
/// Maximum occurrences returned with one item, newest first.
pub const MAX_ITEM_OCCURRENCES: usize = 50;
/// Maximum signals recorded on one decision.
pub const MAX_SIGNALS: usize = 16;
/// Maximum UTF-8 bytes of one signal.
pub const MAX_SIGNAL_BYTES: usize = 128;
/// Maximum UTF-8 bytes of a model or agent profile name on a reporter.
pub const MAX_REPORTER_FIELD_BYTES: usize = 128;
/// Maximum UTF-8 bytes of a machine name on a reporter.
pub const MAX_MACHINE_NAME_BYTES: usize = 128;
/// Maximum UTF-8 bytes of a repository name on a reporter.
pub const MAX_REPOSITORY_BYTES: usize = 256;
/// Maximum UTF-8 bytes of an idempotent delivery key on a report.
pub const MAX_DELIVERY_ID_BYTES: usize = 128;
/// Default maximum UTF-8 bytes of a captured session transcript.
pub const DEFAULT_MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;
/// Hard ceiling on UTF-8 bytes of a captured session transcript.
pub const MAX_TRANSCRIPT_BYTES_LIMIT: usize = 512 * 1024;
/// Maximum reports returned by one export call.
pub const MAX_EXPORT_REPORTS: usize = 500;
/// Maximum candidate items offered to the intake agent for one report.
pub const MAX_ADJUDICATION_CANDIDATES: usize = 5;
/// Maximum reports delivered to the intake agent in one turn.
pub const MAX_ADJUDICATION_BATCH: usize = 8;
/// Maximum related items a new item may be linked to by one decision.
pub const MAX_RELATED: usize = 8;

/// Plugin configuration key: `"off"` stops agents filing reports.
pub const AGENT_REPORTS_CONFIG_KEY: &str = "agent_reports";
/// Plugin configuration key: `"off"` stops detectors filing reports.
pub const DETECTORS_CONFIG_KEY: &str = "detectors";
/// Plugin configuration key: new items one session's reports may create.
pub const MAX_NEW_PER_SESSION_CONFIG_KEY: &str = "max_new_per_session";
/// Plugin configuration key: new items agent and detector reports may create per day.
pub const MAX_NEW_PER_DAY_CONFIG_KEY: &str = "max_new_per_day";
/// Plugin configuration key: score, in thousandths, at or above which a report attaches without
/// the intake agent, given supporting evidence and none against.
pub const ATTACH_THRESHOLD_CONFIG_KEY: &str = "attach_threshold";
/// Plugin configuration key: score, in thousandths, below which a report is new without the
/// intake agent.
pub const REVIEW_THRESHOLD_CONFIG_KEY: &str = "review_threshold";
/// Plugin configuration key: thousandths of automatic attaches the intake agent spot-checks.
pub const AUDIT_SAMPLE_CONFIG_KEY: &str = "audit_sample";

/// Who filed an item or a report.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReporterKind {
    /// A person, in their own words.
    #[default]
    Person,
    /// An agent, about its own experience of the application.
    Agent,
    /// The host, which noticed a failure without the model.
    Detector,
}

impl ReporterKind {
    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Detector => "detector",
        }
    }

    /// Parse a stable name; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "person" => Some(Self::Person),
            "agent" => Some(Self::Agent),
            "detector" => Some(Self::Detector),
            _ => None,
        }
    }
}

/// Who filed something, and from where.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reporter {
    /// Person, agent or detector.
    pub kind: ReporterKind,
    /// Session it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Model in use, such as `anthropic/claude-opus-5-5`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Agent profile in use, such as `build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Version of the reporting application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// Machine it came from, such as `web` or `laptop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Authenticated collector machine that imported and forwarded this report, when distinct from
    /// direct delivery by [`Self::machine`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collected_by: Option<String>,
    /// Repository the session was working in, such as `BSteffaniak/bcode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

impl Reporter {
    /// A reporter of `kind` with no context.
    #[must_use]
    pub const fn new(kind: ReporterKind) -> Self {
        Self {
            kind,
            session_id: None,
            model: None,
            profile: None,
            app_version: None,
            machine: None,
            collected_by: None,
            repository: None,
        }
    }

    /// Check every field.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`] for a malformed session id, or
    /// [`FeedbackValidationError::InvalidReporter`] for a model, profile, version, machine,
    /// collector or repository that is blank, oversized or has control characters.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if let Some(session) = &self.session_id {
            validate_reference(session)?;
        }
        for (field, max_len) in [
            (&self.model, MAX_REPORTER_FIELD_BYTES),
            (&self.profile, MAX_REPORTER_FIELD_BYTES),
            (&self.app_version, MAX_REPORTER_FIELD_BYTES),
            (&self.machine, MAX_MACHINE_NAME_BYTES),
            (&self.collected_by, MAX_MACHINE_NAME_BYTES),
            (&self.repository, MAX_REPOSITORY_BYTES),
        ] {
            if let Some(field) = field
                && (field.trim().is_empty()
                    || field.len() > max_len
                    || field.chars().any(char::is_control))
            {
                return Err(FeedbackValidationError::InvalidReporter);
            }
        }
        Ok(())
    }
}

/// Identity of a stored report, written `r-<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReportId(pub u64);

impl fmt::Display for ReportId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r-{}", self.0)
    }
}

impl FromStr for ReportId {
    type Err = FeedbackValidationError;

    /// Parse `r-17`, `R-17` or `17`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let trimmed = value.trim();
        let digits = trimmed
            .get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("r-"))
            .map_or(trimmed, |_| &trimmed[2..]);
        digits
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .map(Self)
            .ok_or(FeedbackValidationError::InvalidId)
    }
}

/// The kind half of a canonical fingerprint `kind:subject`.
///
/// The vocabulary is versioned by [`FINGERPRINT_VOCABULARY_VERSION`]; adding a kind raises it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FingerprintKind {
    /// Instructions or docs mention a tool the agent was not offered, or the model called one.
    ToolUnavailable,
    /// A tool failed in a way that looks like a bug in the application.
    ToolError,
    /// A tool rejected its arguments against its own schema.
    SchemaRejected,
    /// A plugin failed to load.
    PluginLoadFailed,
    /// Documentation or instructions disagree with how the application behaves.
    DocsMismatch,
    /// Output was cut short.
    OutputTruncated,
    /// Permission prompts or rules got in the way.
    PermissionFriction,
    /// Output was confusing or misleading.
    ConfusingOutput,
    /// The agent had to repeat a workaround.
    Workaround,
}

impl FingerprintKind {
    /// Every kind, in vocabulary order.
    pub const ALL: [Self; 9] = [
        Self::ToolUnavailable,
        Self::ToolError,
        Self::SchemaRejected,
        Self::PluginLoadFailed,
        Self::DocsMismatch,
        Self::OutputTruncated,
        Self::PermissionFriction,
        Self::ConfusingOutput,
        Self::Workaround,
    ];

    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolUnavailable => "tool_unavailable",
            Self::ToolError => "tool_error",
            Self::SchemaRejected => "schema_rejected",
            Self::PluginLoadFailed => "plugin_load_failed",
            Self::DocsMismatch => "docs_mismatch",
            Self::OutputTruncated => "output_truncated",
            Self::PermissionFriction => "permission_friction",
            Self::ConfusingOutput => "confusing_output",
            Self::Workaround => "workaround",
        }
    }

    /// Parse a stable name; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }

    /// Whether the subject names one exact thing, such as a tool or a plugin, so equal
    /// fingerprints mean the same problem. Other kinds describe an area and need more evidence.
    #[must_use]
    pub const fn is_exact(self) -> bool {
        matches!(
            self,
            Self::ToolUnavailable | Self::ToolError | Self::SchemaRejected | Self::PluginLoadFailed
        )
    }
}

/// A canonical fingerprint: a vocabulary kind and a normalized subject, written `kind:subject`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Fingerprint {
    /// What kind of problem.
    pub kind: FingerprintKind,
    /// What it is about: `[a-z0-9._:/-]`, such as `page_create` or `shell.run:panic`.
    pub subject: String,
}

impl Fingerprint {
    /// Build a fingerprint, checking the subject.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidFingerprint`] for an empty, oversized or malformed
    /// subject.
    pub fn new(
        kind: FingerprintKind,
        subject: impl Into<String>,
    ) -> Result<Self, FeedbackValidationError> {
        let fingerprint = Self {
            kind,
            subject: subject.into(),
        };
        let subject_ok = !fingerprint.subject.is_empty()
            && fingerprint.to_string().len() <= MAX_FINGERPRINT_BYTES
            && fingerprint.subject.bytes().all(
                |byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b':' | b'/'),
            );
        if subject_ok {
            Ok(fingerprint)
        } else {
            Err(FeedbackValidationError::InvalidFingerprint)
        }
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_str(), self.subject)
    }
}

impl FromStr for Fingerprint {
    type Err = FeedbackValidationError;

    /// Parse the exact canonical form `kind:subject`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (kind, subject) = value
            .split_once(':')
            .ok_or(FeedbackValidationError::InvalidFingerprint)?;
        let kind =
            FingerprintKind::parse(kind).ok_or(FeedbackValidationError::InvalidFingerprint)?;
        Self::new(kind, subject)
    }
}

impl TryFrom<String> for Fingerprint {
    type Error = FeedbackValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Fingerprint> for String {
    fn from(value: Fingerprint) -> Self {
        value.to_string()
    }
}

/// What an agent or detector ran into, in its own structured words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReport {
    /// Application it is about, such as `bcode` or `bmux`.
    pub app: String,
    /// One-line title.
    pub title: String,
    /// What happened.
    pub what_happened: String,
    /// What the agent expected instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// How it affected the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<String>,
    /// Supporting evidence, such as an error message or a minimal snippet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Area of the application, such as `tools` or `permissions`. One line of at most
    /// [`MAX_REPORTER_FIELD_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Free-form fingerprint hint, such as `tool_unavailable:page_create`; canonicalized on
    /// receipt, and ignored if it maps to no [`Fingerprint`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl AgentReport {
    /// Check every bound.
    ///
    /// # Errors
    /// * [`FeedbackValidationError::InvalidAppId`] for a malformed app id.
    /// * [`FeedbackValidationError::InvalidTitle`] for an empty, oversized or multi-line title.
    /// * [`FeedbackValidationError::InvalidNote`] for an empty or oversized field, or a
    ///   multi-line area.
    /// * [`FeedbackValidationError::InvalidFingerprint`] for a hint that is blank, oversized or
    ///   has control characters.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_app_id(&self.app)?;
        validate_title(&self.title)?;
        validate_note(&self.what_happened)?;
        for field in [&self.expected, &self.impact, &self.evidence]
            .into_iter()
            .flatten()
        {
            validate_note(field)?;
        }
        if let Some(area) = &self.area
            && (area.trim().is_empty()
                || area.len() > MAX_REPORTER_FIELD_BYTES
                || area.contains('\n'))
        {
            return Err(FeedbackValidationError::InvalidNote);
        }
        if let Some(hint) = &self.fingerprint
            && (hint.trim().is_empty()
                || hint.len() > MAX_FINGERPRINT_BYTES
                || hint.chars().any(char::is_control))
        {
            return Err(FeedbackValidationError::InvalidFingerprint);
        }
        Ok(())
    }

    /// The item text a new item filed from this report starts with.
    #[must_use]
    pub fn item_text(&self) -> String {
        let mut text = format!("{}\n\nWhat happened: {}", self.title, self.what_happened);
        for (label, value) in [
            ("Expected", &self.expected),
            ("Impact", &self.impact),
            ("Evidence", &self.evidence),
        ] {
            if let Some(value) = value {
                text.push_str("\n\n");
                text.push_str(label);
                text.push_str(": ");
                text.push_str(value);
            }
        }
        text
    }
}

/// A bounded snapshot of the session transcript captured around a report.
///
/// A transcript can contain anything the agent has read or written, including source code,
/// command output, and sensitive data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccurrenceTranscript {
    /// UTF-8 text of the captured transcript.
    pub text: String,
    /// Total UTF-8 bytes of `text`.
    pub bytes: u64,
    /// Whether the session had more content than the configured size limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Number of session events included in this snapshot, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<u32>,
}

impl OccurrenceTranscript {
    /// Build a transcript snapshot from `text`, setting `bytes` from its UTF-8 length.
    #[must_use]
    pub fn new(text: String, truncated: bool, events: Option<u32>) -> Self {
        let bytes = u64::try_from(text.len()).unwrap_or(u64::MAX);
        Self {
            text,
            bytes,
            truncated,
            events,
        }
    }

    /// Check that the transcript is non-empty and within [`MAX_TRANSCRIPT_BYTES_LIMIT`].
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidTranscript`] when blank or larger than the limit.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.text.trim().is_empty() || self.text.len() > MAX_TRANSCRIPT_BYTES_LIMIT {
            return Err(FeedbackValidationError::InvalidTranscript);
        }
        Ok(())
    }
}

/// File a report. The report is saved before anything decides whether it is new.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFeedbackRequest {
    /// The report.
    pub report: AgentReport,
    /// Who filed it; an agent or a detector.
    pub reporter: Reporter,
    /// Stable idempotency key for offline replay and cross-machine collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    /// Optional bounded session transcript captured around the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<OccurrenceTranscript>,
    /// Original Unix-millisecond timestamp when replaying an offline or imported report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at_ms: Option<u64>,
    /// True when this report was imported from another machine rather than originated locally.
    ///
    /// Imported reports must not be enriched with local session transcripts, local Bcode version,
    /// or local machine provenance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
    /// Canonical remote feedback service origin this report was originally bound to, when queued
    /// in an offline outbox. Collectors must never forward a report bound to one service origin to
    /// a different remote service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_origin: Option<String>,
    /// True when this report came from an outbox entry whose intended remote destination is
    /// unknown (for example, legacy unbound outbox rows). Collectors must fail closed: preserve
    /// locally in quarantine for explicit recovery and never auto-forward to any active remote.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub destination_unknown: bool,
    /// Authority of the originating session store that owns `reporter.session_id`, when known.
    ///
    /// Used to route settled report notices exclusively back to the authoritative source session
    /// store and never append or acknowledge them in another owner's store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl ReportFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// [`AgentReport::validate`]'s and [`Reporter::validate`]'s errors, or
    /// [`FeedbackValidationError::InvalidReporter`] when the reporter claims to be a person or
    /// `target_origin` is malformed, or [`FeedbackValidationError::InvalidDeliveryId`] /
    /// [`FeedbackValidationError::InvalidTranscript`] /
    /// [`FeedbackValidationError::InvalidReference`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.reporter.kind == ReporterKind::Person {
            return Err(FeedbackValidationError::InvalidReporter);
        }
        self.report.validate()?;
        self.reporter.validate()?;
        if let Some(delivery_id) = &self.delivery_id {
            validate_delivery_id(delivery_id)?;
        }
        if let Some(transcript) = &self.transcript {
            transcript.validate()?;
        }
        if let Some(target_origin) = &self.target_origin
            && (target_origin.is_empty()
                || target_origin.len() > MAX_REPOSITORY_BYTES
                || target_origin
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control()))
        {
            return Err(FeedbackValidationError::InvalidReporter);
        }
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// Check a delivery id: 1-[`MAX_DELIVERY_ID_BYTES`] bytes without whitespace or control chars.
///
/// # Errors
/// [`FeedbackValidationError::InvalidDeliveryId`] when malformed.
pub fn validate_delivery_id(delivery_id: &str) -> Result<(), FeedbackValidationError> {
    if delivery_id.is_empty()
        || delivery_id.len() > MAX_DELIVERY_ID_BYTES
        || delivery_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        Err(FeedbackValidationError::InvalidDeliveryId)
    } else {
        Ok(())
    }
}

/// Read the captured transcript of one occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTranscriptRequest {
    /// The feedback item.
    pub item: FeedbackId,
    /// The occurrence id on that item.
    pub occurrence: u64,
}

/// Export stored and locally queued reports for collection from a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReportsRequest {
    /// Maximum reports to export in this page, from 1 to [`MAX_EXPORT_REPORTS`].
    pub limit: usize,
    /// Continue stored reports strictly after this local report id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_report_id: Option<ReportId>,
    /// Continue outbox reports strictly after this outbox row id (when set, stored reports are
    /// already exhausted and only outbox rows are scanned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_outbox_id: Option<u64>,
}

impl Default for ExportReportsRequest {
    fn default() -> Self {
        Self {
            limit: MAX_EXPORT_REPORTS,
            after_report_id: None,
            after_outbox_id: None,
        }
    }
}

impl ExportReportsRequest {
    /// Check the export limit.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLimit`] when zero or above [`MAX_EXPORT_REPORTS`].
    pub const fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.limit == 0 || self.limit > MAX_EXPORT_REPORTS {
            Err(FeedbackValidationError::InvalidLimit)
        } else {
            Ok(())
        }
    }
}

/// One bounded page of exported reports with pagination cursors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportReportsPage {
    /// Exported reports in this page.
    pub reports: Vec<ExportedReport>,
    /// Cursor to pass as [`ExportReportsRequest::after_report_id`] for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_report_id: Option<ReportId>,
    /// Cursor to pass as [`ExportReportsRequest::after_outbox_id`] for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_outbox_id: Option<u64>,
    /// Whether additional stored or outbox reports remain beyond this page.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_more: bool,
}

/// One exported report with its provenance and optional transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedReport {
    /// Local report id when stored in the local reports table; absent for outbox-only reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ReportId>,
    /// When the report was recorded, in Unix milliseconds.
    pub at_ms: u64,
    /// Existing idempotency key, when the report already carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    /// What was reported.
    pub report: AgentReport,
    /// Who reported it and from where.
    pub reporter: Reporter,
    /// Captured session transcript, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<OccurrenceTranscript>,
    /// Intended remote feedback service origin when exported from an offline outbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_origin: Option<String>,
    /// True when exported from an outbox entry whose intended remote destination is unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub destination_unknown: bool,
    /// Authority of the originating session store that owns `reporter.session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

const fn default_true() -> bool {
    true
}

/// Summary of flushing locally queued offline reports to a remote feedback service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxFlushResult {
    /// Reports delivered to the remote service during this pass.
    pub sent: u32,
    /// Reports still waiting in the local outbox (including deferred retries and other targets).
    pub pending: u32,
    /// Reports whose delivery failed during this pass (transient or permanent).
    pub failed: u32,
    /// Reports currently quarantined in the local outbox after permanent service rejection.
    #[serde(default)]
    pub quarantined: u32,
    /// Most recent delivery failure reason, when actionable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Whether the active backend allows owner-level triage/settlement operations.
    ///
    /// `false` for machine-scoped remote credentials or when the remote capability check cannot
    /// confirm owner access, so background workers skip owner-only routes.
    #[serde(default = "default_true")]
    pub owner_access: bool,
}

impl Default for OutboxFlushResult {
    fn default() -> Self {
        Self {
            sent: 0,
            pending: 0,
            failed: 0,
            quarantined: 0,
            last_error: None,
            owner_access: true,
        }
    }
}

/// How an occurrence was matched to its item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matcher {
    /// The report that created the item.
    Origin,
    /// Equal canonical fingerprints, or an earlier report of the same shape from this session.
    Fingerprint,
    /// A fingerprint and entities learned from an earlier decision.
    Alias,
    /// Deterministic similarity of entities, error template and text.
    Similarity,
    /// The intake agent decided.
    Llm,
    /// A person or an agent attached it directly.
    Manual,
}

impl Matcher {
    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Origin => "origin",
            Self::Fingerprint => "fingerprint",
            Self::Alias => "alias",
            Self::Similarity => "similarity",
            Self::Llm => "llm",
            Self::Manual => "manual",
        }
    }

    /// Parse a stable name; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Origin,
            Self::Fingerprint,
            Self::Alias,
            Self::Similarity,
            Self::Llm,
            Self::Manual,
        ]
        .into_iter()
        .find(|matcher| matcher.as_str() == value)
    }

    /// Whether the deterministic filter made the match without a model or a person.
    #[must_use]
    pub const fn is_automatic(self) -> bool {
        matches!(self, Self::Fingerprint | Self::Alias | Self::Similarity)
    }
}

/// One session's experience of an item's problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occurrence {
    /// Stable identity.
    pub id: u64,
    /// The report it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<ReportId>,
    /// Who reported it.
    pub reporter: Reporter,
    /// Application it happened in.
    pub app: String,
    /// When it first happened in this session, in Unix milliseconds.
    pub at_ms: u64,
    /// When it last happened in this session, in Unix milliseconds.
    pub last_at_ms: u64,
    /// Times it happened in this session, from 1.
    pub repeat_count: u32,
    /// Short context: the report's title.
    pub context: String,
    /// The report's evidence, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// How it was matched.
    pub matcher: Matcher,
    /// Match score in thousandths; 1000 for exact matches.
    pub score_permille: u16,
    /// Why it matched, such as `fingerprint=tool_unavailable:page_create`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    /// The item it was on before a merge moved it, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<FeedbackId>,
    /// Whether this occurrence has a stored session transcript snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_transcript: bool,
    /// Size of the stored transcript snapshot in bytes, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_bytes: Option<u64>,
    /// Whether the stored transcript snapshot was truncated to the size limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transcript_truncated: bool,
}

impl Occurrence {
    /// Whether the deterministic filter attached it.
    #[must_use]
    pub const fn is_automatic(&self) -> bool {
        self.matcher.is_automatic()
    }
}

/// How often and how widely an item's problem happened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccurrenceSummary {
    /// Reports of it, counting repeats within a session.
    pub count: u32,
    /// Distinct sessions that reported it.
    pub sessions: u32,
    /// First report, in Unix milliseconds.
    pub first_seen_ms: u64,
    /// Latest report, in Unix milliseconds.
    pub last_seen_ms: u64,
}

/// Where a report stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportState {
    /// Saved, not yet compared with existing items.
    Received,
    /// Waiting for the intake agent to decide.
    Pending,
    /// Recorded as an occurrence of an existing item.
    Attached,
    /// Filed as a new item.
    Filed,
    /// Would create a new item, but a cap on new items was reached; kept for later.
    Held,
}

impl ReportState {
    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Pending => "pending",
            Self::Attached => "attached",
            Self::Filed => "filed",
            Self::Held => "held",
        }
    }

    /// Parse a stable name; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Received,
            Self::Pending,
            Self::Attached,
            Self::Filed,
            Self::Held,
        ]
        .into_iter()
        .find(|state| state.as_str() == value)
    }
}

/// What settled a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// The deterministic filter, without a model. Also recorded when a report the intake agent
    /// never decided is filed as new.
    Filter,
    /// The intake agent.
    Llm,
    /// A person or an agent, directly.
    Manual,
}

impl DecidedBy {
    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filter => "filter",
            Self::Llm => "llm",
            Self::Manual => "manual",
        }
    }

    /// Parse a stable name; `None` when unrecognized.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Filter, Self::Llm, Self::Manual]
            .into_iter()
            .find(|by| by.as_str() == value)
    }
}

/// A report as stored, with how it was settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredReport {
    /// Identity.
    pub id: ReportId,
    /// When it was received, in Unix milliseconds.
    pub at_ms: u64,
    /// What was reported.
    pub report: AgentReport,
    /// Who reported it.
    pub reporter: Reporter,
    /// The canonical fingerprint, when the report has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Fingerprint>,
    /// Where it stands.
    pub state: ReportState,
    /// The item it was attached to or filed as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<FeedbackId>,
    /// What settled it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<DecidedBy>,
    /// Best score against existing items, in thousandths, when it was scored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_permille: Option<u16>,
    /// Why, such as the signals of the best match or the intake agent's reasoning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
    /// Why it is held, while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<String>,
    /// Why the last attempt to have the intake agent decide it failed. Kept when the report was
    /// then filed or held without a decision; gone once a new turn starts or the agent decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// What filing a report did, at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportReceipt {
    /// The stored report.
    pub report: ReportId,
    /// Where it stands.
    pub state: ReportState,
    /// The item it was attached to or filed as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<FeedbackId>,
    /// One line for the reporter, such as `received as r-17; +1 on fb-31`.
    pub message: String,
    /// True when this submission matched an already-recorded delivery (`delivery_id`) and
    /// returned its previously settled receipt without creating a new report or occurrence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
}

/// Filters for listing stored reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportQuery {
    /// Only this report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ReportId>,
    /// Any of these states; all when empty.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub states: BTreeSet<ReportState>,
    /// Reports from this session only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Maximum reports returned, from 1 to [`crate::MAX_DISPATCH_BATCH`].
    pub limit: usize,
}

impl Default for ReportQuery {
    fn default() -> Self {
        Self {
            id: None,
            states: BTreeSet::new(),
            session_id: None,
            limit: 25,
        }
    }
}

impl ReportQuery {
    /// Check the report limit.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReportLimit`] when the limit is zero or above
    /// [`crate::MAX_DISPATCH_BATCH`].
    pub const fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.limit == 0 || self.limit > crate::MAX_DISPATCH_BATCH {
            return Err(FeedbackValidationError::InvalidReportLimit);
        }
        Ok(())
    }
}

/// What the intake agent decided about one report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum AdjudicationDecision {
    /// Record it as an occurrence of an existing item.
    Attach {
        /// The item.
        item: FeedbackId,
    },
    /// File it as a new, distinct item.
    New,
    /// File it as a new item linked `related` to others.
    Related {
        /// The related items.
        items: Vec<FeedbackId>,
    },
}

/// Settle a report the intake agent adjudicated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicateReportRequest {
    /// The report.
    pub report: ReportId,
    /// The decision.
    #[serde(flatten)]
    pub decision: AdjudicationDecision,
    /// Why, recorded in the item's history.
    pub reasoning: String,
}

impl AdjudicateReportRequest {
    /// Check the reasoning and the related list.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidNote`] for empty or oversized reasoning, or
    /// [`FeedbackValidationError::InvalidRelated`] for an empty or oversized related list.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_note(&self.reasoning)?;
        if let AdjudicationDecision::Related { items } = &self.decision
            && (items.is_empty() || items.len() > MAX_RELATED)
        {
            return Err(FeedbackValidationError::InvalidRelated);
        }
        Ok(())
    }
}

/// Merge `loser` into `survivor`: its occurrences and notes move, and it becomes
/// [`FeedbackStatus::Merged`](crate::FeedbackStatus::Merged), pointing at the survivor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeFeedbackRequest {
    /// The item that remains.
    pub survivor: FeedbackId,
    /// The item merged away.
    pub loser: FeedbackId,
    /// Why they are the same problem.
    pub reasoning: String,
}

impl MergeFeedbackRequest {
    /// Check the pair and the reasoning.
    ///
    /// # Errors
    /// [`FeedbackValidationError::SelfLink`] when both are the same item, or
    /// [`FeedbackValidationError::InvalidNote`] for empty or oversized reasoning.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.survivor == self.loser {
            return Err(FeedbackValidationError::SelfLink);
        }
        validate_note(&self.reasoning)
    }
}

/// Undo the merge that merged `item` away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmergeFeedbackRequest {
    /// The merged item to restore.
    pub item: FeedbackId,
    /// Why. The store does not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Detach an occurrence, whose report goes back to the intake agent.
///
/// The filter stops matching that report's fingerprint and entities to the item. The occurrence that created
/// the item cannot be detached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachOccurrenceRequest {
    /// The item.
    pub item: FeedbackId,
    /// The occurrence.
    pub occurrence: u64,
    /// Why it is not this item's problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Clear an item's suspected regression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearRegressionRequest {
    /// The item.
    pub item: FeedbackId,
}

/// One candidate item shown to the intake agent beside a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationCandidate {
    /// The item, redacted, with its latest history and occurrences.
    pub item: FeedbackItem,
    /// The filter's score against the report, in thousandths.
    pub score_permille: u16,
    /// The filter's signals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
}

/// One report for the intake agent to decide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationCase {
    /// The report.
    pub report: StoredReport,
    /// The shortlisted items, best first.
    pub candidates: Vec<AdjudicationCandidate>,
    /// A spot-check of a decision the filter already made; the decision stands whatever the
    /// intake agent's verdict, which is only recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audit: bool,
}

/// Lease the next batch of undecided reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAdjudicationRequest {
    /// Who is dispatching, unique per dispatcher.
    pub holder: String,
    /// How long the lease lasts, at most [`crate::MAX_LEASE_MS`].
    pub lease_ms: u64,
    /// Most reports, at most [`MAX_ADJUDICATION_BATCH`].
    pub limit: usize,
    /// Lease even before a retry delay passed, as a dispatcher that just started does.
    #[serde(default)]
    pub ignore_retry_delay: bool,
}

impl LeaseAdjudicationRequest {
    /// Check the holder, lease length and limit.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLease`] or [`FeedbackValidationError::InvalidLimit`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        crate::validate_lease(&self.holder, self.lease_ms)?;
        if self.limit > MAX_ADJUDICATION_BATCH {
            return Err(FeedbackValidationError::InvalidLimit);
        }
        validate_batch(self.limit)
    }
}

/// Start of the idempotency key of a batch's intake turn; the batch key and the generation
/// follow.
pub const BATCH_KEY_PREFIX: &str = "feedback-reports:";

/// Reports leased together for one intake turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationBatch {
    /// Batch identity; the intake turn's idempotency key derives from it.
    pub key: String,
    /// Delivery generation of the batch, from 1.
    pub generation: u32,
    /// The lease holder.
    pub holder: String,
    /// The reports and their candidates.
    pub cases: Vec<AdjudicationCase>,
}

impl AdjudicationBatch {
    /// The idempotency key of this generation's intake turn.
    #[must_use]
    pub fn idempotency_key(&self) -> String {
        format!("{BATCH_KEY_PREFIX}{}:{}", self.key, self.generation)
    }
}

/// A leased batch's intake turn was admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationStartedRequest {
    /// The batch.
    pub key: String,
    /// The lease holder.
    pub holder: String,
    /// The intake session.
    pub session_id: String,
    /// The admitted turn.
    pub turn_id: String,
    /// Authority of the session store that owns `session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl AdjudicationStartedRequest {
    /// Check the references.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`] or [`FeedbackValidationError::InvalidLease`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        crate::validate_holder(&self.holder)?;
        validate_reference(&self.key)?;
        validate_reference(&self.session_id)?;
        validate_reference(&self.turn_id)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// A leased batch could not be delivered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationFailedRequest {
    /// The batch.
    pub key: String,
    /// The lease holder.
    pub holder: String,
    /// What went wrong, recorded on the batch's reports.
    pub reason: String,
    /// Retry after a delay; otherwise its undecided reports are filed as new items, subject to
    /// the caps, and its audits are dropped.
    pub retry: bool,
}

/// An admitted intake turn whose end has not been recorded yet; its reports may all be decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedAdjudication {
    /// The batch.
    pub key: String,
    /// The intake session.
    pub session_id: String,
    /// The admitted turn.
    pub turn_id: String,
    /// Authority of the session store that owns `session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

/// Ask whether reports wait for one generation of a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationDeliveryRequest {
    /// The batch.
    pub key: String,
    /// The generation, from 1.
    pub generation: u32,
}

/// Reports wait for a generation of a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationDelivery {
    /// The admitted turn; absent while its admission has not been recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// A batch's intake turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationTurnEndedRequest {
    /// The batch.
    pub key: String,
    /// The turn that ended.
    pub turn_id: String,
    /// How it ended. For a batch, undecided reports are delivered again after a failed or
    /// finished turn, up to [`crate::MAX_TRIAGE_GENERATIONS`] turns. After that, or when
    /// cancelled, they are filed as new items, subject to the caps, and audits are dropped. A
    /// turn that never started does not count.
    pub ending: IntakeTurnEnding,
    /// What happened, recorded on the reports it left undecided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Tokens the turn used, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// Authority of the session store that owns this started adjudication turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl AdjudicationTurnEndedRequest {
    /// Check the references.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_reference(&self.key)?;
        validate_reference(&self.turn_id)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// Ask for settled reports whose session has not been told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeQuery {
    /// Most notices, at most [`crate::MAX_DISPATCH_BATCH`].
    pub limit: usize,
    /// Authority of the calling session store; only notices belonging to this store match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl NoticeQuery {
    /// Check the limit and optional session authority.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidLimit`] or [`FeedbackValidationError::InvalidReference`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        crate::validate_batch(self.limit)?;
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// One line telling a session what became of its report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportNotice {
    /// The report.
    pub report: ReportId,
    /// The session that filed it.
    pub session_id: String,
    /// Machine provenance of the reporting session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// Authority of the reporting session store that owns `session_id`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
    /// The line, such as `Filed fb-31: page tools missing` or `+1 on fb-31: …`.
    pub text: String,
}

/// Notices that were shown, or that can never be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticesShownRequest {
    /// The reports.
    pub reports: Vec<ReportId>,
    /// Authority of the reporting session store acknowledging these notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<String>,
}

impl NoticesShownRequest {
    /// Check the optional session authority.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidReference`].
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if let Some(authority) = &self.session_authority {
            validate_reference(authority)?;
        }
        Ok(())
    }
}

/// How reports were settled, and what deduplication cost.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackStats {
    /// Reports received.
    pub reports: u64,
    /// Attached by the filter without a model.
    pub filter_attached: u64,
    /// Filed as new by the filter, including reports the intake agent never decided.
    pub filter_filed: u64,
    /// Settled by the intake agent.
    pub llm_decided: u64,
    /// Of those, attached.
    pub llm_attached: u64,
    /// Settled directly by a person or an agent.
    pub manual: u64,
    /// Waiting for the intake agent, or saved and not yet settled.
    pub pending: u64,
    /// Held by a cap on new items.
    pub held: u64,
    /// Occurrences the filter attached, still or once.
    pub automatic_attaches: u64,
    /// Of those, later detached.
    pub automatic_detached: u64,
    /// Merges made.
    pub merges: u64,
    /// Of those, undone.
    pub merges_undone: u64,
    /// Intake turns spent deciding reports.
    pub llm_turns: u64,
    /// Tokens those turns used, where known.
    pub llm_tokens: u64,
    /// Filter decisions the intake agent spot-checked.
    pub audits: u64,
    /// Of those, where its verdict differed.
    pub audit_disagreements: u64,
    /// Values of the report policy's configuration that are wrong, each with the default used
    /// instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_problems: Vec<String>,
}

/// Limits and thresholds for reports, from plugin configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportPolicy {
    /// New items one session's reports may create.
    pub max_new_per_session: u32,
    /// New items agent and detector reports may create per day, across sessions.
    pub max_new_per_day: u32,
    /// Score, in thousandths, at or above which a report attaches without the intake agent,
    /// given supporting evidence and none against.
    pub attach_threshold: u16,
    /// Score, in thousandths, below which a report is new without the intake agent.
    pub review_threshold: u16,
    /// Thousandths of filter attaches the intake agent spot-checks; 0 turns audits off.
    pub audit_sample: u16,
}

impl Default for ReportPolicy {
    fn default() -> Self {
        Self {
            max_new_per_session: 3,
            max_new_per_day: 20,
            attach_threshold: 850,
            review_threshold: 350,
            audit_sample: 0,
        }
    }
}

impl ReportPolicy {
    /// Check that thresholds are ordered and in range, and the audit sample is in range.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidPolicy`] when they are not.
    pub const fn validate(&self) -> Result<(), FeedbackValidationError> {
        if self.attach_threshold > 1000
            || self.review_threshold > self.attach_threshold
            || self.audit_sample > 1000
        {
            Err(FeedbackValidationError::InvalidPolicy)
        } else {
            Ok(())
        }
    }
}

/// Check a signal list: at most [`MAX_SIGNALS`] single-line signals of at most
/// [`MAX_SIGNAL_BYTES`].
///
/// # Errors
/// [`FeedbackValidationError::InvalidNote`] when out of bounds.
pub fn validate_signals(signals: &[String]) -> Result<(), FeedbackValidationError> {
    if signals.len() > MAX_SIGNALS
        || signals.iter().any(|signal| {
            signal.is_empty() || signal.len() > MAX_SIGNAL_BYTES || signal.contains('\n')
        })
    {
        Err(FeedbackValidationError::InvalidNote)
    } else {
        Ok(())
    }
}

/// `text` cut to at most `max` bytes on a character boundary.
#[must_use]
pub fn clip(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_ids_round_trip_through_their_display_form() {
        assert_eq!(ReportId(17).to_string(), "r-17");
        assert_eq!("r-17".parse::<ReportId>(), Ok(ReportId(17)));
        assert_eq!("R-17".parse::<ReportId>(), Ok(ReportId(17)));
        assert_eq!("17".parse::<ReportId>(), Ok(ReportId(17)));
        assert!("r-0".parse::<ReportId>().is_err());
        assert!("fb-1".parse::<ReportId>().is_err());
    }

    #[test]
    fn fingerprints_parse_only_the_canonical_form() {
        let fingerprint: Fingerprint = "tool_unavailable:page_create".parse().unwrap();
        assert_eq!(fingerprint.kind, FingerprintKind::ToolUnavailable);
        assert_eq!(fingerprint.to_string(), "tool_unavailable:page_create");
        assert!(
            "Tool_Unavailable:page_create"
                .parse::<Fingerprint>()
                .is_err()
        );
        assert!("unknown_kind:x".parse::<Fingerprint>().is_err());
        assert!("tool_error:".parse::<Fingerprint>().is_err());
        assert!("tool_error:has space".parse::<Fingerprint>().is_err());
        let json = serde_json::to_string(&fingerprint).unwrap();
        assert_eq!(json, "\"tool_unavailable:page_create\"");
        assert_eq!(
            serde_json::from_str::<Fingerprint>(&json).unwrap(),
            fingerprint
        );
    }

    #[test]
    fn people_cannot_be_impersonated_by_reports() {
        let request = ReportFeedbackRequest {
            report: AgentReport {
                app: "bcode".into(),
                title: "page tools missing".into(),
                what_happened: "page_create was not offered".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter::new(ReporterKind::Person),
            delivery_id: None,
            transcript: None,
            reported_at_ms: None,
            imported: false,
            target_origin: None,
            destination_unknown: false,
            session_authority: None,
        };
        assert_eq!(
            request.validate(),
            Err(FeedbackValidationError::InvalidReporter)
        );
        let agent = ReportFeedbackRequest {
            reporter: Reporter::new(ReporterKind::Agent),
            ..request
        };
        assert_eq!(agent.validate(), Ok(()));
    }

    #[test]
    fn policies_need_ordered_thresholds() {
        assert_eq!(ReportPolicy::default().validate(), Ok(()));
        let inverted = ReportPolicy {
            review_threshold: 900,
            attach_threshold: 800,
            ..ReportPolicy::default()
        };
        assert_eq!(
            inverted.validate(),
            Err(FeedbackValidationError::InvalidPolicy)
        );
    }

    #[test]
    fn report_queries_keep_their_own_limit() {
        let report = |limit| ReportQuery {
            limit,
            ..ReportQuery::default()
        };
        assert_eq!(report(1).validate(), Ok(()));
        assert_eq!(report(crate::MAX_DISPATCH_BATCH).validate(), Ok(()));
        assert_eq!(
            report(crate::MAX_DISPATCH_BATCH + 1).validate(),
            Err(FeedbackValidationError::InvalidReportLimit)
        );
        assert_eq!(
            report(0).validate(),
            Err(FeedbackValidationError::InvalidReportLimit)
        );
        assert_eq!(
            FeedbackValidationError::InvalidReportLimit.to_string(),
            format!("report limit must be 1-{}", crate::MAX_DISPATCH_BATCH)
        );

        // The item list keeps its separate limit of 100.
        let list = |limit| crate::FeedbackQuery {
            limit,
            ..crate::FeedbackQuery::default()
        };
        assert_eq!(list(crate::MAX_PAGE_LIMIT).validate(), Ok(()));
        assert_eq!(
            list(crate::MAX_PAGE_LIMIT + 1).validate(),
            Err(FeedbackValidationError::InvalidLimit)
        );
    }
}
