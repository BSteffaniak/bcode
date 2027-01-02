#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Durable feedback store.
//!
//! One `SQLite` database per state location, at `<state-root>/feedback/feedback.db`, shared by
//! every daemon serving that location. Writes are short transactions; concurrent daemons
//! serialize through `SQLite` locking. The store is the record of truth for feedback: an intake
//! session's transcript may be compacted, but items, triage and status live here.
//!
//! Items recorded with [`FeedbackStore::record_for_triage`] carry a durable triage request,
//! written in the same transaction. Unless triage was skipped, dispatchers lease it and deliver
//! it to the intake session until a turn triages the item or delivery is blocked (see
//! [`dispatch`]).
//!
//! Compatibility: schema version 1 gained the `feedback_triage_requests` table additively. It
//! is created on open when missing; builds that predate it ignore it, and items they record
//! have no triage request.
//!
//! Compatibility: item history (`feedback_events`), the fields a person set
//! (`feedback_overrides`) and the triage round of a request (`round_start`, `uncounted`) were
//! added the same way; older builds ignore them, and changes they make are absent from history.
//!
//! History: every change after recording is an event, so an edited text keeps its previous
//! wording. Fields a person set win over triage until the person clears them.
//!
//! Status rules: apart from merging and undoing a merge, an [`Actor::Agent`] may only move an
//! item between [`FeedbackStatus::Open`] and [`FeedbackStatus::AgentResolved`], and never changes
//! the status of an item a person has verified or dismissed. Only an [`Actor::User`] verifies or
//! dismisses.

mod attachments;
mod database;
pub mod dedup;
pub mod dispatch;
mod editing;
#[cfg(feature = "http-server")]
pub mod http_server;
#[cfg(feature = "http-client")]
pub mod remote;
pub mod reports;

use std::path::{Path, PathBuf};
use std::time::Duration;

use bcode_feedback_models::{
    Actor, ClaimIntakeSessionRequest, Facet, FeedbackAnswer, FeedbackChange, FeedbackEvent,
    FeedbackId, FeedbackItem, FeedbackLink, FeedbackPage, FeedbackQuery, FeedbackStatus,
    FeedbackValidationError, IntakeSession, LinkFeedbackRequest, LinkKind, ListOrder,
    OccurrenceSummary, RecordFeedbackRequest, Reporter, SetFeedbackStatusRequest, StatusChange,
    Triage, TriageFeedbackRequest, TriageOverrides, TriageState,
};
use switchy_database::query::{FilterableQuery as _, SortDirection, where_in};
use switchy_database::{Database, DatabaseValue, Row, TransactionMode};

/// Current on-disk schema version.
pub const SCHEMA_VERSION: i64 = 1;
/// Database file name inside the feedback directory.
pub const DATABASE_FILE: &str = "feedback.db";
/// Table of item history, one row per change.
pub(crate) const EVENTS: &str = "feedback_events";
/// Table of the triage fields a person set, one row per item that has any.
pub(crate) const OVERRIDES: &str = "feedback_overrides";
/// Rows read per scan step while listing.
const SCAN_CHUNK: usize = 200;
/// Rows a single list call may scan before returning a partial page.
const MAX_SCAN: usize = 5_000;

