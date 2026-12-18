//! Multiplexed connection-owned session subscriptions.
//!
//! A connection opens one subscription session with negotiated per-class budgets, then adds
//! and removes subscriptions by client-chosen id. Each subscription is pumped by one task that
//! reads its source (an activity watch, a semantic window observation or a plugin notification
//! feed) and writes deliveries
//! as connection events. A pump reads the next state only after the previous delivery was
//! written, so sources coalesce and nothing queues without bound. A write that cannot complete
//! within the event-send timeout disconnects the client, which ends every subscription.
//!
//! Ordering: the `SessionSubscribed` response precedes a subscription's first delivery, and
//! the `SessionUnsubscribed` response follows its last one. Cancellation is only observed while
//! waiting on the source, never during a write, so a frame is never cut short.

use crate::{
    ClientEventSink, ServerState, SessionApplicationHandle, SharedWriter, session_observation,
};
use bcode_ipc::Event;
use bcode_session_models::{
    ClientId, SessionActivityWatchHandle, SessionApplication as _,
    SessionObservationApplication as _, SessionSubscriptionBudgets as Budgets,
    SessionSubscriptionCapabilities as Capabilities, SessionSubscriptionClass as Class,
    SessionSubscriptionDelivery, SessionSubscriptionEnd as End,
    SessionSubscriptionPayload as Payload, SessionSubscriptionTarget as Target,
    application::SessionApplicationFailure as Failure,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{oneshot, watch};

fn failure(code: &str, message: &str) -> Failure {
    Failure {
        code: code.into(),
        message: message.into(),
    }
}

struct Subscription {
    class: Class,
    cancel: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

struct Connection {
    granted: Budgets,
    capabilities: Capabilities,
    sink: ClientEventSink,
    subscriptions: BTreeMap<u64, Subscription>,
}

impl Connection {
    fn count(&self, class: Class) -> usize {
        self.subscriptions
            .values()
            .filter(|subscription| subscription.class == class)
            .count()
    }

    fn admit(&self, class: Class) -> bool {
        let granted = match class {
            Class::Live => self.granted.live,
            Class::Window => self.granted.windows,
            Class::Activity => self.granted.activity,
            Class::Plugin => self.granted.plugins,
        };
        self.count(class) < usize::from(granted)
    }
}

/// Daemon-wide registry of multiplexed subscription connections.
#[derive(Default)]
pub struct SessionSubscriptionHub {
    connections: Mutex<BTreeMap<ClientId, Connection>>,
}

impl std::fmt::Debug for SessionSubscriptionHub {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionSubscriptionHub")
            .finish_non_exhaustive()
    }
}

/// A source opened for a subscription, owned by its pump. Dropping it releases the source.
enum Source {
    Activity(ActivityGuard),
    Window(Box<session_observation::SessionObservation>),
    Plugin(crate::plugin_notifications::PluginNotificationSubscriber),
}

const fn is_window(class: Class) -> bool {
    matches!(class, Class::Live | Class::Window)
}

/// Releases the activity watch when its pump stops for any reason.
struct ActivityGuard {
    state: Weak<ServerState>,
    owner: ClientId,
    handle: SessionActivityWatchHandle,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            state.activity_watches.close(self.owner, self.handle);
        }
    }
}

/// Start signal for an admitted subscription; fire it after the response was written.
pub struct SubscriptionStart(oneshot::Sender<()>);

impl SubscriptionStart {
    /// Allow deliveries to begin.
    pub fn start(self) {
        let _ = self.0.send(());
    }
}

impl SessionSubscriptionHub {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<ClientId, Connection>>, Failure> {
        self.connections.lock().map_err(|_| {
            failure(
                "session_subscriptions_unavailable",
                "Session subscriptions are unavailable.",
            )
        })
    }

    fn window_count(connections: &BTreeMap<ClientId, Connection>) -> usize {
        connections
            .values()
            .map(|connection| connection.count(Class::Live) + connection.count(Class::Window))
            .sum()
    }

    /// Open this connection's subscription session with negotiated budgets.
    ///
    /// # Errors
    /// Rejects a connection that already opened one.
    pub fn open(
        &self,
        client_id: ClientId,
        writer: SharedWriter,
        metrics: bcode_metrics::MetricsRegistry,
        requested: Budgets,
    ) -> Result<Capabilities, Failure> {
        let granted = requested.granted();
        let capabilities = Capabilities::for_budgets(
            granted,
            crate::activity_watch::MAX_DELIVERY_BYTES,
            crate::plugin_notifications::MAX_SNAPSHOT_BYTES,
        );
        let mut connections = self.lock()?;
        if connections.contains_key(&client_id) {
            return Err(failure(
                "session_subscriptions_already_open",
                "This connection already opened session subscriptions.",
            ));
        }
        connections.insert(
            client_id,
            Connection {
                granted,
                capabilities,
                sink: ClientEventSink::new(client_id, writer, metrics),
                subscriptions: BTreeMap::new(),
            },
        );
        drop(connections);
        Ok(capabilities)
    }

