//! Bounded, fire-and-forget delivery of host failure facts to registry-discovered observers.
//!
//! Reporting never waits on observers: facts are admitted under deduplication and
//! per-session caps, queued with `try_send`, and dropped when the queue is full. A
//! background task delivers each fact to every provider of the observer interface with a
//! short timeout, ignoring responses and failures.
use bcode_plugin::{PluginInvocationScope, PluginRuntimeHost, PluginServiceCallError};
use bcode_plugin_sdk::host_failure::contract::client::{ObserveEndpoint, ObserveRequest};
use bcode_plugin_sdk::host_failure::{
    HostFailure, HostFailureKind, bounded_identifier, bounded_summary, contract,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::mpsc;

mod rejection;
pub use rejection::{rejection_summary, schema_violation};

/// Facts waiting for delivery; further facts are dropped while full.
const QUEUE_CAPACITY: usize = 64;
/// Distinct facts remembered for deduplication before the oldest is forgotten.
const MAX_REMEMBERED_FACTS: usize = 4_096;
/// Facts delivered per session over the daemon lifetime.
const MAX_FACTS_PER_SESSION: u32 = 32;
/// Sessions whose emission counts are tracked before the oldest is forgotten.
const MAX_TRACKED_SESSIONS: usize = 1_024;
/// Deadline for one observer to accept one fact.
const OBSERVER_TIMEOUT: Duration = Duration::from_secs(2);

type FactKey = (
    Option<String>,
    &'static str,
    Option<String>,
    Option<String>,
    Option<String>,
);

struct Delivery {
    failure: HostFailure,
    plugins: PluginRuntimeHost,
    providers: Vec<String>,
}

#[derive(Default)]
struct Admission {
    remembered: BTreeSet<FactKey>,
    remembered_order: VecDeque<FactKey>,
    per_session: BTreeMap<String, u32>,
    session_order: VecDeque<String>,
}

impl Admission {
    /// A rejection is one occurrence per call. Keep the session budget even for repeats.
    fn admit(&mut self, failure: &HostFailure) -> bool {
        let key = (failure.kind != HostFailureKind::ArgumentsRejected
            || failure.session_id.is_none())
        .then(|| fact_key(failure));
        if key
            .as_ref()
            .is_some_and(|key| self.remembered.contains(key))
        {
            return false;
        }
        if let Some(session_id) = &failure.session_id {
            let count = self.per_session.get(session_id).copied().unwrap_or(0);
            if count >= MAX_FACTS_PER_SESSION {
                return false;
            }
            if count == 0 {
                if self.session_order.len() >= MAX_TRACKED_SESSIONS
                    && let Some(oldest) = self.session_order.pop_front()
                {
                    self.per_session.remove(&oldest);
                }
                self.session_order.push_back(session_id.clone());
            }
            self.per_session.insert(session_id.clone(), count + 1);
        }
        let Some(key) = key else { return true };
        if self.remembered_order.len() >= MAX_REMEMBERED_FACTS
            && let Some(oldest) = self.remembered_order.pop_front()
        {
            self.remembered.remove(&oldest);
        }
        self.remembered.insert(key.clone());
        self.remembered_order.push_back(key);
        true
    }
}

/// Plugin availability is a daemon-wide fact: report it once per plugin, whichever
/// session first observed it.
fn fact_key(failure: &HostFailure) -> FactKey {
    if failure.kind == HostFailureKind::PluginUnavailable {
        return (
            None,
            failure.kind.as_str(),
            None,
            failure.plugin_id.clone(),
            None,
        );
    }
    (
        failure.session_id.clone(),
        failure.kind.as_str(),
        failure.tool_name.clone(),
        failure.plugin_id.clone(),
        failure.failure_class.clone(),
    )
}

/// Daemon-lifetime host failure reporter.
#[derive(Default)]
pub struct HostFailureObservers {
    admission: Mutex<Admission>,
    sender: OnceLock<mpsc::Sender<Delivery>>,
}

impl std::fmt::Debug for HostFailureObservers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostFailureObservers")
            .finish_non_exhaustive()
    }
}

impl HostFailureObservers {
    /// Queue `failure` for observers without waiting. Does nothing when no plugin observes
    /// host failures, when a non-rejection fact was already reported, when its session exhausted its
    /// budget, or when the delivery queue is full.
    pub fn report(&self, plugins: &PluginRuntimeHost, failure: &HostFailure) {
        let providers = plugins
            .registry()
            .service_registry()
            .providers_for(contract::INTERFACE_ID_STR)
            .map_or_default(|providers| providers.iter().cloned().collect::<Vec<_>>());
        if providers.is_empty() {
            return;
        }
        let Some(sender) = self.sender() else {
            return;
        };
        let failure = normalized(failure);
        if !self
            .admission
            .lock()
            .is_ok_and(|mut admission| admission.admit(&failure))
        {
            return;
        }
        if sender
            .try_send(Delivery {
                failure,
                plugins: plugins.clone(),
                providers,
            })
            .is_err()
        {
            tracing::debug!("host failure observer queue full; fact dropped");
        }
    }

