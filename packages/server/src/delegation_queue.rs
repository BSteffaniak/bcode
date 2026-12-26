//! Durable delegation work queue and its host dispatcher.
//!
//! A coordinator enqueues delegation tasks through the native delegation interface
//! (`harness.enqueue`, `harness.queue`, `harness.dequeue`, `harness.dispatch`). The queue is
//! durable state of the coordinator's session: each change appends one canonical
//! `delegation_queue_changed` event holding the whole bounded queue, and the current queue is
//! the latest such event, found through the event-type index without replaying history.
//!
//! The dispatcher is mechanical. Whenever the session has fewer active children than its target
//! and dispatch is not paused, it starts the highest-priority task whose dependencies settled,
//! through [`native_delegation::start_child`], the same admission, limits, credentials, worktree
//! creation and spawn path as `harness.delegate`. It runs:
//!
//! * after enqueue and dispatch changes;
//! * after a delegated child of the session settles, once the child's runtime is idle;
//! * at daemon startup, for every session marked as holding dispatchable work, and when this
//!   daemon recovers a session a stopped daemon left behind (startup recheck).
//!
//! A queue with queued tasks and dispatch not paused is marked by a small file in the session
//! store's `delegation-queues/` directory (beside the session directories, which discovery
//! ignores). The marker is coordination metadata, not session history: it only tells the next
//! daemon which sessions to recheck, so startup finds them with a bounded directory scan instead
//! of opening or replaying every session. The canonical queue event decides what is dispatched;
//! a stale marker costs one bounded queue read and is removed. A session released cleanly (for
//! example by a daemon that stopped normally) is therefore dispatched again at the next startup,
//! not only once its queue changes or one of its children settles.
//!
//! Each start, and each task that cannot start, is reported to the session through a session
//! notification worded by the plugin that enqueued the task (`dispatch-notifier/v1`).
//! Only one pass runs per session at a time; triggers during a pass rerun it.
//!
//! A task whose new worktree is refused because its filesystem is below the free-space floor
//! stays queued: low space is transient, so blocking it (and, transitively, its dependents)
//! would need the coordinator to restore each task by hand. The pass stops there, keeping
//! priority order, and the session is told once per low-space episode (a `deferred` event). The
//! episode ends when a later start attempt gets past the space check. The task is retried at the
//! next trigger, including any `harness.dispatch` call, so a coordinator that freed space with
//! nothing running can resume dispatch itself. While deferred, the session does not count as
//! dispatchable work for idle shutdown (nothing happens until someone acts or a child settles),
//! but its marker stays so the next daemon's startup retries it.
//!
//! A task whose parent's provider account cannot be passed on right now (its credentials are being
//! refreshed, or no caller configuration has verified it yet) is deferred the same way. Every
//! queued task uses that account, so the pass stops there too. Nothing announces that the account
//! works again, so the dispatcher also retries by itself with a growing, bounded delay.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::dispatch_notification::{
    ComposeRequest, ComposeResponse, DispatchEvent, contract,
};
use bcode_session_models::delegation::{
    NativeChildStatus, NativeDelegateRequest, NativeDelegationLimits, SessionDelegationPermissions,
    bounded_single_line,
};
use bcode_session_models::delegation_queue::{
    DelegationQueue, DelegationQueueTask, DelegationQueuedRequest, DelegationTaskState,
    MAX_QUEUE_OPEN_TASKS, MAX_QUEUE_REASON_BYTES, MAX_QUEUE_RETAINED_TASKS, NativeDequeueAction,
    NativeDequeueRequest, NativeDequeueSkipped, NativeDispatchRequest, NativeEnqueueRequest,
    NativeQueueRequest, NativeQueueResponse, NativeQueueTaskView,
};
use bcode_session_models::{SessionEventKind, SessionId, TurnPermissionMode};

use crate::native_delegation::{self, Caller, ChildStart, Failure};
use crate::session_notifications::{self, SessionNotification};
use crate::{ServerState, TurnCancelState};

/// Canonical event kind holding the queue.
const QUEUE_EVENT: &str = "delegation_queue_changed";
/// Deadline for the enqueuing plugin to word a notification.
const COMPOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Recheck interval while waiting for a settled child's runtime to go idle.
const SETTLE_IDLE_POLL: Duration = Duration::from_millis(100);
/// Sessions remembered as having no queue, at most.
const MAX_REMEMBERED_WITHOUT_QUEUE: usize = 4096;
/// Failure code of a dispatch that found no free delegation slot.
const SLOTS_EXHAUSTED: &str = "native_delegation_active_children_exhausted";
/// Directory of dispatchable-queue markers under the session store root.
const MARKER_DIR: &str = "delegation-queues";
/// Version of the marker files this build writes and reads.
const MARKER_VERSION: u32 = 1;
/// Marker files examined at startup, at most.
const MAX_SCANNED_MARKERS: usize = 4_096;

/// A dispatchable-queue marker, as stored. The file is named by the session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u32,
    session_id: SessionId,
}

fn marker_path(state: &ServerState, session: SessionId) -> Option<std::path::PathBuf> {
    state
        .sessions
        .session_store_root()
        .map(|root| root.join(MARKER_DIR).join(session.to_string()))
}

/// Record whether `session`'s queue holds dispatchable work, in daemon memory and in the
/// durable marker the next daemon's startup reads. Marker failures are logged, not fatal: the
/// queue itself stays canonical and dispatches on its next change or child settlement.
fn note_dispatchable(state: &ServerState, session: SessionId, dispatchable: bool) {
    state
        .delegation_queues
        .set_dispatchable(session, dispatchable);
    let Some(path) = marker_path(state, session) else {
        return;
    };
    let result = if dispatchable {
        if path.exists() {
            Ok(())
        } else {
            write_marker(&path, session)
        }
    } else {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    };
    if let Err(error) = result {
        tracing::warn!(%session, %error, "delegation queue marker not updated");
    }
}

