//! Fills the session list while it is open.
//!
//! The list shows what is there at once. What takes longer, such as older sessions, what each
//! session does, and sessions in other places, is added as it arrives and never waited for.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use bcode_client::{BcodeClient, ClientError, SessionCatalogChange};
use bcode_session_elsewhere::{
    ElsewhereSession, ListElsewhereSessionsRequest, MAX_ELSEWHERE_SESSIONS, contract,
};
use bcode_session_import::application::ImportApplication as _;
use bcode_session_models::{
    MAX_SESSION_GLANCE_BATCH, SessionActivityWatchScope, SessionCatalogPage, SessionCatalogQuery,
    SessionCatalogStatus, SessionDiscoveryScope, SessionGlanceEntry, SessionId, SessionSummary,
    application::SessionApplication as _,
};
use bcode_session_view::{
    catalog::{SessionListDetails, session_list_details},
    navigation::SessionNavigationKey,
    project::Project,
};
use tokio::sync::{mpsc, watch};

use super::effects::TuiEffectResult;

/// How many sessions are read at a time.
const PAGE: usize = 256;
/// How many of them the list has before the user asks for older ones, and gets more with each time.
pub const PAGES: usize = 8;

/// What is added to a list that is already shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionListAddition {
    /// Agent, model and state of some sessions.
    Details(BTreeMap<SessionId, SessionListDetails>),
    /// All sessions that one plugin knows of in other places.
    Elsewhere {
        /// The plugin.
        plugin_id: String,
        /// The sessions, in place of those it told before.
        sessions: Vec<ElsewhereSession>,
    },
}

/// Which list to fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListRequest {
    /// The opening of the list, which the results repeat.
    pub generation: u64,
    /// The directory the user is in.
    pub directory: PathBuf,
    /// How many pages of sessions to read at most.
    pub pages: usize,
}

/// Fill the list until it is closed. Returns only what ends it.
pub async fn run(
    client: &BcodeClient,
    request: SessionListRequest,
    sender: mpsc::Sender<TuiEffectResult>,
) -> ClientError {
    let (shown, watched) = watch::channel(Vec::new());
    let output = Output {
        generation: request.generation,
        sender,
    };
    // The others only add to the list, so that their failures do not end it.
    let ended = async { Err::<(), _>(catalog(client, &request, &output, &shown).await) };
    let additions = async {
        tokio::join!(
            newest_details(client, watched.clone(), &output),
            older_details(client, watched, &output),
            elsewhere(client, &request, &output),
        );
        Ok(())
    };
    match tokio::try_join!(ended, additions) {
        Ok(_) => closed(),
        Err(error) => error,
    }
}

fn closed() -> ClientError {
    ClientError::Protocol("the session list was closed".into())
}

struct Output {
    generation: u64,
    sender: mpsc::Sender<TuiEffectResult>,
}

impl Output {
    async fn page(&self, page: SessionCatalogPage) -> Result<(), ClientError> {
        let result = TuiEffectResult::SessionPickerLoaded {
            generation: self.generation,
            result: Ok(page),
        };
        self.sender.send(result).await.map_err(|_| closed())
    }

    /// Returns whether the list is still open.
    async fn add(&self, addition: SessionListAddition) -> bool {
        let result = TuiEffectResult::SessionPickerAdded {
            generation: self.generation,
            addition,
        };
        self.sender.send(result).await.is_ok()
    }
}

/// The sessions of this computer that were read so far.
#[derive(Default)]
struct Catalog {
    sessions: BTreeMap<SessionNavigationKey, SessionSummary>,
    /// Those of other programs. They are found apart from the pages.
    foreign: Vec<SessionSummary>,
    status: SessionCatalogStatus,
    foreign_status: SessionCatalogStatus,
    /// Everything up to this change has been read.
    revision: u64,
    next: Option<bcode_session_models::SessionCatalogCursor>,
}

impl Catalog {
    fn add(&mut self, page: &SessionCatalogPage) {
        for session in &page.sessions {
            let key = SessionNavigationKey::from_summary(session);
            self.sessions.insert(key, session.clone());
        }
        self.status = page.catalog_status.clone();
    }

