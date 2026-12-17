//! One dedicated connection carrying many session subscriptions.
//!
//! [`SessionSubscriptions`] owns the connection. A reader task routes responses to waiting
//! requests and deliveries to their [`SessionSubscription`]. Each subscription keeps at most
//! its latest undelivered replacement plus its terminal delivery: deliveries are complete
//! replacements, so a slow consumer skips intermediate states (the sequence then jumps)
//! instead of growing a queue. When the connection ends, every open subscription receives a
//! client-produced `ConnectionLost` terminal delivery; open a new subscription connection to
//! resynchronize. No delivery is replayed. The daemon's shutdown announcement on this connection
//! makes the client dormant (see `docs/daemon-dormancy.md`): subscribers wait on
//! [`BcodeClient::daemon_live`] before opening a new connection, so passive subscriptions never
//! start a daemon.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bcode_ipc::{EnvelopeKind, Event, Request, Response, ResponsePayload};
use bcode_session_models::{
    SessionSubscriptionBudgets, SessionSubscriptionCapabilities, SessionSubscriptionEnd,
    SessionSubscriptionPayload, SessionSubscriptionTarget,
};
use bcode_session_view_models::SessionViewSnapshot;
use switchy_async::io::{ReadHalf, WriteHalf};
use tokio::sync::{Notify, oneshot};

use crate::{BcodeClient, ClientError, LocalIpcStream};

/// One delivery on a multiplexed subscription connection.
pub type SessionSubscriptionDelivery =
    bcode_session_models::SessionSubscriptionDelivery<SessionViewSnapshot>;

#[derive(Default)]
struct Slot {
    latest: Option<SessionSubscriptionDelivery>,
    terminal: Option<SessionSubscriptionDelivery>,
    finished: bool,
}

#[derive(Default)]
struct Route {
    slot: Mutex<Slot>,
    notify: Notify,
}

impl Route {
    fn push(&self, delivery: SessionSubscriptionDelivery) {
        {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.terminal.is_some() || slot.finished {
                return;
            }
            if delivery.is_terminal() {
                slot.terminal = Some(delivery);
            } else {
                slot.latest = Some(delivery);
            }
        }
        self.notify.notify_one();
    }

    fn lose(&self, id: u64) {
        self.push(SessionSubscriptionDelivery {
            subscription_id: id,
            sequence: u64::MAX,
            payload: SessionSubscriptionPayload::Ended {
                reason: SessionSubscriptionEnd::ConnectionLost,
            },
        });
    }
}

struct Shared {
    writer: tokio::sync::Mutex<Option<WriteHalf<LocalIpcStream>>>,
    pending: Mutex<BTreeMap<u64, oneshot::Sender<Response>>>,
    routes: Mutex<BTreeMap<u64, Arc<Route>>>,
    next_request: AtomicU64,
    next_subscription: AtomicU64,
    lost: Mutex<bool>,
    closed: Notify,
    request_timeout: std::time::Duration,
    /// The client's shared daemon presence: the shutdown announcement on this connection makes
    /// it dormant, so waiting subscribers resubscribe only once real work revives the daemon.
    presence: crate::presence::Presence,
}

impl Shared {
    fn lose_all(&self) {
        *self
            .lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let routes = std::mem::take(
            &mut *self
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (id, route) in routes {
            route.lose(id);
        }
        self.closed.notify_waiters();
    }

    fn is_lost(&self) -> bool {
        *self
            .lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn request(&self, request: Request) -> Result<ResponsePayload, ClientError> {
        if self.is_lost() {
            return Err(ClientError::Protocol(
                "session subscription connection is closed".into(),
            ));
        }
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        let envelope = bcode_ipc::request_envelope(id, &request)?;
        let mut writer = self.writer.lock().await;
        let written = match writer.as_mut() {
            Some(writer) => Some(
                tokio::time::timeout(
                    self.request_timeout,
                    bcode_ipc::send_envelope(writer, &envelope),
                )
                .await,
            ),
            None => None,
        };
        drop(writer);
        let Some(written) = written else {
            return Err(ClientError::Protocol(
                "session subscription connection is closed".into(),
            ));
        };
        match written {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.lose_all();
                return Err(error.into());
            }
            Err(_) => {
                // A partial frame may have been written; the connection cannot be reused.
                self.lose_all();
                return Err(ClientError::RequestTimeout {
                    timeout: self.request_timeout,
                });
            }
        }
        let response = tokio::time::timeout(self.request_timeout, receiver)
            .await
            .map_err(|_| ClientError::RequestTimeout {
                timeout: self.request_timeout,
            })?
            .map_err(|_| ClientError::Protocol("session subscription connection closed".into()))?;
        match response {
            Response::Ok(payload) => Ok(payload),
            Response::Err(error) => Err(error.into()),
        }
    }
}

async fn read_loop(shared: Arc<Shared>, mut reader: ReadHalf<LocalIpcStream>) {
    while let Ok(envelope) = bcode_ipc::recv_envelope(&mut reader).await {
        match envelope.kind {
            EnvelopeKind::Response => {
                let Ok(response) = bcode_ipc::decode_response(&envelope.payload) else {
                    break;
                };
                let sender = shared
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&envelope.request_id);
                if let Some(sender) = sender {
                    let _ = sender.send(response);
                }
            }
            EnvelopeKind::Event => match bcode_ipc::decode_event(&envelope.payload) {
                Ok(Event::SessionSubscription(delivery)) => {
                    let route = shared
                        .routes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&delivery.subscription_id)
                        .cloned();
                    if let Some(route) = route {
                        let terminal = delivery.is_terminal();
                        let id = delivery.subscription_id;
                        route.push(*delivery);
                        if terminal {
                            shared
                                .routes
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&id);
                        }
                    }
                }
                Ok(Event::DaemonShutdown { reason }) => {
                    shared.presence.stopped(reason);
                    break;
                }
                Err(_) => break,
                Ok(_) => {}
            },
            _ => break,
        }
    }
    shared.lose_all();
}

