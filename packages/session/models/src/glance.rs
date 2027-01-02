//! Bounded card-band session glances served from derived state.
//!
//! A glance summarizes one session for presentation at low zoom: title, activity, selected
//! model, usage totals, a short preview of the latest transcript message, a bounded direct-child
//! count, and pending interaction counts. Every field comes from existing derived projections
//! and in-memory runtime observations; producing a glance never replays or repairs history.
//! Missing, stale, or damaged derived state is reported through `coverage` and `issues` rather
//! than failing an entire batch.

use crate::{SessionActivity, SessionActivityCoverage, SessionId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum sessions in one glance batch or glance watch scope.
pub const MAX_SESSION_GLANCE_BATCH: usize = 64;
/// Maximum UTF-8 bytes retained in one glance preview.
pub const MAX_SESSION_GLANCE_PREVIEW_BYTES: usize = 512;
/// Direct-child candidates examined per glance; larger families report `more`.
pub const MAX_SESSION_GLANCE_CHILD_PROBE: usize = 128;
/// Latest transcript items examined when selecting a preview.
pub const SESSION_GLANCE_PREVIEW_SCAN: usize = 8;

/// One bounded glance batch request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceRequest {
    /// Distinct sessions, in requested order. Between one and [`MAX_SESSION_GLANCE_BATCH`].
    pub session_ids: Vec<SessionId>,
}

impl SessionGlanceRequest {
    /// Validate the request bounds before any storage access.
    ///
    /// # Errors
    /// Returns a message when the batch is empty, too large, or contains duplicates.
    pub fn validate(&self) -> Result<(), String> {
        validate_glance_ids(&self.session_ids)
    }
}

/// Validate a glance id list used by a batch or a watch scope.
///
/// # Errors
/// Returns a message when the list is empty, too large, or contains duplicates.
pub fn validate_glance_ids(ids: &[SessionId]) -> Result<(), String> {
    if ids.is_empty() || ids.len() > MAX_SESSION_GLANCE_BATCH {
        return Err(format!(
            "glance requires between 1 and {MAX_SESSION_GLANCE_BATCH} sessions"
        ));
    }
    let distinct = ids.iter().collect::<std::collections::BTreeSet<_>>();
    if distinct.len() != ids.len() {
        return Err("glance session ids must be distinct".into());
    }
    Ok(())
}

/// Usage totals read from the session's maintained usage projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceUsage {
    /// Cumulative metered tokens across every represented request.
    pub cumulative_metered_tokens: u64,
    /// Estimated cost totals, in micro-units, grouped by ISO 4217 currency code.
    pub totals_micros: BTreeMap<String, u64>,
    /// Whether every represented request has a complete cost estimate.
    pub cost_complete: bool,
}

/// Who authored the previewed transcript item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionGlancePreviewRole {
    /// The latest assistant message or result.
    Assistant,
    /// The latest user prompt, when no later assistant message exists.
    User,
}

/// Bounded preview of the latest transcript message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlancePreview {
    /// Author of the previewed item.
    pub role: SessionGlancePreviewRole,
    /// At most [`MAX_SESSION_GLANCE_PREVIEW_BYTES`] UTF-8 bytes, cut on a character boundary.
    pub text: String,
    /// Whether `text` was shortened.
    pub truncated: bool,
}

/// How a session's last turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SessionGlanceOutcome {
    /// It ran to its end.
    Completed,
    /// Somebody ended it.
    Interrupted,
    /// It ended with an error.
    Failed {
        /// What went wrong, bounded, when the session recorded it.
        reason: Option<String>,
    },
    /// The use of its model is limited. It ended for that, or waits to try again.
    UsageLimit {
        /// What the provider said, bounded, when it is known.
        reason: Option<String>,
        /// When the limit ends, in milliseconds since the Unix epoch, when it is known.
        until_ms: Option<u64>,
        /// Whether the session goes on by itself then. Otherwise its turn is over, and somebody has
        /// to go on with it.
        #[serde(default)]
        goes_on: bool,
    },
    /// No end is recorded. The turn runs, or was cut off.
    Unfinished,
}

impl SessionGlanceOutcome {
    /// Whether a usage limit holds the session at `now_ms`, in milliseconds since the Unix epoch.
    ///
    /// `running` tells whether its turn runs. That may stay open although the limit stopped it, so it
    /// only counts as work once the limit has ended or when nobody knows when it ends.
    #[must_use]
    pub fn is_at_usage_limit(&self, running: bool, now_ms: u64) -> bool {
        matches!(self, Self::UsageLimit { until_ms, goes_on, .. }
            if *goes_on || !running || until_ms.is_some_and(|until| until > now_ms))
    }
}

/// What the agent of a session signs in with, where it has several sign-ins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceSignIn {
    /// Its name in the settings.
    pub name: String,
    /// What the harness calls that kind of sign-in.
    pub title: String,
    /// Whether its use costs money or credit.
    pub costs: bool,
    /// Why it is this one, in plain words.
    pub reason: String,
}

