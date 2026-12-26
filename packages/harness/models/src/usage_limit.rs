//! A native turn that ended because the sign-in reached its usage limit.
//!
//! An adapter reports it as a vendor observation, before the terminal evidence of the turn where
//! it can. A host that does not know the namespace keeps the observation and does nothing.

use crate::{HarnessObservationKind, NATIVE_USAGE_LIMIT_NAMESPACE};
use serde_json::{Value, json};

const CODE: &str = "usage_limit_reached";
/// Maximum UTF-8 bytes of a native window name.
const MAX_WINDOW_BYTES: usize = 64;

/// A usage limit that resets by itself, as the native harness reported it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessUsageLimit {
    /// When the limit resets, in milliseconds since the Unix epoch, when the harness tells it.
    pub resets_at_ms: Option<u64>,
    /// The harness's own name of the limit, such as `five_hour`.
    pub window: Option<String>,
}

impl HarnessUsageLimit {
    /// A limit as a harness tells it: the reset in seconds since the Unix epoch, and its name.
    /// A name that is not a short plain word is left out.
    #[must_use]
    pub fn new(resets_at_secs: Option<u64>, window: Option<&str>) -> Self {
        Self {
            resets_at_ms: resets_at_secs.and_then(|seconds| seconds.checked_mul(1_000)),
            window: window.filter(|name| plain(name)).map(ToOwned::to_owned),
        }
    }

    /// The observation that reports this limit.
    #[must_use]
    pub fn observation(&self) -> HarnessObservationKind {
        let mut detail = json!({"code": CODE});
        if let Some(resets_at) = self.resets_at_ms {
            detail["resets_at_ms"] = json!(resets_at);
        }
        if let Some(window) = &self.window {
            detail["window"] = json!(window);
        }
        HarnessObservationKind::Vendor {
            namespace: NATIVE_USAGE_LIMIT_NAMESPACE.into(),
            detail,
        }
    }

    /// The limit that `kind` reports, if it reports one.
    #[must_use]
    pub fn from_observation(kind: &HarnessObservationKind) -> Option<Self> {
        let HarnessObservationKind::Vendor { namespace, detail } = kind else {
            return None;
        };
        if namespace != NATIVE_USAGE_LIMIT_NAMESPACE
            || detail.get("code").and_then(Value::as_str) != Some(CODE)
        {
            return None;
        }
        Some(Self {
            resets_at_ms: detail.get("resets_at_ms").and_then(Value::as_u64),
            window: detail
                .get("window")
                .and_then(Value::as_str)
                .filter(|name| plain(name))
                .map(ToOwned::to_owned),
        })
    }
}

fn plain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_WINDOW_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_survives_its_observation() {
        for limit in [
            HarnessUsageLimit::new(Some(1_790_000_000), Some("five_hour")),
            HarnessUsageLimit::default(),
        ] {
            let read = HarnessUsageLimit::from_observation(&limit.observation());
            assert_eq!(read, Some(limit));
        }
    }

    #[test]
    fn other_observations_and_odd_names_are_not_taken() {
        let other = HarnessObservationKind::Vendor {
            namespace: crate::NATIVE_CONTEXT_NAMESPACE.into(),
            detail: json!({"code": CODE}),
        };
        assert_eq!(HarnessUsageLimit::from_observation(&other), None);
        let odd = HarnessUsageLimit::new(Some(u64::MAX), Some("a\u{1b}[31m name"));
        assert_eq!(odd, HarnessUsageLimit::default());
    }
}
