//! Storage contract conformance, run against every backend.

use std::collections::BTreeMap;

use bcode_workflow_models::{
    AdmissionPolicy, CommitAuthor, CommitRecord, DefinitionRef, DocumentId, DocumentRecord,
    DocumentScope, EffectClass, IdempotencyKey, LeaseState, OutputRecord, OwnerId, RunId,
    RunParent, RunRecord, RunStatus, SignalKey, SignalRecord, SignalState, StepKey, TaskId,
    TaskRecord, TaskState, Timestamp, TriggerCursor, Workflow,
};
use serde_json::{Value, json};

use super::support::{Backend, START, Store};
use crate::error::Refusal;
use crate::storage::{
    Admission, AdmitOutcome, AdvanceOutcome, Authority, CommitBatch, CommitOutcome, LeaseOutcome,
    OutputQuery, Precondition, RunCursor, RunOrder, RunQuery, Storage, StorageReader as _,
    TriggerAdvance,
};

pub(super) fn definition() -> (Workflow, DefinitionRef) {
    let workflow = Workflow::new("conf", Vec::new());
    let reference = crate::hash::definition_ref(&workflow).expect("hash");
    (workflow, reference)
}

pub(super) fn task(run: &RunId, id: u64, owner: Option<u64>) -> TaskRecord {
    TaskRecord {
        run_id: run.clone(),
        id: TaskId(id),
        kind: "test.echo".into(),
        version: 1,
        owner: owner.map(TaskId),
        step_key: None,
        partition_key: None,
        definition: None,
        upstream: Vec::new(),
        input: Value::Null,
        state: TaskState::pending(Value::Null),
        memos: BTreeMap::new(),
        effect: EffectClass::Pure,
        effect_open: None,
        retry: None,
        attempt: 0,
        failures: Vec::new(),
        output_schema: None,
        timeout_ms: None,
        timed_out: false,
        abort_requested: false,
        abort_reason: None,
        aborting: false,
        restarts: 0,
        created_at: START,
        started_at: None,
        ended_at: None,
        revision: 1,
    }
}

pub(super) fn run_record(id: &str, owner: &str, parent: Option<(&RunId, &RunId)>) -> RunRecord {
    let id = RunId::from(id);
    RunRecord {
        definition: definition().1,
        status: RunStatus::Active,
        root_task: TaskId(1),
        parent: parent.map(|(run, _)| RunParent {
            run_id: run.clone(),
            task_id: TaskId(1),
        }),
        root_run: parent.map_or_else(|| id.clone(), |(_, root)| root.clone()),
        depth: u32::from(parent.is_some()),
        policy: AdmissionPolicy::default(),
        idempotency_key: None,
        session: None,
        working_directory: None,
        pre_approved_tools: Vec::new(),
        launch_context: None,
        lease: Some(LeaseState {
            owner: OwnerId::from(owner),
            epoch: 1,
            heartbeat_at: START,
            ttl_ms: 1_000,
            released: false,
        }),
        head_seq: 0,
        created_at: START,
        ended_at: None,
        id,
    }
}

pub(super) async fn admit(
    storage: &dyn Storage,
    run: RunRecord,
    max_descendants: Option<u64>,
) -> AdmitOutcome {
    let root = task(&run.id, 1, None);
    storage
        .admit(Admission {
            run,
            workflow: Some(definition().0),
            root_task: root,
            max_descendants,
            trigger: None,
        })
        .await
        .expect("admit")
}

pub(super) fn lease(owner: &str, epoch: u64) -> crate::models::Lease {
    crate::models::Lease {
        owner: OwnerId::from(owner),
        epoch,
    }
}

fn batch(run: &RunId, authority: Authority, records: Vec<CommitRecord>) -> CommitBatch {
    CommitBatch {
        run_id: run.clone(),
        authority,
        preconditions: Vec::new(),
        records,
        deliveries: Vec::new(),
        at: START,
    }
}