/// Who works in a session and what came of it last, read from its newest events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceWork {
    /// The harness instance that does the work. Absent for Bcode's own agent.
    #[serde(default)]
    pub harness: Option<String>,
    /// When the session last recorded work, in milliseconds since the Unix epoch. Clients that
    /// come and go, titles and diagnostics do not count.
    #[serde(default)]
    pub last_activity_ms: Option<u64>,
    /// Latest turn text or active harness tool label, at most [`MAX_SESSION_GLANCE_PREVIEW_BYTES`].
    #[serde(default)]
    pub last_text: Option<String>,
    /// How the last turn ended. Absent when there was none, or when it is not known.
    #[serde(default)]
    pub outcome: Option<SessionGlanceOutcome>,
    /// What the agent signs in with. Absent when it has only one way, or does not run.
    #[serde(default)]
    pub sign_in: Option<SessionGlanceSignIn>,
}

/// Derived per-session state read by the session owner for a glance.
///
/// This is a projection read, not canonical state, and carries its own degradation reasons.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceProjection {
    /// Selected provider plugin, when known.
    pub provider_plugin_id: Option<String>,
    /// Selected model, when known.
    pub model_id: Option<String>,
    /// Usage totals, when the usage projection is current.
    pub usage: Option<SessionGlanceUsage>,
    /// Latest message preview, when the transcript projection is current and has one.
    pub preview: Option<SessionGlancePreview>,
    /// Who works in the session and what came of it last.
    #[serde(default)]
    pub work: SessionGlanceWork,
    /// Reasons that individual fields are unavailable or stale.
    pub issues: Vec<String>,
}

/// Selected model presentation for a glance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceModel {
    /// Selected provider plugin, when known.
    pub provider_plugin_id: Option<String>,
    /// Selected model id.
    pub model_id: String,
    /// Presentation label configured for this selection, when one exists.
    pub display_name: Option<String>,
}

/// Bounded direct-child count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceChildren {
    /// Direct children observed in the bounded candidate window.
    pub observed: u32,
    /// More candidates exist beyond the window; `observed` is a lower bound.
    pub more: bool,
    /// Whether the parent's relationship index is trustworthy. False does not prove absence.
    pub complete: bool,
}

/// Card-band state for one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlance {
    /// Observed session.
    pub session_id: SessionId,
    /// Immutable direct parent, when verified.
    pub parent_id: Option<SessionId>,
    /// Resolved display title, when any.
    pub title: Option<String>,
    /// Canonical summary update time.
    pub updated_at_ms: u64,
    /// Own-session activity facts and evidence, including the current operation label.
    pub activity: SessionActivity,
    /// Selected model, when known.
    pub model: Option<SessionGlanceModel>,
    /// Usage totals, when available.
    pub usage: Option<SessionGlanceUsage>,
    /// Latest message preview, when available.
    pub preview: Option<SessionGlancePreview>,
    /// Bounded direct-child count.
    pub children: SessionGlanceChildren,
    /// Pending permission and user-input requests observed for this session.
    pub pending_interactions: u32,
    /// Who works in the session and what came of it last.
    #[serde(default)]
    pub work: SessionGlanceWork,
    /// `Complete` when every field was read from current state; otherwise `Degraded`.
    pub coverage: SessionActivityCoverage,
    /// Reasons for degraded coverage.
    pub issues: Vec<String>,
}

/// One requested glance; failures are per session and never fail the batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceEntry {
    /// Requested session.
    pub session_id: SessionId,
    /// The glance, or a normalized failure such as an absent or damaged session.
    pub glance: Result<SessionGlance, crate::application::SessionApplicationFailure>,
}

/// Glances in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGlanceBatch {
    /// One entry per requested session, in request order.
    pub entries: Vec<SessionGlanceEntry>,
    /// Observation wall-clock timestamp, not an execution generation.
    pub observed_at_ms: u64,
}

/// Cut `text` to at most `max_bytes` UTF-8 bytes on a character boundary.
///
/// Surrounding whitespace is trimmed first; the returned flag says whether text was then cut.
#[must_use]
pub fn bounded_preview_text(text: &str, max_bytes: usize) -> (String, bool) {
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes {
        return (trimmed.to_owned(), false);
    }
    let mut end = max_bytes;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    (trimmed[..end].to_owned(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_rejects_empty_oversized_and_duplicate_batches() {
        let id = SessionId::new();
        assert!(validate_glance_ids(&[]).is_err());
        assert!(validate_glance_ids(&[id, id]).is_err());
        let many = (0..=MAX_SESSION_GLANCE_BATCH)
            .map(|_| SessionId::new())
            .collect::<Vec<_>>();
        assert!(validate_glance_ids(&many).is_err());
        assert!(validate_glance_ids(&many[..MAX_SESSION_GLANCE_BATCH]).is_ok());
    }

    #[test]
    fn preview_cuts_on_character_boundaries() {
        assert_eq!(bounded_preview_text("  hi  ", 8), ("hi".into(), false));
        let (text, truncated) = bounded_preview_text("ééé", 3);
        assert_eq!(text, "é");
        assert!(truncated);
        let (text, truncated) = bounded_preview_text("🙂🙂", 5);
        assert_eq!(text, "🙂");
        assert!(truncated);
    }
}
