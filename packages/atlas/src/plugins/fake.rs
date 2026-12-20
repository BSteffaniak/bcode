//! An in-memory plugin host for tests and demos.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use bcode_atlas_models::plugin::contract::{self, client};
use bcode_atlas_models::plugin::{
    AtlasContributions, DecorateRequest, DecorateResponse, GroupAssignment, GroupRequest,
    GroupResponse, ListNodesRequest, NodePage, PanelDecoration, PluginNode,
};
use bcode_plugin_models::notification::{
    PluginNotificationProvider, PluginNotificationSnapshot, PluginNotificationStatus,
};
use bcode_session_models::SessionId;
use futures::StreamExt as _;
use futures::channel::mpsc;

use super::host::{
    AtlasPluginHost, PluginCallError, PluginNotifications, decode_request_frame, response_frame,
};

/// One fake plugin's answers.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    /// What `describe` returns.
    pub contributions: AtlasContributions,
    /// Every node, paged in order with a numeric cursor.
    pub nodes: Vec<PluginNode>,
    /// The node revision reported with pages.
    pub revision: u64,
    /// Whether the provider does not push notifications (reported as unsupported).
    pub silent: bool,
    /// Group segments by grouper and session.
    pub groups: BTreeMap<(String, SessionId), String>,
    /// Decorations by session.
    pub decorations: BTreeMap<SessionId, PanelDecoration>,
    /// Operations that fail with a service error.
    pub failing: Vec<String>,
}

/// One fake provider's notification stream.
#[derive(Debug, Clone, Copy)]
struct FakeStream {
    stream: u64,
    sequence: u64,
    /// The sequence last published to subscribers.
    published: u64,
}

#[derive(Debug, Default)]
struct Inner {
    providers: BTreeMap<String, FakeProvider>,
    streams: BTreeMap<String, FakeStream>,
    /// Scopes changed since the last publication, per plugin; `None` for everything.
    pending: BTreeMap<String, Option<Vec<String>>>,
    next_stream: u64,
    subscribers: Vec<mpsc::UnboundedSender<PluginNotificationSnapshot>>,
    calls: Vec<(String, String)>,
    largest_page: usize,
    largest_batch: usize,
}

impl Inner {
    fn open_stream(&mut self, plugin: &str) {
        self.next_stream += 1;
        self.streams.insert(
            plugin.to_owned(),
            FakeStream {
                stream: self.next_stream,
                sequence: 1,
                published: 0,
            },
        );
        self.pending.insert(plugin.to_owned(), None);
    }

    fn snapshot(&mut self) -> PluginNotificationSnapshot {
        let mut providers = Vec::new();
        for (plugin, provider) in &self.providers {
            let Some(stream) = self.streams.get_mut(plugin) else {
                continue;
            };
            let scopes = self.pending.remove(plugin).unwrap_or(Some(Vec::new()));
            providers.push(PluginNotificationProvider {
                plugin_id: plugin.clone(),
                stream: stream.stream,
                status: if provider.silent {
                    PluginNotificationStatus::Unsupported
                } else {
                    PluginNotificationStatus::Live
                },
                sequence: stream.sequence,
                revision: Some(provider.revision),
                since_sequence: stream.published,
                scopes,
            });
            stream.published = stream.sequence;
        }
        PluginNotificationSnapshot {
            interface_id: contract::INTERFACE_ID_STR.to_owned(),
            providers,
        }
    }

    fn publish(&mut self) {
        let snapshot = self.snapshot();
        self.subscribers
            .retain(|subscriber| subscriber.unbounded_send(snapshot.clone()).is_ok());
    }
}

/// An [`AtlasPluginHost`] answering from in-memory [`FakeProvider`]s, and pushing provider
/// changes to its subscribers as the daemon would. Clones share state.
#[derive(Debug, Clone, Default)]
pub struct FakePluginHost {
    inner: Arc<Mutex<Inner>>,
}