/// Failure of a store operation.
#[derive(Debug, thiserror::Error)]
pub enum FeedbackStoreError {
    /// Validation failed: the request, policy or item breaks a bound or rule.
    #[error(transparent)]
    Invalid(#[from] FeedbackValidationError),
    /// No item has this id, or the item does not have the occurrence asked for.
    #[error("{0} does not exist")]
    NotFound(FeedbackId),
    /// No report has this id.
    #[error("{0} does not exist")]
    ReportNotFound(bcode_feedback_models::ReportId),
    /// The operation is not allowed for this actor or in the current state, or it names
    /// nothing to act on.
    #[error("{0}")]
    Forbidden(&'static str),
    /// An attachment source is missing or cannot be inspected, is or contains a symbolic link or
    /// special file, is too large or nested too deeply, or the item is full.
    #[error("attachment rejected: {0}")]
    AttachmentRejected(String),
    /// The item or its triage request is not in the expected state, for example because it
    /// changed concurrently; read it again.
    #[error("{0} changed concurrently; read it again")]
    Conflict(FeedbackId),
    /// A `delivery_id` was reused with different report content.
    #[error("delivery conflict: {0}")]
    DeliveryConflict(String),
    /// The database was written by a newer or unknown schema; it is left untouched.
    #[error("feedback store schema {0} is not supported by this build")]
    UnsupportedSchema(i64),
    /// The database path or an attachment's stored path is unusable, for example because a
    /// directory cannot be created or a source file cannot be copied.
    #[error("feedback store path {0} is unusable: {1}")]
    Path(PathBuf, String),
    /// A stored row does not decode, or a value cannot be encoded for storage.
    #[error("feedback store holds invalid data: {0}")]
    Corrupt(String),
    /// The database rejected an operation.
    #[error("feedback store database error: {0}")]
    Database(String),
}

impl From<switchy_database::DatabaseError> for FeedbackStoreError {
    fn from(error: switchy_database::DatabaseError) -> Self {
        Self::Database(error.to_string())
    }
}

impl From<switchy_database_connection::InitSqliteRusqliteError> for FeedbackStoreError {
    fn from(error: switchy_database_connection::InitSqliteRusqliteError) -> Self {
        Self::Database(error.to_string())
    }
}

/// Return the feedback database path for a resolved state location.
#[must_use]
pub fn database_path(state_dir: &Path) -> PathBuf {
    state_dir.join("feedback").join(DATABASE_FILE)
}

/// Open handle to the feedback store.
pub struct FeedbackStore {
    database: Box<dyn Database>,
    /// Directory holding the database and the `attachments` tree.
    root: PathBuf,
}

impl std::fmt::Debug for FeedbackStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedbackStore").finish_non_exhaustive()
    }
}

impl FeedbackStore {
    /// Open, creating if needed, the store of a resolved state location.
    ///
    /// # Errors
    /// See [`Self::open_at`].
    pub fn open_in_state_dir(state_dir: &Path) -> Result<Self, FeedbackStoreError> {
        Self::open_at(&database_path(state_dir))
    }

    /// Open, creating if needed, the store at an explicit database path.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Path`] when the path has no parent, cannot be inspected or is not
    ///   a regular file, or its directory cannot be created.
    /// * [`FeedbackStoreError::UnsupportedSchema`] when the database has an unknown version.
    /// * [`FeedbackStoreError::Corrupt`] when the schema version cannot be read.
    /// * [`FeedbackStoreError::Database`] when `SQLite` fails.
    pub fn open_at(path: &Path) -> Result<Self, FeedbackStoreError> {
        let parent = path
            .parent()
            .ok_or_else(|| FeedbackStoreError::Path(path.to_owned(), "no parent".into()))?;
        std::fs::create_dir_all(parent)
            .map_err(|error| FeedbackStoreError::Path(parent.to_owned(), error.to_string()))?;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(FeedbackStoreError::Path(
                    path.to_owned(),
                    "not a regular file".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(FeedbackStoreError::Path(path.to_owned(), error.to_string()));
            }
        }
        let database = database::open(path, Duration::from_secs(5))?;
        database::block_on(database::initialize(&database))?;
        Ok(Self {
            root: parent.to_owned(),
            database: Box::new(database),
        })
    }

    /// Return the durable opaque identity of this state location's local session store,
    /// generating and persisting one on first read.
    ///
    /// Shared remote feedback services bind started intake turns and report notices to this
    /// authority so multiple owner clients with separate session stores never reconcile or
    /// acknowledge each other's local sessions.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Corrupt`] when the meta row is missing, or a database error.
    pub fn session_authority(&self) -> Result<String, FeedbackStoreError> {
        database::block_on(async {
            if let Some(existing) = self
                .database
                .select("feedback_meta")
                .columns(&["session_authority"])
                .where_eq("id", 1)
                .execute_first(&*self.database)
                .await?
                .and_then(|row| optional_text(&row, "session_authority").transpose())
                .transpose()?
            {
                return Ok(existing);
            }
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let row = tx
                .select("feedback_meta")
                .columns(&["session_authority"])
                .where_eq("id", 1)
                .execute_first(&*tx)
                .await?
                .ok_or_else(|| FeedbackStoreError::Corrupt("missing meta row".into()))?;
            if let Some(existing) = optional_text(&row, "session_authority")? {
                tx.commit().await?;
                return Ok(existing);
            }
            let generated = format!("store-{}", uuid::Uuid::new_v4().simple());
            tx.update("feedback_meta")
                .value("session_authority", generated.as_str())
                .where_eq("id", 1)
                .execute(&*tx)
                .await?;
            tx.commit().await?;
            Ok(generated)
        })
    }

