//! Disposable outcome snapshot. Its watermark is the last turn edge, not the log tail:
//! streaming deltas and unrelated metadata neither rewrite it nor hide an older terminal.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::Path,
};

use bcode_session_models::{
    ModelTurnOutcome, SessionActivityState, SessionEvent, SessionEventKind, SessionId,
};
use serde::{Deserialize, Serialize};
use switchy::database::{
    Database,
    query::{FilterableQuery as _, SortDirection},
};
use tokio::task::JoinSet;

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
const MAX_OPEN_STORES: usize = 4;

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
        | SessionEventKind::ModelTurnCancelRequested { .. }
        | SessionEventKind::ExternalSubmissionAccepted { .. }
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
    /// Missing, busy, incompatible and unverifiable sessions are omitted. Pending input
    /// hides the outcome except for steering stranded on the interrupted turn itself.
    pub async fn recorded_activity(
        &self,
        ids: &[SessionId],
    ) -> BTreeMap<SessionId, SessionActivityState> {
        let Some(root) = self.session_store_root() else {
            return BTreeMap::new();
        };
        observe_batch(ids, |id| {
            let root = root.clone();
            async move {
                crate::db_connection::without_open_retries(observe(&root, id))
                    .await
                    .ok()
                    .flatten()
            }
        })
        .await
    }
}

// Refill as each store finishes. Dropping the batch aborts outstanding observations.
async fn observe_batch<F>(
    ids: &[SessionId],
    observe_one: impl Fn(SessionId) -> F,
) -> BTreeMap<SessionId, SessionActivityState>
where
    F: Future<Output = Option<SessionActivityState>> + Send + 'static,
{
    let mut result = BTreeMap::new();
    let mut ids = ids.iter().copied().collect::<BTreeSet<_>>().into_iter();
    let mut tasks = JoinSet::new();
    loop {
        for id in ids.by_ref().take(MAX_OPEN_STORES - tasks.len()) {
            let observation = observe_one(id);
            tasks.spawn(async move { (id, observation.await) });
        }
        let Some(completed) = tasks.join_next().await else {
            break;
        };
        if let Ok((id, Some(state))) = completed {
            result.insert(id, state);
        }
    }
    result
}

async fn observe(root: &Path, id: SessionId) -> SessionDbResult<Option<SessionActivityState>> {
    let store = SessionDb::open_existing_turso_in_root(id, root).await?;
    let tx = store.database().begin_transaction().await?;
    let result = read(&*tx, id).await;
    tx.rollback().await?;
    result
}

