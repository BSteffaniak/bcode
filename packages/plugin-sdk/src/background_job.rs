//! Plugin-owned background jobs whose exits the host reports to the owning session.
//!
//! A tool that starts work outliving its invocation (for example a background shell command)
//! registers the job with the host during that invocation through the nested service
//! `background-job-host/v1` ([`host_contract`]). The host binds the job to the invoking plugin
//! and to the session that owns the invocation; the plugin never names a session. The host then
//! asks the plugin about the job through `background-job/v1` ([`contract`]) until the job exits
//! or is unknown, and delivers the plugin's notification to the bound session at most once per
//! job. When that session is deleted, the
//! host asks the plugin to terminate its jobs.
//!
//! A plugin that can tell when a job ends spares the host asking again and again: it declares
//! `plugin-notification/v1` beside `background-job/v1` and serves its watch of
//! [`contract::INTERFACE_ID`] from a [`NotificationFeed`](crate::notifications::NotificationFeed). It
//! then owes a notice naming the job whenever a job about which it answered
//! [`StatusResponse::Running`] would be answered differently. The host asks about the job then, once
//! more after each interruption of the notices, and rarely besides. A plugin without this is asked
//! every second.
//!
//! Jobs may outlive the daemon. The host keeps registrations across daemon restarts and, after
//! one, resumes asking about each job, passing the owning session's artifact directory
//! ([`JobRequest::artifact_root`]) so a plugin that keeps its job state there can find it. A
//! plugin that no longer knows a job answers [`StatusResponse::Unknown`] and nothing is
//! delivered.
//!
//! A plugin that also serves `background-job-view/v1` ([`view_contract`]) lets a person list a
//! session's jobs, read their output and stop them. The host only routes these calls. They do not
//! count as the session having seen a job, so its exit is still reported.
//!
//! The contracts are declared in `bpdl/background-job.bpdl`; calls cross as their generated
//! clients' checked frames.

/// The background-job contracts generated from `bpdl/background-job.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/background_job.rs"));
}

/// The interface a plugin serves so the host can follow its registered jobs.
pub use bpdl::background_job as contract;
pub use bpdl::background_job::{JobRequest, Notification, StatusResponse, TerminateResponse};
/// The nested host service an invocation calls to register a job it started.
pub use bpdl::background_job_host as host_contract;
pub use bpdl::background_job_host::RegisterRequest;
/// The interface a plugin serves so a person can see and stop a session's jobs.
pub use bpdl::background_job_view as view_contract;

/// Largest job identifier, in bytes.
pub const MAX_JOB_ID_BYTES: usize = 128;
/// Largest notification text, in bytes.
pub const MAX_NOTIFICATION_TEXT_BYTES: usize = 4096;
/// Largest notification display label, in bytes.
pub const MAX_NOTIFICATION_LABEL_BYTES: usize = 64;
/// Largest command or start error of a job view, in bytes.
pub const MAX_VIEW_TEXT_BYTES: usize = 1024;

/// Whether `job_id` is a nonempty, bounded identifier of visible ASCII characters.
#[must_use]
pub fn is_valid_job_id(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id.len() <= MAX_JOB_ID_BYTES
        && job_id.bytes().all(|byte| byte.is_ascii_graphic())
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
            artifact_root: Some("/sessions/session-artifacts/s".to_owned()),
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