    /// Record a new item, untriaged and open.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for an out-of-bounds request, or a database error.
    pub fn record(
        &self,
        request: &RecordFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        database::block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let id = insert_item(&*tx, request, now_ms).await?;
            tx.commit().await?;
            Ok::<_, FeedbackStoreError>(id)
        })
        .and_then(|id| self.get(id))
    }

    /// Read one item.
    ///
    /// # Errors
    /// [`FeedbackStoreError::NotFound`] for an unknown id, or a database error.
    pub fn get(&self, id: FeedbackId) -> Result<FeedbackItem, FeedbackStoreError> {
        database::block_on(async {
            let rows = self
                .database
                .select("feedback_items")
                .where_eq("id", int(id.0)?)
                .execute(&*self.database)
                .await?;
            let row = rows.first().ok_or(FeedbackStoreError::NotFound(id))?;
            let mut items = self.hydrate(std::slice::from_ref(row)).await?;
            let mut item = items.pop().ok_or(FeedbackStoreError::NotFound(id))?;
            item.history = history(&*self.database, id).await?;
            item.occurrences = reports::item_occurrences(&*self.database, id).await?;
            Ok(item)
        })
    }

    /// List matching items in the query's order, newest first by default.
    ///
    /// A call scans a bounded number of rows. Newest first, when the scan budget runs out before
    /// `limit` matches are found, the page holds fewer items and `next_before` continues the
    /// scan. A page that ends the list has no cursor. In other orders only the first 5000 rows are considered, and `next_offset` pages
    /// through the matches among them.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a bad limit, or a database error.
    pub fn list(&self, query: &FeedbackQuery) -> Result<FeedbackPage, FeedbackStoreError> {
        query.validate()?;
        if !query.order.is_newest() {
            return self.list_ordered(query);
        }
        let needle = query.text.as_ref().map(|text| text.to_lowercase());
        database::block_on(async {
            let mut page = FeedbackPage::default();
            let mut cursor = query.before;
            let mut scanned = 0;
            loop {
                let mut select = self
                    .database
                    .select("feedback_items")
                    .sort("id", SortDirection::Desc)
                    .limit(SCAN_CHUNK);
                if let Some(app) = &query.app {
                    select = select.where_eq("app", app.as_str());
                }
                if let Some(state) = query.triage_state {
                    select = select.where_eq("triage_state", triage_state_name(state));
                }
                select = filter_statuses(select, query);
                if let Some(before) = cursor {
                    select = select.where_lt("id", int(before.0)?);
                }
                let rows = select.execute(&*self.database).await?;
                let exhausted = rows.len() < SCAN_CHUNK;
                scanned += rows.len();
                let items = self.hydrate(&rows).await?;
                cursor = items.last().map(|item| item.id);
                for item in items {
                    if matches(&item, query, needle.as_deref()) {
                        // Only another match says that the list goes on.
                        if page.items.len() == query.limit {
                            page.next_before = page.items.last().map(|item| item.id);
                            return Ok(page);
                        }
                        page.items.push(item);
                    }
                }
                if exhausted {
                    return Ok(page);
                }
                if scanned >= MAX_SCAN {
                    page.next_before = cursor;
                    return Ok(page);
                }
            }
        })
    }

    /// List matching items most reported or most recently reported first.
    ///
    /// Reads at most a bounded number of rows in that order; `next_offset` continues.
    fn list_ordered(&self, query: &FeedbackQuery) -> Result<FeedbackPage, FeedbackStoreError> {
        let needle = query.text.as_ref().map(|text| text.to_lowercase());
        let column = match query.order {
            ListOrder::Occurrences => "occurrence_count",
            ListOrder::LastSeen | ListOrder::Newest => "last_seen_ms",
        };
        database::block_on(async {
            let mut select = self
                .database
                .select("feedback_items")
                .sort(column, SortDirection::Desc)
                .sort("id", SortDirection::Desc)
                .limit(MAX_SCAN);
            if let Some(app) = &query.app {
                select = select.where_eq("app", app.as_str());
            }
            if let Some(state) = query.triage_state {
                select = select.where_eq("triage_state", triage_state_name(state));
            }
            select = filter_statuses(select, query);
            let rows = select.execute(&*self.database).await?;
            let skip = query.offset.unwrap_or(0);
            let mut page = FeedbackPage::default();
            let mut matched = 0;
            for chunk in rows.chunks(SCAN_CHUNK) {
                for item in self.hydrate(chunk).await? {
                    if !matches(&item, query, needle.as_deref()) {
                        continue;
                    }
                    if page.items.len() == query.limit {
                        page.next_offset = Some(matched);
                        return Ok(page);
                    }
                    matched += 1;
                    if matched > skip {
                        page.items.push(item);
                    }
                }
            }
            Ok(page)
        })
    }

    /// Replace an item's triage and mark it triaged, completing its triage request.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::NotFound`], or a database error.
    pub fn triage(
        &self,
        request: &TriageFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let triage = serde_json::to_string(&request.triage)
            .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
        database::block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let changed = tx
                .update("feedback_items")
                .where_eq("id", int(request.id.0)?)
                .value("triage_json", triage)
                .value("triage_state", triage_state_name(TriageState::Triaged))
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            if changed.is_empty() {
                tx.rollback().await?;
                return Err(FeedbackStoreError::NotFound(request.id));
            }
            log(
                &*tx,
                request.id,
                Actor::Agent,
                &FeedbackChange::Triaged {
                    title: request.triage.title.clone(),
                },
                now_ms,
            )
            .await?;
            dispatch::complete(&*tx, request.id, now_ms).await?;
            tx.commit().await?;
            Ok(())
        })?;
        self.get(request.id)
    }

    /// Change an item's status.
    ///
    /// # Errors
    /// * [`FeedbackStoreError::Forbidden`] when an agent sets a status reserved for people, or
    ///   changes an item a person verified or dismissed; or when anyone changes a merged item or
    ///   sets [`FeedbackStatus::Merged`].
    /// * [`FeedbackStoreError::Conflict`] when the status changed since it was read.
    /// * [`FeedbackStoreError::Invalid`], [`FeedbackStoreError::NotFound`], or a database error.
    pub fn set_status(
        &self,
        request: &SetFeedbackStatusRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        request.validate()?;
        let current = self.get(request.id)?;
        check_transition(current.status, request.status, request.actor)?;
        let change = StatusChange {
            by: request.actor,
            at_ms: now_ms,
            note: request.note.clone(),
            session_id: request.session_id.clone(),
            commits: request.commits.clone(),
        };
        let change = serde_json::to_string(&change)
            .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
        database::block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let changed = tx
                .update("feedback_items")
                .where_eq("id", int(request.id.0)?)
                .where_eq("status", current.status.as_str())
                .value("status", request.status.as_str())
                .value("status_change_json", change)
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            if changed.is_empty() {
                tx.rollback().await?;
                return Err(FeedbackStoreError::Conflict(request.id));
            }
            log(
                &*tx,
                request.id,
                request.actor,
                &FeedbackChange::StatusChanged {
                    from: current.status,
                    to: request.status,
                    note: request.note.clone(),
                },
                now_ms,
            )
            .await?;
            tx.commit().await?;
            Ok(())
        })?;
        self.get(request.id)
    }

    /// Link one item to another, as the person. Linking twice with the same kind adds no second
    /// link or history entry.
    ///
    /// # Errors
    /// See [`Self::link_as`].
    pub fn link(
        &self,
        request: &LinkFeedbackRequest,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        self.link_as(request, Actor::User, now_ms)
    }

    /// Link one item to another, recording `actor` in its history.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for a self-link, [`FeedbackStoreError::NotFound`] when
    /// either item is missing, or a database error.
    pub fn link_as(
        &self,
        request: &LinkFeedbackRequest,
        actor: Actor,
        now_ms: u64,
    ) -> Result<FeedbackItem, FeedbackStoreError> {
        if request.from == request.to {
            return Err(FeedbackValidationError::SelfLink.into());
        }
        self.get(request.to)?;
        self.get(request.from)?;
        database::block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let inserted = tx
                .insert("feedback_links")
                .value("from_id", int(request.from.0)?)
                .value("to_id", int(request.to.0)?)
                .value("kind", link_kind_name(request.kind))
                .or_ignore()
                .execute_count(&*tx)
                .await?;
            if inserted > 0 {
                log(
                    &*tx,
                    request.from,
                    actor,
                    &FeedbackChange::Linked {
                        kind: request.kind,
                        target: request.to,
                    },
                    now_ms,
                )
                .await?;
            }
            tx.update("feedback_items")
                .where_eq("id", int(request.from.0)?)
                .value("updated_at_ms", int(now_ms)?)
                .execute(&*tx)
                .await?;
            tx.commit().await?;
            Ok::<(), FeedbackStoreError>(())
        })?;
        self.get(request.from)
    }

    /// Read the intake session.
    ///
    /// # Errors
    /// A database error.
    pub fn intake_session(&self) -> Result<IntakeSession, FeedbackStoreError> {
        database::block_on(async {
            let row = self
                .database
                .select("feedback_meta")
                .where_eq("id", 1)
                .execute_first(&*self.database)
                .await?
                .ok_or_else(|| FeedbackStoreError::Corrupt("missing meta row".into()))?;
            Ok(IntakeSession {
                session_id: optional_text(&row, "intake_session_id")?,
            })
        })
    }

    /// Install `session_id` as the intake session when the current one equals `expected`.
    ///
    /// Returns the intake session after the attempt, which is the caller's session when the
    /// claim won and the concurrent winner otherwise.
    ///
    /// # Errors
    /// [`FeedbackStoreError::Invalid`] for malformed ids, or a database error.
    pub fn claim_intake_session(
        &self,
        request: &ClaimIntakeSessionRequest,
    ) -> Result<IntakeSession, FeedbackStoreError> {
        request.validate()?;
        database::block_on(async {
            let tx = self
                .database
                .begin_transaction_with_mode(TransactionMode::Immediate)
                .await?;
            let row = tx
                .select("feedback_meta")
                .where_eq("id", 1)
                .execute_first(&*tx)
                .await?
                .ok_or_else(|| FeedbackStoreError::Corrupt("missing meta row".into()))?;
            let current = optional_text(&row, "intake_session_id")?;
            let winner = if current == request.expected {
                tx.update("feedback_meta")
                    .where_eq("id", 1)
                    .value("intake_session_id", request.session_id.as_str())
                    .execute(&*tx)
                    .await?;
                Some(request.session_id.clone())
            } else {
                current
            };
            tx.commit().await?;
            Ok(IntakeSession { session_id: winner })
        })
    }

    /// Add what the person did to `items`: the fields they set, which win over triage, and
    /// their answers to triage questions.
    async fn apply_person(
        &self,
        items: &mut [FeedbackItem],
        ids: Vec<DatabaseValue>,
    ) -> Result<(), FeedbackStoreError> {
        let overrides = self
            .database
            .select(OVERRIDES)
            .filter(Box::new(where_in("item_id", ids.clone())))
            .execute(&*self.database)
            .await?;
        let answers = self
            .database
            .select(EVENTS)
            .where_eq("kind", "answered")
            .filter(Box::new(where_in("item_id", ids.clone())))
            .sort("id", SortDirection::Asc)
            .execute(&*self.database)
            .await?;
        for item in items {
            let id = item.id.0;
            for row in &overrides {
                if unsigned(row, "item_id")? == id {
                    item.overrides = decode(&text(row, "overrides_json")?)?;
                }
            }
            for row in &answers {
                if unsigned(row, "item_id")? == id
                    && let FeedbackChange::Answered { question, answer } =
                        decode(&text(row, "change_json")?)?
                {
                    item.answers.push(FeedbackAnswer {
                        question,
                        answer,
                        at_ms: unsigned(row, "at_ms")?,
                    });
                }
            }
            // The person's fields win over triage.
            item.triage = item.overrides.apply(item.triage.as_ref());
        }
        Ok(())
    }

    async fn hydrate(&self, rows: &[Row]) -> Result<Vec<FeedbackItem>, FeedbackStoreError> {
        let mut items = rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        if items.is_empty() {
            return Ok(items);
        }
        let ids: Vec<DatabaseValue> = items
            .iter()
            .map(|item| int(item.id.0))
            .collect::<Result<_, _>>()?;
        let facets = self
            .database
            .select("feedback_facets")
            .filter(Box::new(where_in("item_id", ids.clone())))
            .sort("key", SortDirection::Asc)
            .execute(&*self.database)
            .await?;
        let links = self
            .database
            .select("feedback_links")
            .filter(Box::new(where_in("from_id", ids.clone())))
            .sort("to_id", SortDirection::Asc)
            .execute(&*self.database)
            .await?;
        let attachments = self
            .database
            .select("feedback_attachments")
            .filter(Box::new(where_in("item_id", ids.clone())))
            .sort("ordinal", SortDirection::Asc)
            .execute(&*self.database)
            .await?;
        let ids_for_person = ids.clone();
        let dispatches = dispatch::dispatches(
            &self
                .database
                .select(dispatch::TABLE)
                .filter(Box::new(where_in("item_id", ids)))
                .execute(&*self.database)
                .await?,
        )?;
        for item in &mut items {
            let id = item.id.0;
            for row in &facets {
                if unsigned(row, "item_id")? == id {
                    item.facets.push(Facet {
                        key: text(row, "key")?,
                        value: text(row, "value")?,
                        sensitive: unsigned(row, "sensitive")? != 0,
                    });
                }
            }
            for row in &links {
                if unsigned(row, "from_id")? == id {
                    item.links.push(FeedbackLink {
                        kind: parse_link_kind(&text(row, "kind")?)?,
                        target: FeedbackId(unsigned(row, "to_id")?),
                    });
                }
            }
            for row in &attachments {
                if unsigned(row, "item_id")? == id {
                    item.attachments.push(attachments::from_row(row)?);
                }
            }
            item.triage_dispatch = dispatches
                .iter()
                .find(|(item_id, _)| *item_id == id)
                .map(|(_, dispatch)| dispatch.clone());
        }
        self.apply_person(&mut items, ids_for_person).await?;
        Ok(items)
    }
}

