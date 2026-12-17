//! Disposable outcome snapshot. Its watermark is the last turn edge, not the log tail:
//! streaming deltas and unrelated metadata neither rewrite it nor hide an older terminal.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use bcode_session_models::{
    ModelTurnOutcome, SessionActivityState, SessionEvent, SessionEventKind, SessionId,
};
use serde::{Deserialize, Serialize};
use switchy::database::{Database, query::FilterableQuery as _};

use super::{
    SessionDb, SessionDbError, SessionDbResult, validate_all_projection_checkpoints_at_tail,
    validate_storage_writer_contract,
};
use crate::{
    SessionManager,
    db_event_store::{
        event_kind_name, last_sequence, seq_to_value, strict_event_from_row_with_budget,
    },
    db_row::{required_non_negative_u64, required_string},
    persisted::EventDecodeBudget,
};

const SNAPSHOT: &str = "native_turn_outcome_v1";
const VERSION: i64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    NeverStarted,
    Pending,
    Finished(ModelTurnOutcome),
}

impl Outcome {
    const fn activity(self) -> Option<SessionActivityState> {
        Some(match self {
            Self::NeverStarted => SessionActivityState::Idle,
            Self::Pending => return None,
            Self::Finished(ModelTurnOutcome::Completed) => SessionActivityState::Settled,
            Self::Finished(ModelTurnOutcome::Cancelled) => SessionActivityState::Interrupted,
            Self::Finished(
                ModelTurnOutcome::Error
                | ModelTurnOutcome::ProviderUnavailable
                | ModelTurnOutcome::ToolRoundLimitReached
                | ModelTurnOutcome::IdleTimeout,
            ) => SessionActivityState::Failed,
        })
    }
}

pub(super) async fn project(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    let outcome = match &event.kind {
        SessionEventKind::SessionCreated { .. } => Outcome::NeverStarted,
        SessionEventKind::ModelTurnStarted { .. }
        | SessionEventKind::UserMessage { .. }
        | SessionEventKind::SubmissionActivated { .. } => Outcome::Pending,
        SessionEventKind::ModelTurnFinished { outcome, .. } => Outcome::Finished(*outcome),
        _ => return Ok(()),
    };
    db.upsert("snapshots")
        .unique(&["snapshot_name"])
        .value("snapshot_name", SNAPSHOT)
        .value("schema_version", VERSION)
        .value("last_event_seq", seq_to_value(event.sequence))
        .value("updated_at_ms", seq_to_value(event.timestamp_ms))
        .value("payload", serde_json::to_string(&outcome)?)
        .execute(db)
        .await?;
    Ok(())
}

impl SessionManager {
    /// Best-effort durable native outcomes, not live execution or ownership evidence.
    /// Each distinct ID costs one existing-only open and a fixed number of indexed probes.
    /// Missing, busy, pending, incompatible and unverifiable sessions are omitted.
    pub async fn recorded_activity(
        &self,
        ids: &[SessionId],
    ) -> BTreeMap<SessionId, SessionActivityState> {
        let mut result = BTreeMap::new();
        let Some(root) = self.session_store_root() else {
            return result;
        };
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            if let Ok(Some(state)) =
                crate::db_connection::without_open_retries(observe(&root, id)).await
            {
                result.insert(id, state);
            }
        }
        result
    }
}

async fn observe(root: &Path, id: SessionId) -> SessionDbResult<Option<SessionActivityState>> {
    let store = SessionDb::open_existing_turso_in_root(id, root).await?;
    let tx = store.database().begin_transaction().await?;
    let result = read(&*tx, id).await;
    tx.rollback().await?;
    result
}

