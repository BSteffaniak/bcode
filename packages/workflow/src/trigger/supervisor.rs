//! The trigger supervisor: one running handle per binding per store.
//!
//! Each pass reconciles the registered bindings with the running handles:
//!
//! * a binding that was removed, became unusable or changed kind or configuration is stopped
//!   and its lease released;
//! * a usable active binding is started once this engine holds its lease, resuming from the
//!   stored cursor; while another engine holds it, it is on standby and taken over when that
//!   lease expires;
//! * a handle that failed is restarted after an exponential backoff, which resets once the
//!   trigger admits an event again; a handle that finished on its own stays finished;
//! * a trigger that reports its configuration as invalid, at its start or later, stays failed
//!   without a restart until the binding's kind or configuration changes;
//! * held leases are renewed every third of their lifetime, and a handle whose lease could not
//!   be renewed is stopped.
//!
//! Passive bindings (`manual`, `signal`) are never started and hold no lease.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, PoisonError, RwLock};
use std::time::Duration;

use bcode_workflow_models::{
    BindingId, Lease, Timestamp, TriggerBinding, TriggerEventSummary, TriggerHealth, TriggerStatus,
};
use tokio::sync::{Mutex, Notify};

use super::binding::Bound;
use super::{TriggerError, TriggerHandle, TriggerKinds, TriggerSink};
use crate::engine::core::Core;
use crate::error::{EngineError, Refusal};
use crate::storage::LeaseOutcome;

/// How long to wait for a stopping trigger; past it, its task is ended.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long an ended task may take to be gone.
const ABORT_GRACE: Duration = Duration::from_secs(1);

/// Restart backoff for failed triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerBackoff {
    /// The delay before the first restart, in milliseconds.
    pub initial_ms: u64,
    /// The longest delay, in milliseconds.
    pub max_ms: u64,
}

impl Default for TriggerBackoff {
    fn default() -> Self {
        Self {
            initial_ms: 1_000,
            max_ms: 300_000,
        }
    }
}

impl TriggerBackoff {
    /// The delay before restart number `attempt`, counting from 1: the initial delay doubled
    /// per earlier attempt, capped at the maximum.
    #[must_use]
    pub fn delay(&self, attempt: u32) -> u64 {
        let doublings = attempt.saturating_sub(1).min(63);
        self.initial_ms
            .saturating_mul(1_u64 << doublings)
            .min(self.max_ms)
    }
}

/// What one supervisor pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerPass {
    /// Handles started.
    pub started: usize,
    /// Handles stopped because their binding was removed, changed or lost.
    pub stopped: usize,
    /// Triggers that failed: scheduled for restart, or settled by a wrong configuration.
    pub failed: usize,
    /// When the next pass has work to do: a lease renewal, a restart or a takeover.
    pub next_wake: Option<Timestamp>,
}

impl TriggerPass {
    fn wake_at(&mut self, at: Timestamp) {
        self.next_wake = Some(self.next_wake.map_or(at, |wake| wake.min(at)));
    }
}

/// One binding's supervision state on this engine.
#[derive(Debug)]
struct Slot {
    /// The kind and configuration the handle was started with.
    spec: (String, serde_json::Value),
    lease: Option<Lease>,
    renewed_at: Timestamp,
    handle: Option<TriggerHandle>,
    emitted: Arc<AtomicU64>,
    health: TriggerHealth,
    restarts: u32,
    retry_at: Option<Timestamp>,
}

impl Slot {
    fn new(binding: &TriggerBinding, now: Timestamp) -> Self {
        Self {
            spec: spec(binding),
            lease: None,
            renewed_at: now,
            handle: None,
            emitted: Arc::new(AtomicU64::new(0)),
            health: TriggerHealth::Pending,
            restarts: 0,
            retry_at: None,
        }
    }

    /// Whether nothing is left to do until the binding changes: the trigger finished, or its
    /// configuration is invalid.
    const fn is_settled(&self) -> bool {
        matches!(
            self.health,
            TriggerHealth::Finished | TriggerHealth::Failed { .. }
        )
    }

