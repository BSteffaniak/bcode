//! Background-job producer of session notifications.
//!
//! A tool that starts a job outliving its invocation (a background shell command) registers it
//! during that invocation through `background-job-host/v1`
//! ([`bcode_plugin_sdk::background_job::host_contract`]). The
//! host binds the job to the invoking plugin and to the session that owns the invocation; the
//! plugin never names a session. The host then asks the plugin about the job until it exits or
//! is unknown, and delivers the plugin's wording to the bound session at most once per job
//! (keyed `job:<job>:exit`). Deleting the session terminates its jobs, and what still runs of
//! those that ended.
//!
//! A plugin that tells of its jobs through `plugin-notification/v1` is asked about a job once when it
//! begins to be followed, and then only when a notice names the job, or the notices may have missed
//! something. Any other plugin is asked every [`POLL_INTERVAL`].
//!
//! Registrations are durable, because jobs outlive daemons. Each is a small file in the session
//! store's `background-jobs/` directory (beside the session directories, which discovery
//! ignores), naming the plugin, the job and the owning session. A daemon follows a registration
//! only while it holds the file's lock, so one live daemon of a state location follows each job.
//! At startup and then every [`SWEEP_INTERVAL`] a daemon claims the registrations no live daemon
//! holds and resumes following them, passing the session's artifact directory so the plugin can
//! find the job's own durable state. So a daemon takes over the jobs of one that ended.
//! A registration whose session no longer exists (it was deleted while no daemon followed the
//! job) has its job terminated and its artifacts removed. A registration is removed once the
//! job's exit was delivered (or the plugin declined to report it, or no longer knows the job).
//!
//! When delivery or status reads keep failing, the daemon releases the job, so another daemon can
//! try, and takes it up again itself after a pause that doubles each time. After
//! [`MAX_ROUNDS`] such rounds it stops for good: it says so in the session and removes the
//! registration. Where even that message cannot be recorded, the registration stays and the
//! daemon keeps trying at the longest pause.
//!
//! Followed jobs are work that keeps the daemon from stopping for idleness, so exits are
//! delivered promptly.

use super::ServerState;
use super::plugin_notifications::PluginNotificationSubscriber;
use super::session_notifications::{self, SessionNotification};
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_models::notification::PluginNotificationStatus;
use bcode_plugin_sdk::background_job::{
    JobRequest, RegisterRequest, StatusResponse, contract, host_contract, is_valid_job_id,
};
use bcode_plugin_sdk::{NestedCall, ServiceCancellation, ServiceOutcome};
use bcode_session_models::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

/// Most jobs the daemon follows at once, across plugins and sessions.
pub const MAX_FOLLOWED_JOBS: usize = 256;
/// Directory of registrations under the session store root.
const REGISTRY_DIR: &str = "background-jobs";
/// Version of the registration files this build writes and reads.
const REGISTRATION_VERSION: u32 = 1;
/// Registration files examined by one sweep, at most. The next sweep goes on after them.
const MAX_SCANNED_REGISTRATIONS: usize = 4 * MAX_FOLLOWED_JOBS;
/// Pause between sweeps for registrations no live daemon holds.
#[cfg(not(test))]
const SWEEP_INTERVAL: Duration = Duration::from_mins(1);
#[cfg(test)]
const SWEEP_INTERVAL: Duration = Duration::from_millis(100);
/// How often the state of a followed job is read whose plugin does not tell of its jobs, or not now.
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often it is read of a running job whose plugin tells of it, in case a notice was lost.
const TOLD_INTERVAL: Duration = Duration::from_mins(1);
/// Longest pause between attempts to deliver an exit.
#[cfg(not(test))]
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(30);
#[cfg(test)]
const MAX_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// Deadline of one status or terminate call.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Failed status reads in a row after which a daemon releases a job.
const MAX_CONSECUTIVE_FAILURES: u32 = 30;
/// Failed deliveries of one exit after which a daemon releases the job.
const MAX_DELIVERY_ATTEMPTS: u32 = 8;
/// Rounds of following one job that may fail before this daemon stops for good.
const MAX_ROUNDS: u32 = 6;
/// Pause before this daemon takes up a job it released; it doubles up to [`MAX_ROUND_PAUSE`].
#[cfg(not(test))]
const FIRST_ROUND_PAUSE: Duration = Duration::from_mins(1);
#[cfg(test)]
const FIRST_ROUND_PAUSE: Duration = Duration::from_millis(10);
/// Longest pause before this daemon takes up a job it released.
const MAX_ROUND_PAUSE: Duration = Duration::from_mins(30);

