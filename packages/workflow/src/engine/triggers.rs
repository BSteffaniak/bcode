//! The engine's trigger surface: binding registration, supervision, ingress and status.

use std::collections::BTreeSet;
use std::sync::Arc;

use bcode_workflow_models::{
    BindingId, Catalog, ConfiguredBinding, Diagnostic, TriggerEvent, TriggerEventOutcome,
    TriggerStatus, WebhookDelivery,
};
use serde_json::{Value, json};

use super::Engine;
use crate::catalog::{self, RegisterError};
use crate::error::EngineError;
use crate::hash::content_hash;
use crate::trigger::{
    self, BoundTrigger, TriggerError, TriggerPass, TriggerSource, admit_event, binding,
};

/// What an externally emitted event did on one binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedEvent {
    /// The binding that received it.
    pub binding: BindingId,
    /// What happened.
    pub outcome: TriggerEventOutcome,
}

fn register_problem(name: &str, error: &RegisterError) -> Diagnostic {
    Diagnostic::error(
        "trigger_workflow_unavailable",
        format!("cannot register {name} for its triggers: {error}"),
    )
}

impl Engine {
    /// Register the trigger bindings of `sources` and the `configured` ones, replacing any
    /// registered before, and wake the supervisor.
    ///
    /// Each bound definition is pinned by content hash so its events' runs can reference
    /// it. A binding keeps its identity, and so its cursor, across definition changes. Bindings
    /// with errors stay registered, report their diagnostics in [`Self::trigger_status`] and
    /// never start. A binding of an unknown workflow, or a second one with the same identity,
    /// is only reported.
    ///
    /// Returns every diagnostic about the bindings.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`] when a definition cannot be pinned.
    pub async fn bind_triggers(
        &self,
        sources: &[TriggerSource],
        configured: &[ConfiguredBinding],
    ) -> Result<Vec<Diagnostic>, EngineError> {
        let core = &self.core;
        let (bound, mut diagnostics) = binding::resolve(
            sources,
            configured,
            &core.triggers.kinds,
            &*core.expressions,
        );
        let now = core.clock.now();
        let mut pinned = BTreeSet::new();
        for entry in &bound {
            if pinned.insert(entry.trigger.definition.clone()) {
                core.storage
                    .pin_definition(&entry.trigger.definition, &entry.workflow, now)
                    .await?;
            }
            diagnostics.extend(entry.diagnostics.iter().cloned());
        }
        core.triggers.replace(bound);
        Ok(diagnostics)
    }

    /// Register the bindings of every runnable catalog entry that declares triggers, plus the
    /// `configured` ones, as [`Self::bind_triggers`] does. Entries are registered with their
    /// package members, so `call` steps between members resolve.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`] when a definition cannot be pinned.
    pub async fn bind_catalog_triggers(
        &self,
        catalog: &Catalog,
        configured: &[ConfiguredBinding],
    ) -> Result<Vec<Diagnostic>, EngineError> {
        let wanted: BTreeSet<&str> = configured
            .iter()
            .map(|binding| binding.workflow.as_str())
            .collect();
        let mut sources = Vec::new();
        let mut diagnostics = Vec::new();
        for entry in &catalog.entries {
            let Some(workflow) = entry.workflow() else {
                continue;
            };
            if !entry.readiness.is_runnable()
                || (workflow.triggers.is_empty() && !wanted.contains(entry.name.as_str()))
            {
                continue;
            }
            match catalog::register(
                &*self.core.storage,
                catalog,
                &entry.name,
                self.core.clock.now(),
            )
            .await
            {
                Ok(_) => sources.push(TriggerSource {
                    name: entry.name.clone(),
                    workflow: workflow.clone(),
                }),
                Err(RegisterError::Storage(error)) => return Err(error.into()),
                Err(error) => diagnostics.push(register_problem(&entry.name, &error)),
            }
        }
        diagnostics.extend(self.bind_triggers(&sources, configured).await?);
        Ok(diagnostics)
    }

    /// The registered bindings, by identity.
    #[must_use]
    pub fn trigger_bindings(&self) -> Vec<BoundTrigger> {
        self.core
            .triggers
            .all()
            .iter()
            .map(|bound| bound.trigger.clone())
            .collect()
    }

