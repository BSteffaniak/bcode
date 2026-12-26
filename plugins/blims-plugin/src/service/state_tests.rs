//! The company's state through its operations, on a real database.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use switchy_database::{Database, DatabaseValue};
use switchy_database_connection::SqliteAccess;

use super::{Serve, client};
use crate::wire::{Command, CommandContext};
use crate::{
    BlimsCommand, BlimsOperationSummary, BlimsStateError, CommandSubmitRequest, DATABASE_FILE_NAME,
    DEFAULT_STATE_ROOT, create_company_state, submit_command,
};

/// A company in a directory of its own, removed at the end of the test.
struct Office {
    directory: PathBuf,
}

impl Office {
    fn empty() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let directory = std::env::temp_dir().join(format!(
            "bcode-blims-state-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if directory.exists() {
            std::fs::remove_dir_all(&directory).unwrap();
        }
        std::fs::create_dir_all(directory.join(DEFAULT_STATE_ROOT)).unwrap();
        Self { directory }
    }

    fn open() -> Self {
        let office = Self::empty();
        create_company_state(&office.directory).unwrap();
        office
    }

    /// An office with an initiative and its plan, whose tasks are `launch-build` and
    /// `launch-polish`.
    fn with_plan() -> Self {
        let office = Self::open();
        office.command::<client::InitiativeCreateEndpoint, _>(json!({"title": "Launch"}));
        office.command::<client::InitiativeImportPlanEndpoint, _>(plan(
            "first",
            &["Build", "Polish"],
        ));
        office
    }

    /// `body` as a request for this office.
    fn request<T: DeserializeOwned>(&self, mut body: Value) -> T {
        body["working_directory"] = json!(self.directory);
        serde_json::from_value(body).unwrap()
    }

    fn query<E>(&self, body: Value) -> E::Answer
    where
        E: Serve,
        E::Asked: DeserializeOwned,
    {
        E::serve(self.request(body)).unwrap()
    }

    fn command<E, T>(&self, body: Value) -> E::Answer
    where
        E: Serve<Asked = Command<T>>,
        T: DeserializeOwned,
    {
        E::serve(Command::new(self.request(body))).unwrap()
    }

    fn submit(&self, id: &str, command: BlimsCommand) -> Result<(), BlimsStateError> {
        self.submit_expecting(id, command, None)
    }

    fn submit_expecting(
        &self,
        id: &str,
        command: BlimsCommand,
        expected_latest_event_id: Option<i64>,
    ) -> Result<(), BlimsStateError> {
        submit_command(&CommandSubmitRequest {
            working_directory: self.directory.clone(),
            command_id: id.to_string(),
            actor: "ceo".to_string(),
            frontend_id: None,
            session_id: None,
            expected_latest_event_id,
            command,
        })
        .map(|_| ())
    }

    fn operation(&self, id: &str) -> BlimsOperationSummary {
        self.query::<client::OperationListEndpoint>(json!({}))
            .into_iter()
            .find(|operation| operation.id == id)
            .unwrap_or_else(|| panic!("no operation {id}"))
    }

    fn latest_event_id(&self) -> i64 {
        self.query::<client::ProjectionDashboardGetEndpoint>(json!({}))
            .latest_event_id
    }

    /// The database's rows as they are. Opening it as the plugin does would rebuild them first.
    fn rows(&self) -> Tables {
        connected(Some(&self.directory), async |database| {
            tables(database).await
        })
    }
}

impl Drop for Office {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

type Tables = BTreeMap<String, Vec<Vec<(String, DatabaseValue)>>>;

/// Run `work` on the database of the office in `directory`, or on a new one in memory, without
/// preparing it first.
fn connected<T>(directory: Option<&Path>, work: impl AsyncFnOnce(&dyn Database) -> T) -> T {
    let path = directory.map_or_else(
        || PathBuf::from(":memory:"),
        |directory| directory.join(DEFAULT_STATE_ROOT).join(DATABASE_FILE_NAME),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let database = crate::open_database(&path, SqliteAccess::ReadWriteCreate).unwrap();
            work(database.as_ref()).await
        })
}