    fn check(&self, client_id: ClientId, id: u64, class: Class) -> Result<Capabilities, Failure> {
        let connections = self.lock()?;
        let result = Self::admission(&connections, client_id, id, class);
        drop(connections);
        result
    }

    fn admission(
        connections: &BTreeMap<ClientId, Connection>,
        client_id: ClientId,
        id: u64,
        class: Class,
    ) -> Result<Capabilities, Failure> {
        let connection = connections.get(&client_id).ok_or_else(|| {
            failure(
                "session_subscriptions_not_open",
                "Open session subscriptions on this connection first.",
            )
        })?;
        if connection.subscriptions.contains_key(&id) {
            return Err(failure(
                "session_subscription_duplicate",
                "Subscription id is already in use on this connection.",
            ));
        }
        if !connection.admit(class) {
            return Err(failure(
                "session_subscription_budget",
                "The negotiated budget for this subscription class is exhausted.",
            ));
        }
        if is_window(class)
            && Self::window_count(connections)
                >= bcode_session_models::MAX_DAEMON_WINDOW_SUBSCRIPTIONS
        {
            return Err(failure(
                "session_subscription_capacity",
                "Daemon window subscription capacity is exhausted.",
            ));
        }
        Ok(connection.capabilities)
    }

    /// Admit and open one subscription. Deliveries begin once the returned start fires.
    ///
    /// # Errors
    /// Rejects unopened connections, duplicate ids, exhausted budgets, invalid targets and
    /// source failures such as absent or unauthorized sessions.
    pub async fn subscribe(
        &self,
        state: &Arc<ServerState>,
        client_id: ClientId,
        id: u64,
        target: Target,
    ) -> Result<SubscriptionStart, Failure> {
        let class = target.class();
        let capabilities = self.check(client_id, id, class)?;
        let source = Self::open_source(state, client_id, class, capabilities, target).await?;
        self.register(state, client_id, id, class, source)
    }

    async fn open_source(
        state: &Arc<ServerState>,
        client_id: ClientId,
        class: Class,
        capabilities: Capabilities,
        target: Target,
    ) -> Result<Source, Failure> {
        Ok(match target {
            Target::Activity { scope } => Source::Activity(ActivityGuard {
                state: Arc::downgrade(state),
                owner: client_id,
                handle: SessionApplicationHandle::new(state, client_id)
                    .open_activity_watch(scope)
                    .await?,
            }),
            Target::Window { request, .. } => {
                let limits = match class {
                    Class::Live => capabilities.live,
                    _ => capabilities.windows,
                };
                if request.max_snapshot_bytes > limits.max_snapshot_bytes
                    || request.window.limits.max_bytes > limits.max_snapshot_bytes
                    || request.max_updates > limits.max_updates
                    || request.window.limits.max_items > request.max_updates
                {
                    return Err(failure(
                        "session_subscription_invalid_window",
                        "Window request exceeds the negotiated limits for its tier.",
                    ));
                }
                let observation = SessionApplicationHandle::new(state, client_id)
                    .observe_session(request)
                    .await
                    .map_err(|error| {
                        failure(
                            "session_subscription_window_unavailable",
                            &error.to_string(),
                        )
                    })?;
                Source::Window(Box::new(observation))
            }
            Target::PluginNotifications { interface_id } => Source::Plugin(
                state
                    .plugin_notifications
                    .subscribe(&state.plugins, &interface_id)?,
            ),
        })
    }

    /// Register an opened source, or release it when admission no longer holds.
    fn register(
        &self,
        state: &Arc<ServerState>,
        client_id: ClientId,
        id: u64,
        class: Class,
        source: Source,
    ) -> Result<SubscriptionStart, Failure> {
        // Re-admit under the lock: another subscribe may have raced this one's source open.
        let mut connections = self.lock()?;
        let admitted = connections.get(&client_id).is_some_and(|connection| {
            !connection.subscriptions.contains_key(&id) && connection.admit(class)
        }) && (!is_window(class)
            || Self::window_count(&connections)
                < bcode_session_models::MAX_DAEMON_WINDOW_SUBSCRIPTIONS);
        let Some(connection) = connections.get_mut(&client_id).filter(|_| admitted) else {
            drop(connections);
            // Dropping the opened source releases its watch or observation.
            drop(source);
            return Err(failure(
                "session_subscription_budget",
                "The negotiated budget for this subscription class is exhausted.",
            ));
        };
        let (cancel, cancelled) = watch::channel(false);
        let (start, started) = oneshot::channel();
        let task = tokio::spawn(pump(
            Arc::downgrade(state),
            client_id,
            id,
            source,
            connection.sink.clone(),
            cancelled,
            started,
        ));
        connection.subscriptions.insert(
            id,
            Subscription {
                class,
                cancel,
                task: Some(task),
            },
        );
        drop(connections);
        Ok(SubscriptionStart(start))
    }