/// A dedicated connection carrying many bounded session subscriptions.
///
/// Dropping it closes the connection, which releases every subscription on the daemon.
pub struct SessionSubscriptions {
    shared: Arc<Shared>,
    capabilities: SessionSubscriptionCapabilities,
    reader: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for SessionSubscriptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionSubscriptions")
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl Drop for SessionSubscriptions {
    fn drop(&mut self) {
        self.reader.abort();
        self.shared.lose_all();
        // Close the write half too, so the daemon releases every subscription even while
        // subscription handles outlive this connection owner.
        let shared = Arc::clone(&self.shared);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                shared.writer.lock().await.take();
            });
        }
    }
}

/// One subscription on a [`SessionSubscriptions`] connection.
///
/// Dropping it requests unsubscription in the background.
pub struct SessionSubscription {
    id: u64,
    route: Arc<Route>,
    shared: Arc<Shared>,
    unsubscribed: bool,
}

impl std::fmt::Debug for SessionSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionSubscription")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl SessionSubscriptions {
    /// Limits the daemon granted for this connection.
    #[must_use]
    pub const fn capabilities(&self) -> &SessionSubscriptionCapabilities {
        &self.capabilities
    }

    /// Whether the connection has ended. Every subscription then ends with `ConnectionLost`.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.is_lost()
    }

    /// Wait until the connection ends.
    pub async fn closed(&self) {
        let notified = self.shared.closed.notified();
        if self.shared.is_lost() {
            return;
        }
        notified.await;
    }

    /// Add one subscription. Its first delivery follows the daemon's acceptance.
    ///
    /// # Errors
    /// Returns the daemon's rejection (`session_subscription_budget`,
    /// `session_subscription_capacity`, `session_subscription_invalid_window`, an activity-watch
    /// scope failure, or an unavailable session) or a transport error.
    pub async fn subscribe(
        &self,
        target: SessionSubscriptionTarget,
    ) -> Result<SessionSubscription, ClientError> {
        let id = self
            .shared
            .next_subscription
            .fetch_add(1, Ordering::Relaxed);
        let route = Arc::new(Route::default());
        // Register before asking, so the first delivery cannot outrun its route.
        self.shared
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, Arc::clone(&route));
        let result = self
            .shared
            .request(Request::SessionSubscribe {
                subscription_id: id,
                target,
            })
            .await;
        match result {
            Ok(ResponsePayload::SessionSubscribed { subscription_id }) if subscription_id == id => {
                Ok(SessionSubscription {
                    id,
                    route,
                    shared: Arc::clone(&self.shared),
                    unsubscribed: false,
                })
            }
            other => {
                self.shared
                    .routes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                match other {
                    Err(error) => Err(error),
                    Ok(_) => Err(ClientError::UnexpectedResponse),
                }
            }
        }
    }
}

