//! Background-job producer of session notifications.
//!
//! A tool that starts a job outliving its invocation (a background shell command) registers it
//! during that invocation through `background-job-host/v1`
//! ([`bcode_plugin_sdk::background_job::host_contract`]). The
//! host binds the job to the invoking plugin and to the session that owns the invocation; the
//! plugin never names a session. The host then asks the plugin about the job until it exits or
//! is unknown, and delivers the plugin's wording to the bound session at most once per job
//! (keyed `job:<job>:exit`). Deleting the session terminates its jobs.
//!
//! Registrations are durable, because jobs outlive daemons. Each is a small file in the session
//! store's `background-jobs/` directory (beside the session directories, which discovery
//! ignores), naming the plugin, the job and the owning session. A daemon follows a registration
//! only while it holds the file's lock, so one live daemon of a state location follows each job.
//! At startup a daemon claims the registrations no live daemon holds and resumes following them,
//! passing the session's artifact directory so the plugin can find the job's own durable state.
//! A registration whose session no longer exists (it was deleted while no daemon followed the
//! job) has its job terminated and its artifacts removed. A registration is removed once the
//! job's exit was delivered (or the plugin declined to report it, or no longer knows the job);
//! when delivery keeps failing it is kept for the next daemon.
//!
//! Followed jobs are work that keeps the daemon from stopping for idleness, so exits are
//! delivered promptly.

use super::ServerState;
use super::session_notifications::{self, SessionNotification};
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::background_job::{
    JobRequest, StatusResponse, contract, host_contract, is_valid_job_id,
};
use bcode_session_models::SessionId;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

/// Most jobs the daemon follows at once, across plugins and sessions.
pub const MAX_FOLLOWED_JOBS: usize = 256;
/// Directory of registrations under the session store root.
const REGISTRY_DIR: &str = "background-jobs";
/// Version of the registration files this build writes and reads.
const REGISTRATION_VERSION: u32 = 1;
/// Registration files examined at startup, at most.
const MAX_SCANNED_REGISTRATIONS: usize = 4 * MAX_FOLLOWED_JOBS;
/// How often a followed job's state is read.
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Longest pause between attempts to deliver an exit.
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Deadline of one status or terminate call.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Failed status reads in a row after which a job is no longer followed by this daemon.
const MAX_CONSECUTIVE_FAILURES: u32 = 30;
/// Failed deliveries of one exit after which this daemon leaves it to the next one.
const MAX_DELIVERY_ATTEMPTS: u32 = 8;

/// One durable registration, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    version: u32,
    plugin_id: String,
    job_id: String,
    session_id: SessionId,
    /// Whether the session's turn waits for the job ([`BackgroundJobs::holding_turn`]).
    #[serde(default = "holds_turn_default")]
    holds_turn: bool,
}

const fn holds_turn_default() -> bool {
    true
}

/// A registration file this daemon holds locked while it follows the job.
#[derive(Debug)]
struct Claim {
    path: PathBuf,
    file: std::fs::File,
}

impl Claim {
    /// File name of the registration of `job_id` from `plugin_id`.
    fn file_name(plugin_id: &str, job_id: &str) -> String {
        use sha2::Digest as _;
        let mut digest = sha2::Sha256::new();
        digest.update(plugin_id.as_bytes());
        digest.update([0]);
        digest.update(job_id.as_bytes());
        format!("{}.json", hex::encode(&digest.finalize()[..16]))
    }

    /// Write and lock the registration in `dir`.
    fn create(dir: &Path, registration: &Registration) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(Self::file_name(
            &registration.plugin_id,
            &registration.job_id,
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock().map_err(std::io::Error::other)?;
        let mut claim = Self { path, file };
        claim.write(registration)?;
        Ok(claim)
    }

    /// Replace the stored registration.
    fn write(&mut self, registration: &Registration) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(registration).map_err(std::io::Error::other)?;
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(&bytes)?;
        self.file.sync_all()
    }

    /// Lock and read the registration at `path`; `None` when another daemon holds it, or it is
    /// unreadable or of another version (left untouched).
    fn take_over(path: PathBuf) -> Option<(Self, Registration)> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .ok()?;
        file.try_lock().ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        let registration =
            serde_json::from_slice::<Registration>(&bytes)
                .ok()
                .filter(|registration| {
                    registration.version == REGISTRATION_VERSION
                        && is_valid_job_id(&registration.job_id)
                })?;
        Some((Self { path, file }, registration))
    }

    /// Remove the registration: its job needs no following any more.
    fn remove(self) {
        let _ = std::fs::remove_file(&self.path);
        drop(self.file);
    }
}

