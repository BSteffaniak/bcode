//! Active skills are derived from canonical history, not from what an attach happens to carry.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::collections::BTreeSet;
use std::path::Path;

use bcode_session::db::{SessionDb, SessionDbError};
use bcode_session::{SessionError, SessionManager};
use bcode_session_models::{ClientId, SessionEventKind, SessionId};
use bcode_skill_models::{SkillActivationMode, SkillId};
use switchy::database::DatabaseValue;
use switchy::database::query::FilterableQuery as _;
use switchy::database::schema::drop_table;

const PROJECTION: &str = "active_skills";
const TABLE: &str = "active_skills";

fn activated(skill: &str) -> SessionEventKind {
    SessionEventKind::SkillActivated {
        skill_id: SkillId::new(skill),
        source: None,
        mode: SkillActivationMode::Explicit,
        activated_at_ms: 1,
    }
}

fn deactivated(skill: &str) -> SessionEventKind {
    SessionEventKind::SkillDeactivated {
        skill_id: SkillId::new(skill),
        deactivated_at_ms: 1,
    }
}

fn filler() -> SessionEventKind {
    SessionEventKind::UserMessage {
        client_id: ClientId::new(),
        text: "continue".to_owned(),
        admission: bcode_session_models::TurnAdmissionMetadata::default(),
    }
}

fn skills(ids: &[&str]) -> BTreeSet<SkillId> {
    ids.iter().map(|id| SkillId::new(*id)).collect()
}

async fn session(manager: &SessionManager, root: &Path) -> SessionId {
    manager.create_session(None, root.into()).await.unwrap().id
}

async fn append(manager: &SessionManager, session: SessionId, kind: SessionEventKind) -> u64 {
    manager.append_event(session, kind).await.unwrap().sequence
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

/// Reproduce storage written before the projection existed.
async fn remove_projection(db: &SessionDb) {
    drop_table(TABLE).execute(db.database()).await.unwrap();
    for (table, column, value) in [
        ("projection_checkpoints", "projection_name", PROJECTION),
        (
            "__bcode_session_schema_steps",
            "step_id",
            "active_skills.table",
        ),
    ] {
        db.database()
            .delete(table)
            .where_eq(column, value)
            .execute(db.database())
            .await
            .unwrap();
    }
}

async fn set_checkpoint(db: &SessionDb, sequence: u64) {
    db.database()
        .update("projection_checkpoints")
        .value(
            "last_event_seq",
            DatabaseValue::Int64(i64::try_from(sequence).unwrap()),
        )
        .where_eq("projection_name", PROJECTION)
        .execute(db.database())
        .await
        .unwrap();
}

async fn projected(db: &SessionDb) -> BTreeSet<SkillId> {
    db.database()
        .select(TABLE)
        .columns(&["skill_id"])
        .execute(db.database())
        .await
        .unwrap()
        .iter()
        .map(|row| SkillId::new(row.get("skill_id").unwrap().as_str().unwrap()))
        .collect()
}

#[tokio::test]
async fn attaching_and_reopening_keep_skills_activated_before_the_attached_history() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let id = session(&manager, root.path()).await;
    append(&manager, id, activated("old")).await;
    append(&manager, id, activated("stopped")).await;
    append(&manager, id, deactivated("stopped")).await;
    for _ in 0..8 {
        append(&manager, id, filler()).await;
    }
    append(&manager, id, activated("recent")).await;
    let expected = skills(&["old", "recent"]);

    let attachment = manager
        .attach_session_recent(id, ClientId::new(), 2)
        .await
        .unwrap();
    assert!(
        !attachment.history.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::SkillActivated { skill_id, .. } if skill_id.as_str() == "old"
        )),
        "the attach carries only recent history"
    );
    assert_eq!(manager.active_skills(id).await.unwrap(), expected);
    drop(attachment);
    close(manager).await;

    let manager = SessionManager::persistent(root.path()).unwrap();
    assert_eq!(
        manager.active_skills(id).await.unwrap(),
        expected,
        "read before anything loads the session"
    );
    let attachment = manager
        .attach_session_recent(id, ClientId::new(), 2)
        .await
        .unwrap();
    assert_eq!(manager.active_skills(id).await.unwrap(), expected);
    append(&manager, id, deactivated("old")).await;
    assert_eq!(
        manager.active_skills(id).await.unwrap(),
        skills(&["recent"])
    );
    append(&manager, id, activated("old")).await;
    assert_eq!(manager.active_skills(id).await.unwrap(), expected);
    drop(attachment);
    close(manager).await;
}

#[tokio::test]
async fn a_session_indexed_before_the_projection_reports_its_skills_and_is_caught_up_on_write() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let id = session(&manager, root.path()).await;
    append(&manager, id, activated("kept")).await;
    append(&manager, id, activated("stopped")).await;
    append(&manager, id, deactivated("stopped")).await;
    append(&manager, id, filler()).await;
    close(manager).await;
    let db = open(root.path(), id).await;
    remove_projection(&db).await;

    assert_eq!(db.active_skills().await.unwrap(), skills(&["kept"]));
    assert!(
        !db.database().table_exists(TABLE).await.unwrap(),
        "reading does not upgrade the session"
    );
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    append(&manager, id, filler()).await;
    assert_eq!(manager.active_skills(id).await.unwrap(), skills(&["kept"]));
    close(manager).await;
    let db = open(root.path(), id).await;
    assert_eq!(projected(&db).await, skills(&["kept"]));
    assert_eq!(
        db.database()
            .select("session_storage_features")
            .execute(db.database())
            .await
            .unwrap()
            .len(),
        0,
        "catching up records no storage feature"
    );
}