    /// Add the newest page, which is read before the others and so tells how current they are.
    fn add_newest(&mut self, page: &SessionCatalogPage) {
        self.add(page);
        self.revision = page.catalog_revision;
    }

    /// Whether the newest page tells everything about `change`. A session that was removed or that
    /// is further back is not on it.
    fn is_told_by(change: &SessionCatalogChange, page: &SessionCatalogPage) -> bool {
        let on_page: BTreeSet<_> = page.sessions.iter().map(|session| session.id).collect();
        (change.changed.as_ref()).is_some_and(|ids| ids.iter().all(|id| on_page.contains(id)))
    }

    /// Read the sessions of other programs. Those that were known stay until the daemon has looked.
    fn read_foreign(&mut self, snapshot: bcode_client::SessionList) {
        let is_foreign = |session: &SessionSummary| {
            (session.import.as_ref()).is_some_and(|it| it.imported_at_ms == 0)
        };
        let earlier = std::mem::take(&mut self.foreign);
        self.foreign_status = snapshot.catalog_status;
        self.foreign = snapshot.sessions.into_iter().filter(is_foreign).collect();
        if is_reading(&self.foreign_status) {
            let identity = |session: &SessionSummary| {
                (session.import.as_ref())
                    .map(|it| (it.source_id.clone(), it.external_session_id.clone()))
            };
            let known: BTreeSet<_> = self.foreign.iter().map(identity).collect();
            self.foreign.extend(
                (earlier.into_iter()).filter(|session| !known.contains(&identity(session))),
            );
        }
    }

    fn page(&self) -> SessionCatalogPage {
        let status = match (&self.status, &self.foreign_status) {
            (SessionCatalogStatus::Loaded, foreign) => foreign.clone(),
            (own, _) => own.clone(),
        };
        SessionCatalogPage {
            sessions: (self.sessions.values())
                .chain(&self.foreign)
                .cloned()
                .collect(),
            catalog_status: status,
            catalog_sources: Vec::new(),
            catalog_revision: self.revision,
            unclassified_origin_count: 0,
            next_cursor: self.next.clone(),
        }
    }
}