/// A job this daemon follows.
#[derive(Debug)]
struct Followed {
    session: SessionId,
    holds_turn: bool,
    claim: Option<Claim>,
}

/// Jobs followed by this daemon, by owning plugin and job, with the session each belongs to.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    jobs: Mutex<BTreeMap<(String, String), Followed>>,
}

impl BackgroundJobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String), Followed>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Jobs being followed.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.lock().len()
    }

    /// The sessions whose jobs are followed, once for each job.
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionId> {
        self.lock()
            .values()
            .map(|followed| followed.session)
            .collect()
    }

    /// Jobs `session_id`'s turn waits for.
    #[must_use]
    pub fn holding_turn(&self, session_id: SessionId) -> usize {
        self.lock()
            .values()
            .filter(|followed| followed.session == session_id && followed.holds_turn)
            .count()
    }

    /// Change whether the owning session's turn waits for a followed job. `None` when
    /// `session_id` has no such job.
    fn update(
        &self,
        plugin_id: &str,
        job_id: &str,
        session_id: SessionId,
        holds_turn: bool,
    ) -> Option<std::io::Result<()>> {
        let mut jobs = self.lock();
        let followed = jobs
            .get_mut(&(plugin_id.to_owned(), job_id.to_owned()))
            .filter(|followed| followed.session == session_id)?;
        let stored = followed.claim.as_mut().map_or(Ok(()), |claim| {
            claim.write(&Registration {
                version: REGISTRATION_VERSION,
                plugin_id: plugin_id.to_owned(),
                job_id: job_id.to_owned(),
                session_id,
                holds_turn,
            })
        });
        if stored.is_ok() {
            followed.holds_turn = holds_turn;
        }
        drop(jobs);
        Some(stored)
    }

    fn bind(
        &self,
        plugin_id: &str,
        job_id: &str,
        session_id: SessionId,
        holds_turn: bool,
        claim: Option<Claim>,
    ) -> Result<(), String> {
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
        jobs.insert(
            key,
            Followed {
                session: session_id,
                holds_turn,
                claim,
            },
        );
        drop(jobs);
        Ok(())
    }

    fn attach(&self, plugin_id: &str, job_id: &str, claim: Claim) {
        if let Some(followed) = self
            .lock()
            .get_mut(&(plugin_id.to_owned(), job_id.to_owned()))
        {
            followed.claim = Some(claim);
        }
    }

    fn owner(&self, plugin_id: &str, job_id: &str) -> Option<SessionId> {
        self.lock()
            .get(&(plugin_id.to_owned(), job_id.to_owned()))
            .map(|followed| followed.session)
    }

    /// Stop following a job. `done` removes its registration; otherwise it stays for the next
    /// daemon.
    fn release(&self, plugin_id: &str, job_id: &str, done: bool) {
        let followed = self
            .lock()
            .remove(&(plugin_id.to_owned(), job_id.to_owned()));
        if let Some(claim) = followed.and_then(|followed| followed.claim)
            && done
        {
            claim.remove();
        }
    }

    fn take_session(&self, session_id: SessionId) -> Vec<(String, String, Option<Claim>)> {
        self.lock()
            .extract_if(.., |_, followed| followed.session == session_id)
            .map(|((plugin_id, job_id), followed)| (plugin_id, job_id, followed.claim))
            .collect()
    }
}

fn failed(code: &str, message: impl Into<String>) -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: code.to_owned(),
        message: message.into(),
    }
}

fn registry_dir(state: &ServerState) -> Option<PathBuf> {
    state
        .sessions
        .session_store_root()
        .map(|root| root.join(REGISTRY_DIR))
}

fn request(state: &ServerState, job_id: &str, session: SessionId) -> JobRequest {
    JobRequest {
        job_id: job_id.to_owned(),
        artifact_root: super::session_artifact_dir(state, session)
            .ok()
            .map(|root| root.display().to_string()),
    }
}