/// Pause before registrations that could not be read are read again: a daemon may be writing them.
const REREAD_PAUSE: Duration = Duration::from_millis(25);
/// Times they are read again.
const MAX_REREADS: u32 = 20;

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
        bcode_confined_fs::create_private_dir_all(dir)?;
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
        // An unreadable file may be one a daemon is about to lock and write: leave it unlocked.
        Self::read(&mut file)?;
        file.try_lock().ok()?;
        let registration = Self::read(&mut file)?;
        // Its last holder may have finished the job and removed the file since it was opened.
        path.exists().then_some((Self { path, file }, registration))
    }

    fn read(file: &mut std::fs::File) -> Option<Registration> {
        let mut bytes = Vec::new();
        file.rewind().ok()?;
        file.read_to_end(&mut bytes).ok()?;
        serde_json::from_slice::<Registration>(&bytes)
            .ok()
            .filter(|registration| {
                registration.version == REGISTRATION_VERSION
                    && is_valid_job_id(&registration.job_id)
            })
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
    /// Ends whoever follows the job once this is dropped.
    _follower: oneshot::Sender<()>,
}

/// A job this daemon released because following it kept failing.
#[derive(Debug, Clone, Copy)]
struct Paused {
    /// Rounds that failed so far.
    rounds: u32,
    /// When this daemon may take the job up again.
    until: Instant,
}

/// Jobs followed by this daemon, by owning plugin and job, with the session each belongs to.
#[derive(Debug, Default)]
pub struct BackgroundJobs {
    jobs: Mutex<BTreeMap<(String, String), Followed>>,
    /// Released jobs by registration file name. Memory only: every daemon counts its own rounds.
    paused: Mutex<BTreeMap<String, Paused>>,
    /// Last file name the previous sweep examined, when it did not reach the end.
    sweep_after: Mutex<Option<String>>,
}