fn write_marker(path: &std::path::Path, session: SessionId) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no marker directory"))?;
    bcode_confined_fs::create_private_dir_all(dir)?;
    let bytes = serde_json::to_vec(&Marker {
        version: MARKER_VERSION,
        session_id: session,
    })
    .map_err(std::io::Error::other)?;
    // Write beside and rename, so a reader never sees a partial marker.
    let temporary = dir.join(format!(".{session}.tmp"));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

/// Sessions marked as holding dispatchable work: at most [`MAX_SCANNED_MARKERS`] files are
/// examined; unreadable markers and markers of other versions are left untouched.
fn marked_sessions(dir: &std::path::Path) -> Vec<SessionId> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .take(MAX_SCANNED_MARKERS)
        .filter_map(|entry| {
            let session = entry.file_name().to_str()?.parse::<SessionId>().ok()?;
            let bytes = std::fs::read(entry.path()).ok()?;
            serde_json::from_slice::<Marker>(&bytes)
                .ok()
                .filter(|marker| marker.version == MARKER_VERSION && marker.session_id == session)
                .map(|marker| marker.session_id)
        })
        .collect()
}

/// Daemon-memory dispatcher state. The queue itself is durable; nothing here is.
#[derive(Debug, Default)]
pub struct Queues {
    /// Serializes read-modify-append of each session's queue.
    locks: StdMutex<BTreeMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    /// Sessions with a running pass, and whether a trigger arrived during it.
    passes: StdMutex<BTreeMap<SessionId, bool>>,
    /// The task each session's pass is starting right now.
    starting: StdMutex<BTreeMap<SessionId, SessionId>>,
    /// Sessions with queued tasks and dispatch not paused, as last evaluated here.
    dispatchable: StdMutex<BTreeSet<SessionId>>,
    /// Sessions known to have no queue, so child settlements skip reading one.
    without_queue: StdMutex<BTreeSet<SessionId>>,
    /// Enqueuing turns that could pass bypass to `inherit` children, by task (never persisted,
    /// so a restarted daemon starts such tasks enforcing).
    bypass: StdMutex<BTreeMap<SessionId, Arc<TurnCancelState>>>,
    /// Sessions whose dispatch waits for a transient condition to clear.
    deferrals: StdMutex<BTreeMap<SessionId, Deferral>>,
}

/// An episode during which a session's dispatch waits for a transient condition.
#[derive(Debug)]
struct Deferral {
    cause: DeferralCause,
    /// The delay before the next automatic retry.
    delay: Duration,
    /// Whether an automatic retry is scheduled.
    armed: bool,
}

/// First delay before the dispatcher retries by itself; it doubles up to
/// [`MAX_ACCOUNT_RETRY_DELAY`].
const FIRST_ACCOUNT_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Longest delay between automatic retries.
const MAX_ACCOUNT_RETRY_DELAY: Duration = Duration::from_secs(300);

/// A transient condition that keeps a session's tasks queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferralCause {
    /// A worktree's filesystem is below the free-space floor.
    DiskSpace,
    /// The parent's provider account cannot be passed to a child.
    Account,
}

impl DeferralCause {
    fn of(code: &str) -> Option<Self> {
        match code {
            native_delegation::DISK_SPACE_LOW => Some(Self::DiskSpace),
            native_delegation::ACCOUNT_BUSY | native_delegation::ACCOUNT_UNAVAILABLE => {
                Some(Self::Account)
            }
            _ => None,
        }
    }
}

fn guard<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Queues {
    fn lock_for(&self, session: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(guard(&self.locks).entry(session).or_default())
    }

    fn set_dispatchable(&self, session: SessionId, dispatchable: bool) {
        let mut set = guard(&self.dispatchable);
        if dispatchable {
            set.insert(session);
        } else {
            set.remove(&session);
        }
    }

    fn remember_without_queue(&self, session: SessionId) {
        let mut set = guard(&self.without_queue);
        if set.len() >= MAX_REMEMBERED_WITHOUT_QUEUE {
            set.clear();
        }
        set.insert(session);
    }

    fn forget_without_queue(&self, session: SessionId) {
        guard(&self.without_queue).remove(&session);
    }

    /// Sessions whose queue holds tasks the dispatcher may still start (queued, not paused).
    /// Blocked tasks and paused queues are not counted: they wait for someone to act.
    pub fn dispatchable_count(&self) -> usize {
        guard(&self.dispatchable).len()
    }

    /// The sessions that [`Self::dispatchable_count`] counts.
    pub fn dispatchable_sessions(&self) -> Vec<SessionId> {
        guard(&self.dispatchable).iter().copied().collect()
    }

    /// Forget daemon memory of a session that went away.
    pub fn forget(&self, session: SessionId) {
        guard(&self.dispatchable).remove(&session);
        guard(&self.without_queue).remove(&session);
        guard(&self.locks).remove(&session);
        guard(&self.deferrals).remove(&session);
    }

    /// Start an episode for `session` waiting on `cause`, returning its identity, or `None` when
    /// one is already open for it (its notification was sent).
    fn open_deferral(&self, session: SessionId, cause: DeferralCause) -> Option<u64> {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        let mut deferrals = guard(&self.deferrals);
        let armed = match deferrals.get(&session) {
            Some(open) if open.cause == cause => return None,
            Some(other) => other.armed,
            None => false,
        };
        deferrals.insert(
            session,
            Deferral {
                cause,
                delay: FIRST_ACCOUNT_RETRY_DELAY,
                armed,
            },
        );
        drop(deferrals);
        Some(started)
    }

    fn close_deferral(&self, session: SessionId) {
        guard(&self.deferrals).remove(&session);
    }

    /// The delay before the session's next automatic retry, unless one is already scheduled.
    fn arm_retry(&self, session: SessionId) -> Option<Duration> {
        let mut deferrals = guard(&self.deferrals);
        let deferral = deferrals
            .get_mut(&session)
            .filter(|deferral| !deferral.armed)?;
        deferral.armed = true;
        let delay = deferral.delay;
        deferral.delay = (delay * 2).min(MAX_ACCOUNT_RETRY_DELAY);
        drop(deferrals);
        Some(delay)
    }

    /// Consume a scheduled retry. `false` when the episode it belonged to ended.
    fn disarm_retry(&self, session: SessionId) -> bool {
        guard(&self.deferrals)
            .get_mut(&session)
            .is_some_and(|deferral| std::mem::take(&mut deferral.armed))
    }
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::new("native_delegation_invalid_request", message)
}