async fn admission_pins_definitions_and_is_idempotent(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let mut run = run_record("r1", "a", None);
    run.idempotency_key = Some(IdempotencyKey::new("key"));
    assert!(matches!(
        admit(storage, run.clone(), None).await,
        AdmitOutcome::Admitted(_)
    ));
    let mut again = run_record("r2", "a", None);
    again.idempotency_key = Some(IdempotencyKey::new("key"));
    match admit(storage, again, None).await {
        AdmitOutcome::Existing(existing) => assert_eq!(existing.id, run.id),
        other => panic!("expected the existing run: {other:?}"),
    }
    assert!(
        storage
            .run(&RunId::from("r2"))
            .await
            .expect("read")
            .is_none()
    );
    let (workflow, reference) = definition();
    assert_eq!(
        storage.definition(&reference).await.expect("def"),
        Some(workflow)
    );
    assert_eq!(
        storage.latest_definition("conf").await.expect("latest"),
        Some(reference)
    );
    let stored = storage.run(&run.id).await.expect("read").expect("run");
    assert_eq!(stored.head_seq, 1);
    let commits = storage.commits(&run.id, 0, 10).await.expect("commits");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].author, CommitAuthor::Admission);
    assert_eq!(
        storage
            .submission(&IdempotencyKey::new("key"))
            .await
            .expect("submission"),
        Some(run.id)
    );
}

async fn stale_leases_and_conflicts_store_nothing(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let mut root = task(&run.id, 1, None);
    root.revision = 2;
    root.state = TaskState::Running {
        checkpoint: Value::Null,
        wake: None,
    };
    let stale = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 7)),
            vec![CommitRecord::Task(root.clone())],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        stale,
        CommitOutcome::Refused(Refusal::StaleLease { .. })
    ));
    let mut conflicting = task(&run.id, 2, Some(1));
    conflicting.revision = 5;
    let partial = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![
                CommitRecord::Task(root.clone()),
                CommitRecord::Task(conflicting),
            ],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        partial,
        CommitOutcome::Refused(Refusal::Conflict(_))
    ));
    let stored = storage
        .task(&run.id, TaskId(1))
        .await
        .expect("read")
        .expect("root");
    assert_eq!(stored.revision, 1, "a refused batch writes nothing");
    assert_eq!(
        storage
            .run(&run.id)
            .await
            .expect("run")
            .expect("run")
            .head_seq,
        1
    );
    let ok = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![
                CommitRecord::Task(root),
                CommitRecord::Task(task(&run.id, 2, Some(1))),
            ],
        ))
        .await
        .expect("commit");
    assert_eq!(ok, CommitOutcome::Stored { seq: 2 });
    let children = storage
        .children(&run.id, TaskId(1))
        .await
        .expect("children");
    assert_eq!(children.len(), 1);
}

async fn terminal_tasks_never_change(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let mut child = task(&run.id, 2, Some(1));
    child.state = TaskState::Terminal {
        outcome: bcode_workflow_models::TaskOutcome::Completed { result: json!(1) },
    };
    storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::Task(child.clone())],
        ))
        .await
        .expect("commit");
    child.revision = 2;
    child.state = TaskState::pending(Value::Null);
    let reopened = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::Task(child)],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        reopened,
        CommitOutcome::Refused(Refusal::Conflict(_))
    ));
}

async fn external_writers_may_only_append_inputs(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let denied = storage
        .commit(batch(
            &run.id,
            Authority::External,
            vec![CommitRecord::Task(task(&run.id, 2, Some(1)))],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        denied,
        CommitOutcome::Refused(Refusal::NotPermitted(_))
    ));
    let signal = SignalRecord {
        run_id: run.id.clone(),
        task_id: TaskId(1),
        key: SignalKey::new("s", "k"),
        value: Some(json!(1)),
        state: SignalState::Delivered,
        at: START,
        revision: 1,
    };
    let mut delivery = batch(
        &run.id,
        Authority::External,
        vec![CommitRecord::Signal(signal.clone())],
    );
    delivery
        .preconditions
        .push(Precondition::TaskLive(TaskId(9)));
    let missing = storage.commit(delivery.clone()).await.expect("commit");
    assert_eq!(
        missing,
        CommitOutcome::Refused(Refusal::TaskNotFound(TaskId(9)))
    );
    delivery.preconditions = vec![Precondition::TaskLive(TaskId(1))];
    assert!(matches!(
        storage.commit(delivery.clone()).await.expect("commit"),
        CommitOutcome::Stored { .. }
    ));
    assert_eq!(
        storage.commit(delivery).await.expect("commit"),
        CommitOutcome::Refused(Refusal::SignalExists(SignalState::Delivered))
    );
    let lease_record = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::LeaseReleased {
                owner: OwnerId::from("a"),
                epoch: 1,
            }],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        lease_record,
        CommitOutcome::Refused(Refusal::NotPermitted(_))
    ));
    assert_eq!(
        storage.signals(&run.id, TaskId(1)).await.expect("signals"),
        vec![signal]
    );
}