    fn sender(&self) -> Option<&mpsc::Sender<Delivery>> {
        if let Some(sender) = self.sender.get() {
            return Some(sender);
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(self.sender.get_or_init(|| {
            let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
            runtime.spawn(deliver(receiver));
            sender
        }))
    }
}

/// Bound every field so facts stay small and identifier-shaped regardless of origin.
fn normalized(failure: &HostFailure) -> HostFailure {
    HostFailure {
        session_id: failure.session_id.as_deref().and_then(bounded_identifier),
        kind: failure.kind,
        tool_name: failure.tool_name.as_deref().and_then(bounded_identifier),
        plugin_id: failure.plugin_id.as_deref().and_then(bounded_identifier),
        failure_class: failure
            .failure_class
            .as_deref()
            .and_then(bounded_identifier),
        summary: failure.summary.as_deref().map(bounded_summary),
    }
}

async fn deliver(mut receiver: mpsc::Receiver<Delivery>) {
    while let Some(delivery) = receiver.recv().await {
        let Ok(request) = bcode_plugin_sdk::endpoint_request::<ObserveEndpoint>(&ObserveRequest {
            failure: delivery.failure.clone(),
        }) else {
            continue;
        };
        let scope = delivery.failure.session_id.clone().map_or_else(
            PluginInvocationScope::default,
            PluginInvocationScope::session,
        );
        for provider in &delivery.providers {
            if let Err(error) = delivery
                .plugins
                .invoke_service_scoped_with_timeout(
                    provider,
                    request.interface_id.clone(),
                    request.operation.clone(),
                    request.payload.clone(),
                    scope.clone(),
                    OBSERVER_TIMEOUT,
                )
                .await
            {
                tracing::debug!(plugin_id = %provider, %error, "host failure observer failed");
            }
        }
    }
}

/// Construct a fact with optional identifiers and a code-derived summary.
#[must_use]
pub fn fact(
    kind: HostFailureKind,
    session_id: Option<String>,
    tool_name: Option<&str>,
    plugin_id: Option<&str>,
    failure_class: &str,
) -> HostFailure {
    let summary = match (tool_name, plugin_id) {
        (Some(tool), _) => format!("{}: {failure_class} ({tool})", kind.as_str()),
        (None, Some(plugin)) => format!("{}: {failure_class} ({plugin})", kind.as_str()),
        (None, None) => format!("{}: {failure_class}", kind.as_str()),
    };
    HostFailure {
        session_id,
        kind,
        tool_name: tool_name.map(str::to_owned),
        plugin_id: plugin_id.map(str::to_owned),
        failure_class: Some(failure_class.to_owned()),
        summary: Some(summary),
    }
}

/// Service error codes tool owners use when a call's arguments are unacceptable.
const ARGUMENT_REJECTION_CODES: [&str; 5] = [
    "invalid_arguments",
    "invalid_argument",
    "invalid_request",
    "invalid_preparation",
    "validation_failed",
];

/// Whether `code` is a tool owner's report that the call's arguments are unacceptable.
#[must_use]
pub fn is_argument_rejection_code(code: &str) -> bool {
    ARGUMENT_REJECTION_CODES.contains(&code)
}

/// Classify a failed plugin preparation call into a kind and a stable class.
///
/// Arguments that violate the tool's declared input schema, or a service error whose code
/// reports unacceptable arguments, are `arguments_rejected`. Everything else is
/// `invocation_failed` with a transport-derived class.
#[must_use]
pub fn classify_preparation_error(
    error: &PluginServiceCallError,
    arguments_match_schema: bool,
) -> (HostFailureKind, String) {
    if !arguments_match_schema {
        return (
            HostFailureKind::ArgumentsRejected,
            "schema_violation".into(),
        );
    }
    match error {
        PluginServiceCallError::Service { code, .. } if is_argument_rejection_code(code) => {
            (HostFailureKind::ArgumentsRejected, code.clone())
        }
        PluginServiceCallError::Service { .. } => {
            (HostFailureKind::InvocationFailed, "preparation".into())
        }
        PluginServiceCallError::Invoke(error) => (
            HostFailureKind::InvocationFailed,
            plugin_load_error_class(error).into(),
        ),
        PluginServiceCallError::RequestEncode(_) | PluginServiceCallError::ResponseDecode(_) => {
            (HostFailureKind::InvocationFailed, "protocol".into())
        }
    }
}

/// Stable class of a plugin runtime failure.
#[must_use]
pub fn plugin_load_error_class(error: &bcode_plugin::PluginLoadError) -> &'static str {
    match error {
        bcode_plugin::PluginLoadError::LifecycleFailed {
            hook: "invocation_panicked",
            ..
        } => "panic",
        bcode_plugin::PluginLoadError::ServiceInvocationTimeout { .. } => "timeout",
        _ => "internal",
    }
}

/// Whether `arguments` satisfy `schema`. Schemas that do not compile are treated as
/// satisfied so only a definite violation is reported.
#[must_use]
pub fn arguments_match_schema(schema: &serde_json::Value, arguments: &serde_json::Value) -> bool {
    jsonschema::validator_for(schema).map_or(true, |validator| validator.is_valid(arguments))
}

#[cfg(test)]
mod tests;