fn check_transition(
    from: FeedbackStatus,
    to: FeedbackStatus,
    actor: Actor,
) -> Result<(), FeedbackStoreError> {
    if from == FeedbackStatus::Unrecognized || to == FeedbackStatus::Unrecognized {
        return Err(FeedbackValidationError::UnrecognizedStatus.into());
    }
    if from == FeedbackStatus::Merged {
        return Err(FeedbackStoreError::Forbidden(
            "this item was merged into another; undo the merge to change it",
        ));
    }
    if to == FeedbackStatus::Merged {
        return Err(FeedbackStoreError::Forbidden(
            "merge items with the merge operation, which moves their occurrences",
        ));
    }
    if actor == Actor::User {
        return Ok(());
    }
    if matches!(from, FeedbackStatus::Verified | FeedbackStatus::Dismissed) {
        return Err(FeedbackStoreError::Forbidden(
            "a person verified or dismissed this item; agents cannot change it",
        ));
    }
    if matches!(to, FeedbackStatus::Verified | FeedbackStatus::Dismissed) {
        return Err(FeedbackStoreError::Forbidden(
            "only a person can verify or dismiss feedback; use agent_resolved",
        ));
    }
    Ok(())
}

/// Restrict `select` to the query's statuses; without any, every status but merged.
fn filter_statuses<'a>(
    select: switchy_database::query::SelectQuery<'a>,
    query: &FeedbackQuery,
) -> switchy_database::query::SelectQuery<'a> {
    if query.statuses.is_empty() {
        return select.where_not_eq("status", FeedbackStatus::Merged.as_str());
    }
    let names: Vec<DatabaseValue> = query
        .statuses
        .iter()
        .map(|status| DatabaseValue::from(status.as_str()))
        .collect();
    select.filter(Box::new(where_in("status", names)))
}