async fn catalog(
    client: &BcodeClient,
    request: &SessionListRequest,
    output: &Output,
    shown: &watch::Sender<Vec<SessionId>>,
) -> ClientError {
    match fill(client, request, output, shown).await {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

async fn fill(
    client: &BcodeClient,
    request: &SessionListRequest,
    output: &Output,
    shown: &watch::Sender<Vec<SessionId>>,
) -> Result<std::convert::Infallible, ClientError> {
    let project = Project::of(&request.directory);
    let show = async |catalog: &Catalog| {
        let page = catalog.page();
        shown.send_replace(in_order(&page.sessions, &project));
        output.page(page).await
    };
    // The list may be the first that this program needs a daemon for.
    client.ensure_daemon_available().await?;
    // Changes from here on are not missed.
    let mut watcher = client
        .watch_session_catalog_with_scope(SessionDiscoveryScope::WorkingDirectory(
            request.directory.clone(),
        ))
        .await?;
    let first = page(client, None).await?;
    let mut catalog = Catalog {
        foreign_status: SessionCatalogStatus::Loading,
        ..Catalog::default()
    };
    catalog.add_newest(&first);
    show(&catalog).await?;
    let snapshot = watcher.initial_snapshot().await?;
    let known = finished_sources(&snapshot);
    catalog.read_foreign(snapshot);
    show(&catalog).await?;
    read_older(client, request, &mut catalog, first.next_cursor).await?;
    show(&catalog).await?;
    look_again(client, request, known).await;
    let mut last = 0;
    loop {
        let change = watcher.next_change().await?;
        // One reading covers all changes before it. A new daemon counts from the start again.
        let is_same_daemon = change.revision >= std::mem::replace(&mut last, change.revision);
        if is_same_daemon && change.revision <= catalog.revision {
            continue;
        }
        let first = page(client, None).await?;
        if Catalog::is_told_by(&change, &first) {
            catalog.add_newest(&first);
        } else {
            let snapshot = client
                .list_sessions_with_scope(SessionDiscoveryScope::WorkingDirectory(
                    request.directory.clone(),
                ))
                .await?;
            catalog.sessions.clear();
            catalog.add_newest(&first);
            catalog.read_foreign(snapshot);
            read_older(client, request, &mut catalog, first.next_cursor).await?;
        }
        show(&catalog).await?;
    }
}

async fn page(
    client: &BcodeClient,
    cursor: Option<bcode_session_models::SessionCatalogCursor>,
) -> Result<SessionCatalogPage, ClientError> {
    client
        .list_sessions_page_with_scope(
            SessionDiscoveryScope::AllWorkingDirectories,
            SessionCatalogQuery::default(),
            cursor,
            PAGE,
        )
        .await
}

const fn is_reading(status: &SessionCatalogStatus) -> bool {
    matches!(
        status,
        SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading
    )
}

/// Which sources of a snapshot have told what they have.
fn finished_sources(snapshot: &bcode_client::SessionList) -> BTreeSet<String> {
    (snapshot.catalog_sources.iter())
        .filter(|source| !is_reading(&source.status))
        .map(|source| source.source_id.clone())
        .collect()
}

/// Have the daemon look again for sessions of other programs, which tell nobody when they begin
/// one. It looks only where it did before, as the user may have turned that off.
async fn look_again(client: &BcodeClient, request: &SessionListRequest, known: BTreeSet<String>) {
    let Ok(found) = client.import_sources().await else {
        return;
    };
    let sources: Vec<_> = (found.sources.into_iter())
        .map(|source| source.source_id)
        .filter(|source| known.contains(source))
        .collect();
    // No source at all would mean every source.
    if !sources.is_empty() {
        let directory = request.directory.clone();
        let asked = client
            .refresh_session_catalog_in_working_directory(directory, Some(sources))
            .await;
        if let Err(error) = asked {
            tracing::warn!(%error, "new sessions of other programs are not known");
        }
    }
}

async fn read_older(
    client: &BcodeClient,
    request: &SessionListRequest,
    catalog: &mut Catalog,
    mut cursor: Option<bcode_session_models::SessionCatalogCursor>,
) -> Result<(), ClientError> {
    for _ in 1..request.pages {
        let Some(from) = cursor.take() else {
            break;
        };
        let older = page(client, Some(from)).await?;
        catalog.add(&older);
        cursor = older.next_cursor;
    }
    catalog.next = cursor;
    Ok(())
}

/// Sort as the list shows sessions: the project the user is in first, and the newest first.
pub fn sort_sessions(sessions: &mut [SessionSummary], is_here: impl Fn(&SessionSummary) -> bool) {
    sessions.sort_by_cached_key(|session| {
        (!is_here(session), std::cmp::Reverse(session.updated_at_ms))
    });
}

/// The sessions whose details are worth reading, those that are seen first at the start.
fn in_order(sessions: &[SessionSummary], project: &Project) -> Vec<SessionId> {
    let mut sessions: Vec<_> = (sessions.iter())
        .filter(|session| (session.import.as_ref()).is_none_or(|it| it.imported_at_ms != 0))
        .collect();
    sessions.sort_by_cached_key(|session| {
        (
            session.parent_id.is_some(),
            !project.contains(&session.working_directory),
            std::cmp::Reverse(session.updated_at_ms),
        )
    });
    let mut seen = BTreeSet::new();
    (sessions.into_iter())
        .map(|session| session.id)
        .filter(|id| seen.insert(*id))
        .collect()
}

fn newest(ids: &[SessionId]) -> BTreeSet<SessionId> {
    ids.iter().take(MAX_SESSION_GLANCE_BATCH).copied().collect()
}

fn details(entries: Vec<SessionGlanceEntry>) -> SessionListAddition {
    SessionListAddition::Details(
        (entries.into_iter())
            .filter_map(|entry| Some((entry.session_id, session_list_details(&entry.glance.ok()?))))
            .collect(),
    )
}

/// Tell what the first sessions of the list do, also when that changes.
async fn newest_details(
    client: &BcodeClient,
    mut shown: watch::Receiver<Vec<SessionId>>,
    output: &Output,
) {
    loop {
        let ids = newest(&shown.borrow_and_update());
        let watching = async {
            if ids.is_empty() {
                return true;
            }
            let scope = SessionActivityWatchScope {
                glance: ids.iter().copied().collect(),
                ..SessionActivityWatchScope::default()
            };
            let Ok(handle) = client.open_activity_watch(scope).await else {
                return true;
            };
            // A watch that ends is opened again with the next change of the list.
            while let Ok(delivery) = client.pull_activity_watch(handle).await {
                if !output.add(details(delivery.snapshot.glance)).await {
                    return false;
                }
            }
            true
        };
        let other = async {
            while shown.changed().await.is_ok() {
                if newest(&shown.borrow_and_update()) != ids {
                    return true;
                }
            }
            false
        };
        // Dropping the watch closes it.
        let is_open = tokio::select! {
            is_open = other => is_open,
            is_open = async {
                if watching.await {
                    std::future::pending::<()>().await;
                }
                false
            } => is_open,
        };
        if !is_open {
            return;
        }
    }
}

/// Tell once what the other sessions of the list do.
async fn older_details(
    client: &BcodeClient,
    mut shown: watch::Receiver<Vec<SessionId>>,
    output: &Output,
) {
    let mut told = BTreeSet::new();
    loop {
        let batch: Vec<_> = (shown.borrow_and_update().iter())
            .skip(MAX_SESSION_GLANCE_BATCH)
            .filter(|id| !told.contains(*id))
            .take(MAX_SESSION_GLANCE_BATCH)
            .copied()
            .collect();
        if batch.is_empty() {
            if shown.changed().await.is_err() {
                return;
            }
            continue;
        }
        told.extend(batch.iter().copied());
        if let Ok(glances) = client.session_glance(batch).await
            && !output.add(details(glances.entries)).await
        {
            return;
        }
    }
}

/// Ask every plugin that knows of sessions in other places.
async fn elsewhere(client: &BcodeClient, request: &SessionListRequest, output: &Output) {
    let Ok(services) = client.plugin_services().await else {
        return;
    };
    let plugins: BTreeSet<_> = (services.into_iter())
        .filter(|service| service.interface_id == contract::INTERFACE_ID_STR)
        .map(|service| service.plugin_id)
        .collect();
    let ask = |plugin_id: String| async move {
        if let Some(sessions) = sessions_of(client, &plugin_id, request).await {
            output
                .add(SessionListAddition::Elsewhere {
                    plugin_id,
                    sessions,
                })
                .await;
        }
    };
    futures_util::future::join_all(plugins.into_iter().map(ask)).await;
}

async fn sessions_of(
    client: &BcodeClient,
    plugin_id: &str,
    request: &SessionListRequest,
) -> Option<Vec<ElsewhereSession>> {
    use contract::client::{ListSessionsEndpoint, ListSessionsRequest};
    let asked = ListSessionsRequest {
        request: ListElsewhereSessionsRequest {
            working_directory: Some(request.directory.to_string_lossy().into_owned()),
            limit: MAX_ELSEWHERE_SESSIONS,
        },
    };
    let answered = bcode_plugin_sdk::call_endpoint::<ListSessionsEndpoint, _, _>(
        |call: bcode_plugin_sdk::ServiceRequest| async move {
            client
                .invoke_plugin_service(
                    plugin_id.to_owned(),
                    call.interface_id,
                    call.operation,
                    call.payload,
                )
                .await
                .map_or_else(
                    |error| {
                        bcode_plugin_sdk::ServiceResponse::error("unavailable", error.to_string())
                    },
                    Into::into,
                )
        },
        &asked,
    )
    .await;
    match answered {
        Ok(mut answer) => {
            // A plugin is not trusted to keep to the limit.
            (answer.sessions).truncate(usize::try_from(MAX_ELSEWHERE_SESSIONS).unwrap_or(0));
            Some(answer.sessions)
        }
        Err(error) => {
            tracing::warn!(
                plugin_id,
                "sessions in other places are not known: {}",
                error.message
            );
            None
        }
    }
}