    /// Stop one subscription and wait until its last delivery was written.
    pub async fn unsubscribe(&self, client_id: ClientId, id: u64) -> bool {
        let removed = self.lock().ok().and_then(|mut connections| {
            connections
                .get_mut(&client_id)
                .and_then(|connection| connection.subscriptions.remove(&id))
        });
        let Some(mut subscription) = removed else {
            return false;
        };
        subscription.cancel.send_replace(true);
        if let Some(task) = subscription.task.take() {
            let _ = task.await;
        }
        true
    }

    /// Forget a subscription whose pump stopped on its own.
    fn finished(&self, client_id: ClientId, id: u64) {
        if let Ok(mut connections) = self.connections.lock()
            && let Some(connection) = connections.get_mut(&client_id)
        {
            connection.subscriptions.remove(&id);
        }
    }

    /// Release every subscription of a closed connection.
    pub fn remove_client(&self, client_id: ClientId) {
        let removed = self
            .connections
            .lock()
            .ok()
            .and_then(|mut connections| connections.remove(&client_id));
        if let Some(connection) = removed {
            for subscription in connection.subscriptions.into_values() {
                subscription.cancel.send_replace(true);
            }
        }
    }

    #[cfg(test)]
    pub fn connection_count(&self) -> usize {
        self.connections.lock().unwrap().len()
    }
}

enum Next {
    Deliver(Payload<bcode_session_view_models::SessionViewSnapshot>),
    DeliverThenEnd(Payload<bcode_session_view_models::SessionViewSnapshot>),
}

async fn next(state: &Weak<ServerState>, owner: ClientId, source: &mut Source) -> Next {
    match source {
        Source::Activity(guard) => {
            let handle = &guard.handle;
            let Some(state) = state.upgrade() else {
                return Next::DeliverThenEnd(Payload::Ended {
                    reason: End::Failed {
                        code: "daemon_stopping".into(),
                        message: "Daemon is stopping.".into(),
                    },
                });
            };
            match state.activity_watches.pull(owner, *handle).await {
                Ok(delivery) => Next::Deliver(Payload::Activity { delivery }),
                Err(error) => Next::DeliverThenEnd(Payload::Ended {
                    reason: End::Failed {
                        code: error.code,
                        message: error.message,
                    },
                }),
            }
        }
        Source::Window(observation) => match observation.recv().await {
            Some(envelope) => {
                let terminal = matches!(
                    envelope.event,
                    bcode_session_models::SessionObservationEvent::Ended { .. }
                );
                let payload = Payload::Window { envelope };
                if terminal {
                    Next::DeliverThenEnd(payload)
                } else {
                    Next::Deliver(payload)
                }
            }
            None => Next::DeliverThenEnd(Payload::Ended {
                reason: End::SourceEnded,
            }),
        },
        Source::Plugin(subscriber) => Next::Deliver(Payload::PluginNotifications {
            snapshot: subscriber.next().await,
        }),
    }
}

/// Whether the daemon is stopping (or already gone).
fn stopping(state: &Weak<ServerState>) -> bool {
    state.upgrade().is_none_or(|state| {
        state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    })
}

async fn pump(
    state: Weak<ServerState>,
    owner: ClientId,
    id: u64,
    mut source: Source,
    sink: ClientEventSink,
    mut cancelled: watch::Receiver<bool>,
    started: oneshot::Receiver<()>,
) {
    if started.await.is_err() {
        return;
    }
    let mut sequence = 0u64;
    let mut ending = false;
    loop {
        let payload = if ending {
            Payload::Ended {
                reason: End::SourceEnded,
            }
        } else {
            let step = tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => break,
                step = next(&state, owner, &mut source) => step,
            };
            match step {
                Next::Deliver(payload) => payload,
                // A daemon that stops closes its sources (activity projections and session
                // observations end with it). That is not this subscription failing: the
                // connection's shutdown announcement and close end it, and the client reports
                // `ConnectionLost` and resubscribes once a daemon is back.
                Next::DeliverThenEnd(_) if stopping(&state) => break,
                Next::DeliverThenEnd(payload) => {
                    // A non-terminal last payload is followed by an explicit end.
                    ending = !matches!(payload, Payload::Ended { .. });
                    payload
                }
            }
        };
        let terminal = matches!(payload, Payload::Ended { .. });
        let delivery = SessionSubscriptionDelivery {
            subscription_id: id,
            sequence,
            payload,
        };
        // Not cancellable: a frame is either fully written or the connection is dropped.
        if sink
            .send(Event::SessionSubscription(Box::new(delivery)))
            .await
            .is_err()
        {
            break;
        }
        sequence += 1;
        if terminal {
            if let Some(state) = state.upgrade() {
                state.session_subscriptions.finished(owner, id);
            }
            break;
        }
    }
    drop(source);
}
