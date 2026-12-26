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

use crate::PluginInvocationBridge;
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse, ServiceCancellation};
use bcode_provider_auth_models::host_contract;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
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
    fn of(call: &ToolInvocationServiceRequest) -> Option<Self> {
        use host_contract::client;
        if call.interface_id != host_contract::INTERFACE_ID_STR {
            return None;
        }
        let payload = call.payload.clone();
        if call.operation == host_contract::OP_DISPATCH_REFRESH.as_str() {
            serde_json::from_value::<client::DispatchRefreshRequest>(payload)
                .ok()
                .map(|call| Self::Dispatch(call.request.attempt))
        } else if call.operation == host_contract::OP_ABANDON_REFRESH.as_str() {
            serde_json::from_value::<client::AbandonRefreshRequest>(payload)
                .ok()
                .map(|call| Self::Settle(call.request.attempt))
        } else if call.operation == host_contract::OP_COMMIT_REFRESH.as_str() {
            serde_json::from_value::<client::CommitRefreshRequest>(payload)
                .ok()
                .map(|call| Self::Settle(call.request.attempt))
        } else {
            None
        }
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

    /// Serve one request of the invocation through `bridge`.
    ///
    /// # Errors
    /// Returns the error of the bridge's handler.
    pub fn request(
        &self,
        bridge: &PluginInvocationBridge,
        request: ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, String> {
        let ServiceBridgeRequest::InvokeService(call) = &request;
        match Step::of(call) {
            Some(Step::Dispatch(attempt)) if self.hold(&attempt) => {
                let answer = bridge.request(request, self.requested.clone());
                if !matches!(
                    answer,
                    Ok(ServiceBridgeResponse::Service(
                        ToolInvocationServiceResolution::Responded { .. }
                    ))
                ) {
                    self.release();
                }
                answer
            }
            Some(Step::Settle(attempt)) if self.holds(&attempt) => {
                let answer = bridge.request(request, self.delivered.clone());
                self.release();
                answer
            }
            _ if self.requested.is_cancelled() => Ok(ServiceBridgeResponse::Service(
                ToolInvocationServiceResolution::Cancelled,
            )),
            _ => bridge.request(request, self.requested.clone()),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn step(operation: &bmux_plugin_sdk::OperationId, attempt: &str) -> ServiceBridgeRequest {
        let mut request = serde_json::json!({
            "schema_version": 1,
            "provider_id": "example",
            "profile": "one",
            "attempt": attempt,
        });
        if operation.as_str() == host_contract::OP_COMMIT_REFRESH.as_str() {
            request["credentials"] = serde_json::json!({"refresh_token": "rotated"});
        }
        ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
            invocation_id: "turn".to_owned(),
            request_id: "refresh".to_owned(),
            route_id: None,
            interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
            operation: operation.as_str().to_owned(),
            payload: serde_json::json!({ "request": request }),
        })
    }

    /// A bridge that refuses calls whose cancellation was requested, and counts the others.
    fn bridge() -> (PluginInvocationBridge, Arc<AtomicUsize>) {
        let served = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&served);
        let bridge = PluginInvocationBridge::new(move |_, cancellation| {
            Ok(ServiceBridgeResponse::Service(
                if cancellation.is_cancelled() {
                    ToolInvocationServiceResolution::Cancelled
                } else {
                    count.fetch_add(1, Ordering::SeqCst);
                    ToolInvocationServiceResolution::Responded {
                        payload: serde_json::Value::Null,
                    }
                },
            ))
        });
        (bridge, served)
    }

    fn served(answer: &Result<ServiceBridgeResponse, String>) -> bool {
        matches!(
            answer,
            Ok(ServiceBridgeResponse::Service(
                ToolInvocationServiceResolution::Responded { .. }
            ))
        )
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
            let (bridge, count) = bridge();
            let requested = ServiceCancellation::default();
            let settlement = RefreshSettlement::new(requested.clone());
            let _watch = settlement.watch(&tokio::runtime::Handle::current());
            let call =
                |operation: &_, attempt| settlement.request(&bridge, step(operation, attempt));

            assert!(served(&call(&host_contract::OP_DISPATCH_REFRESH, "one")));
            requested.cancel();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!settlement.delivered.is_cancelled());
            for (operation, attempt) in [
                (&host_contract::OP_BEGIN_REFRESH, "one"),
                (&host_contract::OP_UPDATE_CREDENTIALS, "one"),
                (&host_contract::OP_DISPATCH_REFRESH, "one"),
                (&settle, "other"),
            ] {
                assert!(!served(&call(operation, attempt)));
            }
            assert_eq!(count.load(Ordering::SeqCst), 1);

            assert!(served(&call(&settle, "one")));
            assert!(settlement.delivered.is_cancelled());
            assert!(!served(&call(&settle, "one")), "an attempt settles once");
        }
    }

    #[tokio::test]
    async fn cancellation_is_delivered_at_once_without_a_dispatched_attempt() {
        let (bridge, _) = bridge();
        let requested = ServiceCancellation::default();
        let settlement = RefreshSettlement::new(requested.clone());
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        assert!(served(&settlement.request(
            &bridge,
            step(&host_contract::OP_BEGIN_REFRESH, "one")
        )));
        requested.cancel();
        delivered(&settlement).await;
        assert!(!served(&settlement.request(
            &bridge,
            step(&host_contract::OP_DISPATCH_REFRESH, "one")
        )));
    }

    #[tokio::test]
    async fn an_attempt_that_never_settles_holds_cancellation_only_for_a_while() {
        let (bridge, _) = bridge();
        let requested = ServiceCancellation::default();
        let settlement =
            RefreshSettlement::with_limit(requested.clone(), Duration::from_millis(100));
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        assert!(served(&settlement.request(
            &bridge,
            step(&host_contract::OP_DISPATCH_REFRESH, "one")
        )));
        requested.cancel();
        delivered(&settlement).await;
        assert!(!served(&settlement.request(
            &bridge,
            step(&host_contract::OP_COMMIT_REFRESH, "one")
        )));
    }

    #[tokio::test]
    async fn a_refused_dispatch_does_not_hold_cancellation_back() {
        let bridge = PluginInvocationBridge::new(|_, _| Err("refused".to_owned()));
        let requested = ServiceCancellation::default();
        let settlement = RefreshSettlement::new(requested.clone());
        let _watch = settlement.watch(&tokio::runtime::Handle::current());
        assert!(
            settlement
                .request(&bridge, step(&host_contract::OP_DISPATCH_REFRESH, "one"))
                .is_err()
        );
        requested.cancel();
        delivered(&settlement).await;
    }
}