async fn leases_fence_acquire_expire_and_release(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let b = OwnerId::from("b");
    let busy = storage
        .acquire_lease(&run.id, &b, START.plus_millis(999), 1_000)
        .await
        .expect("acquire");
    assert!(matches!(
        busy,
        LeaseOutcome::Refused(Refusal::LeaseBusy { .. })
    ));
    assert!(matches!(
        storage
            .renew_lease(&run.id, &lease("a", 1), START.plus_millis(500))
            .await
            .expect("renew"),
        LeaseOutcome::Held(_)
    ));
    let still_busy = storage
        .acquire_lease(&run.id, &b, START.plus_millis(1_200), 1_000)
        .await
        .expect("acquire");
    assert!(matches!(
        still_busy,
        LeaseOutcome::Refused(Refusal::LeaseBusy { .. })
    ));
    let taken = storage
        .acquire_lease(&run.id, &b, START.plus_millis(1_500), 1_000)
        .await
        .expect("acquire");
    assert_eq!(taken, LeaseOutcome::Held(lease("b", 2)));
    let stale = storage
        .renew_lease(&run.id, &lease("a", 1), START.plus_millis(1_600))
        .await
        .expect("renew");
    assert!(matches!(
        stale,
        LeaseOutcome::Refused(Refusal::StaleLease { .. })
    ));
    let commit = storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::SessionDetached],
        ))
        .await
        .expect("commit");
    assert!(matches!(
        commit,
        CommitOutcome::Refused(Refusal::StaleLease { .. })
    ));
    assert!(matches!(
        storage
            .release_lease(&run.id, &lease("b", 2), START.plus_millis(1_700))
            .await
            .expect("release"),
        LeaseOutcome::Held(_)
    ));
    let released = storage
        .acquire_lease(&run.id, &OwnerId::new("c"), START.plus_millis(1_701), 1_000)
        .await
        .expect("acquire");
    assert_eq!(released, LeaseOutcome::Held(lease("c", 3)));
    let same_owner = storage
        .acquire_lease(
            &run.id,
            &OwnerId::from("c"),
            START.plus_millis(1_702),
            1_000,
        )
        .await
        .expect("acquire");
    assert_eq!(
        same_owner,
        LeaseOutcome::Held(lease("c", 4)),
        "a restarted owner fences its old self"
    );
    assert_lease_epochs(
        storage,
        &run.id,
        &[
            ("acquired", 1),
            ("acquired", 2),
            ("released", 2),
            ("acquired", 3),
            ("acquired", 4),
        ],
    )
    .await;
}

