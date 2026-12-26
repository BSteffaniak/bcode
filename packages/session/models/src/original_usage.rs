//! Original provider billing observations retained independently of normalization.

use std::collections::BTreeMap;

pub use crate::bpdl::provider_output::{OriginalUsage, OriginalUsageReport, UsageCaptureIssue};

/// Maximum retained billing data per provider request.
pub const MAX_ORIGINAL_USAGE_BYTES: usize = 64 * 1024;
/// Maximum independently reported usage fragments per request.
pub const MAX_ORIGINAL_USAGE_REPORTS: usize = 64;

// Every field of the generated record has an empty form; it derives no `Default` because the
// provider identity and API shape are required on the wire. The record is generated, so the
// derive clippy suggests cannot be written here.
#[allow(clippy::derivable_impls)]
impl Default for OriginalUsage {
    fn default() -> Self {
        Self {
            provider_id: String::new(),
            api_shape: String::new(),
            requested: BTreeMap::new(),
            reports: Vec::new(),
            complete: false,
            capture_issue: None,
        }
    }
}

impl OriginalUsage {
    /// Validate capture budgets and reject non-billing/secret-bearing structures.
    ///
    /// # Errors
    ///
    /// Rejects usage with neither reports nor a capture issue, excessive reports, bytes or depth,
    /// unsafe labels, and malformed/non-numeric usage.
    pub fn validate(&self) -> Result<(), String> {
        if self.reports.is_empty() && self.capture_issue.is_none() {
            return Err("original usage has no observations".into());
        }
        if self.reports.len() > MAX_ORIGINAL_USAGE_REPORTS
            || serde_json::to_vec(self)
                .map_err(|_| "invalid original usage")?
                .len()
                > MAX_ORIGINAL_USAGE_BYTES
        {
            return Err("original usage exceeds capture budget".into());
        }
        if !safe_label(&self.provider_id)
            || !safe_label(&self.api_shape)
            || !safe_context(&self.requested)
        {
            return Err("invalid original usage identity or billing settings".into());
        }
        for report in &self.reports {
            if !safe_label(&report.source) || !safe_context(&report.confirmed) {
                return Err("unsafe original usage labels".into());
            }
            let value: Box<serde_json::value::RawValue> = serde_json::from_str(&report.usage_json)
                .map_err(|_| "invalid original usage JSON")?;
            if !value.get().trim_start().starts_with('{') || !safe_usage_json(value.get(), 0) {
                return Err("unsafe original usage subtree".into());
            }
        }
        Ok(())
    }
}
fn safe_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 256
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-:/".contains(&byte))
}
fn safe_context(context: &BTreeMap<String, String>) -> bool {
    context.len() <= 8
        && context.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                "model"
                    | "service_tier"
                    | "cache_ttl_seconds"
                    | "prompt_cache_retention"
                    | "billing_scope"
                    | "invocation_class"
            ) && safe_label(value)
        })
}
fn safe_usage_json(json: &str, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    let json = json.trim();
    if json.starts_with('{') {
        let Ok(map) =
            serde_json::from_str::<BTreeMap<String, Box<serde_json::value::RawValue>>>(json)
        else {
            return false;
        };
        map.iter().all(|(key, value)| {
            safe_label(key)
                && !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization"
                        | "api_key"
                        | "access_token"
                        | "refresh_token"
                        | "password"
                        | "secret"
                        | "prompt"
                        | "content"
                )
                && if value.get().starts_with('"') {
                    matches!(
                        key.as_str(),
                        "model" | "service_tier" | "prompt_cache_retention"
                    ) && serde_json::from_str::<String>(value.get())
                        .is_ok_and(|label| safe_label(&label))
                } else {
                    safe_usage_json(value.get(), depth + 1)
                }
        })
    } else if json.starts_with('[') {
        serde_json::from_str::<Vec<Box<serde_json::value::RawValue>>>(json).is_ok_and(|items| {
            items
                .iter()
                .all(|item| safe_usage_json(item.get(), depth + 1))
        })
    } else {
        matches!(json, "null" | "true" | "false")
            || json
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'-')
    }
}
