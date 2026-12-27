//! Lets a credential refresh that was already sent finish after its invocation was cancelled.
//!
//! Once a refresh credential left the process, the provider may have replaced it. Its replacement
//! must reach the host's custody even if the user stops the turn meanwhile. Cancellation closes
//! the invocation's host port as a whole, so the host holds it back from the invocation while a
//! dispatched attempt is open:
//!
//! * The caller's own view of the cancellation does not change, so it need not wait.
//! * Only `commit-refresh` and `abandon-refresh` of that attempt are still served. Either ends
//!   the hold, whatever its outcome.
//! * The hold ends by itself after [`SETTLEMENT_LIMIT`].

use bcode_plugin_sdk::definition::invocation_services::{Artifact, Exchange, HostAnswer};
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceCancellation, ServiceOutcome};
use bcode_provider_auth_models::host_contract::client::{
    AbandonRefreshEndpoint, CommitRefreshEndpoint, DispatchRefreshEndpoint,
};
use bcode_tool::{
    ToolArtifactWriteResolution, ToolExchangeResolution, ToolInvocationInputResolution,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Longest a dispatched attempt holds cancellation back: a provider's bounded exchange (30 s) and
/// the bounded wait of its commit for the vault (10 s), with some room.
const SETTLEMENT_LIMIT: Duration = Duration::from_secs(45);

/// A step of the refresh protocol, with the attempt it names.
enum Step {
    Dispatch(String),
    Settle(String),
}

impl Step {
    fn of(call: &NestedCall) -> Option<Self> {
        if let Some(call) = call.read::<DispatchRefreshEndpoint>() {
            return Some(Self::Dispatch(call.request.attempt));
        }
        if let Some(call) = call.read::<AbandonRefreshEndpoint>() {
            return Some(Self::Settle(call.request.attempt));
        }
        call.read::<CommitRefreshEndpoint>()
            .map(|call| Self::Settle(call.request.attempt))
    }
}

struct OpenAttempt {
    attempt: String,
    deadline: Instant,
}

/// The cancellation of one invocation that may refresh credentials.
pub struct RefreshSettlement {
    /// The caller's cancellation.
    requested: ServiceCancellation,
    /// The cancellation that the invocation and its host port observe.
    delivered: ServiceCancellation,
    limit: Duration,
    open: Mutex<Option<OpenAttempt>>,
}

/// Ends the watch of an invocation's cancellation with the invocation.
pub struct Watch(tokio::task::JoinHandle<()>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl RefreshSettlement {
    /// Follow `requested`, the caller's cancellation of one invocation.
    pub fn new(requested: ServiceCancellation) -> Arc<Self> {
        Self::with_limit(requested, SETTLEMENT_LIMIT)
    }

    fn with_limit(requested: ServiceCancellation, limit: Duration) -> Arc<Self> {
        Arc::new(Self {
            requested,
            delivered: ServiceCancellation::default(),
            limit,
            open: Mutex::new(None),
        })
    }

    /// The cancellation to give to the invocation.
    pub const fn delivered(&self) -> &ServiceCancellation {
        &self.delivered
    }

    /// Deliver the cancellation, from `runtime`, once no attempt holds it back.
    pub fn watch(self: &Arc<Self>, runtime: &tokio::runtime::Handle) -> Watch {
        let settlement = Arc::clone(self);
        Watch(runtime.spawn(async move {
            settlement.requested.cancelled().await;
            while let Some(deadline) = settlement.deliver() {
                tokio::select! {
                    () = settlement.delivered.cancelled() => return,
                    () = tokio::time::sleep_until(deadline.into()) => {}
                }
            }
        }))
    }

    /// `host` as the invocation reaches it: closed by the caller's cancellation, but for what
    /// settles an open attempt.
    pub fn host(self: &Arc<Self>, host: Arc<dyn InvocationHost>) -> Arc<dyn InvocationHost> {
        Arc::new(SettlingHost {
            settlement: Arc::clone(self),
            host,
        })
    }

    /// Hold cancellation back for `attempt`, unless it was already requested.
    fn hold(&self, attempt: &str) -> bool {
        let mut open = self.open();
        // Checked under the lock that `deliver` takes, so a later cancellation sees the hold.
        if self.requested.is_cancelled() {
            return false;
        }
        *open = Some(OpenAttempt {
            attempt: attempt.to_owned(),
            deadline: Instant::now() + self.limit,
        });
        drop(open);
        true
    }

    fn holds(&self, attempt: &str) -> bool {
        self.open()
            .as_ref()
            .is_some_and(|open| open.attempt == attempt && Instant::now() < open.deadline)
    }

    fn release(&self) {
        *self.open() = None;
        self.deliver();
    }

    /// Deliver a requested cancellation, or return until when an open attempt holds it back.
    fn deliver(&self) -> Option<Instant> {
        let open = self.open();
        if !self.requested.is_cancelled() {
            return None;
        }
        let held = open
            .as_ref()
            .map(|open| open.deadline)
            .filter(|deadline| Instant::now() < *deadline);
        drop(open);
        if held.is_none() {
            self.delivered.cancel();
        }
        held
    }

    fn open(&self) -> MutexGuard<'_, Option<OpenAttempt>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Releases the hold of an attempt when its call ends, however it ends.
struct Release(Option<Arc<RefreshSettlement>>);

impl Release {
    fn of(settlement: &Arc<RefreshSettlement>) -> Self {
        Self(Some(Arc::clone(settlement)))
    }

    /// Keep the hold beyond the call.
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(settlement) = &self.0 {
            settlement.release();
        }
    }
}

struct SettlingHost {
    settlement: Arc<RefreshSettlement>,
    host: Arc<dyn InvocationHost>,
}

impl SettlingHost {
    /// The answer of the host, or `cancelled` once the caller cancelled the invocation.
    fn unless_cancelled<T: Send + 'static>(
        &self,
        cancelled: T,
        ask: impl FnOnce(&dyn InvocationHost) -> HostAnswer<T>,
    ) -> HostAnswer<T> {
        if self.settlement.requested.is_cancelled() {
            return Box::pin(std::future::ready(cancelled));
        }
        ask(&*self.host)
    }
}

impl InvocationHost for SettlingHost {
    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        self.unless_cancelled(ToolArtifactWriteResolution::Cancelled, |host| {
            host.write_artifact(artifact)
        })
    }

    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        self.unless_cancelled(ToolInvocationInputResolution::Cancelled, |host| {
            host.receive_input(timeout)
        })
    }

    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        self.unless_cancelled(ToolExchangeResolution::Cancelled, |host| {
            host.exchange(exchange)
        })
    }

    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        match Step::of(&call) {
            Some(Step::Dispatch(attempt)) if self.settlement.hold(&attempt) => {
                let hold = Release::of(&self.settlement);
                let answer = self.host.call_service(call);
                Box::pin(async move {
                    let answer = answer.await;
                    if matches!(answer, ServiceOutcome::Responded { .. }) {
                        hold.keep();
                    }
                    answer
                })
            }
            Some(Step::Settle(attempt)) if self.settlement.holds(&attempt) => {
                let hold = Release::of(&self.settlement);
                let answer = self.host.call_service(call);
                Box::pin(async move {
                    let answer = answer.await;
                    drop(hold);
                    answer
                })
            }
            _ => self.unless_cancelled(ServiceOutcome::Cancelled, |host| host.call_service(call)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_provider_auth_models::host_contract::{self, client};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn step(operation: &bmux_plugin_sdk::OperationId, attempt: &str) -> NestedCall {
        use bcode_provider_auth_models::{
            AuthCredentialUpdateRequest, AuthRefreshAttemptRequest, AuthRefreshBeginRequest,
            AuthRefreshCommitRequest,
        };
        let named = || AuthRefreshAttemptRequest {
            schema_version: 1,
            provider_id: "example".into(),
            profile: "one".into(),
            attempt: attempt.into(),
        };
        let AuthRefreshAttemptRequest {
            schema_version,
            provider_id,
            profile,
            attempt,
        } = named();
        let credentials = BTreeMap::from([("refresh_token".to_owned(), Some("rotated".into()))]);
        let operation = operation.as_str();
        if operation == host_contract::OP_DISPATCH_REFRESH.as_str() {
            NestedCall::new::<DispatchRefreshEndpoint>(&client::DispatchRefreshRequest {
                request: named(),
            })
        } else if operation == host_contract::OP_ABANDON_REFRESH.as_str() {
            NestedCall::new::<AbandonRefreshEndpoint>(&client::AbandonRefreshRequest {
                request: named(),
            })
        } else if operation == host_contract::OP_COMMIT_REFRESH.as_str() {
            NestedCall::new::<CommitRefreshEndpoint>(&client::CommitRefreshRequest {
                request: AuthRefreshCommitRequest {
                    schema_version,
                    provider_id,
                    profile,
                    attempt,
                    credentials,
                },
            })
        } else if operation == host_contract::OP_BEGIN_REFRESH.as_str() {
            NestedCall::new::<client::BeginRefreshEndpoint>(&client::BeginRefreshRequest {
                request: AuthRefreshBeginRequest {
                    schema_version,
                    provider_id,
                    profile,
                    credentials,
                    staged: Some(true),
                },
            })
        } else {
            NestedCall::new::<client::UpdateCredentialsEndpoint>(
                &client::UpdateCredentialsRequest {
                    request: AuthCredentialUpdateRequest {
                        schema_version,
                        provider_id,
                        profile,
                        credentials,
                    },
                },
            )
        }
        .expect("a call")
    }

    /// Answers every call with `answer`, and counts them.
    struct Host {
        answer: ServiceOutcome,
        served: Arc<AtomicUsize>,
    }

    impl InvocationHost for Host {
        fn call_service(&self, _: NestedCall) -> HostAnswer<ServiceOutcome> {
            self.served.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(self.answer.clone()))
        }
    }

    fn host(answer: ServiceOutcome) -> (Arc<dyn InvocationHost>, Arc<AtomicUsize>) {
        let served = Arc::new(AtomicUsize::new(0));
        let host = Host {
            answer,
            served: Arc::clone(&served),
        };
        (Arc::new(host), served)
    }

    const fn responded() -> ServiceOutcome {
        ServiceOutcome::Responded {
            response: Vec::new(),
        }
    }

    const fn served(answer: &ServiceOutcome) -> bool {
        matches!(answer, ServiceOutcome::Responded { .. })
    }

    async fn delivered(settlement: &RefreshSettlement) {
        tokio::time::timeout(Duration::from_secs(5), settlement.delivered.cancelled())
            .await
            .expect("cancellation is delivered");
    }

    #[tokio::test]
    async fn a_dispatched_attempt_settles_after_cancellation_and_nothing_else_is_served() {
        for settle in [
            host_contract::OP_COMMIT_REFRESH,
            host_contract::OP_ABANDON_REFRESH,
        ] {
            let (host, count) = host(responded());
            let requested = ServiceCancellation::default();
            let settlement = RefreshSettlement::new(requested.clone());
            let _watch = settlement.watch(&tokio::runtime::Handle::current());
            let host = settlement.host(host);
            let call = |operation: &_, attempt| host.call_service(step(operation, attempt));

            assert!(served(
                &call(&host_contract::OP_DISPATCH_REFRESH, "one").await
            ));
            requested.cancel();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!settlement.delivered.is_cancelled());
            for (operation, attempt) in [
                (&host_contract::OP_BEGIN_REFRESH, "one"),
                (&host_contract::OP_UPDATE_CREDENTIALS, "one"),
                (&host_contract::OP_DISPATCH_REFRESH, "one"),
                (&settle, "other"),
            ] {
                assert!(!served(&call(operation, attempt).await));
            }
            assert_eq!(count.load(Ordering::SeqCst), 1);

            assert!(served(&call(&settle, "one").await));
            assert!(settlement.delivered.is_cancelled());
            assert!(
                !served(&call(&settle, "one").await),
                "an attempt settles once"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_is_delivered_at_once_without_a_dispatched_attempt() {
        let (host, _) = host(responded());
        let requested = ServiceCancellation::default();
        let settlement = RefreshSettlement::new(requested.clone());
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        let host = settlement.host(host);
        assert!(served(
            &host
                .call_service(step(&host_contract::OP_BEGIN_REFRESH, "one"))
                .await
        ));
        requested.cancel();
        delivered(&settlement).await;
        assert!(!served(
            &host
                .call_service(step(&host_contract::OP_DISPATCH_REFRESH, "one"))
                .await
        ));
    }

    #[tokio::test]
    async fn an_attempt_that_never_settles_holds_cancellation_only_for_a_while() {
        let (host, _) = host(responded());
        let requested = ServiceCancellation::default();
        let settlement =
            RefreshSettlement::with_limit(requested.clone(), Duration::from_millis(100));
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        let host = settlement.host(host);
        assert!(served(
            &host
                .call_service(step(&host_contract::OP_DISPATCH_REFRESH, "one"))
                .await
        ));
        requested.cancel();
        delivered(&settlement).await;
        assert!(!served(
            &host
                .call_service(step(&host_contract::OP_COMMIT_REFRESH, "one"))
                .await
        ));
    }

    #[tokio::test]
    async fn a_refused_dispatch_does_not_hold_cancellation_back() {
        let (host, _) = host(ServiceOutcome::failed("refused", "refused"));
        let requested = ServiceCancellation::default();
        let settlement = RefreshSettlement::new(requested.clone());
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        let host = settlement.host(host);
        assert!(!served(
            &host
                .call_service(step(&host_contract::OP_DISPATCH_REFRESH, "one"))
                .await
        ));
        requested.cancel();
        delivered(&settlement).await;
    }

    #[tokio::test]
    async fn a_dispatch_nobody_waits_for_does_not_hold_cancellation_back() {
        struct Silent;
        impl InvocationHost for Silent {
            fn call_service(&self, _: NestedCall) -> HostAnswer<ServiceOutcome> {
                Box::pin(std::future::pending())
            }
        }
        let requested = ServiceCancellation::default();
        let settlement = RefreshSettlement::new(requested.clone());
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        let host = settlement.host(Arc::new(Silent));
        drop(host.call_service(step(&host_contract::OP_DISPATCH_REFRESH, "one")));
        requested.cancel();
        delivered(&settlement).await;
    }
}
