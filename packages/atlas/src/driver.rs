//! Executes coordinator commands against a data source.
//!
//! The driver owns the resources commands create (the catalog subscription, activity watch
//! handles and window follows) and runs commands concurrently. A renderer submits commands,
//! awaits [`AtlasDriver::next`] alongside its own events, feeds each completion to the
//! coordinator, and pumps open windows through [`AtlasDriver::window_mut`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bcode_session_models::{SessionActivityWatchHandle, SessionId};
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;

use crate::coordinator::{Command, Completion, WatchKey};
use crate::source::{AtlasDataSource, SourceError};

enum Outcome<D: AtlasDataSource> {
    Done(Completion),
    CatalogWatch(Result<D::CatalogWatch, SourceError>),
    CatalogChange(D::CatalogWatch, Completion),
    WatchOpened(WatchKey, Result<SessionActivityWatchHandle, SourceError>),
    Window(SessionId, Result<D::Window, SourceError>),
}

/// Runs [`Command`]s concurrently and yields their [`Completion`]s.
pub struct AtlasDriver<D: AtlasDataSource> {
    source: Arc<D>,
    catalog_watch: Option<D::CatalogWatch>,
    handles: BTreeMap<WatchKey, SessionActivityWatchHandle>,
    closed_keys: BTreeSet<WatchKey>,
    windows: BTreeMap<SessionId, D::Window>,
    cancelled_windows: BTreeSet<SessionId>,
    pending: FuturesUnordered<BoxFuture<'static, Outcome<D>>>,
}