/// Answer a `background-job-host/v1` call of `plugin_id` from a live invocation owned by
/// `session_id`, which the caller has verified.
pub async fn serve_host(
    state: &Arc<ServerState>,
    session_id: SessionId,
    plugin_id: &str,
    request: &ToolInvocationServiceRequest,
) -> ToolInvocationServiceResolution {
    let operation = request.operation.as_str();
    if operation == host_contract::OP_REGISTER.as_str() {
        register(state, session_id, plugin_id, request)
    } else if operation == host_contract::OP_INPUT_WAITING.as_str() {
        let waiting = super::open_work::input_waiting(state, session_id).await;
        ToolInvocationServiceResolution::Responded {
            payload: serde_json::json!({ "waiting": waiting }),
        }
    } else {
        ToolInvocationServiceResolution::Cancelled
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
    // The invocation bridge carries JSON: the generated request frame's.
    let Ok(host_contract::client::RegisterRequest { request: register }) =
        serde_json::from_value(request.payload.clone())
    else {
        return failed("invalid_request", "invalid background job registration");
    };
    if !is_valid_job_id(&register.job_id) {
        return failed("invalid_request", "invalid background job identifier");
    }
    let holds_turn = register.holds_turn.unwrap_or(true);
    if let Some(updated) =
        state
            .background_jobs
            .update(plugin_id, &register.job_id, session_id, holds_turn)
    {
        return match updated {
            Ok(()) => ToolInvocationServiceResolution::Responded {
                payload: serde_json::Value::Null,
            },
            Err(error) => failed(
                "registration_refused",
                format!("the background job could not be recorded: {error}"),
            ),
        };
    }
    if let Err(message) =
        state
            .background_jobs
            .bind(plugin_id, &register.job_id, session_id, holds_turn, None)
    {
        return failed("registration_refused", message);
    }
    if let Some(dir) = registry_dir(state) {
        let registration = Registration {
            version: REGISTRATION_VERSION,
            plugin_id: plugin_id.to_owned(),
            job_id: register.job_id.clone(),
            session_id,
            holds_turn,
        };
        match Claim::create(&dir, &registration) {
            Ok(claim) => state
                .background_jobs
                .attach(plugin_id, &register.job_id, claim),
            Err(error) => {
                state
                    .background_jobs
                    .release(plugin_id, &register.job_id, false);
                return failed(
                    "registration_refused",
                    format!("the background job could not be recorded: {error}"),
                );
            }
        }
    }
    tokio::spawn(follow(
        Arc::downgrade(state),
        plugin_id.to_owned(),
        register.job_id,
        session_id,
        false,
    ));
    ToolInvocationServiceResolution::Responded {
        payload: serde_json::Value::Null,
    }
}

/// Resume following the registrations no live daemon holds, as at startup. Jobs of sessions
/// that no longer exist are terminated and their artifacts removed.
pub async fn recover(state: &Arc<ServerState>) {
    let Some(dir) = registry_dir(state) else {
        return;
    };
    let claimed = tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .take(MAX_SCANNED_REGISTRATIONS)
            .filter_map(Claim::take_over)
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for (claim, registration) in claimed {
        let session = registration.session_id;
        match state.sessions.session_summary_non_owning(session).await {
            Err(bcode_session::SessionError::NotFound(_)) => {
                ended_while_down(state, &registration, claim).await;
            }
            // Anything else (including damaged or busy storage) keeps the job followed.
            _ => {
                if state
                    .background_jobs
                    .bind(
                        &registration.plugin_id,
                        &registration.job_id,
                        session,
                        registration.holds_turn,
                        Some(claim),
                    )
                    .is_ok()
                {
                    tokio::spawn(follow(
                        Arc::downgrade(state),
                        registration.plugin_id,
                        registration.job_id,
                        session,
                        true,
                    ));
                }
            }
        }
    }
}

/// Terminate the job of a session deleted while no daemon followed it, and remove what is left
/// of the session's artifacts.
async fn ended_while_down(state: &ServerState, registration: &Registration, claim: Claim) {
    let session = registration.session_id;
    if !terminate(
        state,
        &registration.plugin_id,
        &registration.job_id,
        session,
    )
    .await
    {
        tracing::warn!(plugin_id = registration.plugin_id, job_id = registration.job_id, %session, "background job of a deleted session was not terminated by its plugin");
    }
    // Without its artifacts the job's supervisor stops it even if the plugin could not.
    if let Ok(root) = super::session_artifact_dir(state, session)
        && let Err(error) = super::remove_session_artifact_dir(&root)
    {
        tracing::warn!(%session, %error, "artifacts of a deleted session could not be removed");
    }
    claim.remove();
}

fn poll_interval(delivery_failures: u32) -> Duration {
    if delivery_failures == 0 {
        return POLL_INTERVAL;
    }
    POLL_INTERVAL
        .saturating_mul(2_u32.saturating_pow(delivery_failures))
        .min(MAX_RETRY_INTERVAL)
}

/// Follow one job until it exits or is unknown, then deliver the plugin's notification.
/// `immediate` reads its state at once, as for a job resumed at startup.
async fn follow(
    state: Weak<ServerState>,
    plugin_id: String,
    job_id: String,
    session: SessionId,
    immediate: bool,
) {
    let mut failures = 0;
    let mut delivery_failures = 0;
    let mut wait = !immediate;
    loop {
        if wait {
            tokio::time::sleep(poll_interval(delivery_failures)).await;
        }
        wait = true;
        let Some(state) = state.upgrade() else {
            return;
        };
        if state.background_jobs.owner(&plugin_id, &job_id) != Some(session) {
            return;
        }
        let status = state
            .plugins
            .invoke_endpoint_scoped_cancellable::<contract::client::StatusEndpoint>(
                &plugin_id,
                &contract::client::StatusRequest {
                    request: request(&state, &job_id, session),
                },
                PluginInvocationScope::session(session.to_string()),
                CALL_TIMEOUT,
                &ServiceCancellation::default(),
            )
            .await;
        match status {
            Ok(StatusResponse::Running) => failures = 0,
            Ok(StatusResponse::Unknown) => {
                state.background_jobs.release(&plugin_id, &job_id, true);
                return;
            }
            Ok(status @ StatusResponse::Exited { .. }) => {
                match Box::pin(exited(&state, &plugin_id, &job_id, session, status)).await {
                    Ok(()) => {
                        state.background_jobs.release(&plugin_id, &job_id, true);
                        return;
                    }
                    Err(reason) => {
                        delivery_failures += 1;
                        if delivery_failures >= MAX_DELIVERY_ATTEMPTS {
                            tracing::warn!(plugin_id, job_id, %session, reason, "background job exit not delivered; left for the next daemon");
                            state.background_jobs.release(&plugin_id, &job_id, false);
                            return;
                        }
                    }
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    tracing::warn!(plugin_id, job_id, %session, "background job no longer followed: its plugin does not answer");
                    state.background_jobs.release(&plugin_id, &job_id, false);
                    return;
                }
            }
        }
    }
}

/// Deliver an exit's notification. `Err` means delivery failed and may be retried; a missing
/// or malformed notification is not retried.
async fn exited(
    state: &ServerState,
    plugin_id: &str,
    job_id: &str,
    session: SessionId,
    status: StatusResponse,
) -> Result<(), String> {
    if !status.is_bounded() {
        tracing::warn!(
            plugin_id,
            job_id,
            "background job notification exceeds its bounds"
        );
        return Ok(());
    }
    let StatusResponse::Exited {
        notification: Some(notification),
    } = status
    else {
        return Ok(());
    };
    let delivery = session_notifications::deliver(
        state,
        session,
        SessionNotification {
            producer: plugin_id.to_owned(),
            idempotency_key: format!("job:{job_id}:exit"),
            text: notification.text,
            display_label: notification.display_label,
        },
    )
    .await?;
    tracing::debug!(plugin_id, job_id, %session, ?delivery, "background job notification");
    Ok(())
}

/// Ask `plugin_id` to terminate a job; whether the plugin answered.
async fn terminate(state: &ServerState, plugin_id: &str, job_id: &str, session: SessionId) -> bool {
    let terminated = state
        .plugins
        .invoke_endpoint_scoped_cancellable::<contract::client::TerminateEndpoint>(
            plugin_id,
            &contract::client::TerminateRequest {
                request: request(state, job_id, session),
            },
            PluginInvocationScope::session(session.to_string()),
            CALL_TIMEOUT,
            &ServiceCancellation::default(),
        )
        .await;
    terminated.is_ok()
}

/// Stop following the jobs of a session that ended and ask their plugins to terminate them.
pub async fn end_session(state: &ServerState, session_id: SessionId) {
    for (plugin_id, job_id, claim) in state.background_jobs.take_session(session_id) {
        if !terminate(state, &plugin_id, &job_id, session_id).await {
            tracing::warn!(plugin_id, job_id, %session_id, "background job of an ended session was not terminated");
        }
        if let Some(claim) = claim {
            claim.remove();
        }
    }
}

#[cfg(test)]
#[path = "background_jobs_tests.rs"]
mod tests;
