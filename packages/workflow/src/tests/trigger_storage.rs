//! Storage conformance for trigger cursors and binding leases.

use bcode_workflow_models::{IdempotencyKey, OwnerId, RunId, Timestamp, TriggerCursor};
use serde_json::json;

use super::conformance::{definition, lease, run_record, task};
use super::support::{Backend, START, Store};
use crate::error::Refusal;
use crate::storage::{
    Admission, AdmitOutcome, AdvanceOutcome, LeaseOutcome, Storage, StorageReader as _,
    TriggerAdvance,
};

const BINDING: &str = "nightly#cron";

fn cursor(tick: u64, revision: u64) -> TriggerCursor {
    TriggerCursor {
        binding: BINDING.into(),
        cursor: json!({ "tick": tick }),
        updated_at: START,
        revision,
        last_event: Some(format!("tick-{tick}")),
    }
}

async fn admit_with(
    storage: &dyn Storage,
    id: &str,
    key: &str,
    trigger: TriggerAdvance,
) -> AdmitOutcome {
    let mut run = run_record(id, "a", None);
    run.idempotency_key = Some(IdempotencyKey::new(key));
    let root = task(&run.id, 1, None);
    storage
        .admit(Admission {
            run,
            workflow: Some(definition().0),
            root_task: root,
            max_descendants: None,
            trigger: Some(trigger),
        })
        .await
        .expect("admit")
}

async fn stored_cursor(storage: &dyn Storage) -> Option<TriggerCursor> {
    storage.trigger_cursor(BINDING).await.expect("cursor")
}

async fn binding_leases_follow_run_lease_rules(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let a = OwnerId::new("a");
    let b = OwnerId::new("b");
    let held = storage
        .acquire_trigger_lease(BINDING, &a, START, 1_000)
        .await
        .expect("acquire");
    assert_eq!(held, LeaseOutcome::Held(lease("a", 1)));
    assert!(matches!(
        storage
            .acquire_trigger_lease(BINDING, &b, START.plus_millis(500), 1_000)
            .await
            .expect("busy"),
        LeaseOutcome::Refused(Refusal::LeaseBusy { .. })
    ));
    storage
        .renew_trigger_lease(BINDING, &lease("a", 1), START.plus_millis(900))
        .await
        .expect("renew");
    assert!(matches!(
        storage
            .acquire_trigger_lease(BINDING, &b, START.plus_millis(1_500), 1_000)
            .await
            .expect("still held after renewal"),
        LeaseOutcome::Refused(Refusal::LeaseBusy { .. })
    ));
    assert_eq!(
        storage
            .acquire_trigger_lease(BINDING, &b, START.plus_millis(1_901), 1_000)
            .await
            .expect("expired"),
        LeaseOutcome::Held(lease("b", 2))
    );
    assert!(matches!(
        storage
            .renew_trigger_lease(BINDING, &lease("a", 1), START.plus_millis(2_000))
            .await
            .expect("stale renew"),
        LeaseOutcome::Refused(Refusal::StaleLease { .. })
    ));
    storage
        .release_trigger_lease(BINDING, &lease("b", 2), START.plus_millis(2_000))
        .await
        .expect("release");
    assert_eq!(
        storage
            .acquire_trigger_lease(BINDING, &a, START.plus_millis(2_001), 1_000)
            .await
            .expect("released"),
        LeaseOutcome::Held(lease("a", 3))
    );
    let state = storage
        .trigger_lease(BINDING)
        .await
        .expect("lease")
        .expect("stored");
    assert_eq!(state.token(), lease("a", 3));
}

