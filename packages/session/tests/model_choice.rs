//! The model that applies without a skill is read from a projection, not by going back in history.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::path::Path;

use bcode_session::SessionManager;
use bcode_session::db::{SessionDb, SessionDbError};
use bcode_session::storage_upgrade::{
    EXTENSION_PROJECTIONS, SCHEMA_STEPS, apply_schema_steps, catch_up_extension_projections,
};
use bcode_session_models::{ModelSelectionSource, SessionEvent, SessionEventKind, SessionId};
use bcode_skill_models::{SkillActivationMode, SkillId};
use switchy::database::DatabaseValue;
use switchy::database::query::FilterableQuery as _;
use switchy::database::schema::drop_table;

const TABLE: &str = "model_choice";

async fn change(
    manager: &SessionManager,
    session: SessionId,
    model: &str,
    source: ModelSelectionSource,
) -> u64 {
    manager
        .append_model_changed(session, "provider".to_owned(), model.to_owned(), source)
        .await
        .unwrap()
        .sequence
}

async fn by_skill(manager: &SessionManager, session: SessionId, count: usize) {
    for _ in 0..count {
        change(
            manager,
            session,
            "skill",
            ModelSelectionSource::SkillRequired,
        )
        .await;
    }
}

fn model(event: Option<SessionEvent>) -> Option<String> {
    match event?.kind {
        SessionEventKind::ModelChanged { model, .. } => Some(model),
        kind => panic!("not a model change: {kind:?}"),
    }
}

async fn stored(root: &Path) -> (SessionManager, SessionId) {
    let manager = SessionManager::persistent(root).unwrap();
    let id = manager.create_session(None, root.into()).await.unwrap().id;
    (manager, id)
}

async fn close(manager: SessionManager) {
    manager.shutdown_catalog_updates().await;
    drop(manager);
}

async fn open(root: &Path, session: SessionId) -> SessionDb {
    SessionDb::open_existing_turso_in_root(session, root)
        .await
        .unwrap()
}

async fn set_checkpoint(db: &SessionDb, sequence: u64) {
    db.database()
        .update("projection_checkpoints")
        .value(
            "last_event_seq",
            DatabaseValue::Int64(i64::try_from(sequence).unwrap()),
        )
        .where_eq("projection_name", TABLE)
        .execute(db.database())
        .await
        .unwrap();
}

#[tokio::test]
async fn the_last_choice_is_kept_apart_from_what_skills_set() {
    use ModelSelectionSource::{ConfigDefault, UserExplicit};
    let root = tempfile::tempdir().unwrap();
    let (manager, id) = stored(root.path()).await;
    assert_eq!(model(manager.last_model_choice(id).await.unwrap()), None);
    by_skill(&manager, id, 1).await;
    assert_eq!(model(manager.last_model_choice(id).await.unwrap()), None);
    let first = change(&manager, id, "first", UserExplicit).await;
    // The stored row alone answers: what it does not name is not looked for.
    by_skill(&manager, id, 40).await;
    let choice = manager.last_model_choice(id).await.unwrap().unwrap();
    assert_eq!(choice.sequence, first);
    change(&manager, id, "default", ConfigDefault).await;
    by_skill(&manager, id, 1).await;
    close(manager).await;
    let manager = SessionManager::persistent(root.path()).unwrap();
    assert_eq!(
        model(manager.last_model_choice(id).await.unwrap()).as_deref(),
        Some("default")
    );
    close(manager).await;
}

