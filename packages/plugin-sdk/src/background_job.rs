//! Plugin-owned background jobs whose exits the host reports to the owning session.
//!
//! A tool that starts work outliving its invocation (for example a background shell command)
//! registers the job with the host during that invocation through the nested service
//! [`HOST_INTERFACE_ID`]. The host binds the job to the invoking plugin and to the session that
//! owns the invocation; the plugin never names a session. The host then asks the plugin about
//! the job through [`INTERFACE_ID`] until the job exits or is unknown, and delivers the plugin's
//! notification to the bound session at most once per job. When that session is deleted, the
//! host asks the plugin to terminate its jobs.
//!
//! Jobs may outlive the daemon. The host keeps registrations across daemon restarts and, after
//! one, resumes asking about each job, passing the owning session's artifact directory
//! ([`JobRequest::artifact_root`]) so a plugin that keeps its job state there can find it. A
//! plugin that no longer knows a job answers [`StatusResponse::Unknown`] and nothing is
//! delivered.
use serde::{Deserialize, Serialize};

/// Nested host service an invocation calls to register a job it started.
pub const HOST_INTERFACE_ID: &str = "bcode.background-job-host/v1";
/// Register one job from a [`RegisterRequest`]; answers a [`RegisterResponse`].
pub const OP_REGISTER: &str = "register";

/// Interface a plugin offers so the host can follow its registered jobs.
pub const INTERFACE_ID: &str = "bcode.background-job/v1";
/// Report one job's state from a [`JobRequest`]; answers a [`StatusResponse`].
pub const OP_STATUS: &str = "status";
/// Terminate one job from a [`JobRequest`]; answers a [`TerminateResponse`].
pub const OP_TERMINATE: &str = "terminate";

/// Largest job identifier, in bytes.
pub const MAX_JOB_ID_BYTES: usize = 128;
/// Largest notification text, in bytes.
pub const MAX_NOTIFICATION_TEXT_BYTES: usize = 4096;
/// Largest notification display label, in bytes.
pub const MAX_NOTIFICATION_LABEL_BYTES: usize = 64;

/// Whether `job_id` is a nonempty, bounded identifier of visible ASCII characters.
#[must_use]
pub fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= MAX_JOB_ID_BYTES
        && job_id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Register a job the current invocation started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRequest {
    /// Plugin-scoped job identifier, unique across daemon restarts (the host keeps
    /// registrations across them).
    pub job_id: String,
}

/// The host accepted the registration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterResponse {}

/// One job the host asks about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
    /// Registered job identifier.
    pub job_id: String,
    /// Artifact directory of the session that owns the job, when it has one. A plugin that
    /// keeps durable job state under it reads the job from there after a daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_root: Option<std::path::PathBuf>,
}

/// One notification for the session that owns a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    /// Model-visible text, delivered as a user-role message attributed to the plugin.
    pub text: String,
    /// Presentation label recorded in the turn origin.
    pub display_label: String,
}

/// A job's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum StatusResponse {
    /// The job is still running.
    Running,
    /// The job exited. `notification`, when present, is delivered once to the owning session;
    /// `None` sends nothing (for example when the session already learned of the exit).
    Exited {
        /// Notification to deliver.
        #[serde(default)]
        notification: Option<Notification>,
    },
    /// The plugin does not know the job (for example its state was removed). The host stops
    /// following it.
    Unknown,
}

impl StatusResponse {
    /// Whether the notification, when present, is nonempty and within its bounds.
    #[must_use]
    pub fn is_bounded(&self) -> bool {
        let Self::Exited {
            notification: Some(notification),
        } = self
        else {
            return true;
        };
        let text = |value: &str, limit: usize| !value.trim().is_empty() && value.len() <= limit;
        text(&notification.text, MAX_NOTIFICATION_TEXT_BYTES)
            && text(&notification.display_label, MAX_NOTIFICATION_LABEL_BYTES)
    }
}

/// Result of a terminate request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminateResponse {
    /// Whether the plugin knew the job.
    pub known: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_round_trip_and_are_bounded() {
        let exited = StatusResponse::Exited {
            notification: Some(Notification {
                text: "job exited".into(),
                display_label: "Background command".into(),
            }),
        };
        let encoded = serde_json::to_value(&exited).unwrap();
        assert_eq!(encoded["state"], "exited");
        assert_eq!(
            serde_json::from_value::<StatusResponse>(encoded).unwrap(),
            exited
        );
        assert_eq!(
            serde_json::from_value::<StatusResponse>(serde_json::json!({"state": "unknown"}))
                .unwrap(),
            StatusResponse::Unknown
        );
        assert!(exited.is_bounded());
        assert!(StatusResponse::Running.is_bounded());
        assert!(
            !StatusResponse::Exited {
                notification: Some(Notification {
                    text: "x".repeat(MAX_NOTIFICATION_TEXT_BYTES + 1),
                    display_label: "label".into(),
                }),
            }
            .is_bounded()
        );
    }

    #[test]
    fn job_requests_name_the_artifact_directory_only_when_known() {
        let bare: JobRequest =
            serde_json::from_value(serde_json::json!({"job_id": "job-1"})).unwrap();
        assert_eq!(bare.artifact_root, None);
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            serde_json::json!({"job_id": "job-1"})
        );
        let located = JobRequest {
            job_id: "job-1".into(),
            artifact_root: Some("/sessions/session-artifacts/s".into()),
        };
        assert_eq!(
            serde_json::from_value::<JobRequest>(serde_json::to_value(&located).unwrap()).unwrap(),
            located
        );
    }

    #[test]
    fn job_ids_are_bounded_visible_ascii() {
        assert!(is_valid_job_id("job-1a2b-3"));
        assert!(!is_valid_job_id(""));
        assert!(!is_valid_job_id("job 1"));
        assert!(!is_valid_job_id(&"j".repeat(MAX_JOB_ID_BYTES + 1)));
    }
}