async fn admission_and_cursor_move_together(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    storage
        .acquire_trigger_lease(BINDING, &OwnerId::new("a"), START, 1_000)
        .await
        .expect("acquire");
    let owned = |cursor| TriggerAdvance {
        cursor,
        lease: Some(lease("a", 1)),
    };
    assert!(matches!(
        admit_with(storage, "r1", "trigger/nightly#cron/1", owned(cursor(1, 1))).await,
        AdmitOutcome::Admitted(_)
    ));
    assert_eq!(stored_cursor(storage).await, Some(cursor(1, 1)));

    // A stale revision refuses the admission and stores nothing.
    assert!(matches!(
        admit_with(storage, "r2", "trigger/nightly#cron/2", owned(cursor(2, 1))).await,
        AdmitOutcome::Refused(Refusal::Conflict(_))
    ));
    assert!(
        storage
            .run(&RunId::new("r2"))
            .await
            .expect("read")
            .is_none()
    );
    assert_eq!(stored_cursor(storage).await, Some(cursor(1, 1)));

    // Re-admitting an admitted event returns its run and still advances the cursor.
    match admit_with(storage, "r3", "trigger/nightly#cron/1", owned(cursor(1, 2))).await {
        AdmitOutcome::Existing(run) => assert_eq!(run.id, RunId::new("r1")),
        other => panic!("expected the existing run: {other:?}"),
    }
    assert_eq!(stored_cursor(storage).await, Some(cursor(1, 2)));

    // A writer whose binding lease was taken over is fenced off.
    storage
        .acquire_trigger_lease(BINDING, &OwnerId::new("b"), START.plus_millis(5_000), 1_000)
        .await
        .expect("takeover");
    assert!(matches!(
        admit_with(storage, "r4", "trigger/nightly#cron/4", owned(cursor(4, 3))).await,
        AdmitOutcome::Refused(Refusal::StaleLease { .. })
    ));
    assert!(
        storage
            .run(&RunId::new("r4"))
            .await
            .expect("read")
            .is_none()
    );
    assert!(matches!(
        storage
            .advance_trigger_cursor(owned(cursor(4, 3)))
            .await
            .expect("advance"),
        AdvanceOutcome::Refused(Refusal::StaleLease { .. })
    ));

    // Writers without a lease are fenced by the revision alone.
    assert_eq!(
        storage
            .advance_trigger_cursor(TriggerAdvance {
                cursor: cursor(5, 3),
                lease: None,
            })
            .await
            .expect("advance"),
        AdvanceOutcome::Advanced
    );
    let stored = stored_cursor(storage).await.expect("cursor");
    assert_eq!(
        (stored.revision, stored.updated_at),
        (3, Timestamp(START.0))
    );
}

both_backends!(
    binding_leases_follow_run_lease_rules,
    admission_and_cursor_move_together,
);

#[tokio::test]
async fn sqlite_upgrades_version_one_stores_in_place() {
    use switchy_database::Database as _;
    use switchy_database::query::FilterableQuery as _;
    use switchy_database::schema::drop_table;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("workflows.db");
    let store = crate::storage::SqliteStorage::open(&path)
        .await
        .expect("create");
    store
        .advance_trigger_cursor(TriggerAdvance {
            cursor: cursor(1, 1),
            lease: None,
        })
        .await
        .expect("cursor");
    drop(store);
    let options = switchy_database_connection::SqliteOpenOptions {
        access: switchy_database_connection::SqliteAccess::ReadWrite,
        allow_uri: false,
        busy_timeout: std::time::Duration::from_secs(5),
        foreign_keys: true,
        connections: std::num::NonZeroUsize::MIN,
    };
    let db = switchy_database_connection::open_sqlite_rusqlite(&path, &options).expect("open");
    drop_table("wf_trigger_leases")
        .execute(&db)
        .await
        .expect("drop the version 2 table");
    drop_table("wf_run_outputs")
        .execute(&db)
        .await
        .expect("drop the version 3 table");
    for index in ["wf_runs_created", "wf_runs_status_created"] {
        switchy_database::schema::drop_index(index, "wf_runs")
            .execute(&db)
            .await
            .expect("drop a version 3 index");
    }
    db.update("wf_meta")
        .value("version", 1)
        .where_eq("id", 1)
        .execute(&db)
        .await
        .expect("downgrade version");
    drop(db);

    let upgraded = crate::storage::SqliteStorage::open(&path)
        .await
        .expect("upgrade");
    assert_eq!(
        upgraded
            .trigger_cursor(BINDING)
            .await
            .expect("cursor")
            .map(|cursor| cursor.revision),
        Some(1)
    );
    assert_eq!(
        upgraded
            .acquire_trigger_lease(BINDING, &OwnerId::new("a"), START, 1_000)
            .await
            .expect("lease table exists"),
        LeaseOutcome::Held(lease("a", 1))
    );
}