/// Every table, in an order that does not depend on when its rows were written.
async fn tables(database: &dyn Database) -> Tables {
    let mut tables = Tables::new();
    for table in database.list_tables().await.unwrap() {
        let mut rows = database
            .select(table.as_str())
            .execute(database)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.columns)
            .collect::<Vec<_>>();
        if table == "companies" {
            // When this database was made, which no event tells.
            for row in &mut rows {
                row.retain(|(column, _)| column != "created_at");
            }
        }
        rows.sort_by_key(|row| format!("{row:?}"));
        tables.insert(table, rows);
    }
    tables
}

fn plan(summary: &str, tasks: &[&str]) -> Value {
    let tasks = tasks
        .iter()
        .map(|title| {
            json!({
                "title": title,
                "description": summary,
                "suggested_agent_id": "jules",
                "rationale": "needed",
            })
        })
        .collect::<Vec<_>>();
    json!({"initiative_id": "launch", "plan": {"summary": summary, "tasks": tasks}})
}

fn proposal(task: &str) -> Value {
    json!({"task_id": task, "session_id": "session-1", "worktree_path": "/work", "branch": "work"})
}

fn move_to(room_id: &str) -> BlimsCommand {
    BlimsCommand::MovePlayer {
        room_id: room_id.to_string(),
    }
}

#[test]
fn a_failed_command_changes_only_its_operation() {
    let office = Office::with_plan();
    let world = office.rows()["worlds"].clone();
    let error = office
        .submit("lost", move_to("nowhere"))
        .unwrap_err()
        .to_string();
    let operation = office.operation("op-lost");
    assert_eq!(
        (operation.status, operation.error),
        ("failed".into(), error)
    );
    assert_eq!(office.rows()["worlds"], world);

    // The same command may be submitted again.
    office.submit("lost", move_to("review")).unwrap();
    assert_eq!(office.operation("op-lost").status, "completed");
}

#[test]
fn an_expected_event_id_admits_a_whole_command_or_refuses_it() {
    let office = Office::with_plan();
    let latest = office.latest_event_id();
    office
        .submit_expecting("current", move_to("review"), Some(latest))
        .unwrap();
    let after = office.latest_event_id();
    let refused = office.submit_expecting("stale", move_to("ceo-nook"), Some(latest));
    assert!(matches!(
        refused,
        Err(BlimsStateError::EventConflict { .. })
    ));
    assert_eq!(office.latest_event_id(), after, "a refusal records nothing");

    let register = |expected| {
        client::ProposalRegisterEndpoint::serve(Command {
            request: office.request(proposal("launch-build")),
            context: Some(CommandContext {
                command_id: "register".into(),
                actor: "jules".into(),
                session_id: None,
                expected_latest_event_id: Some(expected),
            }),
        })
    };
    assert!(register(latest).is_err());
    register(after).unwrap();
}

#[test]
fn a_suspended_or_fired_agent_does_not_start_to_work_again() {
    let office = Office::open();
    office.command::<client::AgentSuspendEndpoint, _>(json!({"agent_id": "pip"}));
    office.command::<client::AgentFireEndpoint, _>(json!({"agent_id": "mira"}));
    let agent = |id: &str| office.query::<client::AgentInspectEndpoint>(json!({"agent_id": id}));
    let (pip, mira, jules) = (agent("pip"), agent("mira"), agent("jules"));
    office.command::<client::WorldTickEndpoint, _>(json!({"tick_id": "one"}));
    assert_eq!((agent("pip"), agent("mira")), (pip, mira));
    assert_ne!(agent("jules"), jules);
}

/// Each call has a connection of its own. All of them read before they write.
#[test]
fn calls_that_write_at_once_wait_for_each_other() {
    const CALLERS: usize = 4;
    const CALLS: usize = 15;
    let office = Office::empty();
    let start = Barrier::new(CALLERS);
    std::thread::scope(|scope| {
        for caller in 0..CALLERS {
            let (office, start) = (&office, &start);
            scope.spawn(move || {
                start.wait();
                let created = create_company_state(&office.directory);
                // A caller that failed must not leave the others waiting.
                start.wait();
                created.unwrap();
                for call in 0..CALLS {
                    let id = format!("{caller}-{call}");
                    office.submit(&id, move_to("review")).unwrap();
                    office.query::<client::ProjectionDashboardGetEndpoint>(json!({}));
                }
            });
        }
    });
    let operations = office.query::<client::OperationListEndpoint>(json!({}));
    assert_eq!(operations.len(), CALLERS * CALLS);
    assert!(
        operations
            .iter()
            .all(|operation| operation.status == "completed")
    );
}