/// Asserts the lease acquisitions and releases a run's commit history records, in order.
async fn assert_lease_epochs(storage: &dyn Storage, run: &RunId, expected: &[(&str, u64)]) {
    let kinds: Vec<_> = storage
        .commits(run, 0, 100)
        .await
        .expect("commits")
        .into_iter()
        .flat_map(|commit| commit.records)
        .filter_map(|record| match record {
            CommitRecord::LeaseAcquired { epoch, .. } => Some(("acquired", epoch)),
            CommitRecord::LeaseReleased { epoch, .. } => Some(("released", epoch)),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, expected);
}

async fn deliveries_reach_other_runs_atomically(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let parent = run_record("parent", "a", None);
    admit(storage, parent.clone(), None).await;
    let child = run_record("child", "a", Some((&parent.id, &parent.id)));
    assert!(matches!(
        admit(storage, child.clone(), Some(1)).await,
        AdmitOutcome::Admitted(_)
    ));
    let second = run_record("child2", "a", Some((&parent.id, &parent.id)));
    assert!(matches!(
        admit(storage, second, Some(1)).await,
        AdmitOutcome::Refused(Refusal::LimitExceeded(_))
    ));
    let delivery = SignalRecord {
        run_id: parent.id.clone(),
        task_id: TaskId(1),
        key: SignalKey::new("bcode.call.done", "child"),
        value: Some(json!("done")),
        state: SignalState::Delivered,
        at: START,
        revision: 1,
    };
    let mut ending = batch(
        &child.id,
        Authority::Lease(lease("a", 1)),
        vec![CommitRecord::RunStatus {
            status: RunStatus::Completed,
        }],
    );
    ending.deliveries.push(delivery.clone());
    ending.deliveries.push(SignalRecord {
        task_id: TaskId(42),
        ..delivery.clone()
    });
    assert!(matches!(
        storage.commit(ending).await.expect("commit"),
        CommitOutcome::Stored { .. }
    ));
    let ended = storage.run(&child.id).await.expect("run").expect("run");
    assert_eq!(ended.status, RunStatus::Completed);
    assert_eq!(ended.ended_at, Some(START));
    assert_eq!(
        storage
            .signal(&parent.id, TaskId(1), &delivery.key)
            .await
            .expect("signal"),
        Some(delivery)
    );
    let parent_commits = storage.commits(&parent.id, 1, 10).await.expect("commits");
    assert_eq!(
        parent_commits.len(),
        1,
        "the delivery to a missing task was dropped"
    );
    assert_eq!(parent_commits[0].author, CommitAuthor::External);
    let after_end = storage
        .commit(batch(
            &child.id,
            Authority::External,
            vec![CommitRecord::AbortRequested {
                task: None,
                reason: None,
            }],
        ))
        .await
        .expect("commit");
    assert_eq!(after_end, CommitOutcome::Refused(Refusal::RunEnded));
    let detach = storage
        .commit(batch(
            &child.id,
            Authority::External,
            vec![CommitRecord::SessionDetached],
        ))
        .await
        .expect("commit");
    assert!(
        matches!(detach, CommitOutcome::Stored { .. }),
        "detaching works after the run ended"
    );
}

async fn projections_documents_and_outputs(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let document = DocumentRecord {
        run_id: run.id.clone(),
        id: DocumentId::from("plan/1"),
        scope: DocumentScope::Task { task: TaskId(1) },
        kind: "bcode.plan".into(),
        version: 1,
        value: json!({ "steps": [] }),
        retired: false,
        revision: 1,
    };
    let output = |hash: &str, partition: Option<&str>| OutputRecord {
        definition: run.definition.clone(),
        step_key: StepKey::from("s"),
        partition_key: partition.map(crate::models::PartitionKey::from),
        content_hash: hash.into(),
        code_version: None,
        upstream: Vec::new(),
        run_id: run.id.clone(),
        task_id: TaskId(1),
        value: json!(hash),
        at: START,
    };
    let records = vec![
        CommitRecord::Document(document.clone()),
        CommitRecord::Output(output("h1", None)),
        CommitRecord::Output(output("h2", None)),
        CommitRecord::Output(output("p1", Some("2026-01"))),
    ];
    assert!(matches!(
        storage
            .commit(batch(&run.id, Authority::Lease(lease("a", 1)), records))
            .await
            .expect("commit"),
        CommitOutcome::Stored { seq: 2 }
    ));
    assert_eq!(
        storage.documents(&run.id).await.expect("docs"),
        vec![document.clone()]
    );
    let outputs = storage
        .outputs(&OutputQuery {
            definition: "conf".into(),
            ..OutputQuery::default()
        })
        .await
        .expect("outputs");
    let hashes: Vec<&str> = outputs
        .iter()
        .map(|output| output.content_hash.as_str())
        .collect();
    assert_eq!(
        hashes,
        ["h2", "p1"],
        "the latest output per step and partition"
    );
    let partition = storage
        .outputs(&OutputQuery {
            definition: "conf".into(),
            step_key: Some(StepKey::from("s")),
            partition_key: Some(crate::models::PartitionKey::from("2026-01")),
        })
        .await
        .expect("outputs");
    assert_eq!(partition.len(), 1);
    let retired = DocumentRecord {
        retired: true,
        revision: 2,
        ..document.clone()
    };
    storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::Document(retired)],
        ))
        .await
        .expect("retire");
    let rewrite = DocumentRecord {
        revision: 3,
        ..document
    };
    assert!(matches!(
        storage
            .commit(batch(
                &run.id,
                Authority::Lease(lease("a", 1)),
                vec![CommitRecord::Document(rewrite)]
            ))
            .await
            .expect("commit"),
        CommitOutcome::Refused(Refusal::Conflict(_))
    ));
}