impl BackgroundJobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String), Followed>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn paused(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Paused>> {
        self.paused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count a failed round of following a job and pause before the next one. Returns the rounds
    /// that failed so far.
    fn pause(&self, plugin_id: &str, job_id: &str) -> u32 {
        let name = Claim::file_name(plugin_id, job_id);
        let mut paused = self.paused();
        let failed = paused.get(&name).map_or(0, |paused| paused.rounds);
        let pause = FIRST_ROUND_PAUSE
            .saturating_mul(2_u32.saturating_pow(failed))
            .min(MAX_ROUND_PAUSE);
        let rounds = failed.saturating_add(1);
        paused.insert(
            name,
            Paused {
                rounds,
                until: Instant::now() + pause,
            },
        );
        drop(paused);
        rounds
    }

    /// Forget failed rounds: the job's plugin answers again.
    fn answered(&self, plugin_id: &str, job_id: &str) {
        let mut paused = self.paused();
        if !paused.is_empty() {
            paused.remove(&Claim::file_name(plugin_id, job_id));
        }
    }

    /// Registration files a sweep need not open: this daemon follows or paused their jobs.
    fn not_due(&self) -> BTreeSet<String> {
        let now = Instant::now();
        let mut names = self
            .paused()
            .iter()
            .filter(|(_, paused)| now < paused.until)
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>();
        names.extend(
            self.lock()
                .keys()
                .map(|(plugin_id, job_id)| Claim::file_name(plugin_id, job_id)),
        );
        names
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

    /// The jobs of `session_id` its turn waits for, by owning plugin and job.
    #[must_use]
    pub fn held_jobs(&self, session_id: SessionId) -> BTreeSet<(String, String)> {
        self.lock()
            .iter()
            .filter(|(_, followed)| followed.session == session_id && followed.holds_turn)
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Change whether the owning session's turn waits for a followed job. `None` when
    /// `session_id` has no such job.
    pub(super) fn update(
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

    /// Have a job of this daemon. The answer resolves once it is not followed any more.
    fn bind(
        &self,
        plugin_id: &str,
        job_id: &str,
        session_id: SessionId,
        holds_turn: bool,
        claim: Option<Claim>,
    ) -> Result<oneshot::Receiver<()>, String> {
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
        let (follower, released) = oneshot::channel();
        jobs.insert(
            key,
            Followed {
                session: session_id,
                holds_turn,
                claim,
                _follower: follower,
            },
        );
        drop(jobs);
        Ok(released)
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

    /// Stop following a job. `done` removes its registration; otherwise it stays for a later
    /// sweep of this or another daemon.
    fn release(&self, plugin_id: &str, job_id: &str, done: bool) {
        if done {
            self.paused().remove(&Claim::file_name(plugin_id, job_id));
        }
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

fn registry_dir(state: &ServerState) -> Option<PathBuf> {
    state
        .sessions
        .session_store_root()
        .map(|root| root.join(REGISTRY_DIR))
}

/// Whether a live daemon follows a job of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Registered {
    /// No live process holds a registration of the session. Its job may still run.
    Left,
    /// This daemon or another live process follows a job of the session.
    Followed,
}

/// The sessions of all jobs that may still run, whether this daemon follows them, released them,
/// or another daemon follows them or will.
///
/// A registration that names no session may be one that a daemon writes at this moment, so it is
/// read again shortly after. One that stays so is passed over as damaged, unless a live process
/// holds it: then a job is followed whose session cannot be told.
///
/// # Errors
/// Fails when the registrations cannot be listed or read, or a live process holds one that names no
/// session.
pub async fn registered_sessions(
    state: &ServerState,
) -> std::io::Result<BTreeMap<SessionId, Registered>> {
    let mut sessions = match registry_dir(state) {
        Some(dir) => tokio::task::spawn_blocking(move || stored_sessions(&dir))
            .await
            .map_err(std::io::Error::other)??,
        None => BTreeMap::new(),
    };
    for session in state.background_jobs.sessions() {
        sessions.insert(session, Registered::Followed);
    }
    Ok(sessions)
}

fn stored_sessions(dir: &Path) -> std::io::Result<BTreeMap<SessionId, Registered>> {
    // A job that ends removes its registration at any time.
    let existing = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    };
    let mut sessions = BTreeMap::new();
    let mut add = |(session, registered): (SessionId, Registered)| {
        let known = sessions.entry(session).or_insert(registered);
        *known = registered.max(*known);
    };
    let mut unreadable = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return existing(error).map(|()| BTreeMap::new()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        match stored_session(&path) {
            Ok(Some(owner)) => add(owner),
            Ok(None) => unreadable.push(path),
            Err(error) => existing(error)?,
        }
    }
    for _ in 0..MAX_REREADS {
        if unreadable.is_empty() {
            break;
        }
        std::thread::sleep(REREAD_PAUSE);
        for path in std::mem::take(&mut unreadable) {
            match stored_session(&path) {
                Ok(Some(owner)) => add(owner),
                Ok(None) => unreadable.push(path),
                Err(error) => existing(error)?,
            }
        }
    }
    for path in unreadable {
        // Its writer would have locked it long ago, so trying the lock does not get in its way.
        match std::fs::File::open(&path).map(|file| file.try_lock_shared()) {
            Ok(Err(std::fs::TryLockError::WouldBlock)) => {
                return Err(std::io::Error::other(format!(
                    "a running daemon holds {}, which names no session",
                    path.display()
                )));
            }
            Ok(_) => {
                tracing::warn!(path = %path.display(), "background job registration names no session");
            }
            Err(error) => existing(error)?,
        }
    }
    Ok(sessions)
}

/// The session that the registration at `path` names, if it names one.
fn stored_session(path: &Path) -> std::io::Result<Option<(SessionId, Registered)>> {
    /// What every version of a registration has.
    #[derive(Deserialize)]
    struct Owner {
        session_id: SessionId,
    }
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let Ok(owner) = serde_json::from_slice::<Owner>(&bytes) else {
        return Ok(None);
    };
    // Only a complete registration is tried, because its writer has locked it already. The lock
    // is given back at once; a daemon that wants to follow the job just then tries again later.
    // Where locks cannot be tried, somebody may hold it.
    let registered = match file.try_lock_shared() {
        Ok(()) => Registered::Left,
        Err(_) => Registered::Followed,
    };
    Ok(Some((owner.session_id, registered)))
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
    call: &NestedCall,
) -> ServiceOutcome {
    use host_contract::client;
    if call.names::<client::RegisterEndpoint>() {
        let Some(client::RegisterRequest { request }) = call.read::<client::RegisterEndpoint>()
        else {
            return ServiceOutcome::failed(
                "invalid_request",
                "invalid background job registration",
            );
        };
        match register(state, session_id, plugin_id, request) {
            Ok(()) => ServiceOutcome::answer::<client::RegisterEndpoint>(&()),
            Err((code, message)) => ServiceOutcome::failed(code, message),
        }
    } else if call.names::<client::InputWaitingEndpoint>() {
        let waiting = super::open_work::input_waiting(state, session_id).await;
        ServiceOutcome::answer::<client::InputWaitingEndpoint>(
            &host_contract::InputWaitingResponse { waiting },
        )
    } else {
        ServiceOutcome::Unsupported
    }
}

/// Register a job that `plugin_id` started in an invocation owned by `session_id`, and start
/// following it. The caller has verified that the request belongs to the live invocation.
///
/// # Errors
///
/// Returns why the job is refused: a stable code and a message.
pub fn register(
    state: &Arc<ServerState>,
    session_id: SessionId,
    plugin_id: &str,
    register: RegisterRequest,
) -> Result<(), (&'static str, String)> {
    let refused = |error: &std::io::Error| {
        (
            "registration_refused",
            format!("the background job could not be recorded: {error}"),
        )
    };
    if !is_valid_job_id(&register.job_id) {
        return Err((
            "invalid_request",
            "invalid background job identifier".to_owned(),
        ));
    }
    let holds_turn = register.holds_turn.unwrap_or(true);
    if let Some(updated) =
        state
            .background_jobs
            .update(plugin_id, &register.job_id, session_id, holds_turn)
    {
        return updated.map_err(|error| refused(&error));
    }
    let released = state
        .background_jobs
        .bind(plugin_id, &register.job_id, session_id, holds_turn, None)
        .map_err(|message| ("registration_refused", message))?;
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
                return Err(refused(&error));
            }
        }
    }
    tokio::spawn(follow(
        Arc::downgrade(state),
        plugin_id.to_owned(),
        register.job_id,
        session_id,
        false,
        released,
    ));
    Ok(())
}

/// Follow the jobs no live daemon follows: those left by earlier daemons at once, and those a
/// daemon releases or leaves behind while this one runs in paced sweeps.
pub fn start(state: &Arc<ServerState>) {
    let weak = Arc::downgrade(state);
    let mut shutdown = state.subscribe_shutdown();
    tokio::spawn(async move {
        loop {
            let Some(state) = weak.upgrade() else {
                return;
            };
            if state
                .shutdown_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            Box::pin(recover(&state)).await;
            drop(state);
            tokio::select! {
                _ = shutdown.recv() => return,
                () = tokio::time::sleep(SWEEP_INTERVAL) => {}
            }
        }
    });
}

/// The next registration files to examine, in name order after `after`, and whether there may be
/// more behind them. `skip` names files that are not examined and do not count.
fn sweep_page(dir: &Path, after: Option<&str>, skip: &BTreeSet<String>) -> (Vec<String>, bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), false);
    };
    let mut names = BTreeSet::new();
    let mut more = false;
    for name in entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
    {
        if Path::new(&name)
            .extension()
            .is_none_or(|extension| extension != "json")
            || after.is_some_and(|after| name.as_str() <= after)
            || skip.contains(&name)
        {
            continue;
        }
        names.insert(name);
        if names.len() > MAX_SCANNED_REGISTRATIONS {
            names.pop_last();
            more = true;
        }
    }
    (names.into_iter().collect(), more)
}

