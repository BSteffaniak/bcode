//! Structured adapter-level failure evidence carried inside vendor observations.
//!
//! Adapters inspect raw native protocol frames (such as Codex's `status == "declined"` or Claude
//! Code's pre-execution permission errors when no tool execution occurred) and emit these signals
//! so the host does not have to guess from arbitrary tool stdout/stderr text. A host that does not
//! know the namespace keeps the observation and does nothing.

use crate::{HarnessObservationKind, MAX_HARNESS_ID_BYTES, NATIVE_FAILURE_SIGNAL_NAMESPACE};
use serde_json::{Value, json};

const TOOL_PERMISSION_REFUSED_CODE: &str = "tool_permission_refused";
const PERMISSION_STREAM_CLOSED_CODE: &str = "permission_stream_closed";

/// Structured failure signal emitted by a harness adapter from native protocol evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessFailureSignal {
    /// A native tool invocation was refused or declined by the harness's permission layer before
    /// execution.
    ToolPermissionRefused { native_tool_id: String },
    /// A native tool invocation failed because the permission stream between the harness and Bcode
    /// closed before the tool could run.
    PermissionStreamClosed { native_tool_id: String },
}

impl HarnessFailureSignal {
    /// The vendor observation that carries this structured signal.
    #[must_use]
    pub fn observation(&self) -> HarnessObservationKind {
        let (code, native_tool_id) = match self {
            Self::ToolPermissionRefused { native_tool_id } => {
                (TOOL_PERMISSION_REFUSED_CODE, native_tool_id.as_str())
            }
            Self::PermissionStreamClosed { native_tool_id } => {
                (PERMISSION_STREAM_CLOSED_CODE, native_tool_id.as_str())
            }
        };
        HarnessObservationKind::Vendor {
            namespace: NATIVE_FAILURE_SIGNAL_NAMESPACE.into(),
            detail: json!({
                "code": code,
                "native_tool_id": native_tool_id,
            }),
        }
    }

    /// Decode a structured failure signal from `kind`, if it carries a valid one.
    #[must_use]
    pub fn from_observation(kind: &HarnessObservationKind) -> Option<Self> {
        let HarnessObservationKind::Vendor { namespace, detail } = kind else {
            return None;
        };
        if namespace != NATIVE_FAILURE_SIGNAL_NAMESPACE {
            return None;
        }
        let code = detail.get("code").and_then(Value::as_str)?;
        let native_tool_id = detail
            .get("native_tool_id")
            .and_then(Value::as_str)
            .filter(|id| valid_tool_id(id))?
            .to_owned();
        match code {
            TOOL_PERMISSION_REFUSED_CODE => Some(Self::ToolPermissionRefused { native_tool_id }),
            PERMISSION_STREAM_CLOSED_CODE => Some(Self::PermissionStreamClosed { native_tool_id }),
            _ => None,
        }
    }
}

fn valid_tool_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_HARNESS_ID_BYTES
        && id.trim() == id
        && !id.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_signals_round_trip_through_vendor_observations() {
        for signal in [
            HarnessFailureSignal::ToolPermissionRefused {
                native_tool_id: "call_1".into(),
            },
            HarnessFailureSignal::PermissionStreamClosed {
                native_tool_id: "toolu_2".into(),
            },
        ] {
            let obs = signal.observation();
            assert_eq!(HarnessFailureSignal::from_observation(&obs), Some(signal));
        }
    }

    #[test]
    fn unknown_namespaces_codes_and_invalid_ids_are_ignored() {
        let wrong_ns = HarnessObservationKind::Vendor {
            namespace: crate::NATIVE_CONTEXT_NAMESPACE.into(),
            detail: json!({"code": TOOL_PERMISSION_REFUSED_CODE, "native_tool_id": "call_1"}),
        };
        assert_eq!(HarnessFailureSignal::from_observation(&wrong_ns), None);

        let wrong_code = HarnessObservationKind::Vendor {
            namespace: NATIVE_FAILURE_SIGNAL_NAMESPACE.into(),
            detail: json!({"code": "unknown", "native_tool_id": "call_1"}),
        };
        assert_eq!(HarnessFailureSignal::from_observation(&wrong_code), None);

        let bad_id = HarnessObservationKind::Vendor {
            namespace: NATIVE_FAILURE_SIGNAL_NAMESPACE.into(),
            detail: json!({"code": TOOL_PERMISSION_REFUSED_CODE, "native_tool_id": "bad\nid"}),
        };
        assert_eq!(HarnessFailureSignal::from_observation(&bad_id), None);
    }
}