    /// Record a failure: a wrong configuration settles the slot, anything else schedules a
    /// restart.
    fn fail(&mut self, error: &TriggerError, now: Timestamp, backoff: TriggerBackoff) {
        if let TriggerError::Config(problem) = error {
            self.retry_at = None;
            self.health = TriggerHealth::Failed {
                error: problem.clone(),
            };
            return;
        }
        let healthy = self.emitted.swap(0, Ordering::SeqCst) > 0;
        self.restarts = if healthy { 1 } else { self.restarts + 1 };
        let retry_at = now.plus_millis(backoff.delay(self.restarts));
        self.retry_at = Some(retry_at);
        self.health = TriggerHealth::Backoff {
            attempt: self.restarts,
            retry_at,
            error: error.to_string(),
        };
    }
}

fn spec(binding: &TriggerBinding) -> (String, serde_json::Value) {
    (binding.kind.clone(), binding.config.clone())
}

/// Trigger state shared by an engine's supervisor, sinks and ingress.
pub struct TriggerState {
    /// The kinds this engine can run.
    pub kinds: Arc<TriggerKinds>,
    /// Restart backoff.
    pub backoff: TriggerBackoff,
    bindings: RwLock<BTreeMap<BindingId, Arc<Bound>>>,
    slots: Mutex<BTreeMap<BindingId, Slot>>,
    last_events: SyncMutex<BTreeMap<BindingId, TriggerEventSummary>>,
    /// Wakes the supervisor loop: bindings changed or a handle ended.
    pub wake: Arc<Notify>,
}

impl std::fmt::Debug for TriggerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TriggerState")
            .field("kinds", &self.kinds)
            .finish_non_exhaustive()
    }
}

impl TriggerState {
    /// State for an engine that runs `kinds`.
    pub fn new(kinds: Arc<TriggerKinds>, backoff: TriggerBackoff) -> Self {
        Self {
            kinds,
            backoff,
            bindings: RwLock::new(BTreeMap::new()),
            slots: Mutex::new(BTreeMap::new()),
            last_events: SyncMutex::new(BTreeMap::new()),
            wake: Arc::new(Notify::new()),
        }
    }

    /// The registered binding `id`.
    pub fn bound(&self, id: &BindingId) -> Option<Arc<Bound>> {
        self.bindings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// Every registered binding, by identity.
    pub fn all(&self) -> Vec<Arc<Bound>> {
        self.bindings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Replace the registered bindings and wake the supervisor.
    pub fn replace(&self, bound: Vec<Bound>) {
        let bindings = bound
            .into_iter()
            .map(|bound| (bound.trigger.id.clone(), Arc::new(bound)))
            .collect();
        *self
            .bindings
            .write()
            .unwrap_or_else(PoisonError::into_inner) = bindings;
        self.wake.notify_one();
    }

    /// Remember the last event handled for `id`.
    pub fn record_event(&self, id: &BindingId, summary: TriggerEventSummary) {
        self.last_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), summary);
    }

    fn last_event(&self, id: &BindingId) -> Option<TriggerEventSummary> {
        self.last_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }
}

async fn stop_handle(id: &BindingId, handle: TriggerHandle) {
    if !handle.stop_within(STOP_GRACE, ABORT_GRACE).await {
        tracing::warn!(binding = %id, "a trigger that does not yield keeps running");
    }
}

/// Stop a slot's handle and release its lease.
async fn retire(core: &Core, id: &BindingId, slot: &mut Slot) -> Result<bool, EngineError> {
    let had_handle = match slot.handle.take() {
        Some(handle) => {
            stop_handle(id, handle).await;
            true
        }
        None => false,
    };
    if let Some(lease) = slot.lease.take() {
        core.storage
            .release_trigger_lease(id.as_str(), &lease, core.clock.now())
            .await?;
    }
    Ok(had_handle)
}