async fn run_outputs_stay_with_their_run(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let output = |hash: &str, partition: Option<&str>| OutputRecord {
        definition: run.definition.clone(),
        step_key: StepKey::from("s"),
        partition_key: partition.map(crate::models::PartitionKey::from),
        content_hash: hash.into(),
        code_version: None,
        upstream: Vec::new(),
        run_id: run.id.clone(),
        task_id: TaskId(1),
        value: json!(hash),
        at: START,
    };
    storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![
                CommitRecord::Output(output("h1", None)),
                CommitRecord::Output(output("p1", Some("2026-01"))),
            ],
        ))
        .await
        .expect("commit");
    let second = run_record("r2", "a", None);
    admit(storage, second.clone(), None).await;
    let newer = OutputRecord {
        run_id: second.id.clone(),
        ..output("h3", None)
    };
    storage
        .commit(batch(
            &second.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::Output(newer)],
        ))
        .await
        .expect("commit");
    let by_run = |outputs: Vec<OutputRecord>| -> Vec<String> {
        outputs
            .into_iter()
            .map(|output| output.content_hash)
            .collect()
    };
    assert_eq!(
        by_run(storage.run_outputs(&run.id).await.expect("run outputs")),
        ["p1"],
        "a run keeps its task's last output even after another run supersedes the step"
    );
    assert_eq!(
        by_run(storage.run_outputs(&second.id).await.expect("run outputs")),
        ["h3"]
    );
}

async fn cursors_run_pages_and_snapshots(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    let run = run_record("r1", "a", None);
    admit(storage, run.clone(), None).await;
    let cursor = TriggerCursor {
        binding: "nightly#cron".into(),
        cursor: json!({ "tick": 3 }),
        updated_at: Timestamp(5),
        revision: 1,
        last_event: None,
    };
    let advance = |cursor: TriggerCursor| TriggerAdvance {
        cursor,
        lease: None,
    };
    assert_eq!(
        storage
            .advance_trigger_cursor(advance(cursor.clone()))
            .await
            .expect("cursor"),
        AdvanceOutcome::Advanced
    );
    assert!(matches!(
        storage
            .advance_trigger_cursor(advance(TriggerCursor {
                cursor: json!({ "tick": 9 }),
                ..cursor.clone()
            }))
            .await
            .expect("cursor"),
        AdvanceOutcome::Refused(Refusal::Conflict(_))
    ));
    storage
        .advance_trigger_cursor(advance(TriggerCursor {
            cursor: json!({ "tick": 4 }),
            revision: 2,
            ..cursor.clone()
        }))
        .await
        .expect("cursor");
    assert_eq!(
        storage
            .trigger_cursor("nightly#cron")
            .await
            .expect("cursor")
            .map(|cursor| cursor.cursor),
        Some(json!({ "tick": 4 }))
    );
    for index in 0..3 {
        admit(storage, run_record(&format!("z{index}"), "a", None), None).await;
    }
    let page = storage
        .runs(&RunQuery {
            status: Some(RunStatus::Active),
            after: Some(RunId::from("r1")),
            limit: 2,
            ..RunQuery::default()
        })
        .await
        .expect("runs");
    let ids: Vec<&str> = page.iter().map(|run| run.id.as_str()).collect();
    assert_eq!(ids, ["z0", "z1"]);
    let snapshot = storage
        .snapshot(&run.id)
        .await
        .expect("snapshot")
        .expect("snapshot");
    assert_eq!(snapshot.run.head_seq, 1);
    assert_eq!(snapshot.tasks.len(), 1);
}