impl SessionSubscription {
    /// Connection-local subscription id.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Receive the latest undelivered replacement, then the terminal delivery, then `None`.
    ///
    /// Cancelling this future loses nothing.
    pub async fn recv(&mut self) -> Option<SessionSubscriptionDelivery> {
        loop {
            let notified = self.route.notify.notified();
            {
                let mut slot = self
                    .route
                    .slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(latest) = slot.latest.take() {
                    return Some(latest);
                }
                if let Some(terminal) = slot.terminal.take() {
                    slot.finished = true;
                    return Some(terminal);
                }
                if slot.finished {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Stop this subscription. Returns whether the daemon still had it.
    ///
    /// No delivery for this subscription is received after this returns.
    ///
    /// # Errors
    /// Returns a transport error when the connection is unusable.
    pub async fn unsubscribe(mut self) -> Result<bool, ClientError> {
        self.unsubscribed = true;
        self.finish_locally();
        match self
            .shared
            .request(Request::SessionUnsubscribe {
                subscription_id: self.id,
            })
            .await?
        {
            ResponsePayload::SessionUnsubscribed { existed, .. } => Ok(existed),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    fn finish_locally(&self) {
        self.shared
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        self.route
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finished = true;
    }
}

impl Drop for SessionSubscription {
    fn drop(&mut self) {
        if self.unsubscribed {
            return;
        }
        self.finish_locally();
        let shared = Arc::clone(&self.shared);
        let id = self.id;
        if !shared.is_lost()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = shared
                    .request(Request::SessionUnsubscribe {
                        subscription_id: id,
                    })
                    .await;
            });
        }
    }
}

impl BcodeClient {
    /// Open a dedicated connection that carries many session subscriptions.
    ///
    /// Requested budgets are clamped by the daemon; read the granted limits from
    /// [`SessionSubscriptions::capabilities`]. This connection is separate from request lanes
    /// and from per-connection watches, which keep working unchanged.
    ///
    /// # Errors
    /// Returns connection, handshake or daemon rejection errors.
    pub async fn open_session_subscriptions(
        &self,
        budgets: SessionSubscriptionBudgets,
    ) -> Result<SessionSubscriptions, ClientError> {
        let mut connection = self.connect("bcode-session-subscriptions").await?;
        connection.reconnect_client = None;
        let payload = connection
            .send_request(Request::OpenSessionSubscriptions { budgets })
            .await?;
        let ResponsePayload::SessionSubscriptionsOpened { capabilities } = payload else {
            return Err(ClientError::UnexpectedResponse);
        };
        let next_request = connection.next_request_id;
        let (reader, writer) = switchy_async::io::split(connection.stream);
        let shared = Arc::new(Shared {
            writer: tokio::sync::Mutex::new(Some(writer)),
            pending: Mutex::default(),
            routes: Mutex::default(),
            next_request: AtomicU64::new(next_request),
            next_subscription: AtomicU64::new(1),
            lost: Mutex::new(false),
            closed: Notify::new(),
            request_timeout: self.request_timeout,
            presence: self.presence.clone(),
        });
        let reader = tokio::spawn(read_loop(Arc::clone(&shared), reader));
        Ok(SessionSubscriptions {
            shared,
            capabilities,
            reader,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery(sequence: u64, terminal: bool) -> SessionSubscriptionDelivery {
        SessionSubscriptionDelivery {
            subscription_id: 7,
            sequence,
            payload: if terminal {
                SessionSubscriptionPayload::Ended {
                    reason: SessionSubscriptionEnd::SourceEnded,
                }
            } else {
                SessionSubscriptionPayload::Activity {
                    delivery: bcode_session_models::SessionActivityWatchDelivery {
                        handle: bcode_session_models::SessionActivityWatchHandle {
                            watch_id: bcode_session_models::SessionId::new(),
                            epoch: bcode_session_models::SessionId::new(),
                        },
                        sequence,
                        update: bcode_session_models::SessionActivityWatchUpdate::Changed,
                        snapshot: bcode_session_models::SessionActivityWatchSnapshot::default(),
                    },
                }
            },
        }
    }

    #[test]
    fn a_slow_consumer_sees_the_latest_replacement_then_the_terminal_delivery() {
        let route = Route::default();
        for sequence in 0..5 {
            route.push(delivery(sequence, false));
        }
        route.push(delivery(5, true));
        // Nothing after the terminal delivery is retained.
        route.push(delivery(6, false));
        let mut slot = route.slot.lock().unwrap();
        assert_eq!(
            slot.latest.take().map(|delivery| delivery.sequence),
            Some(4)
        );
        assert_eq!(
            slot.terminal.take().map(|delivery| delivery.sequence),
            Some(5)
        );
    }

    #[test]
    fn losing_the_connection_ends_open_routes_once() {
        let route = Route::default();
        route.push(delivery(0, false));
        route.lose(7);
        route.lose(7);
        let slot = route.slot.lock().unwrap();
        assert!(matches!(
            slot.terminal.as_ref().map(|delivery| &delivery.payload),
            Some(SessionSubscriptionPayload::Ended {
                reason: SessionSubscriptionEnd::ConnectionLost
            })
        ));
        assert_eq!(
            slot.latest.as_ref().map(|delivery| delivery.sequence),
            Some(0)
        );
    }
}