fn matches(item: &FeedbackItem, query: &FeedbackQuery, needle: Option<&str>) -> bool {
    if query
        .reporter
        .is_some_and(|reporter| reporter != item.reporter_kind())
    {
        return false;
    }
    let triage = item.triage.as_ref();
    if let Some(category) = &query.category
        && triage.and_then(|triage| triage.category.as_ref()) != Some(category)
    {
        return false;
    }
    if !query.tags.is_empty() && !triage.is_some_and(|triage| query.tags.is_subset(&triage.tags)) {
        return false;
    }
    if !query.facets.iter().all(|(key, value)| {
        item.facets
            .iter()
            // A match would confirm a guess of a value that is withheld.
            .any(|facet| !facet.sensitive && &facet.key == key && &facet.value == value)
    }) {
        return false;
    }
    needle.is_none_or(|needle| {
        item.text.to_lowercase().contains(needle)
            || triage.is_some_and(|triage| {
                triage.title.to_lowercase().contains(needle)
                    || triage
                        .summary
                        .as_ref()
                        .is_some_and(|summary| summary.to_lowercase().contains(needle))
            })
    })
}

/// Record one change to `id` inside `database`'s transaction.
pub(crate) async fn log(
    database: &dyn Database,
    id: FeedbackId,
    by: Actor,
    change: &FeedbackChange,
    now_ms: u64,
) -> Result<(), FeedbackStoreError> {
    let json = serde_json::to_string(change)
        .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
    database
        .insert(EVENTS)
        .value("item_id", int(id.0)?)
        .value("at_ms", int(now_ms)?)
        .value("actor", actor_name(by))
        .value("kind", change.kind())
        .value("change_json", json)
        .execute(database)
        .await?;
    Ok(())
}