/// Run one supervisor pass.
pub async fn pass(core: &Arc<Core>) -> Result<TriggerPass, EngineError> {
    let state = &core.triggers;
    let mut report = TriggerPass::default();
    let mut slots = state.slots.lock().await;
    let bindings: BTreeMap<BindingId, Arc<Bound>> = state
        .all()
        .into_iter()
        .map(|bound| (bound.trigger.id.clone(), bound))
        .collect();
    let retired: Vec<BindingId> = slots
        .iter()
        .filter(|(id, slot)| {
            bindings
                .get(*id)
                .is_none_or(|bound| !bound.usable || spec(&bound.trigger.binding) != slot.spec)
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in retired {
        if let Some(mut slot) = slots.remove(&id)
            && retire(core, &id, &mut slot).await?
        {
            report.stopped += 1;
        }
    }
    for (id, bound) in &bindings {
        if !bound.usable {
            continue;
        }
        let Some(kind) = state.kinds.get(&bound.trigger.binding.kind).cloned() else {
            continue;
        };
        let now = core.clock.now();
        let slot = slots
            .entry(id.clone())
            .or_insert_with(|| Slot::new(&bound.trigger.binding, now));
        if kind.is_passive() {
            slot.health = TriggerHealth::Running;
            continue;
        }
        supervise(core, id, bound, &*kind, slot, &mut report).await?;
    }
    drop(slots);
    Ok(report)
}

/// Reconcile one active binding's slot.
async fn supervise(
    core: &Arc<Core>,
    id: &BindingId,
    bound: &Bound,
    kind: &dyn super::TriggerKind,
    slot: &mut Slot,
    report: &mut TriggerPass,
) -> Result<(), EngineError> {
    let state = &core.triggers;
    let now = core.clock.now();
    let renew_every = (core.config.lease_ttl_ms / 3).max(1);
    if slot.handle.as_ref().is_some_and(TriggerHandle::is_finished)
        && let Some(mut handle) = slot.handle.take()
    {
        match handle.join().await {
            Ok(()) => slot.health = TriggerHealth::Finished,
            Err(error) => {
                slot.fail(&error, now, state.backoff);
                report.failed += 1;
            }
        }
    }
    if slot.is_settled() {
        return settle(core, id, slot, now).await;
    }
    if let Some(lease) = slot.lease.clone()
        && now.since(slot.renewed_at) >= renew_every
    {
        match core
            .storage
            .renew_trigger_lease(id.as_str(), &lease, now)
            .await?
        {
            LeaseOutcome::Held(_) => slot.renewed_at = now,
            LeaseOutcome::Refused(_) => {
                slot.lease = None;
                if let Some(handle) = slot.handle.take() {
                    stop_handle(id, handle).await;
                    report.stopped += 1;
                }
                slot.health = TriggerHealth::Standby { holder: None };
            }
        }
    }
    if slot.handle.is_none() {
        if let Some(retry_at) = slot.retry_at
            && retry_at > now
        {
            report.wake_at(retry_at);
            if slot.lease.is_some() {
                report.wake_at(slot.renewed_at.plus_millis(renew_every));
            }
            return Ok(());
        }
        if slot.lease.is_none() && !acquire(core, id, slot, now, report).await? {
            return Ok(());
        }
        start(core, id, bound, kind, slot, now, report).await?;
        if slot.is_settled() {
            return settle(core, id, slot, now).await;
        }
    }
    if slot.lease.is_some() {
        report.wake_at(slot.renewed_at.plus_millis(renew_every));
    }
    Ok(())
}

/// Release the lease of a slot that starts nothing more.
async fn settle(
    core: &Core,
    id: &BindingId,
    slot: &mut Slot,
    now: Timestamp,
) -> Result<(), EngineError> {
    if let Some(lease) = slot.lease.take() {
        core.storage
            .release_trigger_lease(id.as_str(), &lease, now)
            .await?;
    }
    Ok(())
}

/// Try to take the binding's lease. Returns whether this engine holds it.
async fn acquire(
    core: &Core,
    id: &BindingId,
    slot: &mut Slot,
    now: Timestamp,
    report: &mut TriggerPass,
) -> Result<bool, EngineError> {
    match core
        .storage
        .acquire_trigger_lease(
            id.as_str(),
            &core.config.owner,
            now,
            core.config.lease_ttl_ms,
        )
        .await?
    {
        LeaseOutcome::Held(lease) => {
            slot.lease = Some(lease);
            slot.renewed_at = now;
            Ok(true)
        }
        LeaseOutcome::Refused(refusal) => {
            let holder = match &refusal {
                Refusal::LeaseBusy { holder } => Some(holder.owner.clone()),
                _ => None,
            };
            slot.health = TriggerHealth::Standby { holder };
            let expires = core
                .storage
                .trigger_lease(id.as_str())
                .await?
                .map_or(now, |state| state.expires_at());
            report.wake_at(expires.max(now.plus_millis(1)));
            Ok(false)
        }
    }
}

/// Start the binding's handle from its stored cursor.
async fn start(
    core: &Arc<Core>,
    id: &BindingId,
    bound: &Bound,
    kind: &dyn super::TriggerKind,
    slot: &mut Slot,
    now: Timestamp,
    report: &mut TriggerPass,
) -> Result<(), EngineError> {
    let cursor = core
        .storage
        .trigger_cursor(id.as_str())
        .await?
        .map(|cursor| cursor.cursor);
    let sink = TriggerSink::new(
        core,
        id.clone(),
        slot.lease.clone(),
        Arc::clone(&slot.emitted),
    );
    match kind.start(&bound.trigger, cursor, sink).await {
        Ok(handle) => {
            let finished = handle.finished();
            let wake = Arc::clone(&core.triggers.wake);
            tokio::spawn(async move {
                finished.await;
                wake.notify_one();
            });
            slot.handle = Some(handle);
            slot.retry_at = None;
            slot.health = TriggerHealth::Running;
            report.started += 1;
        }
        Err(error) => {
            slot.fail(&error, now, core.triggers.backoff);
            report.failed += 1;
            if let Some(retry_at) = slot.retry_at {
                report.wake_at(retry_at);
            }
        }
    }
    Ok(())
}

/// Stop every handle, all at once, and release every lease this engine holds.
pub async fn stop_all(core: &Core) -> Result<(), EngineError> {
    let mut slots = core.triggers.slots.lock().await;
    let taken = std::mem::take(&mut *slots);
    let retired = futures::future::join_all(
        taken
            .into_iter()
            .map(|(id, mut slot)| async move { retire(core, &id, &mut slot).await }),
    )
    .await;
    drop(slots);
    retired
        .into_iter()
        .find_map(Result::err)
        .map_or(Ok(()), Err)
}

/// Every registered binding's status.
pub async fn status(core: &Core) -> Result<Vec<TriggerStatus>, EngineError> {
    let state = &core.triggers;
    let slots: BTreeMap<BindingId, (TriggerHealth, Option<Lease>, u32)> = state
        .slots
        .lock()
        .await
        .iter()
        .map(|(id, slot)| {
            (
                id.clone(),
                (slot.health.clone(), slot.lease.clone(), slot.restarts),
            )
        })
        .collect();
    let mut statuses = Vec::new();
    for bound in state.all() {
        let id = &bound.trigger.id;
        let slot = slots.get(id);
        let health = match slot {
            Some((health, _, _)) => health.clone(),
            None if bound.usable => TriggerHealth::Pending,
            None => TriggerHealth::Failed {
                error: bound.diagnostics.iter().find(|d| d.is_error()).map_or_else(
                    || {
                        format!(
                            "no installed trigger kind is named {}",
                            bound.trigger.binding.kind
                        )
                    },
                    |diagnostic| diagnostic.message.clone(),
                ),
            },
        };
        statuses.push(TriggerStatus {
            binding: id.to_string(),
            kind: bound.trigger.binding.kind.clone(),
            health,
            lease: slot.and_then(|(_, lease, _)| lease.clone()),
            cursor: core
                .storage
                .trigger_cursor(id.as_str())
                .await?
                .map(|cursor| cursor.cursor),
            last_event: state.last_event(id),
            restarts: slot.map_or(0, |(_, _, restarts)| *restarts),
            diagnostics: bound.diagnostics.clone(),
        });
    }
    Ok(statuses)
}
