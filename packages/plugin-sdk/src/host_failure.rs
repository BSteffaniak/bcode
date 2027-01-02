//! Best-effort notification of host-observed tool and plugin failures.
//!
//! The host reports normalized facts about failures it observes while routing model tool
//! calls and discovering plugin tools. Observers receive the facts without model
//! involvement and decide on their own what, if anything, to record.
//!
//! The contract (`host-failure-observer/v1`) is declared in `bpdl/host-failure.bpdl`; facts
//! cross as its generated client's checked frames.
//!
//! * Delivery is fire-and-forget, deduplicated, rate-limited, and not durable. Observers
//!   must not infer that an absent notification means an absent failure.
//! * The host ignores the observer's response payload and any error it returns.
/// The host-failure observer contract generated from `bpdl/host-failure.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/host_failure.rs"));
}

/// Interface identity, operations and endpoints of `host-failure-observer/v1`.
pub use bpdl::host_failure_observer as contract;
pub use bpdl::host_failure_observer::{HostFailure, HostFailureKind};

/// Maximum byte length of [`HostFailure::summary`].
pub const MAX_SUMMARY_BYTES: usize = 200;
/// Maximum byte length of the identifier fields of a [`HostFailure`].
pub const MAX_IDENTIFIER_BYTES: usize = 128;

impl HostFailureKind {
    /// Stable wire name of this kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::ArgumentsRejected => "arguments_rejected",
            Self::InvocationFailed => "invocation_failed",
            Self::PluginUnavailable => "plugin_unavailable",
            Self::HarnessConnectionFailed => "harness_connection_failed",
            Self::RepeatedPermissionRefusal => "repeated_permission_refusal",
        }
    }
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
    fn facts_are_strict_and_kinds_keep_their_wire_names() {
        assert!(
            serde_json::from_value::<HostFailure>(serde_json::json!({"kind": "future_kind"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<HostFailure>(
                serde_json::json!({"kind": "unknown_tool", "future_field": 1})
            )
            .is_err()
        );
        for kind in [
            HostFailureKind::UnknownTool,
            HostFailureKind::ArgumentsRejected,
            HostFailureKind::InvocationFailed,
            HostFailureKind::PluginUnavailable,
            HostFailureKind::HarnessConnectionFailed,
            HostFailureKind::RepeatedPermissionRefusal,
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
            let round_trip: HostFailure =
                serde_json::from_value(serde_json::to_value(HostFailure::new(kind)).unwrap())
                    .unwrap();
            assert_eq!(round_trip.kind, kind);
        }
    }

    #[test]
    fn bounding_limits_identifiers_and_summaries() {
        assert_eq!(bounded_identifier("read file\n"), Some("read_file_".into()));
        assert_eq!(bounded_identifier(""), None);
        assert_eq!(bounded_identifier(&"x".repeat(400)).unwrap().len(), 128);
        assert!(bounded_summary(&"é".repeat(400)).len() <= 200);
    }
}
