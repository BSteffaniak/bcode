//! Report policy from plugin configuration.
//!
//! ```toml
//! [plugins.config."bcode.feedback"]
//! agent_reports = "on"          # "off" stops agent reports, including feedback.report
//! detectors = "on"              # "off" stops detector reports
//! max_new_per_session = 3       # new items one session's reports may create
//! max_new_per_day = 20          # new items reports may create per rolling day
//! attach_threshold = 850        # thousandths (or a fraction such as 0.85)
//! review_threshold = 350
//! audit_sample = 0              # thousandths of automatic attaches spot-checked
//! ```
//!
//! An invalid value of the last five keys fails the reporting and settling tools, detector
//! reports and every `feedback/v1` operation except resolving and reading the intake policy or
//! an application's repository.

use bcode_feedback_models::{
    AGENT_REPORTS_CONFIG_KEY, ATTACH_THRESHOLD_CONFIG_KEY, AUDIT_SAMPLE_CONFIG_KEY,
    DETECTORS_CONFIG_KEY, MAX_NEW_PER_DAY_CONFIG_KEY, MAX_NEW_PER_SESSION_CONFIG_KEY,
    REVIEW_THRESHOLD_CONFIG_KEY, ReportPolicy, ReporterKind,
};
use bcode_plugin_sdk::NativeServiceContext;
use serde_json::Value;

/// The configured policy; absent keys keep their defaults.
///
/// # Errors
/// A message naming the key when a value has the wrong type or is out of range, or one saying
/// how the thresholds must be ordered when `review_threshold` exceeds `attach_threshold`.
pub fn report_policy(context: &NativeServiceContext) -> Result<ReportPolicy, String> {
    let config = &context.config.config;
    let defaults = ReportPolicy::default();
    let policy = ReportPolicy {
        max_new_per_session: count(config.get(MAX_NEW_PER_SESSION_CONFIG_KEY))
            .map_err(|()| key_error(MAX_NEW_PER_SESSION_CONFIG_KEY))?
            .unwrap_or(defaults.max_new_per_session),
        max_new_per_day: count(config.get(MAX_NEW_PER_DAY_CONFIG_KEY))
            .map_err(|()| key_error(MAX_NEW_PER_DAY_CONFIG_KEY))?
            .unwrap_or(defaults.max_new_per_day),
        attach_threshold: permille(config.get(ATTACH_THRESHOLD_CONFIG_KEY))
            .map_err(|()| key_error(ATTACH_THRESHOLD_CONFIG_KEY))?
            .unwrap_or(defaults.attach_threshold),
        review_threshold: permille(config.get(REVIEW_THRESHOLD_CONFIG_KEY))
            .map_err(|()| key_error(REVIEW_THRESHOLD_CONFIG_KEY))?
            .unwrap_or(defaults.review_threshold),
        audit_sample: permille(config.get(AUDIT_SAMPLE_CONFIG_KEY))
            .map_err(|()| key_error(AUDIT_SAMPLE_CONFIG_KEY))?
            .unwrap_or(defaults.audit_sample),
    };
    policy.validate().map_err(|error| error.to_string())?;
    Ok(policy)
}

/// Whether reports from `kind` are turned on.
///
/// # Errors
/// A message naming the key when configuration turns them off.
pub fn check_reports_enabled(
    context: &NativeServiceContext,
    kind: ReporterKind,
) -> Result<(), String> {
    let key = match kind {
        ReporterKind::Detector => DETECTORS_CONFIG_KEY,
        ReporterKind::Agent | ReporterKind::Person => AGENT_REPORTS_CONFIG_KEY,
    };
    if switched_off(context, key) {
        Err(format!(
            "feedback reports are turned off by [plugins.config.\"bcode.feedback\"] {key}"
        ))
    } else {
        Ok(())
    }
}

/// Whether `key` is set to `"off"`, `"disabled"`, `"false"` or `false`.
#[must_use]
pub fn switched_off(context: &NativeServiceContext, key: &str) -> bool {
    match context.config.config.get(key) {
        Some(Value::String(value)) => matches!(value.as_str(), "off" | "disabled" | "false"),
        Some(Value::Bool(enabled)) => !enabled,
        _ => false,
    }
}

fn key_error(key: &str) -> String {
    format!("[plugins.config.\"bcode.feedback\"] {key} has an invalid value")
}

fn count(value: Option<&Value>) -> Result<Option<u32>, ()> {
    value.map_or(Ok(None), |value| {
        value
            .as_u64()
            .and_then(|count| u32::try_from(count).ok())
            .map(Some)
            .ok_or(())
    })
}

/// Thousandths, given as an integer up to 1000 or a fraction up to 1.0.
fn permille(value: Option<&Value>) -> Result<Option<u16>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    if let Some(whole) = value.as_u64() {
        return u16::try_from(whole)
            .ok()
            .filter(|whole| *whole <= 1000)
            .map(Some)
            .ok_or(());
    }
    let fraction = value.as_f64().ok_or(())?;
    if (0.0..=1.0).contains(&fraction) {
        // In range, so the product fits.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(Some((fraction * 1000.0).round() as u16))
    } else {
        Err(())
    }
}