// Steering accepted during an interrupted turn is still owed to the user, but cannot
// run on that closed turn. Once redirected, the new follow-up hides the old failure.
// Only make this distinction for a bounded page verified against canonical acceptances.
async fn pending_input(
    db: &dyn Database,
    id: SessionId,
    interrupted: Option<(String, u64, u64)>,
    budget: &mut EventDecodeBudget,
) -> SessionDbResult<bool> {
    const LIMIT: usize = 16;
    let rows = db
        .select("submissions")
        .columns(&["submission_id", "accepted_seq"])
        .where_eq("pending", 1_i64)
        .limit(if interrupted.is_some() { LIMIT + 1 } else { 1 })
        .execute(db)
        .await?;
    let Some((turn, begin, end)) = interrupted else {
        return Ok(!rows.is_empty());
    };
    if rows.len() > LIMIT {
        return Ok(true);
    }
    for row in rows {
        let seq = required_non_negative_u64(&row, "accepted_seq")?;
        if seq <= begin || seq >= end {
            return Ok(true);
        }
        let SessionEventKind::SubmissionAccepted { submission } = fact(db, id, seq, budget).await?
        else {
            return Ok(true);
        };
        if submission.id.0 != required_string(&row, "submission_id")?
            || !matches!(&submission.target, bcode_session_models::SubmissionTarget::Steering { turn_id } if turn_id.0 == turn)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn pending_work(db: &dyn Database) -> SessionDbResult<bool> {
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
    if crate::db_work_submissions::unfinished(db).await? {
        return Ok(true);
    }
    Ok(db
        .select("runtime_work")
        .columns(&["status"])
        .where_in(
            "status",
            vec!["queued", "running", "cancelling", "suspended"],
        )
        .limit(1)
        .execute_first(db)
        .await?
        .is_some())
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

// Do not silently fall back to history scans on a damaged store.
async fn require_indexes(db: &dyn Database) -> SessionDbResult<()> {
    let names = vec![
        "idx_events_event_type",
        "idx_submissions_pending",
        "idx_runtime_work_status",
    ];
    let expected = names.len();
    let indexes = db
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", "index")
        .where_in("name", names)
        .execute(db)
        .await?;
    if indexes.len() != expected {
        return Err(invalid());
    }
    Ok(())
}

// event_seq is the integer primary key, hence the tie-breaker in idx_events_event_type.
async fn latest(db: &dyn Database, kind: &str) -> SessionDbResult<Option<u64>> {
    db.select("events")
        .columns(&["event_seq"])
        .where_eq("event_type", kind)
        .sort("event_seq", SortDirection::Desc)
        .limit(1)
        .execute_first(db)
        .await?
        .map(|row| required_non_negative_u64(&row, "event_seq"))
        .transpose()
}

async fn newer_edge(db: &dyn Database, edge: u64, tail: u64) -> SessionDbResult<bool> {
    if edge == tail {
        return Ok(false);
    }
    let mut kinds = vec![
        "model_turn_started",
        "model_turn_finished",
        "user_message",
        "submission_activated",
        "model_turn_cancel_requested",
        "external_submission_accepted",
    ];
    if edge == 0 {
        kinds.push("submission_accepted");
    }
    Ok(db
        .select("events")
        .columns(&["event_seq"])
        .where_in("event_type", kinds)
        .where_gt("event_seq", seq_to_value(edge))
        .limit(1)
        .execute_first(db)
        .await?
        .is_some())
}

// One shared decode budget for the turn and all pending acceptances.
const fn observation_budget() -> EventDecodeBudget {
    EventDecodeBudget::new(
        1024 * 1024,
        bcode_session_models::retention::ObservationRetentionLimits {
            scalar_capacity_bytes: 1024 * 1024,
            collection_entries: 4096,
            value_nodes: 4096,
            depth: 64,
            copies: 4,
        },
    )
}

async fn read(db: &dyn Database, id: SessionId) -> SessionDbResult<Option<SessionActivityState>> {
    validate_storage_writer_contract(db).await?;
    crate::db_storage_features::validate_storage_feature_access(db, false).await?;
    let tail = last_sequence(db).await?.ok_or_else(invalid)?;
    validate_all_projection_checkpoints_at_tail(db, Some(tail)).await?;
    let saved = checkpoint(db).await?;
    if let Some((seq, value)) = saved {
        if seq > tail || (seq == 0) != (value == Outcome::NeverStarted) {
            return Err(invalid());
        }
        if seq == tail && value == Outcome::Pending {
            return Ok(None);
        }
    }
    require_indexes(db).await?;
    if pending_work(db).await? {
        return Ok(None);
    }
    // A current checkpoint locates the terminal directly. Metadata-only suffixes need
    // one existence probe; only absent or superseded checkpoints require discovery.
    let edge = match saved {
        Some((seq, value)) if !newer_edge(db, seq, tail).await? => {
            if value == Outcome::Pending {
                return Ok(None);
            }
            seq
        }
        _ => {
            let seq = latest(db, "model_turn_finished").await?.unwrap_or(0);
            if saved.is_some_and(|(previous, _)| previous >= seq)
                || newer_edge(db, seq, tail).await?
            {
                return Ok(None);
            }
            seq
        }
    };
    let mut budget = observation_budget();
    if !matches!(
        fact(db, id, 0, &mut budget).await?,
        SessionEventKind::SessionCreated { .. }
    ) {
        return Ok(None);
    }
    let mut interrupted = None;
    let canonical = if edge == 0 {
        Outcome::NeverStarted
    } else {
        let begin = latest(db, "model_turn_started")
            .await?
            .ok_or_else(invalid)?;
        // A second terminal cannot reuse a start already closed by an earlier finish.
        if db
            .select("events")
            .columns(&["event_seq"])
            .where_eq("event_type", "model_turn_finished")
            .where_gt("event_seq", seq_to_value(begin))
            .where_lt("event_seq", seq_to_value(edge))
            .limit(1)
            .execute_first(db)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        let SessionEventKind::ModelTurnStarted { turn_id } =
            fact(db, id, begin, &mut budget).await?
        else {
            return Ok(None);
        };
        let SessionEventKind::ModelTurnFinished {
            turn_id: terminal,
            outcome,
            message,
        } = fact(db, id, edge, &mut budget).await?
        else {
            return Ok(None);
        };
        if turn_id.trim().is_empty() || terminal != turn_id {
            return Ok(None);
        }
        if outcome == ModelTurnOutcome::Error
            && message
                .as_deref()
                .is_some_and(bcode_session_models::is_interrupted_turn_message)
        {
            interrupted = Some((turn_id, begin, edge));
        }
        Outcome::Finished(outcome)
    };
    if pending_input(db, id, interrupted, &mut budget).await? {
        return Ok(None);
    }
    if saved.is_some_and(|(seq, value)| seq == edge && value != canonical) {
        return Err(invalid());
    }
    Ok(canonical.activity())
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
    async fn batch_limits_in_flight_observations_and_deduplicates_ids() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let mut ids: Vec<_> = (0..27).map(|_| SessionId::new()).collect();
        ids.push(ids[0]);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);
        let result = observe_batch(&ids, |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            let active = Arc::clone(&active);
            peak.fetch_max(
                active.fetch_add(1, Ordering::Relaxed) + 1,
                Ordering::Relaxed,
            );
            async move {
                tokio::task::yield_now().await;
                active.fetch_sub(1, Ordering::Relaxed);
                Some(SessionActivityState::Idle)
            }
        })
        .await;
        assert_eq!(calls.into_inner(), 27);
        assert_eq!(result.len(), 27);
        assert_eq!(peak.into_inner(), MAX_OPEN_STORES);
    }

    async fn set_checkpoint(db: &dyn Database, sequence: u64, outcome: Outcome) {
        db.update("snapshots")
            .value("last_event_seq", seq_to_value(sequence))
            .value("payload", serde_json::to_string(&outcome).unwrap())
            .where_eq("snapshot_name", SNAPSHOT)
            .execute(db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn older_writes_supersede_pending_and_finished_snapshots_without_backfill() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        let id = store.session_id();
        let db = store.database();
        turn(&store, ModelTurnOutcome::Completed).await;
        set_checkpoint(db, 1, Outcome::Pending).await;
        assert_eq!(
            read(db, id).await.unwrap(),
            Some(SessionActivityState::Settled)
        );
        assert_eq!(checkpoint(db).await.unwrap(), Some((1, Outcome::Pending)));

        let previous = Outcome::Finished(ModelTurnOutcome::Completed);
        append(
            &store,
            3,
            SessionEventKind::ModelTurnStarted {
                turn_id: "two".into(),
            },
        )
        .await;
        set_checkpoint(db, 2, previous).await;
        assert_eq!(read(db, id).await.unwrap(), None);
        append(
            &store,
            4,
            SessionEventKind::ModelTurnFinished {
                turn_id: "two".into(),
                outcome: ModelTurnOutcome::Error,
                message: None,
            },
        )
        .await;
        set_checkpoint(db, 2, previous).await;
        assert_eq!(
            read(db, id).await.unwrap(),
            Some(SessionActivityState::Failed)
        );
        assert_eq!(checkpoint(db).await.unwrap(), Some((2, previous)));
    }

    #[tokio::test]
    async fn current_snapshot_cannot_override_queue_or_contradict_canonical_facts() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        let id = store.session_id();
        let db = store.database();
        turn(&store, ModelTurnOutcome::Completed).await;
        set_checkpoint(db, 2, Outcome::Finished(ModelTurnOutcome::Error)).await;
        assert!(read(db, id).await.is_err());
        set_checkpoint(db, 3, Outcome::Pending).await;
        assert!(read(db, id).await.is_err());
        set_checkpoint(db, 2, Outcome::Finished(ModelTurnOutcome::Completed)).await;
        assert_eq!(
            read(db, id).await.unwrap(),
            Some(SessionActivityState::Settled)
        );
        db.insert("native_input_queue")
            .value("submission_id", "queued")
            .value("attempt_id", "attempt")
            .value("text", "next")
            .value("queued_at_ms", 1_i64)
            .execute(db)
            .await
            .unwrap();
        assert_eq!(read(db, id).await.unwrap(), None);
    }

    fn pending_prompt(
        id: &str,
        target: bcode_session_models::SubmissionTarget,
    ) -> SessionEventKind {
        use bcode_session_models::{
            ClientId, PromptSubmission, SubmissionId, SubmissionPlacement, SubmissionTarget,
        };
        SessionEventKind::SubmissionAccepted {
            submission: PromptSubmission {
                id: SubmissionId(id.into()),
                client_id: ClientId::new(),
                text: "job finished".into(),
                admission: bcode_session_models::TurnAdmissionMetadata::default(),
                requested_placement: match target {
                    SubmissionTarget::Steering { .. } => SubmissionPlacement::Steer,
                    SubmissionTarget::OwnTurn { .. } => SubmissionPlacement::FollowUp,
                },
                target,
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: None,
            },
        }
    }

    #[tokio::test]
    async fn only_steering_stranded_on_the_interrupted_turn_preserves_its_failure() {
        use bcode_session_models::{INTERRUPTED_TURN_MESSAGE, SubmissionTarget, TurnId};
        let steering = SubmissionTarget::Steering {
            turn_id: TurnId("one".into()),
        };
        let other = SubmissionTarget::Steering {
            turn_id: TurnId("other".into()),
        };
        let follow_up = SubmissionTarget::OwnTurn {
            turn_id: TurnId("next".into()),
        };
        let failed = Some(SessionActivityState::Failed);
        for (target, count, message, expected) in [
            (&steering, 1, INTERRUPTED_TURN_MESSAGE, failed),
            (&steering, 16, INTERRUPTED_TURN_MESSAGE, failed),
            (&steering, 17, INTERRUPTED_TURN_MESSAGE, None),
            (&steering, 1, "provider failed", None),
            (&other, 1, INTERRUPTED_TURN_MESSAGE, None),
            (&follow_up, 1, INTERRUPTED_TURN_MESSAGE, None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let store = create(root.path()).await;
            append(
                &store,
                1,
                SessionEventKind::ModelTurnStarted {
                    turn_id: "one".into(),
                },
            )
            .await;
            for index in 0..count {
                append(
                    &store,
                    index + 2,
                    pending_prompt(&index.to_string(), target.clone()),
                )
                .await;
            }
            assert_eq!(
                read(store.database(), store.session_id()).await.unwrap(),
                None
            );
            append(
                &store,
                count + 2,
                SessionEventKind::ModelTurnFinished {
                    turn_id: "one".into(),
                    outcome: ModelTurnOutcome::Error,
                    message: Some(message.into()),
                },
            )
            .await;
            assert_eq!(
                read(store.database(), store.session_id()).await.unwrap(),
                expected,
                "{target:?}, {count}, {message}"
            );
            append(&store, count + 3, pending_prompt("later", steering.clone())).await;
            assert_eq!(
                read(store.database(), store.session_id()).await.unwrap(),
                None
            );
        }
    }

    #[tokio::test]
    async fn steering_before_the_recorded_start_does_not_prove_a_turn_interval() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        let steering = bcode_session_models::SubmissionTarget::Steering {
            turn_id: bcode_session_models::TurnId("one".into()),
        };
        append(&store, 1, pending_prompt("early", steering)).await;
        append(
            &store,
            2,
            SessionEventKind::ModelTurnStarted {
                turn_id: "one".into(),
            },
        )
        .await;
        append(
            &store,
            3,
            SessionEventKind::ModelTurnFinished {
                turn_id: "one".into(),
                outcome: ModelTurnOutcome::Error,
                message: Some(bcode_session_models::INTERRUPTED_TURN_MESSAGE.into()),
            },
        )
        .await;
        assert_eq!(
            read(store.database(), store.session_id()).await.unwrap(),
            None
        );
    }

    /// A child that ran a turn and then got a skill or a compaction is not done.
    #[tokio::test]
    async fn queued_and_running_work_hides_the_previous_outcome() {
        use bcode_session_models::{
            ClientId, PromptSubmission, SubmissionId, SubmissionPlacement, SubmissionTarget,
            SubmissionWork, TurnAdmissionMetadata, TurnId, WorkSubmissionChange,
            WorkSubmissionOutcome,
        };
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        turn(&store, ModelTurnOutcome::Completed).await;
        let settled = Some(SessionActivityState::Settled);
        let id = SubmissionId("work".into());
        let accepted = WorkSubmissionChange::Accepted {
            submission: Box::new(PromptSubmission {
                id: id.clone(),
                client_id: ClientId::new(),
                text: "/compact".into(),
                admission: TurnAdmissionMetadata::default(),
                requested_placement: SubmissionPlacement::FollowUp,
                target: SubmissionTarget::OwnTurn {
                    turn_id: TurnId("own".into()),
                },
                execution_descriptor: None,
                redirected_from: None,
                steering_refusal: None,
                work: Some(Box::new(SubmissionWork::Compaction)),
            }),
        };
        let finished = WorkSubmissionChange::Finished {
            outcome: WorkSubmissionOutcome::Ended,
        };
        for (sequence, change, expected) in [
            (3, accepted, None),
            (4, WorkSubmissionChange::Started, None),
            (5, finished, settled),
        ] {
            append(
                &store,
                sequence,
                SessionEventKind::WorkSubmissionChanged {
                    submission_id: id.clone(),
                    change: Box::new(change),
                },
            )
            .await;
            assert_eq!(
                read(store.database(), store.session_id()).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn conflicting_terminals_do_not_reuse_a_closed_turn() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        turn(&store, ModelTurnOutcome::Completed).await;
        append(
            &store,
            3,
            SessionEventKind::ModelTurnFinished {
                turn_id: "one".into(),
                outcome: ModelTurnOutcome::Error,
                message: None,
            },
        )
        .await;
        assert_eq!(
            read(store.database(), store.session_id()).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn missing_event_index_fails_closed_instead_of_scanning_history() {
        let root = tempfile::tempdir().unwrap();
        let store = create(root.path()).await;
        turn(&store, ModelTurnOutcome::Completed).await;
        let db = store.database();
        switchy::database::schema::drop_index("idx_events_event_type", "events")
            .execute(db)
            .await
            .unwrap();
        assert!(read(db, store.session_id()).await.is_err());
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
