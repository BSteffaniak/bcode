//! Background-job producer of session notifications.
//!
//! A tool that starts a job outliving its invocation (a background shell command) registers it
//! during that invocation through [`bcode_plugin_sdk::background_job::HOST_INTERFACE_ID`]. The
//! host binds the job to the invoking plugin and to the session that owns the invocation; the
//! plugin never names a session. The host then asks the plugin about the job until it exits or
//! is unknown, and delivers the plugin's wording to the bound session at most once per job.
//! Deleting the session terminates its jobs.
//!
//! Registrations live in this daemon only: after a restart nothing is followed and nothing is
//! delivered. Followed jobs are work that keeps the daemon from stopping for idleness.

use super::ServerState;
use super::session_notifications::{self, SessionNotification};
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::background_job::{
    INTERFACE_ID, JobRequest, OP_STATUS, OP_TERMINATE, RegisterRequest, RegisterResponse,
    StatusResponse, TerminateResponse, is_valid_job_id,
};
use bcode_session_models::SessionId;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

/// Most jobs the daemon follows at once, across plugins and sessions.
pub const MAX_FOLLOWED_JOBS: usize = 256;
/// How often a followed job's state is read.
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Deadline of one status or terminate call.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Failed status reads in a row after which a job is no longer followed.
const MAX_CONSECUTIVE_FAILURES: u32 = 30;

/// Jobs followed by this daemon, by owning plugin and job, with the session each belongs to.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    jobs: Mutex<BTreeMap<(String, String), SessionId>>,
}

impl BackgroundJobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String), SessionId>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Jobs being followed.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.lock().len()
    }

    fn bind(&self, plugin_id: &str, job_id: &str, session_id: SessionId) -> Result<(), String> {
        let mut jobs = self.lock();
        let key = (plugin_id.to_owned(), job_id.to_owned());
        if jobs.contains_key(&key) {
            return Err("the job is already registered".into());
        }
        if jobs.len() >= MAX_FOLLOWED_JOBS {
            return Err(format!(
                "the daemon already follows {MAX_FOLLOWED_JOBS} background jobs"
            ));
        }
        jobs.insert(key, session_id);
        drop(jobs);
        Ok(())
    }

    fn owner(&self, plugin_id: &str, job_id: &str) -> Option<SessionId> {
        self.lock()
            .get(&(plugin_id.to_owned(), job_id.to_owned()))
            .copied()
    }

    fn release(&self, plugin_id: &str, job_id: &str) {
        self.lock()
            .remove(&(plugin_id.to_owned(), job_id.to_owned()));
    }

    fn take_session(&self, session_id: SessionId) -> Vec<(String, String)> {
        let mut jobs = self.lock();
        let owned = jobs
            .iter()
            .filter(|(_, owner)| **owner == session_id)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in &owned {
            jobs.remove(key);
        }
        drop(jobs);
        owned
    }
}

fn failed(code: &str, message: impl Into<String>) -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: code.to_owned(),
        message: message.into(),
    }
}

/// Register a job that `plugin_id` started in an invocation owned by `session_id`, and start
/// following it. The caller has verified that the request belongs to the live invocation.
pub fn register(
    state: &Arc<ServerState>,
    session_id: SessionId,
    plugin_id: &str,
    request: &ToolInvocationServiceRequest,
) -> ToolInvocationServiceResolution {
    let Ok(register) = serde_json::from_value::<RegisterRequest>(request.payload.clone()) else {
        return failed("invalid_request", "invalid background job registration");
    };
    if !is_valid_job_id(&register.job_id) {
        return failed("invalid_request", "invalid background job identifier");
    }
    if let Err(message) = state
        .background_jobs
        .bind(plugin_id, &register.job_id, session_id)
    {
        return failed("registration_refused", message);
    }
    tokio::spawn(follow(
        Arc::downgrade(state),
        plugin_id.to_owned(),
        register.job_id,
        session_id,
    ));
    ToolInvocationServiceResolution::Responded {
        payload: serde_json::to_value(RegisterResponse::default())
            .unwrap_or(serde_json::Value::Null),
    }
}

/// Follow one job until it exits or is unknown, then deliver the plugin's notification.
async fn follow(state: Weak<ServerState>, plugin_id: String, job_id: String, session: SessionId) {
    let mut failures = 0;
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        let Some(state) = state.upgrade() else {
            return;
        };
        if state.background_jobs.owner(&plugin_id, &job_id) != Some(session) {
            return;
        }
        let status: Result<StatusResponse, _> = state
            .plugins
            .invoke_service_json_scoped_cancellable(
                &plugin_id,
                INTERFACE_ID,
                OP_STATUS,
                &JobRequest {
                    job_id: job_id.clone(),
                },
                PluginInvocationScope::session(session.to_string()),
                CALL_TIMEOUT,
                &ServiceCancellation::default(),
            )
            .await;
        match status {
            Ok(StatusResponse::Running) => failures = 0,
            Ok(StatusResponse::Unknown) => {
                state.background_jobs.release(&plugin_id, &job_id);
                return;
            }
            Ok(status @ StatusResponse::Exited { .. }) => {
                Box::pin(exited(&state, &plugin_id, &job_id, session, status)).await;
                state.background_jobs.release(&plugin_id, &job_id);
                return;
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    tracing::warn!(plugin_id, job_id, %session, "background job no longer followed: its plugin does not answer");
                    state.background_jobs.release(&plugin_id, &job_id);
                    return;
                }
            }
        }
    }
}

async fn exited(
    state: &ServerState,
    plugin_id: &str,
    job_id: &str,
    session: SessionId,
    status: StatusResponse,
) {
    if !status.is_bounded() {
        tracing::warn!(
            plugin_id,
            job_id,
            "background job notification exceeds its bounds"
        );
        return;
    }
    let StatusResponse::Exited {
        notification: Some(notification),
    } = status
    else {
        return;
    };
    let delivered = session_notifications::deliver(
        state,
        session,
        SessionNotification {
            producer: plugin_id.to_owned(),
            idempotency_key: format!("job:{job_id}:exit"),
            text: notification.text,
            display_label: notification.display_label,
        },
    )
    .await;
    match delivered {
        Ok(delivery) => {
            tracing::debug!(plugin_id, job_id, %session, ?delivery, "background job notification");
        }
        Err(reason) => {
            tracing::warn!(plugin_id, job_id, %session, reason, "background job notification not delivered");
        }
    }
}

/// Stop following the jobs of a session that ended and ask their plugins to terminate them.
pub async fn end_session(state: &ServerState, session_id: SessionId) {
    for (plugin_id, job_id) in state.background_jobs.take_session(session_id) {
        let terminated: Result<TerminateResponse, _> = state
            .plugins
            .invoke_service_json_scoped_cancellable(
                &plugin_id,
                INTERFACE_ID,
                OP_TERMINATE,
                &JobRequest {
                    job_id: job_id.clone(),
                },
                PluginInvocationScope::session(session_id.to_string()),
                CALL_TIMEOUT,
                &ServiceCancellation::default(),
            )
            .await;
        if terminated.is_err() {
            tracing::warn!(plugin_id, job_id, %session_id, "background job of an ended session was not terminated");
        }
    }
}

#[cfg(test)]
#[path = "background_jobs_tests.rs"]
mod tests;
