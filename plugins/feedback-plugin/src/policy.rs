//! Report policy, transcript capture, and remote feedback service configuration.
//!
//! ```toml
//! [plugins.config."bcode.feedback"]
//! agent_reports = "on"          # "off" stops agent reports, including feedback.report
//! detectors = "on"              # "off" stops detector reports
//! max_new_per_session = 3       # new items one session's reports may create
//! max_new_per_day = 20          # new items reports may create per rolling day (across all machines)
//! attach_threshold = 850        # thousandths (or a fraction such as 0.85)
//! review_threshold = 350
//! audit_sample = 0              # thousandths of automatic attaches spot-checked
//! machine = "laptop"            # optional explicit machine name on reports
//!
//! # Opt-in bounded session transcript capture on reports.
//! # NOTE: A transcript can contain anything the agent has read (code, files, command output).
//! include_transcript = false
//! max_transcript_bytes = 65536
//!
//! # Optional shared remote feedback service (used by this computer and remote machines).
//! [plugins.config."bcode.feedback".remote]
//! url = "https://broker.example"
//! device = "~/.config/bcode/auth-broker-device.json"
//! # Or a static owner bearer token file:
//! # token_file = "~/.config/bcode/feedback-token"
//! ```
//!
//! Each invalid value of the numeric keys is replaced by its default, and thresholds in the
//! wrong order both are. Every operation keeps working; [`ConfiguredPolicy::problems`] says what
//! was wrong, which the daemon logs and `feedback stats` and `feedback inbox` show.

use std::path::PathBuf;

use bcode_feedback::remote::{RemoteFeedbackAuth, RemoteFeedbackConfig};
use bcode_feedback_models::{
    AGENT_REPORTS_CONFIG_KEY, ATTACH_THRESHOLD_CONFIG_KEY, AUDIT_SAMPLE_CONFIG_KEY,
    DEFAULT_MAX_TRANSCRIPT_BYTES, DETECTORS_CONFIG_KEY, INCLUDE_TRANSCRIPT_CONFIG_KEY,
    MACHINE_CONFIG_KEY, MAX_NEW_PER_DAY_CONFIG_KEY, MAX_NEW_PER_SESSION_CONFIG_KEY,
    MAX_TRANSCRIPT_BYTES_CONFIG_KEY, MAX_TRANSCRIPT_BYTES_LIMIT, REMOTE_CONFIG_KEY,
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

/// Configured transcript capture settings.
///
/// Transcripts are opt-in (`include = false` by default) because a transcript can contain
/// anything the agent has read during the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptPolicy {
    /// Whether reports include a bounded session transcript snapshot.
    pub include: bool,
    /// Maximum UTF-8 bytes captured per transcript.
    pub max_bytes: usize,
}

impl Default for TranscriptPolicy {
    fn default() -> Self {
        Self {
            include: false,
            max_bytes: DEFAULT_MAX_TRANSCRIPT_BYTES,
        }
    }
}

/// Parse transcript capture settings from plugin config.
#[must_use]
pub fn transcript_policy(context: &ProductInvocationContext) -> TranscriptPolicy {
    let config = &context.config.config;
    let include = match config.get(INCLUDE_TRANSCRIPT_CONFIG_KEY) {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::String(text)) => matches!(text.as_str(), "on" | "enabled" | "true"),
        _ => false,
    };
    let max_bytes = config
        .get(MAX_TRANSCRIPT_BYTES_CONFIG_KEY)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .map_or(DEFAULT_MAX_TRANSCRIPT_BYTES, |n| {
            n.min(MAX_TRANSCRIPT_BYTES_LIMIT)
        });
    TranscriptPolicy { include, max_bytes }
}

/// Configured explicit machine name, or `None` when absent/blank.
#[must_use]
pub fn configured_machine(context: &ProductInvocationContext) -> Option<String> {
    let config = &context.config.config;
    config
        .get(MACHINE_CONFIG_KEY)
        .or_else(|| {
            config
                .get(REMOTE_CONFIG_KEY)
                .and_then(|r| r.get(MACHINE_CONFIG_KEY))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parse the configured remote feedback service, if any.
///
/// # Errors
/// Returns an explanation when `remote` is present but malformed.
pub fn remote_config(
    context: &ProductInvocationContext,
) -> Result<Option<RemoteFeedbackConfig>, String> {
    let Some(remote) = context.config.config.get(REMOTE_CONFIG_KEY) else {
        return Ok(None);
    };
    if remote.is_null() {
        return Ok(None);
    }
    let table = remote.as_object().ok_or_else(|| {
        format!("{CONFIG_TABLE}.{REMOTE_CONFIG_KEY} must be a table with `url` and `device` or `token_file`")
    })?;
    let Some(url) = table
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(format!(
            "{CONFIG_TABLE}.{REMOTE_CONFIG_KEY}.url is required"
        ));
    };
    let device = table
        .get("device")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde);
    let token_file = table
        .get("token_file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde);
    let token = table
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auth = match (device, token_file, token) {
        (Some(path), None, None) => RemoteFeedbackAuth::DeviceFile(path),
        (None, Some(path), None) => RemoteFeedbackAuth::TokenFile(path),
        (None, None, Some(token)) => RemoteFeedbackAuth::BearerToken(token),
        _ => {
            return Err(format!(
                "{CONFIG_TABLE}.{REMOTE_CONFIG_KEY} needs exactly one of `device`, `token_file`, or `token`"
            ));
        }
    };
    Ok(Some(RemoteFeedbackConfig {
        url: url.to_owned(),
        auth,
        machine: configured_machine(context),
    }))
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}