#[tokio::test]
async fn skill_changes_an_older_build_appended_are_in_force_before_catch_up() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let id = session(&manager, root.path()).await;
    append(&manager, id, activated("kept")).await;
    append(&manager, id, activated("stopped")).await;
    append(&manager, id, activated("restarted")).await;
    let covered = append(&manager, id, filler()).await;
    close(manager).await;
    let db = open(root.path(), id).await;
    let rows = projected(&db).await;
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    append(&manager, id, deactivated("stopped")).await;
    append(&manager, id, deactivated("restarted")).await;
    append(&manager, id, activated("restarted")).await;
    append(&manager, id, activated("added")).await;
    close(manager).await;

    // Put the projection back to `covered`, as if a build without it had appended the rest.
    let db = open(root.path(), id).await;
    db.database()
        .delete(TABLE)
        .execute(db.database())
        .await
        .unwrap();
    for (sequence, skill) in (1_i64..).zip(["kept", "stopped", "restarted"]) {
        assert!(rows.contains(&SkillId::new(skill)));
        db.database()
            .insert(TABLE)
            .value("skill_id", skill)
            .value("activated_event_seq", DatabaseValue::Int64(sequence))
            .execute(db.database())
            .await
            .unwrap();
    }
    set_checkpoint(&db, covered).await;
    let expected = skills(&["kept", "restarted", "added"]);
    assert_eq!(db.active_skills().await.unwrap(), expected);
    drop(db);

    let manager = SessionManager::persistent(root.path()).unwrap();
    append(&manager, id, filler()).await;
    assert_eq!(manager.active_skills(id).await.unwrap(), expected);
    close(manager).await;
    assert_eq!(projected(&open(root.path(), id).await).await, expected);
}

#[tokio::test]
async fn a_projection_ahead_of_history_is_an_error_rather_than_a_guess() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let id = session(&manager, root.path()).await;
    let tail = append(&manager, id, activated("kept")).await;
    close(manager).await;
    let db = open(root.path(), id).await;
    set_checkpoint(&db, tail + 5).await;
    assert!(matches!(
        db.active_skills().await,
        Err(SessionDbError::ProjectionStale { .. })
    ));
    drop(db);
    let manager = SessionManager::persistent(root.path()).unwrap();
    assert!(manager.active_skills(id).await.is_err());
    let attachment = manager
        .attach_session_recent(id, ClientId::new(), 10)
        .await
        .expect("the session itself is intact");
    assert_eq!(attachment.history.last().unwrap().sequence, tail);
    assert!(
        manager.active_skills(id).await.is_err(),
        "loading the session does not turn the error into an empty set"
    );
    drop(attachment);
    close(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_while_another_daemon_appends_never_reports_a_wrong_projection() {
    let root = tempfile::tempdir().unwrap();
    let manager = SessionManager::persistent(root.path()).unwrap();
    let id = session(&manager, root.path()).await;
    append(&manager, id, activated("kept")).await;
    let db = open(root.path(), id).await;
    let writing = std::sync::atomic::AtomicBool::new(true);
    let write = async {
        for _ in 0..40 {
            append(&manager, id, filler()).await;
        }
        writing.store(false, std::sync::atomic::Ordering::SeqCst);
    };
    let read = async {
        while writing.load(std::sync::atomic::Ordering::SeqCst) {
            assert_eq!(db.active_skills().await.unwrap(), skills(&["kept"]));
            // Let the append through; both use the same file.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    };
    tokio::join!(write, read);
    drop(db);
    close(manager).await;
}

#[tokio::test]
async fn a_released_session_follows_the_skills_another_daemon_changed() {
    let root = tempfile::tempdir().unwrap();
    let first = SessionManager::persistent(root.path()).unwrap();
    let id = session(&first, root.path()).await;
    append(&first, id, activated("review")).await;
    assert_eq!(first.active_skills(id).await.unwrap(), skills(&["review"]));
    first.release_idle_session_resources(id).await.unwrap();

    let second = SessionManager::persistent(root.path()).unwrap();
    append(&second, id, deactivated("review")).await;
    append(&second, id, activated("other")).await;
    second.release_idle_session_resources(id).await.unwrap();

    assert_eq!(first.active_skills(id).await.unwrap(), skills(&["other"]));
    let attachment = first
        .attach_session_recent(id, ClientId::new(), 1)
        .await
        .unwrap();
    assert_eq!(first.active_skills(id).await.unwrap(), skills(&["other"]));
    append(&first, id, activated("review")).await;
    assert_eq!(
        first.active_skills(id).await.unwrap(),
        skills(&["other", "review"])
    );
    drop(attachment);
    close(first).await;
    close(second).await;
}

#[tokio::test]
async fn storage_free_sessions_track_active_skills_and_unknown_sessions_are_errors() {
    let manager = SessionManager::default();
    let id = session(&manager, &std::env::temp_dir()).await;
    append(&manager, id, activated("review")).await;
    append(&manager, id, activated("other")).await;
    append(&manager, id, deactivated("other")).await;
    assert_eq!(
        manager.active_skills(id).await.unwrap(),
        skills(&["review"])
    );
    assert!(matches!(
        manager.active_skills(SessionId::new()).await,
        Err(SessionError::NotFound(_))
    ));
}
