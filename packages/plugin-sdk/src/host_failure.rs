//! Best-effort notification of host-observed tool and plugin failures.
//!
//! The host reports normalized facts about failures it observes while routing model tool
//! calls and discovering plugin tools. Observers receive the facts without model
//! involvement and decide on their own what, if anything, to record.
//!
//! # Compatibility
//!
//! * The interface identifier carries the contract version. Additive changes keep it.
//! * Observers must tolerate unrecognized fields and unrecognized [`HostFailureKind`]
//!   values; an unknown kind decodes as [`HostFailureKind::Unknown`] and should be ignored.
//! * Delivery is fire-and-forget, deduplicated, rate-limited, and not durable. Observers
//!   must not infer that an absent notification means an absent failure.
//! * The host ignores the observer's response payload and any error it returns.
use serde::{Deserialize, Serialize};

/// Multi-provider observer interface. Missing observers are a no-op.
pub const INTERFACE_ID: &str = "bcode.host-failure-observer/v1";
/// Observe one host failure fact; the request payload is a [`HostFailure`].
pub const OP_OBSERVE: &str = "observe";
/// Maximum byte length of [`HostFailure::summary`].
pub const MAX_SUMMARY_BYTES: usize = 200;
/// Maximum byte length of the identifier fields of a [`HostFailure`].
pub const MAX_IDENTIFIER_BYTES: usize = 128;

/// Category of a host-observed failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFailureKind {
    /// The model called a tool that is unknown or not offered to the turn.
    UnknownTool,
    /// The tool owner rejected the call's arguments.
    ArgumentsRejected,
    /// The tool's preparation or invocation failed in the host or plugin runtime, as
    /// distinct from a tool reporting an ordinary error result.
    InvocationFailed,
    /// A plugin could not contribute its tools.
    PluginUnavailable,
    /// A kind introduced by a newer host; observers should ignore it.
    #[serde(other)]
    Unknown,
}

impl HostFailureKind {
    /// Stable wire name of this kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::ArgumentsRejected => "arguments_rejected",
            Self::InvocationFailed => "invocation_failed",
            Self::PluginUnavailable => "plugin_unavailable",
            Self::Unknown => "unknown",
        }
    }
}

/// Normalized, secret-safe failure fact.
///
/// Fields carry identifiers and stable codes only; never tool output, provider output,
/// arguments, or raw error text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFailure {
    /// Session in which the failure occurred, when one applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Failure category.
    pub kind: HostFailureKind,
    /// Tool name involved, bounded to [`MAX_IDENTIFIER_BYTES`] identifier characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Plugin involved, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// Short stable code such as `panic`, `internal`, `preparation`, or `timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    /// Bounded description built from codes and class names, at most
    /// [`MAX_SUMMARY_BYTES`] bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl HostFailure {
    /// Construct a fact of `kind` with no optional facts.
    #[must_use]
    pub const fn new(kind: HostFailureKind) -> Self {
        Self {
            session_id: None,
            kind,
            tool_name: None,
            plugin_id: None,
            failure_class: None,
            summary: None,
        }
    }
}

/// Reduce untrusted text to a bounded identifier.
///
/// Keeps ASCII alphanumerics and `_ - . : /`, replaces other characters with `_`, and
/// truncates to [`MAX_IDENTIFIER_BYTES`]. Returns `None` for empty input.
#[must_use]
pub fn bounded_identifier(value: &str) -> Option<String> {
    let bounded = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.' | ':' | '/')
            {
                character
            } else {
                '_'
            }
        })
        .take(MAX_IDENTIFIER_BYTES)
        .collect::<String>();
    (!bounded.is_empty()).then_some(bounded)
}

/// Bound a summary to [`MAX_SUMMARY_BYTES`] on a character boundary.
#[must_use]
pub fn bounded_summary(value: &str) -> String {
    let end = value.floor_char_boundary(value.len().min(MAX_SUMMARY_BYTES));
    value[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{HostFailure, HostFailureKind, bounded_identifier, bounded_summary};

    #[test]
    fn unknown_kinds_and_fields_decode_for_forward_compatibility() {
        let failure: HostFailure = serde_json::from_value(serde_json::json!({
            "kind": "future_kind",
            "future_field": 1,
        }))
        .unwrap();
        assert_eq!(failure.kind, HostFailureKind::Unknown);
        let round_trip: HostFailure = serde_json::from_value(
            serde_json::to_value(HostFailure::new(HostFailureKind::ArgumentsRejected)).unwrap(),
        )
        .unwrap();
        assert_eq!(round_trip.kind, HostFailureKind::ArgumentsRejected);
    }

    #[test]
    fn bounding_limits_identifiers_and_summaries() {
        assert_eq!(bounded_identifier("read file\n"), Some("read_file_".into()));
        assert_eq!(bounded_identifier(""), None);
        assert_eq!(bounded_identifier(&"x".repeat(400)).unwrap().len(), 128);
        assert!(bounded_summary(&"é".repeat(400)).len() <= 200);
    }
}