/// Every change to `id`, oldest first.
async fn history(
    database: &dyn Database,
    id: FeedbackId,
) -> Result<Vec<FeedbackEvent>, FeedbackStoreError> {
    database
        .select(EVENTS)
        .where_eq("item_id", int(id.0)?)
        .sort("id", SortDirection::Asc)
        .execute(database)
        .await?
        .iter()
        .map(|row| {
            Ok(FeedbackEvent {
                at_ms: unsigned(row, "at_ms")?,
                by: parse_actor(&text(row, "actor")?)?,
                change: decode(&text(row, "change_json")?)?,
            })
        })
        .collect()
}

fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, FeedbackStoreError> {
    serde_json::from_str(json).map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))
}

const fn actor_name(actor: Actor) -> &'static str {
    match actor {
        Actor::User => "user",
        Actor::Agent => "agent",
    }
}

fn parse_actor(value: &str) -> Result<Actor, FeedbackStoreError> {
    match value {
        "user" => Ok(Actor::User),
        "agent" => Ok(Actor::Agent),
        other => Err(FeedbackStoreError::Corrupt(format!("actor {other:?}"))),
    }
}

fn item_from_row(row: &Row) -> Result<FeedbackItem, FeedbackStoreError> {
    let triage = optional_text(row, "triage_json")?
        .map(|json| serde_json::from_str::<Triage>(&json))
        .transpose()
        .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
    let status_change = optional_text(row, "status_change_json")?
        .map(|json| serde_json::from_str::<StatusChange>(&json))
        .transpose()
        .map_err(|error| FeedbackStoreError::Corrupt(error.to_string()))?;
    let reporter = optional_text(row, "reporter_json")?
        .map(|json| decode::<Reporter>(&json))
        .transpose()?;
    // A fingerprint this build cannot parse is ignored rather than failing the item.
    let fingerprint = optional_text(row, "fingerprint")?.and_then(|value| value.parse().ok());
    let occurrence_summary = match optional_unsigned(row, "occurrence_count")? {
        Some(count) if count > 0 => Some(OccurrenceSummary {
            count: u32::try_from(count).unwrap_or(u32::MAX),
            sessions: u32::try_from(optional_unsigned(row, "session_count")?.unwrap_or(0))
                .unwrap_or(u32::MAX),
            first_seen_ms: optional_unsigned(row, "first_seen_ms")?.unwrap_or(0),
            last_seen_ms: optional_unsigned(row, "last_seen_ms")?.unwrap_or(0),
        }),
        _ => None,
    };
    Ok(FeedbackItem {
        id: FeedbackId(unsigned(row, "id")?),
        app: text(row, "app")?,
        text: text(row, "text")?,
        facets: Vec::new(),
        created_at_ms: unsigned(row, "created_at_ms")?,
        updated_at_ms: unsigned(row, "updated_at_ms")?,
        triage_state: parse_triage_state(&text(row, "triage_state")?)?,
        triage,
        status: FeedbackStatus::parse(&text(row, "status")?),
        status_change,
        links: Vec::new(),
        attachments: Vec::new(),
        triage_dispatch: None,
        overrides: TriageOverrides::default(),
        answers: Vec::new(),
        history: Vec::new(),
        reporter,
        fingerprint,
        occurrence_summary,
        merged_into: optional_unsigned(row, "merged_into")?.map(FeedbackId),
        suspected_regression: optional_unsigned(row, "suspected_regression")?.unwrap_or(0) != 0,
        occurrences: Vec::new(),
    })
}