/// The session's current queue: the latest queue event, with each open task's request
/// sequence resolved.
pub async fn load(
    state: &ServerState,
    session: SessionId,
) -> Result<Option<DelegationQueue>, Failure> {
    let event = state
        .sessions
        .latest_event_of_type(session, QUEUE_EVENT)
        .await
        .map_err(|error| native_delegation::session_failure(&error))?;
    let Some(event) = event else {
        return Ok(None);
    };
    let SessionEventKind::DelegationQueueChanged { queue, .. } = event.kind else {
        return Err(damaged());
    };
    let mut queue = *queue;
    queue.validate().map_err(|_| damaged())?;
    for task in &mut queue.tasks {
        if task.state.is_open() && task.request_sequence.is_none() {
            task.request_sequence = Some(event.sequence);
        }
    }
    Ok(Some(queue))
}

fn damaged() -> Failure {
    Failure::new(
        "native_delegation_queue_unavailable",
        "the session's delegation queue could not be read",
    )
}

/// Drop the oldest finished tasks no open task depends on until the queue fits its bound.
fn prune(queue: &mut DelegationQueue) {
    while queue.tasks.len() > MAX_QUEUE_RETAINED_TASKS {
        let needed = queue
            .tasks
            .iter()
            .filter(|task| task.state.is_open())
            .flat_map(|task| task.depends_on.iter().cloned())
            .collect::<BTreeSet<_>>();
        let oldest = queue
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                !task.state.is_open() && task.key.as_ref().is_none_or(|key| !needed.contains(key))
            })
            .min_by_key(|(_, task)| task.order)
            .map(|(index, _)| index);
        let Some(index) = oldest else {
            return;
        };
        queue.tasks.remove(index);
    }
}

/// Append `queue` as the session's current queue, with the requests of tasks it enqueues.
async fn persist(
    state: &ServerState,
    session: SessionId,
    queue: &mut DelegationQueue,
    requests: Vec<DelegationQueuedRequest>,
) -> Result<(), Failure> {
    prune(queue);
    let mut snapshot = queue.clone();
    for task in &mut snapshot.tasks {
        if !task.state.is_open()
            || requests
                .iter()
                .any(|request| request.task_id == task.task_id)
        {
            task.request_sequence = None;
        }
    }
    snapshot
        .validate()
        .map_err(|message| Failure::new("native_delegation_queue_full", message))?;
    let event = state
        .sessions
        .append_event(
            session,
            SessionEventKind::DelegationQueueChanged {
                queue: Box::new(snapshot),
                requests,
            },
        )
        .await
        .map_err(|error| native_delegation::session_failure(&error))?;
    crate::publish_session_event(state, &event).await;
    for task in &mut queue.tasks {
        if !task.state.is_open() {
            task.request_sequence = None;
        } else if task.request_sequence.is_none() {
            task.request_sequence = Some(event.sequence);
        }
    }
    state.delegation_queues.forget_without_queue(session);
    note_dispatchable(
        state,
        session,
        !queue.paused
            && queue
                .tasks
                .iter()
                .any(|task| task.state == DelegationTaskState::Queued),
    );
    Ok(())
}

/// The delegation request of an open task, read from the event that carries it.
async fn request_of(
    state: &ServerState,
    session: SessionId,
    task: &DelegationQueueTask,
) -> Result<NativeDelegateRequest, String> {
    let sequence = task
        .request_sequence
        .ok_or("the task's request is not recorded")?;
    let events = state
        .sessions
        .session_events_range(session, sequence, sequence, 1)
        .await
        .map_err(|_| "the task's request could not be read")?;
    events
        .into_iter()
        .find_map(|event| match event.kind {
            SessionEventKind::DelegationQueueChanged { requests, .. } => requests
                .into_iter()
                .find(|request| request.task_id == task.task_id)
                .map(|request| request.request),
            _ => None,
        })
        .ok_or_else(|| "the task's request is missing".to_owned())
}

/// Tasks in presentation order: open tasks by priority then enqueue order, then finished tasks,
/// most recent first.
fn ordered(queue: &DelegationQueue) -> Vec<&DelegationQueueTask> {
    let mut tasks = queue.tasks.iter().collect::<Vec<_>>();
    tasks.sort_by_key(|task| {
        let open = task.state.is_open();
        (
            !open,
            if open { -i64::from(task.priority) } else { 0 },
            if open {
                i64::try_from(task.order).unwrap_or(i64::MAX)
            } else {
                -i64::try_from(task.order).unwrap_or(i64::MAX)
            },
        )
    });
    tasks
}