    /// Run one supervisor pass: start, restart, renew and stop trigger handles to match the
    /// registered bindings.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn supervise_triggers(&self) -> Result<TriggerPass, EngineError> {
        trigger::supervisor_pass(&self.core).await
    }

    /// Supervise triggers until `shutdown` resolves, then stop every handle and release every
    /// binding lease. Passes run when bindings change, when a handle ends, and when a lease
    /// renewal, restart or takeover is due.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn run_triggers(
        &self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<(), EngineError> {
        let mut shutdown = std::pin::pin!(shutdown);
        let core = &self.core;
        let result = async {
            loop {
                let pass = self.supervise_triggers().await?;
                let idle = core
                    .clock
                    .now()
                    .plus_millis((core.config.lease_ttl_ms / 3).max(1));
                let wake_at = pass.next_wake.map_or(idle, |wake| wake.min(idle));
                let notified = core.triggers.wake.notified();
                tokio::select! {
                    () = &mut shutdown => return Ok::<(), EngineError>(()),
                    () = core.clock.sleep_until(wake_at) => {}
                    () = notified => {}
                }
            }
        }
        .await;
        let stopped = self.stop_triggers().await;
        result.and(stopped)
    }

    /// Stop every trigger handle and release every binding lease this engine holds.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn stop_triggers(&self) -> Result<(), EngineError> {
        trigger::stop_all(&self.core).await
    }

    /// Every registered binding's status on this engine: health, lease, cursor, last event,
    /// restarts and diagnostics.
    ///
    /// # Errors
    ///
    /// * [`EngineError::Storage`].
    pub async fn trigger_status(&self) -> Result<Vec<TriggerStatus>, EngineError> {
        trigger::status(&self.core).await
    }

    /// Emit an event from outside to the bindings `target` names: a binding identity
    /// (`<workflow>#<binding>`) or a signal name, which reaches every binding with that name.
    ///
    /// Each binding admits the event as it would its own trigger's: the run's idempotency key
    /// is `trigger/<binding id>/<event_id>`, so emitting the same event again returns the
    /// existing run. Needs no binding lease.
    ///
    /// # Errors
    ///
    /// * [`TriggerError::UnknownSignal`] when nothing registered matches `target`.
    /// * [`TriggerError::NotExternal`] when every binding `target` names is unusable or without
    ///   ingress.
    /// * [`TriggerError::Unready`] when a binding's run cannot start now. Every other binding got
    ///   the event; nothing keeps it for this one, so emit it again under the same identity
    ///   later.
    /// * [`TriggerError::Engine`] for an empty event identity and storage failures.
    /// * [`TriggerError::Failed`] when a binding's cursor keeps moving under concurrent writers.
    pub async fn emit_trigger_event(
        &self,
        target: &str,
        event_id: &str,
        payload: Value,
    ) -> Result<Vec<EmittedEvent>, TriggerError> {
        let event = TriggerEvent::new(event_id, json!({ "last_event": event_id }), payload);
        let mut emitted = Vec::new();
        let mut unready = None;
        for bound in self.ingress_targets(target, false)? {
            match admit_event(&self.core, &bound, event.clone(), None).await {
                Err(error @ TriggerError::Unready { .. }) => {
                    unready.get_or_insert(error);
                }
                admitted => emitted.push(EmittedEvent {
                    binding: bound.trigger.id.clone(),
                    outcome: admitted?,
                }),
            }
        }
        unready.map_or(Ok(emitted), Err)
    }

    /// Deliver a webhook to the bindings `target` names that accept webhooks.
    ///
    /// The event identity is the delivery's `delivery_id`, or its content hash when it has
    /// none, so a redelivered webhook returns its existing run. The event payload is the
    /// delivery itself (`body`, `headers`, `content_type`, `token_verified`). A binding that
    /// requires a verified token rejects an unverified delivery without consuming it.
    ///
    /// # Errors
    ///
    /// * As [`Self::emit_trigger_event`]; [`TriggerError::NotExternal`] also when no matching
    ///   binding accepts webhooks.
    pub async fn emit_webhook(
        &self,
        target: &str,
        delivery: WebhookDelivery,
    ) -> Result<Vec<EmittedEvent>, TriggerError> {
        let payload = serde_json::to_value(&delivery)
            .map_err(|error| TriggerError::Engine(EngineError::Invalid(error.to_string())))?;
        let event_id = delivery.delivery_id.clone().unwrap_or_else(|| {
            let mut identity = payload.clone();
            if let Some(object) = identity.as_object_mut() {
                object.remove("token_verified");
            }
            format!("sha256-{}", content_hash(&identity))
        });
        let event = TriggerEvent::new(&event_id, json!({ "last_event": event_id }), payload);
        let mut emitted = Vec::new();
        let mut unready = None;
        for bound in self.ingress_targets(target, true)? {
            let policy = self
                .core
                .triggers
                .kinds
                .get(&bound.trigger.binding.kind)
                .and_then(|kind| kind.ingress(&bound.trigger.binding))
                .and_then(|ingress| ingress.webhook);
            let admitted = if policy.is_some_and(|policy| policy.require_verified_token)
                && !delivery.token_verified
            {
                Ok(TriggerEventOutcome::Rejected {
                    reason: "the delivery's token was not verified".into(),
                })
            } else {
                admit_event(&self.core, &bound, event.clone(), None).await
            };
            match admitted {
                Err(error @ TriggerError::Unready { .. }) => {
                    unready.get_or_insert(error);
                }
                admitted => emitted.push(EmittedEvent {
                    binding: bound.trigger.id.clone(),
                    outcome: admitted?,
                }),
            }
        }
        unready.map_or(Ok(emitted), Err)
    }

    /// The usable bindings with ingress that `target` names, restricted to webhook ingress when
    /// `webhook` is set.
    fn ingress_targets(
        &self,
        target: &str,
        webhook: bool,
    ) -> Result<Vec<Arc<trigger::Bound>>, TriggerError> {
        let state = &self.core.triggers;
        let mut matched = Vec::new();
        let mut refused = None;
        for bound in state.all() {
            let ingress = state
                .kinds
                .get(&bound.trigger.binding.kind)
                .and_then(|kind| kind.ingress(&bound.trigger.binding));
            let by_id = bound.trigger.id.as_str() == target;
            let by_name = ingress
                .as_ref()
                .is_some_and(|ingress| ingress.name == target);
            if !by_id && !by_name {
                continue;
            }
            let accepts = bound.usable
                && ingress
                    .as_ref()
                    .is_some_and(|ingress| !webhook || ingress.webhook.is_some());
            if accepts {
                matched.push(bound);
            } else {
                refused.get_or_insert_with(|| bound.trigger.id.clone());
            }
        }
        if matched.is_empty() {
            return Err(refused.map_or_else(
                || TriggerError::UnknownSignal(target.to_owned()),
                TriggerError::NotExternal,
            ));
        }
        Ok(matched)
    }
}
