//! Triggers: the `workflow-trigger/v1` contract, its registry and the built-in kinds.
//!
//! A [`TriggerKind`] turns a binding's configuration into a running [`TriggerHandle`] that
//! produces [`TriggerEvent`]s through a [`TriggerSink`]. Every event becomes a submission of
//! the binding's workflow:
//!
//! * the run input is the binding's `input` expression evaluated over `event` (the payload)
//!   and `trigger` (`binding`, `workflow`, `kind` and `event_id`), or the payload itself;
//! * the idempotency key is `trigger/<binding id>/<event_id>`;
//! * the binding's cursor advances to the event's `cursor_after` in the same storage
//!   transaction that admits the run.
//!
//! An event that can never fit (its mapping fails, or the workflow rejects its input or
//! parameters) is consumed without a run. An event that only cannot start now, because
//! something its run needs is missing for the moment, is not consumed: the cursor stays, the
//! trigger fails with [`TriggerError::Unready`] and produces the event again when the
//! supervisor restarts it.
//!
//! Admission and cursor therefore move together or not at all. A trigger restarted after a
//! crash resumes from the stored cursor, so an admitted event is not produced again, and an
//! event produced again anyway (after a crash between admission and the trigger learning of it,
//! or by another daemon) finds its run through the idempotency key instead of starting a
//! second one.
//!
//! The engine's supervisor runs one handle per binding per store: it holds a lease per binding,
//! restarts failed triggers with backoff and reports each binding's [`TriggerStatus`]. Events
//! from outside (the `signal` kind's CLI and webhook ingress) need no lease: they enter through
//! [`Engine::emit_trigger_event`](crate::Engine::emit_trigger_event) and
//! [`Engine::emit_webhook`](crate::Engine::emit_webhook) respectively.
//!
//! Built-in kinds are [`manual`], [`cron`] and [`signal`]. File and git triggers are contributed
//! by plugins through the same contract as typed poll requests (see
//! [`PluginTriggerKind`](crate::plugin::PluginTriggerKind)): the plugin watches for changes,
//! coalesces them into events and keeps nothing durable, while the engine keeps the cursor,
//! such as a commit sha.
//!
//! [`TriggerStatus`]: bcode_workflow_models::TriggerStatus

pub mod cron;
pub mod manual;
pub mod signal;

mod admit;
pub(crate) mod binding;
mod handle;
mod sink;
mod supervisor;
mod validate;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use bcode_workflow_models::{BindingId, TriggerBinding};
use serde_json::Value;
use thiserror::Error;

pub(crate) use self::admit::admit_event;
pub(crate) use self::binding::Bound;
pub use self::binding::{BindingSource, BoundTrigger, TriggerSource};
pub use self::handle::{StopSignal, TriggerHandle};
pub use self::sink::TriggerSink;
pub use self::supervisor::{TriggerBackoff, TriggerPass};
pub(crate) use self::supervisor::{TriggerState, pass as supervisor_pass, status, stop_all};
pub use self::validate::{
    INPUT_VARIABLES, validate_binding, validate_binding_target, validate_bindings,
};
pub use bcode_workflow_models::TriggerEvent;

use crate::error::EngineError;

/// The contract version trigger kinds implement.
pub const TRIGGER_CONTRACT_VERSION: u32 = bcode_workflow_models::contract::CONTRACT_VERSION;

/// A trigger failed or was refused.
#[derive(Debug, Error)]
pub enum TriggerError {
    /// The binding's configuration is invalid for its kind; the trigger is not started again
    /// until the configuration changes.
    #[error("invalid trigger configuration: {0}")]
    Config(String),
    /// The trigger failed; the supervisor restarts it with backoff.
    #[error("trigger failed: {0}")]
    Failed(String),
    /// The event cannot start its run now because something the run needs is missing for the
    /// moment, such as a step kind of a disabled plugin. Neither the cursor nor a run was
    /// stored, so the event is admitted when it is emitted again later.
    #[error("event {event_id} cannot start a run now and was not consumed: {reason}")]
    Unready {
        /// The event.
        event_id: String,
        /// What is missing.
        reason: String,
    },
    /// No binding with this identity is registered.
    #[error("binding {0} is not registered")]
    Unbound(BindingId),
    /// No registered binding accepts external events under this name.
    #[error("no signal binding is named {0}")]
    UnknownSignal(String),
    /// The binding does not accept events from outside.
    #[error("binding {0} does not accept external events")]
    NotExternal(BindingId),
    /// The writer no longer holds the binding: another engine took it over.
    #[error("binding {0} is held by another engine")]
    Fenced(BindingId),
    /// The kind cannot be registered.
    #[error("cannot register trigger kind {kind}: {reason}")]
    Registration {
        /// The kind.
        kind: String,
        /// Why.
        reason: String,
    },
    /// The engine that issued the sink has shut down.
    #[error("the engine has shut down")]
    EngineGone,
    /// The engine or its storage failed.
    #[error(transparent)]
    Engine(#[from] EngineError),
}

impl From<crate::error::StorageError> for TriggerError {
    fn from(value: crate::error::StorageError) -> Self {
        Self::Engine(value.into())
    }
}

/// How events from outside reach a binding: the `signal` kind's ingress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingress {
    /// The name events are emitted under. Several bindings may share one name; an event
    /// emitted under it reaches each of them.
    pub name: String,
    /// Whether webhook deliveries are accepted, and on what terms.
    pub webhook: Option<WebhookPolicy>,
}