async fn response(
    state: &ServerState,
    session: SessionId,
    queue: &DelegationQueue,
    limits: NativeDelegationLimits,
) -> Result<NativeQueueResponse, Failure> {
    let active_children =
        native_delegation::active_children(state, session, session, limits.max_active_children)
            .await?;
    Ok(NativeQueueResponse {
        target_concurrency: queue.target_concurrency,
        paused: queue.paused,
        active_children,
        tasks: ordered(queue)
            .into_iter()
            .map(NativeQueueTaskView::from)
            .collect(),
        enqueued: Vec::new(),
        skipped: Vec::new(),
    })
}

/// `harness.enqueue`: add tasks to the calling session's queue and dispatch.
pub async fn enqueue(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeEnqueueRequest,
) -> Result<NativeQueueResponse, Failure> {
    input.validate().map_err(invalid)?;
    let session = caller.session_id;
    if input
        .tasks
        .iter()
        .any(|task| task.request.child_id == session)
    {
        return Err(invalid("a session cannot delegate to itself"));
    }
    let limits = input.tasks[0].request.limits;
    let bypass = native_delegation::bypassing_turn(state, caller).await;
    let lock = state.delegation_queues.lock_for(session);
    let held = lock.lock().await;
    let mut queue = load(state, session)
        .await?
        .unwrap_or_else(|| DelegationQueue::new(input.default_concurrency));
    let mut keys = queue
        .tasks
        .iter()
        .filter_map(|task| task.key.clone())
        .collect::<BTreeSet<_>>();
    let mut enqueued = Vec::with_capacity(input.tasks.len());
    let mut requests = Vec::new();
    for task in input.tasks {
        let task_id = task.request.child_id;
        enqueued.push(task_id);
        // An identical retry of the same enqueue finds its tasks already queued.
        if queue.tasks.iter().any(|queued| queued.task_id == task_id) {
            continue;
        }
        if let Some(dependency) = task
            .depends_on
            .iter()
            .find(|dependency| !keys.contains(*dependency))
        {
            return Err(invalid(format!(
                "depends_on names {dependency:?}, which is not the key of a queued task or of an earlier task in this request"
            )));
        }
        if let Some(key) = &task.key
            && !keys.insert(key.clone())
        {
            return Err(Failure::new(
                "native_delegation_conflict",
                format!("the key {key:?} is already used by another task of this queue"),
            ));
        }
        queue.tasks.push(DelegationQueueTask {
            task_id,
            key: task.key,
            title: task.request.title.clone(),
            priority: task.priority,
            order: queue.next_order,
            depends_on: task.depends_on,
            ledger_refs: task.ledger_refs,
            producer_plugin_id: caller.plugin_id.to_owned(),
            state: DelegationTaskState::Queued,
            reason: None,
            attempt: 0,
            request_sequence: None,
        });
        queue.next_order = queue.next_order.saturating_add(1);
        requests.push(DelegationQueuedRequest {
            task_id,
            request: task.request,
        });
    }
    if queue
        .tasks
        .iter()
        .filter(|task| task.state.is_open())
        .count()
        > MAX_QUEUE_OPEN_TASKS
    {
        return Err(Failure::new(
            "native_delegation_queue_full",
            format!(
                "the queue would hold more than {MAX_QUEUE_OPEN_TASKS} queued or blocked tasks; wait for some to start or cancel some"
            ),
        ));
    }
    if !requests.is_empty() {
        persist(state, session, &mut queue, requests).await?;
        if let Some(turn) = &bypass {
            let mut map = guard(&state.delegation_queues.bypass);
            for task_id in &enqueued {
                map.insert(*task_id, Arc::clone(turn));
            }
        }
    }
    drop(held);
    trigger(state, session);
    let mut response = response(state, session, &queue, limits).await?;
    response.enqueued = enqueued;
    Ok(response)
}

/// `harness.queue`: the calling session's queue. Reads only; never dispatches.
pub async fn queue(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeQueueRequest,
) -> Result<NativeQueueResponse, Failure> {
    let queue = load(state, caller.session_id)
        .await?
        .unwrap_or_else(|| DelegationQueue::new(1));
    let mut response = response(state, caller.session_id, &queue, input.limits).await?;
    if queue.tasks.is_empty() && queue.next_order == 0 {
        response.target_concurrency = 0;
    }
    Ok(response)
}

/// Find the task a dequeue reference names: its identity or its key.
fn find(queue: &DelegationQueue, reference: &str) -> Option<usize> {
    queue.tasks.iter().position(|task| {
        task.key.as_deref() == Some(reference) || task.task_id.to_string() == reference
    })
}