/// Insert a new open, untriaged item and its facets inside `database`'s transaction.
async fn insert_item(
    database: &dyn Database,
    request: &RecordFeedbackRequest,
    now_ms: u64,
) -> Result<FeedbackId, FeedbackStoreError> {
    let row = database
        .insert("feedback_items")
        .value("app", request.app.as_str())
        .value("text", request.text.as_str())
        .value("created_at_ms", int(now_ms)?)
        .value("updated_at_ms", int(now_ms)?)
        .value("triage_state", triage_state_name(TriageState::Pending))
        .value("status", FeedbackStatus::Open.as_str())
        .execute(database)
        .await?;
    let id = FeedbackId(unsigned(&row, "id")?);
    for facet in &request.facets {
        database
            .insert("feedback_facets")
            .value("item_id", int(id.0)?)
            .value("key", facet.key.as_str())
            .value("value", facet.value.as_str())
            .value("sensitive", i64::from(facet.sensitive))
            .execute(database)
            .await?;
    }
    Ok(id)
}

const fn triage_state_name(state: TriageState) -> &'static str {
    match state {
        TriageState::Pending => "pending",
        TriageState::Triaged => "triaged",
    }
}

fn parse_triage_state(value: &str) -> Result<TriageState, FeedbackStoreError> {
    match value {
        "pending" => Ok(TriageState::Pending),
        "triaged" => Ok(TriageState::Triaged),
        other => Err(FeedbackStoreError::Corrupt(format!(
            "triage state {other:?}"
        ))),
    }
}