/// Resume following registrations no live daemon holds: one bounded sweep. Jobs of sessions
/// that no longer exist are terminated and their artifacts removed.
pub async fn recover(state: &Arc<ServerState>) {
    let Some(dir) = registry_dir(state) else {
        return;
    };
    let jobs = &state.background_jobs;
    let capacity = MAX_FOLLOWED_JOBS.saturating_sub(jobs.active_count());
    if capacity == 0 {
        return;
    }
    let after = jobs
        .sweep_after
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    // Another daemon may have finished a job this one released.
    jobs.paused().retain(|name, _| dir.join(name).exists());
    let skip = jobs.not_due();
    let (claimed, next) = tokio::task::spawn_blocking(move || {
        let (names, more) = sweep_page(&dir, after.as_deref(), &skip);
        let mut claimed = Vec::new();
        let mut next = None;
        for name in names {
            if claimed.len() >= capacity {
                return (claimed, next);
            }
            claimed.extend(Claim::take_over(dir.join(&name)));
            next = Some(name);
        }
        (claimed, next.filter(|_| more))
    })
    .await
    .unwrap_or_default();
    *jobs
        .sweep_after
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = next;
    for (claim, registration) in claimed {
        let session = registration.session_id;
        match state.sessions.session_summary_non_owning(session).await {
            Err(bcode_session::SessionError::NotFound(_)) => {
                ended_while_down(state, &registration, claim).await;
            }
            // Anything else (including damaged or busy storage) keeps the job followed.
            _ => {
                if let Ok(released) = state.background_jobs.bind(
                    &registration.plugin_id,
                    &registration.job_id,
                    session,
                    registration.holds_turn,
                    Some(claim),
                ) {
                    tokio::spawn(follow(
                        Arc::downgrade(state),
                        registration.plugin_id,
                        registration.job_id,
                        session,
                        true,
                        released,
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
    end_unfollowed(state, session).await;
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

/// What the plugin of a job tells of its jobs, if it does.
struct Notices {
    feed: Option<PluginNotificationSubscriber>,
    /// Whether it tells now.
    live: bool,
}

impl Notices {
    fn new(state: &Weak<ServerState>) -> Self {
        let feed = state.upgrade().and_then(|state| {
            let hub = &state.plugin_notifications;
            hub.subscribe(&state.plugins, contract::INTERFACE_ID_STR)
                .ok()
        });
        Self { feed, live: false }
    }

    /// Returns when the state of the job is to be read: it may have changed, or whether its plugin
    /// tells did.
    async fn next(&mut self, plugin_id: &str, job_id: &str) {
        let Some(feed) = &mut self.feed else {
            return std::future::pending().await;
        };
        loop {
            let snapshot = feed.next().await;
            let provider = (snapshot.providers.iter()).find(|one| one.plugin_id == plugin_id);
            let live = provider.is_some_and(|one| one.status == PluginNotificationStatus::Live);
            let changed = std::mem::replace(&mut self.live, live) != live;
            let named = provider
                .and_then(|one| one.scopes.as_ref())
                .is_none_or(|scopes| scopes.iter().any(|scope| scope == job_id));
            if changed || live && named {
                return;
            }
        }
    }
}

/// Follow one job until it exits or is unknown, then deliver the plugin's notification.
/// `immediate` reads its state at once, as for a job resumed at startup. Ends when the job is
/// `released`.
async fn follow(
    state: Weak<ServerState>,
    plugin_id: String,
    job_id: String,
    session: SessionId,
    immediate: bool,
    mut released: oneshot::Receiver<()>,
) {
    let mut notices = Notices::new(&state);
    // Its plugin said so, and tells when that changes.
    let mut running = false;
    let mut failures = 0;
    let mut delivery_failures = 0;
    let mut wait = !immediate;
    loop {
        if wait {
            let pause = if running && notices.live {
                TOLD_INTERVAL
            } else {
                poll_interval(delivery_failures)
            };
            tokio::select! {
                biased;
                _ = &mut released => return,
                () = notices.next(&plugin_id, &job_id), if delivery_failures == 0 => {}
                () = tokio::time::sleep(pause) => {}
            }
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
        running = matches!(status, Ok(StatusResponse::Running));
        match status {
            Ok(StatusResponse::Running) => {
                failures = 0;
                state.background_jobs.answered(&plugin_id, &job_id);
            }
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
                            tracing::warn!(plugin_id, job_id, %session, reason, "background job exit not delivered");
                            round_failed(
                                &state,
                                &plugin_id,
                                &job_id,
                                session,
                                "ended, but the session could not be notified",
                            )
                            .await;
                            return;
                        }
                    }
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    tracing::warn!(plugin_id, job_id, %session, "background job status unavailable: its plugin does not answer");
                    round_failed(
                        &state,
                        &plugin_id,
                        &job_id,
                        session,
                        "is no longer followed because its plugin does not answer; its end will not be reported",
                    )
                    .await;
                    return;
                }
            }
        }
    }
}

/// Release a job after a round of following it failed, or stop for good after [`MAX_ROUNDS`] and
/// say `outcome` in the session.
async fn round_failed(
    state: &ServerState,
    plugin_id: &str,
    job_id: &str,
    session: SessionId,
    outcome: &str,
) {
    let rounds = state.background_jobs.pause(plugin_id, job_id);
    // The registration stays locked until the message is recorded, so no other daemon can
    // deliver the notice after this one said that it will not come.
    let done = rounds >= MAX_ROUNDS
        && match Box::pin(session_notifications::already_delivered(
            state,
            session,
            plugin_id,
            &exit_key(job_id),
        ))
        .await
        {
            Ok(true) => true,
            Ok(false) => report_lost(state, plugin_id, job_id, session, outcome).await,
            Err(_) => false,
        };
    state.background_jobs.release(plugin_id, job_id, done);
}

/// Show in the session that a job's end will not be reported as usual; whether it was recorded.
async fn report_lost(
    state: &ServerState,
    plugin_id: &str,
    job_id: &str,
    session: SessionId,
    outcome: &str,
) -> bool {
    let text = format!("Background job {job_id} ({plugin_id}) {outcome}.");
    match state.sessions.append_system_message(session, text).await {
        Ok(event) => {
            super::publish_session_event(state, &event).await;
            true
        }
        Err(error) => {
            tracing::warn!(plugin_id, job_id, %session, %error, "lost background job could not be shown in its session");
            false
        }
    }
}

/// Idempotency key of the notification of a job's exit.
fn exit_key(job_id: &str) -> String {
    format!("job:{job_id}:exit")
}

/// Deliver an exit's notification. `Err` means delivery failed and may be retried. A missing
/// notification sends nothing; an oversized one is an error like any other failed delivery.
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
        return Err("the notification exceeds its bounds".to_owned());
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
            idempotency_key: exit_key(job_id),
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
    end_unfollowed(state, session_id).await;
}

/// Ask the plugins to terminate the jobs of a session that ended which run, or left processes, and
/// are not followed: a registration goes when the end of its job was reported, also when an earlier
/// stop could not end all of it. Only plugins that show their jobs can name them. Call it before the
/// session's artifacts go, which name the processes.
async fn end_unfollowed(state: &ServerState, session_id: SessionId) {
    let list = super::background_job_operations::list(state, session_id).await;
    for job in list.jobs.iter().filter(|job| job.can_stop()) {
        let (plugin_id, job_id) = (&job.job.plugin_id, &job.job.job_id);
        if !terminate(state, plugin_id, job_id, session_id).await {
            tracing::warn!(plugin_id, job_id, %session_id, "what an ended session's background job left was not terminated");
        }
    }
}

#[cfg(test)]
#[path = "background_jobs_tests.rs"]
mod tests;