/// `harness.dequeue`: cancel or reprioritize queued or blocked tasks.
pub async fn dequeue(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeDequeueRequest,
) -> Result<NativeQueueResponse, Failure> {
    input.validate().map_err(invalid)?;
    let session = caller.session_id;
    let lock = state.delegation_queues.lock_for(session);
    let held = lock.lock().await;
    let mut queue = load(state, session).await?.ok_or_else(|| {
        Failure::new(
            "native_delegation_queue_empty",
            "this session has no queued tasks",
        )
    })?;
    let starting = guard(&state.delegation_queues.starting)
        .get(&session)
        .copied();
    let mut skipped = Vec::new();
    let mut changed = false;
    for reference in &input.tasks {
        let skip = |reason: &str| NativeDequeueSkipped {
            task: reference.clone(),
            reason: reason.to_owned(),
        };
        let Some(index) = find(&queue, reference) else {
            skipped.push(skip("no task of this queue has this identity or key"));
            continue;
        };
        let task = &mut queue.tasks[index];
        if starting == Some(task.task_id) {
            skipped.push(skip("the task is being started right now"));
            continue;
        }
        if !task.state.is_open() {
            skipped.push(skip(match task.state {
                DelegationTaskState::Started => {
                    "the task already started; use harness.interrupt on its child session"
                }
                _ => "the task is already cancelled",
            }));
            continue;
        }
        match (input.action, input.priority) {
            (NativeDequeueAction::Cancel, _) => {
                task.state = DelegationTaskState::Cancelled;
                task.reason = None;
                guard(&state.delegation_queues.bypass).remove(&task.task_id);
            }
            (NativeDequeueAction::Reprioritize, priority) => {
                task.priority = priority.unwrap_or(task.priority);
                if task.state == DelegationTaskState::Blocked {
                    task.state = DelegationTaskState::Queued;
                    task.reason = None;
                    task.attempt = task.attempt.saturating_add(1);
                }
            }
        }
        changed = true;
    }
    if changed {
        persist(state, session, &mut queue, Vec::new()).await?;
    }
    drop(held);
    if changed {
        trigger(state, session);
    }
    let mut response = response(state, session, &queue, NativeDelegationLimits::default()).await?;
    response.skipped = skipped;
    Ok(response)
}

/// `harness.dispatch`: set the target concurrency, or pause or resume dispatch.
pub async fn dispatch(
    state: &Arc<ServerState>,
    caller: Caller<'_>,
    input: NativeDispatchRequest,
) -> Result<NativeQueueResponse, Failure> {
    let max = input.limits.max_active_children;
    if let Some(target) = input.target_concurrency
        && !(1..=max).contains(&target)
    {
        return Err(invalid(format!(
            "target_concurrency must be between 1 and max_active_children ({max})"
        )));
    }
    if input.default_concurrency == 0 || max == 0 {
        return Err(invalid("concurrency limits must be positive"));
    }
    let session = caller.session_id;
    let lock = state.delegation_queues.lock_for(session);
    let held = lock.lock().await;
    let existing = load(state, session).await?;
    let created = existing.is_none();
    let mut queue =
        existing.unwrap_or_else(|| DelegationQueue::new(input.default_concurrency.min(max)));
    let before = (queue.target_concurrency, queue.paused);
    if let Some(target) = input.target_concurrency {
        queue.target_concurrency = target;
    }
    if let Some(paused) = input.paused {
        queue.paused = paused;
    }
    let changed = created || before != (queue.target_concurrency, queue.paused);
    if changed {
        persist(state, session, &mut queue, Vec::new()).await?;
    }
    drop(held);
    // Every call retries dispatch, so a coordinator can resume a task deferred for low disk
    // space once it freed some.
    trigger(state, session);
    response(state, session, &queue, input.limits).await
}

/// Run a dispatch pass for `session` now, or once the running pass ends.
pub fn trigger(state: &Arc<ServerState>, session: SessionId) {
    {
        let mut passes = guard(&state.delegation_queues.passes);
        if let Some(rerun) = passes.get_mut(&session) {
            *rerun = true;
            return;
        }
        passes.insert(session, false);
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            if let Err(reason) = Box::pin(pass(&state, session)).await {
                state.delegation_queues.set_dispatchable(session, false);
                tracing::warn!(%session, code = reason.code, reason = %reason.message, "delegation queue dispatch deferred");
            }
            if !take_rerun(&state, session) {
                return;
            }
        }
    });
}

/// Consume a rerun requested during the pass; otherwise end the session's pass.
fn take_rerun(state: &ServerState, session: SessionId) -> bool {
    let mut passes = guard(&state.delegation_queues.passes);
    match passes.get_mut(&session) {
        Some(rerun) if *rerun => {
            *rerun = false;
            true
        }
        _ => {
            passes.remove(&session);
            false
        }
    }
}

/// Whether a dependency lets a task start.
enum Dependency {
    Ready,
    Waiting,
    Failed(String),
}

/// Evaluate `task`'s dependencies. `statuses` caches child statuses within one pass.
async fn dependencies(
    state: &ServerState,
    queue: &DelegationQueue,
    task: &DelegationQueueTask,
    statuses: &mut BTreeMap<SessionId, NativeChildStatus>,
) -> Dependency {
    let mut waiting = false;
    for key in &task.depends_on {
        let Some(dependency) = queue
            .tasks
            .iter()
            .find(|candidate| candidate.key.as_deref() == Some(key.as_str()))
        else {
            return Dependency::Failed(format!("dependency {key} is no longer in the queue"));
        };
        match dependency.state {
            DelegationTaskState::Cancelled => {
                return Dependency::Failed(format!("dependency {key} was cancelled"));
            }
            DelegationTaskState::Blocked => {
                return Dependency::Failed(format!("dependency {key} is blocked"));
            }
            DelegationTaskState::Queued => waiting = true,
            DelegationTaskState::Started => {
                let status = if let Some(status) = statuses.get(&dependency.task_id) {
                    *status
                } else {
                    let status = match state
                        .sessions
                        .session_summary_non_owning(dependency.task_id)
                        .await
                    {
                        Ok(summary) => native_delegation::summarize(state, &summary).await.status,
                        Err(_) => NativeChildStatus::Unknown,
                    };
                    statuses.insert(dependency.task_id, status);
                    status
                };
                match status {
                    NativeChildStatus::Settled => {}
                    NativeChildStatus::Failed | NativeChildStatus::FailedTransient => {
                        return Dependency::Failed(format!(
                            "dependency {key} (child {}) failed",
                            dependency.task_id
                        ));
                    }
                    NativeChildStatus::Interrupted => {
                        return Dependency::Failed(format!(
                            "dependency {key} (child {}) was interrupted",
                            dependency.task_id
                        ));
                    }
                    NativeChildStatus::Blocked | NativeChildStatus::Cancelled => {
                        return Dependency::Failed(format!(
                            "dependency {key} (child {}) did not start",
                            dependency.task_id
                        ));
                    }
                    NativeChildStatus::Running
                    | NativeChildStatus::NeedsAttention
                    | NativeChildStatus::Unknown
                    | NativeChildStatus::Queued => waiting = true,
                }
            }
        }
    }
    if waiting {
        Dependency::Waiting
    } else {
        Dependency::Ready
    }
}