async fn runs_list_newest_first_in_pages(backend: Backend) {
    let store = Store::new(backend).await;
    let storage = &*store.storage;
    for id in ["r1", "z0", "z1", "z2"] {
        admit(storage, run_record(id, "a", None), None).await;
    }
    for (index, created) in [(0, 30), (1, 10), (2, 20), (3, 20)] {
        admit(
            storage,
            RunRecord {
                created_at: Timestamp(created),
                ..run_record(&format!("t{index}"), "a", None)
            },
            None,
        )
        .await;
    }
    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = storage
            .runs(&RunQuery {
                order: RunOrder::NewestFirst,
                before: before.clone(),
                limit: 2,
                ..RunQuery::default()
            })
            .await
            .expect("runs");
        seen.extend(page.iter().map(|run| run.id.clone()));
        match page.last() {
            Some(last) if page.len() == 2 => before = Some(RunCursor::after_run(last)),
            _ => break,
        }
    }
    assert_eq!(
        seen,
        ["z2", "z1", "z0", "r1", "t0", "t3", "t2", "t1"].map(RunId::from),
        "newest first, ties by descending identity, each run once across pages"
    );
}

both_backends!(
    admission_pins_definitions_and_is_idempotent,
    stale_leases_and_conflicts_store_nothing,
    terminal_tasks_never_change,
    external_writers_may_only_append_inputs,
    leases_fence_acquire_expire_and_release,
    deliveries_reach_other_runs_atomically,
    projections_documents_and_outputs,
    run_outputs_stay_with_their_run,
    cursors_run_pages_and_snapshots,
    runs_list_newest_first_in_pages,
);

#[tokio::test]
async fn sqlite_rejects_unknown_schema_versions() {
    use switchy_database::Database as _;
    use switchy_database::query::FilterableQuery as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("workflows.db");
    drop(
        crate::storage::SqliteStorage::open(&path)
            .await
            .expect("create"),
    );
    drop(
        crate::storage::SqliteStorage::open(&path)
            .await
            .expect("the current version reopens"),
    );
    let options = switchy_database_connection::SqliteOpenOptions {
        access: switchy_database_connection::SqliteAccess::ReadWrite,
        allow_uri: false,
        busy_timeout: std::time::Duration::from_secs(5),
        foreign_keys: true,
        connections: std::num::NonZeroUsize::MIN,
    };
    let db = switchy_database_connection::open_sqlite_rusqlite(&path, &options).expect("open");
    db.update("wf_meta")
        .value("version", 99)
        .where_eq("id", 1)
        .execute(&db)
        .await
        .expect("bump version");
    drop(db);
    let future = crate::storage::SqliteStorage::open(&path).await;
    assert!(matches!(
        future,
        Err(crate::StorageError::UnsupportedSchema(99))
    ));
}

#[tokio::test]
async fn sqlite_upgrades_version_two_with_its_latest_outputs() {
    use switchy_database::Database as _;
    use switchy_database::query::FilterableQuery as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("workflows.db");
    let storage = crate::storage::SqliteStorage::open(&path)
        .await
        .expect("create");
    let run = run_record("r1", "a", None);
    admit(&storage, run.clone(), None).await;
    let output = OutputRecord {
        definition: run.definition.clone(),
        step_key: StepKey::from("s"),
        partition_key: None,
        content_hash: "h1".into(),
        code_version: None,
        upstream: Vec::new(),
        run_id: run.id.clone(),
        task_id: TaskId(1),
        value: json!(1),
        at: START,
    };
    storage
        .commit(batch(
            &run.id,
            Authority::Lease(lease("a", 1)),
            vec![CommitRecord::Output(output.clone())],
        ))
        .await
        .expect("commit");
    drop(storage);
    let options = switchy_database_connection::SqliteOpenOptions {
        access: switchy_database_connection::SqliteAccess::ReadWrite,
        allow_uri: false,
        busy_timeout: std::time::Duration::from_secs(5),
        foreign_keys: true,
        connections: std::num::NonZeroUsize::MIN,
    };
    let db = switchy_database_connection::open_sqlite_rusqlite(&path, &options).expect("open");
    for index in ["wf_runs_created", "wf_runs_status_created"] {
        switchy_database::schema::drop_index(index, "wf_runs")
            .execute(&db)
            .await
            .expect("drop index");
    }
    switchy_database::schema::drop_table("wf_run_outputs")
        .execute(&db)
        .await
        .expect("drop table");
    db.update("wf_meta")
        .value("version", 2)
        .where_eq("id", 1)
        .execute(&db)
        .await
        .expect("downgrade version");
    drop(db);
    let storage = crate::storage::SqliteStorage::open(&path)
        .await
        .expect("upgrade");
    assert_eq!(
        storage.run_outputs(&run.id).await.expect("run outputs"),
        vec![output]
    );
}