const fn link_kind_name(kind: LinkKind) -> &'static str {
    match kind {
        LinkKind::Duplicate => "duplicate",
        LinkKind::Related => "related",
        LinkKind::CausedBy => "caused_by",
    }
}

fn parse_link_kind(value: &str) -> Result<LinkKind, FeedbackStoreError> {
    match value {
        "duplicate" => Ok(LinkKind::Duplicate),
        "related" => Ok(LinkKind::Related),
        "caused_by" => Ok(LinkKind::CausedBy),
        other => Err(FeedbackStoreError::Corrupt(format!("link kind {other:?}"))),
    }
}

fn int(value: u64) -> Result<DatabaseValue, FeedbackStoreError> {
    i64::try_from(value)
        .map(DatabaseValue::Int64)
        .map_err(|_| FeedbackStoreError::Corrupt("integer exceeds storage range".into()))
}

fn unsigned(row: &Row, column: &str) -> Result<u64, FeedbackStoreError> {
    row.get(column)
        .and_then(|value| value.as_i64())
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| FeedbackStoreError::Corrupt(format!("column {column}")))
}

fn text(row: &Row, column: &str) -> Result<String, FeedbackStoreError> {
    optional_text(row, column)?
        .ok_or_else(|| FeedbackStoreError::Corrupt(format!("column {column}")))
}

fn optional_unsigned(row: &Row, column: &str) -> Result<Option<u64>, FeedbackStoreError> {
    match row.get(column) {
        None | Some(DatabaseValue::Null | DatabaseValue::Int64Opt(None)) => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|value| u64::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| FeedbackStoreError::Corrupt(format!("column {column}"))),
    }
}

fn optional_text(row: &Row, column: &str) -> Result<Option<String>, FeedbackStoreError> {
    match row.get(column) {
        None | Some(DatabaseValue::Null | DatabaseValue::StringOpt(None)) => Ok(None),
        Some(DatabaseValue::String(value) | DatabaseValue::StringOpt(Some(value))) => {
            Ok(Some(value))
        }
        Some(_) => Err(FeedbackStoreError::Corrupt(format!("column {column}"))),
    }
}

#[cfg(test)]
mod tests;