fn reason(text: &str) -> String {
    bounded_single_line(text, MAX_QUEUE_REASON_BYTES)
}

/// Block queued tasks whose dependencies failed (transitively) and pick the highest-priority
/// ready task.
async fn evaluate(
    state: &ServerState,
    queue: &mut DelegationQueue,
) -> (Vec<DelegationQueueTask>, Option<usize>) {
    let mut statuses = BTreeMap::new();
    let mut blocked = Vec::new();
    loop {
        let mut ready = None;
        let mut changed = false;
        let candidates = ordered(queue)
            .into_iter()
            .filter(|task| task.state == DelegationTaskState::Queued)
            .map(|task| task.task_id)
            .collect::<Vec<_>>();
        for task_id in candidates {
            let Some(index) = queue.tasks.iter().position(|task| task.task_id == task_id) else {
                continue;
            };
            let task = queue.tasks[index].clone();
            match dependencies(state, queue, &task, &mut statuses).await {
                Dependency::Ready => {
                    ready.get_or_insert(index);
                }
                Dependency::Waiting => {}
                Dependency::Failed(why) => {
                    let task = &mut queue.tasks[index];
                    task.state = DelegationTaskState::Blocked;
                    task.reason = Some(reason(&why));
                    blocked.push(task.clone());
                    changed = true;
                }
            }
        }
        // A newly blocked task blocks its own dependents; re-evaluate until nothing changes.
        if !changed {
            return (blocked, ready);
        }
    }
}

/// Start ready tasks while the session has fewer active children than its target.
async fn pass(state: &Arc<ServerState>, session: SessionId) -> Result<(), Failure> {
    let lock = state.delegation_queues.lock_for(session);
    loop {
        let held = lock.lock().await;
        let Some(mut queue) = load(state, session).await? else {
            state.delegation_queues.remember_without_queue(session);
            note_dispatchable(state, session, false);
            return Ok(());
        };
        if queue.paused {
            note_dispatchable(state, session, false);
            return Ok(());
        }
        let (blocked, ready) = evaluate(state, &mut queue).await;
        if !blocked.is_empty() {
            persist(state, session, &mut queue, Vec::new()).await?;
        }
        note_dispatchable(
            state,
            session,
            queue
                .tasks
                .iter()
                .any(|task| task.state == DelegationTaskState::Queued),
        );
        let started = if let Some(index) = ready {
            let task = queue.tasks[index].clone();
            start_ready(state, session, &queue, task, held).await?
        } else {
            drop(held);
            None
        };
        for task in &blocked {
            report(state, session, &queue, task, DispatchEvent::Blocked, None).await;
        }
        match started {
            Some(Attempt::Recorded(queue, task, event)) => {
                report(state, session, &queue, &task, event, None).await;
            }
            Some(Attempt::Deferred(task, episode)) => {
                if let Some(episode) = episode {
                    report(
                        state,
                        session,
                        &queue,
                        &task,
                        DispatchEvent::Deferred,
                        Some(episode),
                    )
                    .await;
                }
                return Ok(());
            }
            None => return Ok(()),
        }
    }
}

/// What a start attempt did, when it did anything to report.
enum Attempt {
    /// The task started or became blocked; the queue was updated.
    Recorded(DelegationQueue, DelegationQueueTask, DispatchEvent),
    /// The task stays queued because of a transient condition ([`DeferralCause`]); the pass
    /// stops. Carries the task with the reason (not persisted) and the episode to report, when
    /// this attempt opened one.
    Deferred(DelegationQueueTask, Option<u64>),
}