impl FakePluginHost {
    /// An empty host.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with<T>(&self, apply: impl FnOnce(&mut Inner) -> T) -> T {
        apply(&mut self.inner.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Enable (or replace, as an upgrade would) a plugin under a new notification stream, and
    /// push the change.
    pub fn enable(&self, plugin: &str, provider: FakeProvider) {
        self.with(|inner| {
            inner.providers.insert(plugin.to_owned(), provider);
            inner.open_stream(plugin);
            inner.publish();
        });
    }

    /// Disable a plugin: it is no longer listed, its calls fail, and the change is pushed.
    pub fn disable(&self, plugin: &str) {
        self.with(|inner| {
            inner.providers.remove(plugin);
            inner.streams.remove(plugin);
            inner.pending.remove(plugin);
            inner.publish();
        });
    }

    /// Push a notification from `plugin`: `Some(scopes)` names what changed, `None` means
    /// anything may have changed.
    pub fn notify(&self, plugin: &str, scopes: Option<&[&str]>) {
        self.with(|inner| {
            let Some(stream) = inner.streams.get_mut(plugin) else {
                return;
            };
            stream.sequence += 1;
            let pending = inner
                .pending
                .entry(plugin.to_owned())
                .or_insert_with(|| Some(Vec::new()));
            match (pending.as_mut(), scopes) {
                (Some(pending), Some(scopes)) => {
                    pending.extend(scopes.iter().map(|scope| (*scope).to_owned()));
                }
                _ => *pending = None,
            }
            inner.publish();
        });
    }

    /// Restart `plugin`'s notification stream under a new identity, as after a provider
    /// failure, and push the change.
    pub fn restart_stream(&self, plugin: &str) {
        self.with(|inner| {
            if inner.providers.contains_key(plugin) {
                inner.open_stream(plugin);
                inner.publish();
            }
        });
    }

    /// End every subscription, as a lost connection would.
    pub fn end_subscriptions(&self) {
        self.with(|inner| inner.subscribers.clear());
    }

    /// Open subscriptions.
    #[must_use]
    pub fn subscriptions(&self) -> usize {
        self.with(|inner| {
            inner
                .subscribers
                .retain(|subscriber| !subscriber.is_closed());
            inner.subscribers.len()
        })
    }

    /// Change a plugin's answers in place, without notifying.
    pub fn update(&self, plugin: &str, change: impl FnOnce(&mut FakeProvider)) {
        self.with(|inner| {
            if let Some(provider) = inner.providers.get_mut(plugin) {
                change(provider);
            }
        });
    }

    /// Every call made, as `(plugin, operation)`.
    #[must_use]
    pub fn calls(&self) -> Vec<(String, String)> {
        self.with(|inner| inner.calls.clone())
    }

    /// The largest node page and subject batch requested so far.
    #[must_use]
    pub fn high_water(&self) -> (usize, usize) {
        self.with(|inner| (inner.largest_page, inner.largest_batch))
    }

    fn answer(
        &self,
        plugin: &str,
        operation: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, PluginCallError> {
        self.with(|inner| {
            inner.calls.push((plugin.to_owned(), operation.to_owned()));
            let Some(provider) = inner.providers.get(plugin).cloned() else {
                return Err(PluginCallError::Host {
                    code: "plugin_not_found".into(),
                    message: "plugin is not enabled".into(),
                });
            };
            if provider.failing.iter().any(|failing| failing == operation) {
                return Err(PluginCallError::Service {
                    code: "fake_failure".into(),
                    message: format!("{operation} failed"),
                });
            }
            match operation {
                _ if operation == contract::OP_DESCRIBE.as_str() => {
                    response_frame::<client::DescribeEndpoint>(&provider.contributions.into())
                }
                _ if operation == contract::OP_LIST_NODES.as_str() => {
                    let request = ListNodesRequest::from(
                        decode_request_frame::<client::ListNodesEndpoint>(payload)?.request,
                    );
                    let limit = request.limit as usize;
                    inner.largest_page = inner.largest_page.max(limit);
                    let start = request
                        .cursor
                        .and_then(|cursor| cursor.parse::<usize>().ok())
                        .unwrap_or(0);
                    let end = start.saturating_add(limit).min(provider.nodes.len());
                    response_frame::<client::ListNodesEndpoint>(
                        &NodePage {
                            nodes: provider.nodes.get(start..end).unwrap_or_default().to_vec(),
                            next_cursor: (end < provider.nodes.len()).then(|| end.to_string()),
                            revision: provider.revision,
                        }
                        .into(),
                    )
                }
                _ if operation == contract::OP_GROUP.as_str() => {
                    let request = GroupRequest::from(
                        decode_request_frame::<client::GroupEndpoint>(payload)?.request,
                    );
                    inner.largest_batch = inner.largest_batch.max(request.subjects.len());
                    let assignments = request
                        .subjects
                        .iter()
                        .map(|subject| GroupAssignment {
                            session_id: subject.session_id,
                            segment: provider
                                .groups
                                .get(&(request.grouper.clone(), subject.session_id))
                                .cloned(),
                        })
                        .collect();
                    response_frame::<client::GroupEndpoint>(&GroupResponse { assignments }.into())
                }
                _ if operation == contract::OP_DECORATE.as_str() => {
                    let request = DecorateRequest::from(
                        decode_request_frame::<client::DecorateEndpoint>(payload)?.request,
                    );
                    inner.largest_batch = inner.largest_batch.max(request.subjects.len());
                    let decorations = request
                        .subjects
                        .iter()
                        .filter_map(|subject| provider.decorations.get(&subject.session_id))
                        .cloned()
                        .collect();
                    response_frame::<client::DecorateEndpoint>(
                        &DecorateResponse { decorations }.into(),
                    )
                }
                _ => Err(PluginCallError::Service {
                    code: "unsupported_operation".into(),
                    message: operation.to_owned(),
                }),
            }
        })
    }
}

impl AtlasPluginHost for FakePluginHost {
    fn subscribe(
        &self,
    ) -> impl std::future::Future<Output = Result<PluginNotifications, PluginCallError>> + Send
    {
        let (sender, receiver) = mpsc::unbounded();
        self.with(|inner| {
            // A new subscriber starts from a complete snapshot of the current providers.
            for stream in inner.streams.values_mut() {
                stream.published = 0;
            }
            let snapshot = inner.snapshot();
            let _ = sender.unbounded_send(snapshot);
            inner.subscribers.push(sender);
        });
        std::future::ready(Ok(receiver.boxed()))
    }

    fn call(
        &self,
        plugin: String,
        operation: String,
        payload: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, PluginCallError>> + Send {
        std::future::ready(self.answer(&plugin, &operation, &payload))
    }
}