impl<D: AtlasDataSource> std::fmt::Debug for AtlasDriver<D> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AtlasDriver")
            .field("watches", &self.handles.len())
            .field("windows", &self.windows.len())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl<D: AtlasDataSource> AtlasDriver<D> {
    /// A driver over `source`.
    #[must_use]
    pub fn new(source: Arc<D>) -> Self {
        Self {
            source,
            catalog_watch: None,
            handles: BTreeMap::new(),
            closed_keys: BTreeSet::new(),
            windows: BTreeMap::new(),
            cancelled_windows: BTreeSet::new(),
            pending: FuturesUnordered::new(),
        }
    }

    /// The data source.
    #[must_use]
    pub const fn source(&self) -> &Arc<D> {
        &self.source
    }

    /// Whether no command is running.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }

    /// The open window follow of `session`.
    pub fn window_mut(&mut self, session: SessionId) -> Option<&mut D::Window> {
        self.windows.get_mut(&session)
    }

    /// Sessions with an open window follow.
    pub fn open_windows(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.windows.keys().copied()
    }

    /// Number of open activity watches.
    #[must_use]
    pub fn open_watch_count(&self) -> usize {
        self.handles.len()
    }

    /// Queue `commands`; they run only while [`Self::next`] is awaited.
    pub fn submit(&mut self, commands: impl IntoIterator<Item = Command>) {
        for command in commands {
            self.submit_one(command);
        }
    }

    fn push(&self, future: impl Future<Output = Outcome<D>> + Send + 'static) {
        self.pending.push(Box::pin(future));
    }

    fn submit_one(&mut self, command: Command) {
        let source = Arc::clone(&self.source);
        match command {
            Command::ListCatalog {
                cursor,
                limit,
                scope,
                query,
            } => {
                let first = cursor.is_none();
                self.push(async move {
                    let result = source.list_catalog_page(scope, query, cursor, limit).await;
                    Outcome::Done(Completion::CatalogPage { first, result })
                });
            }
            Command::WatchCatalog { scope } => {
                self.catalog_watch = None;
                self.push(async move { Outcome::CatalogWatch(source.watch_catalog(scope).await) });
            }
            Command::NextCatalogChange => {
                if let Some(watch) = self.catalog_watch.take() {
                    self.push(async move {
                        let (watch, result) = source.next_catalog_change(watch).await;
                        Outcome::CatalogChange(watch, Completion::CatalogChange(result))
                    });
                }
            }
            Command::QueryChildren(query) => self.push(async move {
                let result = source.query_children(query.clone()).await;
                Outcome::Done(Completion::Children { query, result })
            }),
            Command::OpenActivityWatch { key, scope } => {
                self.closed_keys.remove(&key);
                self.push(async move {
                    Outcome::WatchOpened(key, source.open_activity_watch(scope).await)
                });
            }
            Command::PullActivityWatch { key } => {
                if let Some(handle) = self.handles.get(&key).copied() {
                    self.push(async move {
                        let result = source.pull_activity_watch(handle).await;
                        Outcome::Done(Completion::ActivityDelivery { key, result })
                    });
                }
            }
            Command::CloseActivityWatch { key } => {
                if let Some(handle) = self.handles.remove(&key) {
                    self.push(async move {
                        let _ = source.close_activity_watch(handle).await;
                        Outcome::Done(Completion::Cancelled)
                    });
                } else {
                    self.closed_keys.insert(key);
                }
            }
            Command::ReadMilestones { session, query } => self.push(async move {
                let limit = query.limit;
                let result = source.milestones(session, query).await;
                Outcome::Done(Completion::Milestones {
                    session,
                    limit,
                    result,
                })
            }),
            Command::GlanceBatch { sessions } => self.push(async move {
                let result = source.glance_batch(sessions.clone()).await;
                Outcome::Done(Completion::Glances { sessions, result })
            }),
            Command::ProbeSubtrees { sessions } => self.push(async move {
                let result = source.probe_subtrees(sessions.clone()).await;
                Outcome::Done(Completion::Probes { sessions, result })
            }),
            Command::OpenWindow { session, request } => {
                self.cancelled_windows.remove(&session);
                self.push(async move {
                    Outcome::Window(session, source.open_window(session, request).await)
                });
            }
            Command::CloseWindow { session } => {
                if self.windows.remove(&session).is_none() {
                    self.cancelled_windows.insert(session);
                }
            }
        }
    }

    /// The next completion, or `None` when nothing is running.
    pub async fn next(&mut self) -> Option<Completion> {
        let outcome = self.pending.next().await?;
        Some(match outcome {
            Outcome::Done(completion) => completion,
            Outcome::CatalogWatch(result) => match result {
                Ok(watch) => {
                    self.catalog_watch = Some(watch);
                    Completion::CatalogWatchOpened(Ok(()))
                }
                Err(error) => Completion::CatalogWatchOpened(Err(error)),
            },
            Outcome::CatalogChange(watch, completion) => {
                if matches!(completion, Completion::CatalogChange(Ok(_))) {
                    self.catalog_watch = Some(watch);
                }
                completion
            }
            Outcome::WatchOpened(key, result) => match result {
                Ok(handle) if self.closed_keys.remove(&key) => {
                    let source = Arc::clone(&self.source);
                    self.push(async move {
                        let _ = source.close_activity_watch(handle).await;
                        Outcome::Done(Completion::Cancelled)
                    });
                    Completion::Cancelled
                }
                Ok(handle) => {
                    self.handles.insert(key, handle);
                    Completion::ActivityWatchOpened {
                        key,
                        result: Ok(()),
                    }
                }
                Err(error) => Completion::ActivityWatchOpened {
                    key,
                    result: Err(error),
                },
            },
            Outcome::Window(session, result) => match result {
                Ok(_) if self.cancelled_windows.remove(&session) => Completion::Cancelled,
                Ok(window) => {
                    self.windows.insert(session, window);
                    Completion::WindowOpened {
                        session,
                        result: Ok(()),
                    }
                }
                Err(error) => {
                    self.cancelled_windows.remove(&session);
                    Completion::WindowOpened {
                        session,
                        result: Err(error),
                    }
                }
            },
        })
    }
}