/// Start `task` if a lane is free, then record and return the outcome to report. `None` means
/// nothing started or was recorded (no free lane, or no slot).
async fn start_ready(
    state: &Arc<ServerState>,
    session: SessionId,
    queue: &DelegationQueue,
    task: DelegationQueueTask,
    held: tokio::sync::MutexGuard<'_, ()>,
) -> Result<Option<Attempt>, Failure> {
    let request = request_of(state, session, &task).await;
    let max = request
        .as_ref()
        .map_or(queue.target_concurrency, |request| {
            request.limits.max_active_children
        });
    let target = queue.target_concurrency.min(max);
    let active = native_delegation::active_children(state, session, task.task_id, target).await?;
    if active >= target {
        drop(held);
        return Ok(None);
    }
    guard(&state.delegation_queues.starting).insert(session, task.task_id);
    drop(held);
    let outcome = match request {
        Ok(request) => {
            let invocation_id = format!("queue:{}", task.task_id);
            let cancel_state = TurnCancelState::default();
            let start = ChildStart {
                parent: session,
                plugin_id: &task.producer_plugin_id,
                invocation_id: &invocation_id,
                delegating_turn_id: None,
                parent_bypasses: may_bypass(state, session, task.task_id, &request),
                cancel_state: &cancel_state,
            };
            native_delegation::start_child(state, &start, request)
                .await
                .map(drop)
        }
        Err(why) => Err(Failure::new("native_delegation_queue_unavailable", why)),
    };
    let lock = state.delegation_queues.lock_for(session);
    let held = lock.lock().await;
    guard(&state.delegation_queues.starting).remove(&session);
    if matches!(&outcome, Err(failure) if failure.code == SLOTS_EXHAUSTED) {
        // Stays queued; the next child settlement retries.
        return Ok(None);
    }
    if let Err(failure) = &outcome
        && let Some(cause) = DeferralCause::of(failure.code)
    {
        // Stays queued and stops the pass; see the module documentation.
        drop(held);
        state.delegation_queues.set_dispatchable(session, false);
        let episode = state.delegation_queues.open_deferral(session, cause);
        if cause == DeferralCause::Account {
            schedule_retry(state, session);
        }
        let mut deferred = task;
        deferred.reason = Some(reason(&failure.message));
        return Ok(Some(Attempt::Deferred(deferred, episode)));
    }
    state.delegation_queues.close_deferral(session);
    let mut queue = load(state, session).await?.ok_or_else(damaged)?;
    let Some(recorded) = queue
        .tasks
        .iter_mut()
        .find(|candidate| candidate.task_id == task.task_id)
        .filter(|candidate| candidate.state == DelegationTaskState::Queued)
    else {
        return Ok(None);
    };
    let event = match outcome {
        Ok(()) => {
            recorded.state = DelegationTaskState::Started;
            recorded.reason = None;
            guard(&state.delegation_queues.bypass).remove(&task.task_id);
            DispatchEvent::Started
        }
        Err(failure) => {
            recorded.state = DelegationTaskState::Blocked;
            recorded.reason = Some(reason(&format!(
                "starting the task failed ({}): {}",
                failure.code, failure.message
            )));
            DispatchEvent::Blocked
        }
    };
    let recorded = recorded.clone();
    persist(state, session, &mut queue, Vec::new()).await?;
    drop(held);
    Ok(Some(Attempt::Recorded(queue, recorded, event)))
}

/// Run a pass for `session` again after its episode's current delay.
fn schedule_retry(state: &Arc<ServerState>, session: SessionId) {
    let Some(delay) = state.delegation_queues.arm_retry(session) else {
        return;
    };
    let mut shutdown = state.subscribe_shutdown();
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown.recv() => return,
            () = tokio::time::sleep(delay) => {}
        }
        if let Some(state) = state.upgrade()
            && state.delegation_queues.disarm_retry(session)
        {
            trigger(&state, session);
        }
    });
}

/// Whether an `inherit` task may receive the parent's bypass: the enqueuing turn could pass it,
/// has not been revoked since, and the session is still in bypass.
fn may_bypass(
    state: &ServerState,
    session: SessionId,
    task: SessionId,
    request: &NativeDelegateRequest,
) -> bool {
    request.permissions == SessionDelegationPermissions::Inherit
        && guard(&state.delegation_queues.bypass)
            .get(&task)
            .is_some_and(|turn| !turn.bypass_revoked())
        && crate::permission_mode::current(state, session) == TurnPermissionMode::Bypass
}

/// Report a dispatch event to the session, worded by the plugin that enqueued the task, at
/// most once per task attempt and event.
async fn report(
    state: &ServerState,
    session: SessionId,
    queue: &DelegationQueue,
    task: &DelegationQueueTask,
    event: DispatchEvent,
    episode: Option<u64>,
) {
    if let Err(reason) = Box::pin(notify(state, session, queue, task, event, episode)).await {
        tracing::warn!(%session, task = %task.task_id, ?event, reason, "dispatch notification not delivered");
    }
}

async fn notify(
    state: &ServerState,
    session: SessionId,
    queue: &DelegationQueue,
    task: &DelegationQueueTask,
    event: DispatchEvent,
    episode: Option<u64>,
) -> Result<(), String> {
    let producer = task.producer_plugin_id.clone();
    let mut key = format!("queue:{}:{}:{}", task.task_id, task.attempt, event.as_str());
    if let Some(episode) = episode {
        key = format!("{key}:{episode}");
    }
    if session_notifications::already_delivered(state, session, &producer, &key).await? {
        return Ok(());
    }
    let request = ComposeRequest {
        session_id: session.into(),
        event,
        task: NativeQueueTaskView::from(task).into(),
        queued: u32::try_from(
            queue
                .tasks
                .iter()
                .filter(|task| task.state == DelegationTaskState::Queued)
                .count(),
        )
        .unwrap_or(u32::MAX),
        target_concurrency: queue.target_concurrency,
        lanes: crate::outcome_ledger::lane_facts(state, session, session)
            .await
            .map(Into::into),
    };
    let response: ComposeResponse = state
        .plugins
        .invoke_endpoint_scoped_cancellable::<contract::client::ComposeEndpoint>(
            &producer,
            &contract::client::ComposeRequest { request },
            PluginInvocationScope::session(session.to_string()),
            COMPOSE_TIMEOUT,
            &ServiceCancellation::default(),
        )
        .await
        .map_err(|_| "the enqueuing plugin did not word the notification")?;
    if !response.is_bounded() {
        return Err("the notification exceeds its bounds".into());
    }
    let Some(notification) = response.notification else {
        return Ok(());
    };
    session_notifications::deliver(
        state,
        session,
        SessionNotification {
            producer,
            idempotency_key: key,
            text: notification.text,
            display_label: notification.display_label,
        },
    )
    .await
    .map(drop)
}