/// The terms on which a binding accepts webhook deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebhookPolicy {
    /// Refuse deliveries whose token the host did not verify.
    pub require_verified_token: bool,
}

/// A kind of trigger, implementing `workflow-trigger/v1`.
///
/// Kinds are stateless factories: all durable state is the binding's cursor, handed to
/// [`start`](Self::start) and advanced through the sink. A kind must produce the same event
/// identity for the same occurrence however often it is produced, and should coalesce bursts
/// of changes into one event when the workflow only needs the latest state.
#[async_trait]
pub trait TriggerKind: Send + Sync + std::fmt::Debug {
    /// The kind's identifier, as bindings name it, such as `cron`.
    fn kind(&self) -> &str;

    /// The kind's own version, for diagnostics.
    fn version(&self) -> u32 {
        1
    }

    /// The trigger contract version the kind implements.
    fn contract_version(&self) -> u32 {
        TRIGGER_CONTRACT_VERSION
    }

    /// The JSON Schema bindings' `config` must match. A binding without `config` is checked as
    /// an empty object.
    fn config_schema(&self) -> Value;

    /// Checks beyond the schema, such as parsing a cron expression.
    ///
    /// # Errors
    ///
    /// * A description of what is wrong with the configuration.
    fn check_config(&self, config: &Value) -> Result<(), String> {
        let _ = config;
        Ok(())
    }

    /// Whether the kind produces nothing on its own. Passive bindings are never started and
    /// hold no lease; `manual` and `signal` are passive.
    fn is_passive(&self) -> bool {
        false
    }

    /// How events from outside reach a binding of this kind, if they may.
    fn ingress(&self, binding: &TriggerBinding) -> Option<Ingress> {
        let _ = binding;
        None
    }

    /// Start producing events for `binding`, resuming after `cursor` (`None` on first start).
    ///
    /// The handle runs until it is stopped or fails. Events go through `sink`, whose
    /// [`emit`](TriggerSink::emit) returns once the event's run and the new cursor are durable.
    ///
    /// # Errors
    ///
    /// * [`TriggerError::Config`] when the configuration is unusable.
    /// * [`TriggerError::Failed`] when the trigger cannot start now; it is retried.
    async fn start(
        &self,
        binding: &BoundTrigger,
        cursor: Option<Value>,
        sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError>;
}

/// The trigger kinds an engine knows, by identifier.
#[derive(Debug, Clone, Default)]
pub struct TriggerKinds {
    kinds: BTreeMap<String, Arc<dyn TriggerKind>>,
}

impl TriggerKinds {
    /// No kinds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in kinds: `manual`, `cron` and `signal`.
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut kinds = Self::new();
        for kind in builtin_kinds() {
            kinds.kinds.insert(kind.kind().to_owned(), kind);
        }
        kinds
    }

    /// A shared registry of the built-in kinds, used where no registry is supplied.
    #[must_use]
    pub fn builtins() -> &'static Self {
        static BUILTINS: OnceLock<TriggerKinds> = OnceLock::new();
        BUILTINS.get_or_init(Self::with_builtins)
    }

    /// Add a kind.
    ///
    /// # Errors
    ///
    /// * [`TriggerError::Registration`] when the kind implements another contract version, its
    ///   identifier is empty or not a plain name, or a kind with the identifier is registered.
    pub fn register(&mut self, kind: Arc<dyn TriggerKind>) -> Result<(), TriggerError> {
        let name = kind.kind().to_owned();
        let refuse = |reason: String| TriggerError::Registration {
            kind: name.clone(),
            reason,
        };
        if kind.contract_version() != TRIGGER_CONTRACT_VERSION {
            return Err(refuse(format!(
                "it implements contract version {}, not {TRIGGER_CONTRACT_VERSION}",
                kind.contract_version()
            )));
        }
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c == '#') {
            return Err(refuse("the identifier must be a plain name".into()));
        }
        if self.kinds.contains_key(&name) {
            return Err(refuse("a kind with this identifier is registered".into()));
        }
        self.kinds.insert(name, kind);
        Ok(())
    }

    /// The kind named `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<&Arc<dyn TriggerKind>> {
        self.kinds.get(kind)
    }

    /// The registered identifiers, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.kinds.keys().map(String::as_str)
    }
}

fn builtin_kinds() -> [Arc<dyn TriggerKind>; 3] {
    [
        Arc::new(manual::ManualTrigger),
        Arc::new(cron::CronTrigger),
        Arc::new(signal::SignalTrigger),
    ]
}

/// A binding's configuration, with an absent one read as an empty object.
#[must_use]
pub fn effective_config(binding: &TriggerBinding) -> Value {
    if binding.config.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        binding.config.clone()
    }
}