async fn pending(db: &dyn Database) -> SessionDbResult<bool> {
    if db
        .select("submissions")
        .columns(&["accepted_seq"])
        .where_eq("pending", 1_i64)
        .limit(1)
        .execute_first(db)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    if db.table_exists("native_input_queue").await?
        && db
            .select("native_input_queue")
            .columns(&["submission_id"])
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
    {
        return Ok(true);
    }
    for status in ["queued", "running", "cancelling", "suspended"] {
        if db
            .select("runtime_work")
            .columns(&["status"])
            .where_eq("status", status)
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn invalid() -> SessionDbError {
    SessionDbError::InvalidData("unverified session outcome".into())
}

async fn fact(
    db: &dyn Database,
    id: SessionId,
    sequence: u64,
    budget: &mut EventDecodeBudget,
) -> SessionDbResult<SessionEventKind> {
    let row = db
        .select("events")
        .columns(&["event_seq", "event_type", "payload"])
        .where_eq("event_seq", seq_to_value(sequence))
        .execute_first(db)
        .await?
        .ok_or_else(invalid)?;
    let event = strict_event_from_row_with_budget(&row, id, budget).map_err(|_| invalid())?;
    if required_string(&row, "event_type")? != event_kind_name(&event.kind) {
        return Err(invalid());
    }
    Ok(event.kind)
}

async fn checkpoint(db: &dyn Database) -> SessionDbResult<Option<(u64, Outcome)>> {
    let Some(row) = db
        .select("snapshots")
        .columns(&["schema_version", "last_event_seq", "payload"])
        .where_eq("snapshot_name", SNAPSHOT)
        .execute_first(db)
        .await?
    else {
        return Ok(None);
    };
    if crate::db_row::required_i64(&row, "schema_version")? != VERSION {
        return Err(invalid());
    }
    Ok(Some((
        required_non_negative_u64(&row, "last_event_seq")?,
        serde_json::from_str(&required_string(&row, "payload")?)?,
    )))
}

async fn read(db: &dyn Database, id: SessionId) -> SessionDbResult<Option<SessionActivityState>> {
    validate_storage_writer_contract(db).await?;
    crate::db_storage_features::validate_storage_feature_access(db, false).await?;
    let tail = last_sequence(db).await?.ok_or_else(invalid)?;
    validate_all_projection_checkpoints_at_tail(db, Some(tail)).await?;
    if pending(db).await? {
        return Ok(None);
    }
    let saved = checkpoint(db).await?;
    let finish = SessionDb::latest_sequence_in(db, "model_turn_finished").await?;
    if let Some((sequence, Outcome::Pending)) = saved
        && Some(sequence) > finish
    {
        return Ok(None);
    }
    let start = SessionDb::latest_sequence_in(db, "model_turn_started").await?;
    if start > finish {
        return Ok(None);
    }
    for kind in [
        "user_message",
        "submission_activated",
        "model_turn_cancel_requested",
        "external_submission_accepted",
    ] {
        if SessionDb::latest_sequence_in(db, kind).await? > finish {
            return Ok(None);
        }
    }
    if finish.is_none()
        && SessionDb::latest_sequence_in(db, "submission_accepted")
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let mut budget = EventDecodeBudget::new(
        1024 * 1024,
        bcode_session_models::retention::ObservationRetentionLimits {
            scalar_capacity_bytes: 1024 * 1024,
            collection_entries: 4096,
            value_nodes: 4096,
            depth: 64,
            copies: 4,
        },
    );
    if !matches!(
        fact(db, id, 0, &mut budget).await?,
        SessionEventKind::SessionCreated { .. }
    ) {
        return Ok(None);
    }
    let canonical = match (start, finish) {
        (None, None) => Outcome::NeverStarted,
        (Some(begin), Some(end)) => {
            let SessionEventKind::ModelTurnStarted { turn_id } =
                fact(db, id, begin, &mut budget).await?
            else {
                return Ok(None);
            };
            let SessionEventKind::ModelTurnFinished {
                turn_id: terminal,
                outcome,
                ..
            } = fact(db, id, end, &mut budget).await?
            else {
                return Ok(None);
            };
            if turn_id.is_empty() || terminal != turn_id {
                return Ok(None);
            }
            Outcome::Finished(outcome)
        }
        _ => return Ok(None),
    };
    // Another writer may not maintain this optional snapshot. Recover in memory only;
    // never let a future or contradictory checkpoint override canonical evidence.
    let edge = finish.unwrap_or(0);
    match saved {
        Some((seq, value)) if seq == edge && value == canonical => Ok(value.activity()),
        Some((seq, _)) if seq >= edge => Ok(None),
        _ => Ok(canonical.activity()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn append(store: &SessionDb, sequence: u64, kind: SessionEventKind) {
        store
            .append_event(&SessionEvent {
                schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                session_id: store.session_id(),
                sequence,
                timestamp_ms: 1,
                provenance: None,
                kind,
            })
            .await
            .unwrap();
    }

    async fn create(root: &Path) -> SessionDb {
        let store = SessionDb::initialize_turso_in_root(SessionId::new(), root)
            .await
            .unwrap();
        append(
            &store,
            0,
            SessionEventKind::SessionCreated {
                name: None,
                working_directory: root.into(),
                origin: None,
            },
        )
        .await;
        store
    }

    async fn turn(store: &SessionDb, outcome: ModelTurnOutcome) {
        append(
            store,
            1,
            SessionEventKind::ModelTurnStarted {
                turn_id: "one".into(),
            },
        )
        .await;
        append(
            store,
            2,
            SessionEventKind::ModelTurnFinished {
                turn_id: "one".into(),
                outcome,
                message: None,
            },
        )
        .await;
    }

    #[tokio::test]
    async fn durable_outcomes_survive_metadata_and_batch_isolates_pending_and_missing() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let idle = create(root.path()).await.session_id();
        let mut expected = BTreeMap::from([(idle, SessionActivityState::Idle)]);
        for (outcome, state) in [
            (ModelTurnOutcome::Completed, SessionActivityState::Settled),
            (ModelTurnOutcome::Error, SessionActivityState::Failed),
            (
                ModelTurnOutcome::Cancelled,
                SessionActivityState::Interrupted,
            ),
        ] {
            let store = create(root.path()).await;
            turn(&store, outcome).await;
            append(
                &store,
                3,
                SessionEventKind::SessionRenamed {
                    name: Some("later".into()),
                },
            )
            .await;
            assert_eq!(
                checkpoint(store.database()).await.unwrap(),
                Some((2, Outcome::Finished(outcome)))
            );
            expected.insert(store.session_id(), state);
        }
        let store = create(root.path()).await;
        turn(&store, ModelTurnOutcome::Completed).await;
        append(
            &store,
            3,
            SessionEventKind::ModelTurnStarted {
                turn_id: "two".into(),
            },
        )
        .await;
        let mut ids: Vec<_> = expected.keys().copied().collect();
        let missing = SessionId::new();
        ids.extend([idle, store.session_id(), missing]);
        drop(store);
        assert_eq!(manager.recorded_activity(&ids).await, expected);
        assert!(!super::super::session_dir_path(root.path(), missing).exists());
    }

    #[tokio::test]
    async fn rejected_batch_rolls_back_the_outcome_with_the_event() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        let start = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            session_id: store.session_id(),
            sequence: 1,
            timestamp_ms: 1,
            provenance: None,
            kind: SessionEventKind::ModelTurnStarted {
                turn_id: "new".into(),
            },
        };
        assert!(
            store
                .append_event_batch(&[(start.clone(), None), (start, None)])
                .await
                .is_err()
        );
        assert_eq!(
            checkpoint(store.database()).await.unwrap(),
            Some((0, Outcome::NeverStarted))
        );
        assert_eq!(store.last_event_sequence().await.unwrap(), Some(0));
    }

    #[tokio::test]
    async fn absent_checkpoint_uses_indexed_facts_without_backfill_and_corruption_is_omitted() {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let store = create(root.path()).await;
        let id = store.session_id();
        turn(&store, ModelTurnOutcome::Completed).await;
        let db = store.database();
        db.delete("snapshots")
            .where_eq("snapshot_name", SNAPSHOT)
            .execute(db)
            .await
            .unwrap();
        drop(store);
        assert_eq!(
            manager.recorded_activity(&[id]).await.get(&id),
            Some(&SessionActivityState::Settled)
        );
        let store = SessionDb::open_existing_turso_in_root(id, root.path())
            .await
            .unwrap();
        let db = store.database();
        assert_eq!(checkpoint(db).await.unwrap(), None);
        db.update("events")
            .value("payload", "invalid")
            .where_eq("event_seq", 2_i64)
            .execute(db)
            .await
            .unwrap();
        drop(store);
        assert!(manager.recorded_activity(&[id]).await.is_empty());
    }
}