/// After a delegated child's turn settled: once the child's runtime is idle, run a pass for its
/// parent, whose lane it freed and whose dependents may now start.
///
/// The settled turn still counts as running until its runtime finishes, and a pass that runs
/// before then finds no free lane and starts nothing. Nothing else would run the parent's pass
/// again, so the wait for the runtime has no deadline: it ends only when the child's runtime is
/// idle or gone, or the daemon stops.
pub fn after_child_settlement(state: &ServerState, child: SessionId) {
    let Some(shared) = state.shared() else {
        return;
    };
    tokio::spawn(async move {
        let Ok(Some((parent, _))) = native_delegation::delegation_intent(&shared, child).await
        else {
            return;
        };
        if guard(&shared.delegation_queues.without_queue).contains(&parent) {
            return;
        }
        // Subscribe before the first check, so a change between the check and the wait wakes it.
        let mut changes = shared.activity_changes.subscribe();
        let mut shutdown = shared.subscribe_shutdown();
        while child_active(&shared, child).await {
            if shared
                .shutdown_requested
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            tokio::select! {
                _ = shutdown.recv() => return,
                // Runtime phase changes notify; the poll covers a change that does not.
                _ = changes.recv() => {}
                () = tokio::time::sleep(SETTLE_IDLE_POLL) => {}
            }
        }
        trigger(&shared, parent);
    });
}

async fn child_active(state: &ServerState, child: SessionId) -> bool {
    let Some(runtime) = state.session_runtimes.lock().await.get(&child).cloned() else {
        return false;
    };
    let busy = runtime.phase.lock().await.has_active_work();
    busy || runtime.current_turn.lock().await.is_some()
}

/// Startup recheck of a session this daemon recovered from a stopped owner: report started or
/// blocked tasks whose notification was not delivered, then dispatch.
pub async fn recheck(state: &Arc<ServerState>, session: SessionId) {
    let queue = match load(state, session).await {
        Ok(Some(queue)) => queue,
        Ok(None) => {
            state.delegation_queues.remember_without_queue(session);
            note_dispatchable(state, session, false);
            return;
        }
        Err(failure) => {
            tracing::warn!(%session, code = failure.code, "delegation queue recheck deferred");
            return;
        }
    };
    for task in &queue.tasks {
        let event = match task.state {
            DelegationTaskState::Started => DispatchEvent::Started,
            DelegationTaskState::Blocked => DispatchEvent::Blocked,
            DelegationTaskState::Queued | DelegationTaskState::Cancelled => continue,
        };
        report(state, session, &queue, task, event, None).await;
    }
    trigger(state, session);
}

/// Add ledger item `item` to the `ledger_refs` of the tasks `references` name (identities or
/// keys). Returns the references that were not linked, with why.
pub async fn link_ledger_item(
    state: &ServerState,
    session: SessionId,
    item: &str,
    references: &[String],
) -> Result<Vec<(String, String)>, Failure> {
    let lock = state.delegation_queues.lock_for(session);
    let held = lock.lock().await;
    let Some(mut queue) = load(state, session).await? else {
        return Ok(references
            .iter()
            .map(|reference| {
                (
                    reference.clone(),
                    "this session has no work queue".to_owned(),
                )
            })
            .collect());
    };
    let mut skipped = Vec::new();
    let mut changed = false;
    for reference in references {
        let Some(index) = find(&queue, reference) else {
            skipped.push((
                reference.clone(),
                "no task of this queue has this identity or key".to_owned(),
            ));
            continue;
        };
        let refs = &mut queue.tasks[index].ledger_refs;
        if refs.iter().any(|existing| existing == item) {
            continue;
        }
        if refs.len() >= bcode_session_models::delegation_queue::MAX_QUEUE_LEDGER_REFS {
            skipped.push((
                reference.clone(),
                "the task already references the most ledger items it may".to_owned(),
            ));
            continue;
        }
        refs.push(item.to_owned());
        changed = true;
    }
    if changed {
        persist(state, session, &mut queue, Vec::new()).await?;
    }
    drop(held);
    Ok(skipped)
}

/// Startup recheck of every session marked as holding dispatchable work, including sessions a
/// daemon released cleanly. The scan is bounded and reads no session history; each marked
/// session's queue is read as its latest queue event. Markers of sessions that no longer exist
/// are removed; a session another live daemon owns fails to open and is left to that daemon.
pub async fn recover(state: &Arc<ServerState>) {
    let Some(dir) = state
        .sessions
        .session_store_root()
        .map(|root| root.join(MARKER_DIR))
    else {
        return;
    };
    let marked = tokio::task::spawn_blocking(move || marked_sessions(&dir))
        .await
        .unwrap_or_default();
    if !marked.is_empty() {
        tracing::info!(
            sessions = marked.len(),
            "rechecking sessions with queued delegation work"
        );
    }
    for session in marked {
        if state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        match state.sessions.session_summary_non_owning(session).await {
            Err(bcode_session::SessionError::NotFound(_)) => {
                note_dispatchable(state, session, false);
            }
            // Anything else (including busy or damaged storage) still rechecks; reading the
            // queue reports what is wrong without changing the marker.
            _ => recheck(state, session).await,
        }
    }
}

/// Forget a session that went away: daemon memory and its marker.
pub fn forget(state: &ServerState, session: SessionId) {
    state.delegation_queues.forget(session);
    note_dispatchable(state, session, false);
}

#[cfg(test)]
pub fn marked(state: &ServerState) -> Vec<SessionId> {
    state
        .sessions
        .session_store_root()
        .map_or_default(|root| marked_sessions(&root.join(MARKER_DIR)))
}

#[cfg(test)]
pub async fn current(state: &ServerState, session: SessionId) -> Option<DelegationQueue> {
    load(state, session).await.ok().flatten()
}

#[cfg(test)]
pub fn pass_running(state: &ServerState, session: SessionId) -> bool {
    guard(&state.delegation_queues.passes).contains_key(&session)
}
