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
//! Each invalid value of the last five keys is replaced by its default, and thresholds in the
//! wrong order both are. Every operation keeps working; [`ConfiguredPolicy::problems`] says what
//! was wrong, which the daemon logs and `feedback stats` and `feedback inbox` show.

use bcode_feedback_models::{
    AGENT_REPORTS_CONFIG_KEY, ATTACH_THRESHOLD_CONFIG_KEY, AUDIT_SAMPLE_CONFIG_KEY,
    DETECTORS_CONFIG_KEY, MAX_NEW_PER_DAY_CONFIG_KEY, MAX_NEW_PER_SESSION_CONFIG_KEY,
    REVIEW_THRESHOLD_CONFIG_KEY, ReportPolicy, ReporterKind, clip,
};
use bcode_plugin_sdk::ProductInvocationContext;
use serde_json::Value;

/// The plugin's configuration table, as messages name it.
const CONFIG_TABLE: &str = "[plugins.config.\"bcode.feedback\"]";
/// Most bytes of an invalid value a message repeats.
const MAX_SHOWN_VALUE_BYTES: usize = 60;

/// The policy in force, and what was wrong with the configuration it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredPolicy {
    /// The configured values, with defaults for absent and invalid ones.
    pub policy: ReportPolicy,
    /// One message per invalid value, naming its key and the default used instead.
    pub problems: Vec<String>,
}

/// The configured policy; absent and invalid values have their defaults.
#[must_use]
pub fn report_policy(context: &ProductInvocationContext) -> ConfiguredPolicy {
    let config = &context.config.config;
    let defaults = ReportPolicy::default();
    let mut problems = Vec::new();
    let mut policy = ReportPolicy {
        max_new_per_session: value(
            config,
            MAX_NEW_PER_SESSION_CONFIG_KEY,
            count,
            defaults.max_new_per_session,
            &mut problems,
        ),
        max_new_per_day: value(
            config,
            MAX_NEW_PER_DAY_CONFIG_KEY,
            count,
            defaults.max_new_per_day,
            &mut problems,
        ),
        attach_threshold: value(
            config,
            ATTACH_THRESHOLD_CONFIG_KEY,
            permille,
            defaults.attach_threshold,
            &mut problems,
        ),
        review_threshold: value(
            config,
            REVIEW_THRESHOLD_CONFIG_KEY,
            permille,
            defaults.review_threshold,
            &mut problems,
        ),
        audit_sample: value(
            config,
            AUDIT_SAMPLE_CONFIG_KEY,
            permille,
            defaults.audit_sample,
            &mut problems,
        ),
    };
    // Each value is in range by now, so only the order of the thresholds can be wrong.
    if let Err(error) = policy.validate() {
        problems.push(format!(
            "{CONFIG_TABLE} {ATTACH_THRESHOLD_CONFIG_KEY} = {} and \
             {REVIEW_THRESHOLD_CONFIG_KEY} = {} do not fit together ({error}); using the \
             defaults {} and {}",
            policy.attach_threshold,
            policy.review_threshold,
            defaults.attach_threshold,
            defaults.review_threshold,
        ));
        policy.attach_threshold = defaults.attach_threshold;
        policy.review_threshold = defaults.review_threshold;
    }
    ConfiguredPolicy { policy, problems }
}

/// The value of `key` as `read` understands it, or `default` when it is absent or invalid.
fn value<T: std::fmt::Display>(
    config: &Value,
    key: &str,
    read: impl Fn(&Value) -> Option<T>,
    default: T,
    problems: &mut Vec<String>,
) -> T {
    let Some(configured) = config.get(key) else {
        return default;
    };
    read(configured).unwrap_or_else(|| {
        problems.push(format!(
            "{CONFIG_TABLE} {key} has the invalid value {}; using the default {default}",
            clip(&configured.to_string(), MAX_SHOWN_VALUE_BYTES),
        ));
        default
    })
}

/// Whether reports from `kind` are turned on.
///
/// # Errors
/// A message naming the key when configuration turns them off.
pub fn check_reports_enabled(
    context: &ProductInvocationContext,
    kind: ReporterKind,
) -> Result<(), String> {
    let key = match kind {
        ReporterKind::Detector => DETECTORS_CONFIG_KEY,
        ReporterKind::Agent | ReporterKind::Person => AGENT_REPORTS_CONFIG_KEY,
    };
    if switched_off(context, key) {
        Err(format!(
            "feedback reports are turned off by {CONFIG_TABLE} {key}"
        ))
    } else {
        Ok(())
    }
}

/// Whether `key` is set to `"off"`, `"disabled"`, `"false"` or `false`.
#[must_use]
pub fn switched_off(context: &ProductInvocationContext, key: &str) -> bool {
    match context.config.config.get(key) {
        Some(Value::String(value)) => matches!(value.as_str(), "off" | "disabled" | "false"),
        Some(Value::Bool(enabled)) => !enabled,
        _ => false,
    }
}

fn count(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|count| u32::try_from(count).ok())
}

/// Thousandths, given as an integer up to 1000 or a fraction up to 1.0.
fn permille(value: &Value) -> Option<u16> {
    if let Some(whole) = value.as_u64() {
        return u16::try_from(whole).ok().filter(|whole| *whole <= 1000);
    }
    let fraction = value.as_f64()?;
    // In range, so the product fits.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (0.0..=1.0)
        .contains(&fraction)
        .then(|| (fraction * 1000.0).round() as u16)
}
