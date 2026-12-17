//! An in-memory plugin host for tests and demos.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use bcode_atlas_models::plugin::{
    ATLAS_PLUGIN_CONTRACT_VERSION, AtlasContributions, DecorateRequest, DecorateResponse,
    GroupAssignment, GroupRequest, GroupResponse, ListNodesRequest, NodePage, NodesRevision,
    OP_DECORATE, OP_DESCRIBE, OP_GROUP, OP_LIST_NODES, OP_NODES_REVISION, PanelDecoration,
    PluginNode,
};
use bcode_session_models::SessionId;

use super::host::{AtlasPluginHost, PluginCallError};

/// One fake plugin's answers.
#[derive(Debug, Clone, Default)]
pub struct FakeProvider {
    /// What `describe` returns.
    pub contributions: AtlasContributions,
    /// Every node, paged in order with a numeric cursor.
    pub nodes: Vec<PluginNode>,
    /// The node revision.
    pub revision: u64,
    /// Group segments by grouper and session.
    pub groups: BTreeMap<(String, SessionId), String>,
    /// Decorations by session.
    pub decorations: BTreeMap<SessionId, PanelDecoration>,
    /// Operations that fail with a service error.
    pub failing: Vec<String>,
}

#[derive(Debug, Default)]
struct Inner {
    providers: BTreeMap<String, FakeProvider>,
    calls: Vec<(String, String)>,
    largest_page: usize,
    largest_batch: usize,
}

/// An [`AtlasPluginHost`] answering from in-memory [`FakeProvider`]s. Clones share state.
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

    /// Enable (or replace) a plugin.
    pub fn enable(&self, plugin: &str, provider: FakeProvider) {
        self.with(|inner| inner.providers.insert(plugin.to_owned(), provider));
    }

    /// Disable a plugin: it is no longer listed and its calls fail.
    pub fn disable(&self, plugin: &str) {
        self.with(|inner| inner.providers.remove(plugin));
    }

    /// Change a plugin's answers in place.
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
        let malformed = |error: serde_json::Error| PluginCallError::Malformed(error.to_string());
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
            let version = ATLAS_PLUGIN_CONTRACT_VERSION;
            match operation {
                OP_DESCRIBE => serde_json::to_vec(&provider.contributions).map_err(malformed),
                OP_NODES_REVISION => serde_json::to_vec(&NodesRevision {
                    contract_version: version,
                    revision: provider.revision,
                })
                .map_err(malformed),
                OP_LIST_NODES => {
                    let request: ListNodesRequest =
                        serde_json::from_slice(payload).map_err(malformed)?;
                    let limit = request.limit as usize;
                    inner.largest_page = inner.largest_page.max(limit);
                    let start = request
                        .cursor
                        .and_then(|cursor| cursor.parse::<usize>().ok())
                        .unwrap_or(0);
                    let end = start.saturating_add(limit).min(provider.nodes.len());
                    serde_json::to_vec(&NodePage {
                        contract_version: version,
                        nodes: provider.nodes.get(start..end).unwrap_or_default().to_vec(),
                        next_cursor: (end < provider.nodes.len()).then(|| end.to_string()),
                        revision: provider.revision,
                    })
                    .map_err(malformed)
                }
                OP_GROUP => {
                    let request: GroupRequest =
                        serde_json::from_slice(payload).map_err(malformed)?;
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
                    serde_json::to_vec(&GroupResponse {
                        contract_version: version,
                        assignments,
                    })
                    .map_err(malformed)
                }
                OP_DECORATE => {
                    let request: DecorateRequest =
                        serde_json::from_slice(payload).map_err(malformed)?;
                    inner.largest_batch = inner.largest_batch.max(request.subjects.len());
                    let decorations = request
                        .subjects
                        .iter()
                        .filter_map(|subject| provider.decorations.get(&subject.session_id))
                        .cloned()
                        .collect();
                    serde_json::to_vec(&DecorateResponse {
                        contract_version: version,
                        decorations,
                    })
                    .map_err(malformed)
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
    fn providers(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<String>, PluginCallError>> + Send {
        std::future::ready(Ok(
            self.with(|inner| inner.providers.keys().cloned().collect())
        ))
    }

    fn call(
        &self,
        plugin: String,
        operation: &'static str,
        payload: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, PluginCallError>> + Send {
        std::future::ready(self.answer(&plugin, operation, &payload))
    }
}