#[tokio::test]
async fn a_session_older_than_the_projection_is_read_and_caught_up_on_write() {
    let root = tempfile::tempdir().unwrap();
    let (manager, id) = stored(root.path()).await;
    change(&manager, id, "chosen", ModelSelectionSource::UserExplicit).await;
    // More than one page.
    by_skill(&manager, id, 70).await;
    close(manager).await;
    let db = open(root.path(), id).await;
    drop_table(TABLE).execute(db.database()).await.unwrap();
    for (table, column, value) in [
        ("projection_checkpoints", "projection_name", TABLE),
        (
            "__bcode_session_schema_steps",
            "step_id",
            "model_choice.table",
        ),
    ] {
        db.database()
            .delete(table)
            .where_eq(column, value)
            .execute(db.database())
            .await
            .unwrap();
    }
    assert_eq!(
        model(db.last_model_choice().await.unwrap()).as_deref(),
        Some("chosen")
    );
    assert!(
        !db.database().table_exists(TABLE).await.unwrap(),
        "reading does not upgrade the session"
    );
    // The model changes alone fill it: no event of the log is replayed.
    apply_schema_steps(db.database(), SCHEMA_STEPS)
        .await
        .unwrap();
    let projection = *EXTENSION_PROJECTIONS
        .iter()
        .find(|projection| projection.id() == TABLE)
        .unwrap();
    let replayed = catch_up_extension_projections(db.database(), id, &[projection], 8)
        .await
        .unwrap();
    assert_eq!(replayed, 0);
    assert_eq!(
        model(db.last_model_choice().await.unwrap()).as_deref(),
        Some("chosen")
    );
    drop(db);
    let manager = SessionManager::persistent(root.path()).unwrap();
    by_skill(&manager, id, 1).await;
    assert_eq!(
        model(manager.last_model_choice(id).await.unwrap()).as_deref(),
        Some("chosen")
    );
    close(manager).await;
    let db = open(root.path(), id).await;
    let rows = db
        .database()
        .select(TABLE)
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn a_checkpoint_behind_is_made_up_for_and_one_ahead_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let (manager, id) = stored(root.path()).await;
    let first = change(&manager, id, "first", ModelSelectionSource::UserExplicit).await;
    change(&manager, id, "second", ModelSelectionSource::UserExplicit).await;
    by_skill(&manager, id, 2).await;
    close(manager).await;
    let db = open(root.path(), id).await;
    // As if a build without the projection had appended what follows the first choice.
    set_checkpoint(&db, first).await;
    db.database()
        .update(TABLE)
        .value(
            "changed_event_seq",
            DatabaseValue::Int64(i64::try_from(first).unwrap()),
        )
        .where_eq("projection_id", 1_i64)
        .execute(db.database())
        .await
        .unwrap();
    assert_eq!(
        model(db.last_model_choice().await.unwrap()).as_deref(),
        Some("second")
    );
    set_checkpoint(&db, 1_000).await;
    assert!(matches!(
        db.last_model_choice().await,
        Err(SessionDbError::ProjectionStale { .. })
    ));
}

#[tokio::test]
async fn activations_name_their_last_event_and_events_are_appended_together() {
    let root = tempfile::tempdir().unwrap();
    for (manager, id) in [stored(root.path()).await, {
        let manager = SessionManager::default();
        let id = manager
            .create_session(None, root.path().into())
            .await
            .unwrap()
            .id;
        (manager, id)
    }] {
        let skill = SkillId::new("review");
        let activated = |at| SessionEventKind::SkillActivated {
            skill_id: SkillId::new("review"),
            source: None,
            mode: SkillActivationMode::Explicit,
            activated_at_ms: at,
        };
        let events = manager
            .append_events(id, vec![activated(1), activated(2)])
            .await
            .unwrap();
        assert_eq!(events[1].sequence, events[0].sequence + 1);
        assert_eq!(
            manager.active_skill_activations(id).await.unwrap(),
            [(skill.clone(), events[1].sequence)].into()
        );
        let end = SessionEventKind::SkillDeactivated {
            skill_id: skill,
            deactivated_at_ms: 3,
        };
        let changed = SessionEventKind::ModelChanged {
            provider: "provider".to_owned(),
            model: "chosen".to_owned(),
            selection_source: ModelSelectionSource::UserExplicit,
            external_auth_binding: None,
            account_reference: None,
            execution_fingerprint: None,
        };
        manager.append_events(id, vec![changed, end]).await.unwrap();
        assert!(manager.active_skills(id).await.unwrap().is_empty());
        assert_eq!(
            model(manager.last_model_choice(id).await.unwrap()).as_deref(),
            Some("chosen")
        );
        close(manager).await;
    }
}
