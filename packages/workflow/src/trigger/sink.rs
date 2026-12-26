//! Where a running trigger sends its events.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use bcode_workflow_models::{BindingId, Lease, Timestamp, TriggerEventOutcome};
use serde_json::Value;

use super::{TriggerError, TriggerEvent, admit};
use crate::clock::Clock;
use crate::engine::core::Core;

/// A running trigger's way to admit events and move its cursor.
///
/// A sink is bound to one binding and to the binding lease its trigger was started under.
/// Once another engine takes the binding over, every call fails with
/// [`TriggerError::Fenced`] and stores nothing, so the trigger should stop.
#[derive(Clone)]
pub struct TriggerSink {
    core: Weak<Core>,
    binding: BindingId,
    lease: Option<Lease>,
    clock: Arc<dyn Clock>,
    emitted: Arc<AtomicU64>,
}

impl std::fmt::Debug for TriggerSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TriggerSink")
            .field("binding", &self.binding)
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

impl TriggerSink {
    pub(crate) fn new(
        core: &Arc<Core>,
        binding: BindingId,
        lease: Option<Lease>,
        emitted: Arc<AtomicU64>,
    ) -> Self {
        Self {
            core: Arc::downgrade(core),
            binding,
            lease,
            clock: Arc::clone(&core.clock),
            emitted,
        }
    }

    /// The binding this sink admits events for.
    #[must_use]
    pub const fn binding(&self) -> &BindingId {
        &self.binding
    }

    /// The engine's clock. Triggers read time and wait for deadlines only through it.
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The current time on the engine's clock.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn core(&self) -> Result<Arc<Core>, TriggerError> {
        self.core.upgrade().ok_or(TriggerError::EngineGone)
    }

    /// Admit `event` and advance the cursor to its `cursor_after`, atomically. Returns once
    /// both are durable. An event admitted before returns its existing run; an event whose
    /// mapping fails or whose input is rejected is consumed without a run.
    ///
    /// # Errors
    ///
    /// * [`TriggerError::Fenced`] when another engine holds the binding.
    /// * [`TriggerError::Unready`] when the event's run cannot start now. The cursor stays: a
    ///   trigger should fail with this error, so that it is restarted and produces the event
    ///   again.
    /// * [`TriggerError::Unbound`] when the binding is no longer registered.
    /// * [`TriggerError::EngineGone`] and [`TriggerError::Engine`].
    pub async fn emit(&self, event: TriggerEvent) -> Result<TriggerEventOutcome, TriggerError> {
        let core = self.core()?;
        let bound = core
            .triggers
            .bound(&self.binding)
            .ok_or_else(|| TriggerError::Unbound(self.binding.clone()))?;
        let outcome = admit::admit_event(&core, &bound, event, self.lease.as_ref()).await?;
        self.emitted.fetch_add(1, Ordering::SeqCst);
        Ok(outcome)
    }

    /// Move the cursor to `cursor` without admitting a run, such as past skipped schedule
    /// ticks or to a starting position.
    ///
    /// # Errors
    ///
    /// * As [`Self::emit`].
    pub async fn advance(&self, cursor: Value) -> Result<(), TriggerError> {
        let core = self.core()?;
        admit::advance_cursor(&core, &self.binding, cursor, None, self.lease.as_ref()).await
    }
}
