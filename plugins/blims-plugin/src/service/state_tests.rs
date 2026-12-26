//! The company's state through its operations, on a real database: what they record is what a
//! rebuild from the event log gives, and databases that older versions left behind recover.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use switchy_database::query::{FilterableQuery as _, where_eq};
use switchy_database::schema::{create_trigger, drop_table};
use switchy_database::{Database, DatabaseValue};
use switchy_database_connection::SqliteAccess;

use super::{COMMANDS, QUERIES, Serve, client};
use crate::wire::{Command, CommandContext};
use crate::{
    BlimsCommand, BlimsEventPayload, BlimsOperationSummary, BlimsStateError, CommandSubmitRequest,
    DATABASE_FILE_NAME, DEFAULT_STATE_ROOT, EventContext, PROJECTIONS, Projected as _,
    ProjectionStamp, append_event, create_company_state, create_core_tables, initialize_schema,
    insert_event, seed_core_rows, submit_command, with_database,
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

    /// Record events directly, as older versions left them.
    fn record(&self, payloads: Vec<(&'static str, BlimsEventPayload)>) {
        with_database(&self.directory, move |database| {
            Box::pin(async move {
                let context = EventContext::of_operation("test");
                for (kind, payload) in payloads {
                    append_event(database, &context, kind, kind.to_string(), &payload).await?;
                }
                Ok(())
            })
        })
        .unwrap();
    }

    /// Leave the database as a version without a stamp does.
    fn forget_stamp(&self) {
        connected(Some(&self.directory), async |database| {
            drop_table(ProjectionStamp::TABLE)
                .execute(database)
                .await
                .unwrap();
        });
    }

    /// Change one text in the row `id` of `table`, behind the plugin's back.
    fn alter(&self, table: &str, id: &str, column: &str, value: &str) {
        connected(Some(&self.directory), async |database| {
            let altered = database
                .update(table)
                .value(column, value)
                .filter(Box::new(where_eq("id", id)))
                .execute(database)
                .await
                .unwrap();
            assert_eq!(altered.len(), 1);
        });
    }

    /// Submit a command without running it, for a worker to claim.
    fn queue(&self, command_id: &str, kind: &str) {
        self.record(vec![submitted(command_id, kind)]);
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

    /// The database's rows as they are. Opening it as the plugin does may rebuild them first.
    fn rows(&self) -> Tables {
        connected(Some(&self.directory), async |database| {
            tables(database).await
        })
    }

    /// Fail unless the rows are what the event log alone gives.
    fn assert_rebuilds(&self, after: &str) {
        let kept = self.rows();
        // The leases of workers go with the log: they tell a claimed operation from a stuck one.
        let copied = ["events", "operation_leases"].map(|table| (table, kept[table].clone()));
        let rows = connected(None, async |database| {
            create_core_tables(database).await.unwrap();
            for (table, rows) in &copied {
                for row in rows {
                    let mut insert = database.insert(table);
                    for (column, value) in row {
                        insert = insert.value(column, value.clone());
                    }
                    insert.execute(database).await.unwrap();
                }
            }
            initialize_schema(database).await.unwrap();
            tables(database).await
        });
        // Turso adds tables of its own to a database, which the new one does not have.
        for (table, rows) in rows {
            // Workers' coordination, which no event tells, and the schema's own record.
            if matches!(
                table.as_str(),
                "operation_leases" | "operation_attempts" | "blims_schema_version"
            ) {
                continue;
            }
            assert_eq!(kept[&table], rows, "`{table}` after {after}");
        }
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

fn submitted(command_id: &str, kind: &str) -> (&'static str, BlimsEventPayload) {
    (
        "command.submitted",
        BlimsEventPayload::CommandSubmitted {
            command_id: command_id.to_string(),
            actor: "ceo".to_string(),
            frontend_id: None,
            kind: kind.to_string(),
            priority: "background".to_string(),
        },
    )
}

fn move_to(room_id: &str) -> BlimsCommand {
    BlimsCommand::MovePlayer {
        room_id: room_id.to_string(),
    }
}

/// Run an example of a command. The office has a plan, a proposal and an artifact.
#[allow(clippy::too_many_lines)]
fn run_command(office: &Office, operation: &str) {
    let workspace = json!({});
    let agent = json!({"agent_id": "pip"});
    let initiative = json!({"initiative_id": "launch"});
    let artifact = json!({"artifact_id": "doc-notes"});
    let proposed = json!({"proposal_id": "proposal-launch-build"});
    match operation {
        "company-pause" => drop(office.command::<client::CompanyPauseEndpoint, _>(workspace)),
        "company-resume" => drop(office.command::<client::CompanyResumeEndpoint, _>(workspace)),
        "company-shutdown" => {
            drop(office.command::<client::CompanyShutdownEndpoint, _>(workspace));
        }
        "agent-set-permission" => {
            drop(
                office.command::<client::AgentSetPermissionEndpoint, _>(json!({
                    "agent_id": "pip", "bcode_agent_id": "blims-pip", "command": "ask",
                    "read": "allow", "write": "ask", "edit": "deny", "external_directory": "deny",
                })),
            );
        }
        "agent-request-permission" => {
            drop(
                office.command::<client::AgentRequestPermissionEndpoint, _>(json!({
                    "agent_id": "pip", "category": "write", "requested_policy": "allow",
                    "reason": "to write docs",
                })),
            );
        }
        "agent-record-conversation" => {
            drop(
                office.command::<client::AgentRecordConversationEndpoint, _>(json!({
                    "conversation_id": "talk", "agent_id": "pip", "session_id": "session-1",
                    "summary": "hello",
                })),
            );
        }
        "agent-hire" => {
            drop(office.command::<client::AgentHireEndpoint, _>(
                json!({"agent_id": "ada", "name": "Ada", "role": "QA"}),
            ));
        }
        "agent-suspend" => drop(office.command::<client::AgentSuspendEndpoint, _>(agent)),
        "agent-fire" => drop(office.command::<client::AgentFireEndpoint, _>(agent)),
        "agent-move" => {
            drop(office.command::<client::AgentMoveEndpoint, _>(
                json!({"agent_id": "pip", "room_id": "review"}),
            ));
        }
        "agent-update-contract" => {
            drop(
                office.command::<client::AgentUpdateContractEndpoint, _>(json!({
                    "agent_id": "pip", "responsibilities": "docs", "restrictions": "no code",
                    "escalation": "ask Mira",
                })),
            );
        }
        "initiative-create" => {
            drop(office.command::<client::InitiativeCreateEndpoint, _>(
                json!({"title": "Second", "priority": 3}),
            ));
        }
        "initiative-set-guidance" => {
            drop(office.command::<client::InitiativeSetGuidanceEndpoint, _>(
                json!({"initiative_id": "launch", "guidance": "small steps"}),
            ));
        }
        "initiative-pause" => {
            drop(office.command::<client::InitiativePauseEndpoint, _>(initiative));
        }
        "initiative-resume" => {
            drop(office.command::<client::InitiativeResumeEndpoint, _>(initiative));
        }
        "initiative-import-plan" => {
            drop(
                office.command::<client::InitiativeImportPlanEndpoint, _>(plan(
                    "second",
                    &["Build", "Ship"],
                )),
            );
        }
        "guidance-set" => {
            drop(office.command::<client::GuidanceSetEndpoint, _>(json!({"guidance": "Be kind"})));
        }
        "task-record-outcome" => {
            drop(office.command::<client::TaskRecordOutcomeEndpoint, _>(
                json!({"task_id": "launch-polish", "success": false, "summary": "no designs"}),
            ));
        }
        "artifact-create" => {
            drop(office.command::<client::ArtifactCreateEndpoint, _>(json!({
                "initiative_id": "launch", "kind": "doc", "title": "Extra", "payload_json": "{}",
            })));
        }
        "artifact-approve" => drop(office.command::<client::ArtifactApproveEndpoint, _>(artifact)),
        "artifact-reject" => drop(office.command::<client::ArtifactRejectEndpoint, _>(artifact)),
        "artifact-defer" => drop(office.command::<client::ArtifactDeferEndpoint, _>(artifact)),
        "proposal-register" => {
            drop(office.command::<client::ProposalRegisterEndpoint, _>(proposal("launch-polish")));
        }
        "proposal-mark-ready" => {
            drop(office.command::<client::ProposalMarkReadyEndpoint, _>(proposed));
        }
        "proposal-approve" => drop(office.command::<client::ProposalApproveEndpoint, _>(proposed)),
        "proposal-reject" => drop(office.command::<client::ProposalRejectEndpoint, _>(proposed)),
        "proposal-defer" => drop(office.command::<client::ProposalDeferEndpoint, _>(proposed)),
        "proposal-record-patch" => {
            drop(office.command::<client::ProposalRecordPatchEndpoint, _>(
                json!({"proposal_id": "proposal-launch-build", "patch": "diff"}),
            ));
        }
        "world-move-player" => {
            drop(
                office.command::<client::WorldMovePlayerEndpoint, _>(json!({"room_id": "review"})),
            );
        }
        "world-tick" => {
            // An earlier example shut the company down.
            office.command::<client::CompanyResumeEndpoint, _>(workspace);
            drop(office.command::<client::WorldTickEndpoint, _>(json!({"tick_id": "one"})));
        }
        "world-select-template" => {
            drop(office.command::<client::WorldSelectTemplateEndpoint, _>(
                json!({"template_id": "guild-hall"}),
            ));
        }
        other => panic!("the command `{other}` needs an example here"),
    }
}

/// Run an example of an operation without a command context, some of which change state too.
fn run_query(office: &Office, operation: &str) {
    let workspace = json!({});
    let agent = json!({"agent_id": "jules"});
    let initiative = json!({"initiative_id": "launch"});
    let task = json!({"task_id": "launch-build"});
    let worker = json!({"worker_id": "worker"});
    match operation {
        "company-create" => drop(office.query::<client::CompanyCreateEndpoint>(workspace)),
        "company-load" => drop(office.query::<client::CompanyLoadEndpoint>(workspace)),
        "agent-inspect" => drop(office.query::<client::AgentInspectEndpoint>(agent)),
        "agent-get-permission" => drop(office.query::<client::AgentGetPermissionEndpoint>(agent)),
        "agent-talk-prompt" => drop(office.query::<client::AgentTalkPromptEndpoint>(agent)),
        "initiative-list" => drop(office.query::<client::InitiativeListEndpoint>(workspace)),
        "initiative-inspect" => drop(office.query::<client::InitiativeInspectEndpoint>(initiative)),
        "initiative-plan-prompt" => {
            drop(office.query::<client::InitiativePlanPromptEndpoint>(initiative));
        }
        "guidance-list" => drop(office.query::<client::GuidanceListEndpoint>(workspace)),
        "task-list" => drop(office.query::<client::TaskListEndpoint>(workspace)),
        "task-inspect" => drop(office.query::<client::TaskInspectEndpoint>(task)),
        "task-work-prompt" => drop(office.query::<client::TaskWorkPromptEndpoint>(task)),
        "artifact-list" => drop(office.query::<client::ArtifactListEndpoint>(workspace)),
        "artifact-inspect" => {
            drop(
                office
                    .query::<client::ArtifactInspectEndpoint>(json!({"artifact_id": "doc-notes"})),
            );
        }
        "proposal-list" => drop(office.query::<client::ProposalListEndpoint>(workspace)),
        "proposal-inspect" => {
            drop(office.query::<client::ProposalInspectEndpoint>(
                json!({"proposal_id": "proposal-launch-build"}),
            ));
        }
        "world-available-interactions" => {
            drop(office.query::<client::WorldAvailableInteractionsEndpoint>(workspace));
        }
        "event-list" => drop(office.query::<client::EventListEndpoint>(workspace)),
        "event-rebuild-projections" => {
            drop(office.query::<client::EventRebuildProjectionsEndpoint>(workspace));
        }
        "command-submit" => {
            drop(office.query::<client::CommandSubmitEndpoint>(json!({
                "command_id": "submitted", "actor": "ceo", "command": {"type": "refresh_dashboard"},
            })));
        }
        "operation-list" => drop(office.query::<client::OperationListEndpoint>(workspace)),
        "operation-claim-next" => {
            office.queue("claimed", "dashboard.refresh");
            let claimed = office.query::<client::OperationClaimNextEndpoint>(worker);
            assert_eq!(claimed.unwrap().id, "op-claimed");
        }
        "operation-complete" => {
            drop(
                office.query::<client::OperationCompleteEndpoint>(
                    json!({"operation_id": "op-claimed"}),
                ),
            );
        }
        "operation-fail" => {
            office.queue("failing", "dashboard.refresh");
            drop(office.query::<client::OperationClaimNextEndpoint>(worker));
            drop(office.query::<client::OperationFailEndpoint>(
                json!({"operation_id": "op-failing", "error": "worker stopped"}),
            ));
        }
        "operation-run-claimed" => {
            office.queue("task-work-launch-build", "task.work.scheduled");
            drop(office.query::<client::OperationClaimNextEndpoint>(worker));
            drop(office.query::<client::OperationRunClaimedEndpoint>(
                json!({"operation_id": "op-task-work-launch-build"}),
            ));
        }
        "scheduler-tick" => {
            office.queue("agent-planning-jules", "agent.planning.scheduled");
            office.queue("agent-planning-nobody", "agent.planning.scheduled");
            let report = office
                .query::<client::SchedulerTickEndpoint>(json!({"worker_id": "w", "limit": 5}));
            assert_eq!((report.completed.len(), report.failed.len()), (1, 1));
        }
        "projection-dashboard-get" => {
            drop(office.query::<client::ProjectionDashboardGetEndpoint>(workspace));
        }
        "projection-world-get" => {
            drop(office.query::<client::ProjectionWorldGetEndpoint>(workspace));
        }
        "projection-ai-work-get" => {
            drop(office.query::<client::ProjectionAiWorkGetEndpoint>(workspace));
        }
        "projection-activity-get" => {
            drop(office.query::<client::ProjectionActivityGetEndpoint>(workspace));
        }
        "projection-ceo-inbox-get" => {
            drop(office.query::<client::ProjectionCeoInboxGetEndpoint>(workspace));
        }
        other => panic!("the operation `{other}` needs an example here"),
    }
}

/// An example of every command that can be submitted, one after the other. A new variant does not
/// compile until it has its place.
fn next_submission(previous: Option<&BlimsCommand>) -> Option<BlimsCommand> {
    Some(match previous {
        None => BlimsCommand::RefreshDashboard,
        Some(BlimsCommand::RefreshDashboard) => move_to("whiteboard"),
        Some(BlimsCommand::MovePlayer { .. }) => BlimsCommand::TickWorld {
            tick_id: Some("tick".to_string()),
            now_ms: Some(1),
        },
        Some(BlimsCommand::TickWorld { .. }) => BlimsCommand::SelectWorldTemplate {
            template_id: "hacker-garage".to_string(),
        },
        Some(BlimsCommand::SelectWorldTemplate { .. }) => BlimsCommand::SetProposalStatus {
            proposal_id: "proposal-launch-build".to_string(),
            status: "approved".to_string(),
        },
        Some(BlimsCommand::SetProposalStatus { .. }) => BlimsCommand::SetArtifactStatus {
            artifact_id: "doc-notes".to_string(),
            status: "approved".to_string(),
        },
        Some(BlimsCommand::SetArtifactStatus { .. }) => BlimsCommand::OpenAgentConversation {
            agent_id: "mira".to_string(),
            conversation_id: "talk".to_string(),
            session_id: "session-1".to_string(),
            summary: "hello".to_string(),
        },
        Some(BlimsCommand::OpenAgentConversation { .. }) => {
            BlimsCommand::RecordConversationMessage {
                conversation_id: "talk".to_string(),
                agent_id: "mira".to_string(),
                speaker: "ceo".to_string(),
                message: "hi".to_string(),
            }
        }
        Some(BlimsCommand::RecordConversationMessage { .. }) => BlimsCommand::ScheduleCompanyTick {
            tick_id: Some("later".to_string()),
            now_ms: Some(2),
        },
        Some(BlimsCommand::ScheduleCompanyTick { .. }) => BlimsCommand::ScheduleAgentPlanning {
            agent_id: "mira".to_string(),
        },
        Some(BlimsCommand::ScheduleAgentPlanning { .. }) => BlimsCommand::ScheduleTaskWork {
            task_id: "launch-build".to_string(),
        },
        Some(BlimsCommand::ScheduleTaskWork { .. }) => BlimsCommand::OpenDashboardView,
        Some(BlimsCommand::OpenDashboardView) => BlimsCommand::CloseDashboardView,
        Some(BlimsCommand::CloseDashboardView) => return None,
    })
}

/// An office where every example finds what it works on.
fn furnished_office() -> Office {
    let office = Office::with_plan();
    office.command::<client::ProposalRegisterEndpoint, _>(proposal("launch-build"));
    office.command::<client::ArtifactCreateEndpoint, _>(json!({
        "initiative_id": "launch", "kind": "doc", "title": "Notes", "payload_json": "{}",
    }));
    office.assert_rebuilds("setting up");
    office
}

#[test]
fn every_command_records_all_that_it_changes() {
    let office = furnished_office();
    for operation in COMMANDS {
        let before = office.latest_event_id();
        run_command(&office, operation.as_str());
        office.assert_rebuilds(operation.as_str());
        assert!(office.latest_event_id() > before, "{}", operation.as_str());
    }
}

#[test]
fn every_other_operation_records_all_that_it_changes() {
    let office = furnished_office();
    for operation in QUERIES {
        run_query(&office, operation.as_str());
        office.assert_rebuilds(operation.as_str());
    }
    // The operations that are served outside the two lists.
    office.query::<client::CompanyStatusEndpoint>(json!({}));
    office.query::<client::AgentListEndpoint>(json!({}));
    office.query::<client::WorldSnapshotEndpoint>(json!({}));
    office.query::<client::ReportDepartmentEndpoint>(json!({"department_id": "engineering"}));
    office.query::<client::ReportAgentEndpoint>(json!({"agent_id": "jules"}));
    office.assert_rebuilds("the reads");
    office.command::<client::ReportMorningEndpoint, _>(json!({}));
    office.assert_rebuilds("report-morning");
}

#[test]
fn every_submitted_command_records_all_that_it_changes() {
    let office = furnished_office();
    let mut previous = None;
    while let Some(command) = next_submission(previous.as_ref()) {
        let kind = command.operation_kind();
        office.submit(kind, command.clone()).unwrap();
        office.assert_rebuilds(kind);
        assert_eq!(office.operation(&format!("op-{kind}")).status, "completed");
        previous = Some(command);
    }
}

#[test]
fn a_task_goes_from_its_plan_through_review_to_its_outcome() {
    let office = Office::with_plan();
    let task = || office.query::<client::TaskInspectEndpoint>(json!({"task_id": "launch-build"}));
    let inbox = || {
        office
            .query::<client::ProjectionCeoInboxGetEndpoint>(json!({}))
            .into_iter()
            .any(|item| item.id == "proposal-launch-build")
    };
    let proposed = || json!({"proposal_id": "proposal-launch-build"});
    assert_eq!(task().status, "proposed");

    office
        .submit(
            "work",
            BlimsCommand::ScheduleTaskWork {
                task_id: "launch-build".to_string(),
            },
        )
        .unwrap();
    office.command::<client::ProposalRegisterEndpoint, _>(proposal("launch-build"));
    office.command::<client::ProposalRecordPatchEndpoint, _>(
        json!({"proposal_id": "proposal-launch-build", "patch": "diff"}),
    );
    office.command::<client::ProposalMarkReadyEndpoint, _>(proposed());
    assert!(inbox(), "a proposal ready for review waits for the CEO");
    office.command::<client::ProposalApproveEndpoint, _>(proposed());
    assert!(!inbox(), "an approved proposal waits no longer");

    let outcome = |success: bool, summary: &str| {
        office.command::<client::TaskRecordOutcomeEndpoint, _>(
            json!({"task_id": "launch-build", "success": success, "summary": summary}),
        )
    };
    outcome(false, "tests fail");
    assert_eq!(
        (task().status.as_str(), task().blocker.as_str()),
        ("blocked", "tests fail")
    );
    let stats = outcome(true, "shipped");
    assert_eq!(
        (task().status.as_str(), task().blocker.as_str()),
        ("completed", "")
    );
    let report = office.command::<client::ReportMorningEndpoint, _>(json!({}));
    assert!(
        report
            .bullets
            .contains(&"Completed work items: 1".to_string())
    );

    office.assert_rebuilds("the outcome");
    let before = office.rows();
    create_company_state(&office.directory).unwrap();
    assert_eq!(office.rows(), before, "a restart changes nothing");
    assert_eq!(stats.agent_id, "jules");
}

#[test]
fn a_selected_world_replaces_the_one_before_it_and_stays() {
    let office = Office::open();
    for (template, rooms, player) in [
        ("hacker-garage", 4, "garage-bay"),
        ("guild-hall", 5, "throne-table"),
        ("cozy-startup-loft", 5, "ceo-nook"),
        ("hacker-garage", 4, "garage-bay"),
    ] {
        let selected = office
            .command::<client::WorldSelectTemplateEndpoint, _>(json!({"template_id": template}));
        assert_eq!(selected.template_id, template);
        assert_eq!(selected.rooms.len(), rooms);
        let mut reopened = office.query::<client::ProjectionWorldGetEndpoint>(json!({}));
        reopened.rooms.sort_by(|a, b| a.id.cmp(&b.id));
        let mut chosen = selected.rooms;
        chosen.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(reopened.rooms, chosen);
        let interactions = office.query::<client::WorldAvailableInteractionsEndpoint>(json!({}));
        assert_eq!(interactions.room_id, player);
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
    office.assert_rebuilds("the failure");
    let claimed =
        office.query::<client::OperationClaimNextEndpoint>(json!({"worker_id": "worker"}));
    assert_eq!(claimed, None);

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

#[test]
fn a_later_plan_keeps_the_work_on_its_tasks() {
    let office = Office::with_plan();
    office.command::<client::TaskRecordOutcomeEndpoint, _>(
        json!({"task_id": "launch-build", "success": true, "summary": "shipped"}),
    );
    office.command::<client::ArtifactApproveEndpoint, _>(json!({"artifact_id": "plan-launch"}));
    office.command::<client::InitiativeImportPlanEndpoint, _>(plan("second", &["Build", "Ship"]));

    let tasks = office
        .query::<client::TaskListEndpoint>(json!({}))
        .into_iter()
        .map(|task| (task.id, (task.status, task.description)))
        .collect::<BTreeMap<_, _>>();
    let state = |status: &str, plan: &str| (status.to_string(), plan.to_string());
    assert_eq!(
        tasks,
        BTreeMap::from([
            ("launch-build".to_string(), state("completed", "second")),
            ("launch-polish".to_string(), state("proposed", "first")),
            ("launch-ship".to_string(), state("proposed", "second")),
        ])
    );
    let plan =
        office.query::<client::ArtifactInspectEndpoint>(json!({"artifact_id": "plan-launch"}));
    assert_eq!(plan.status, "draft");
    assert!(plan.payload_json.contains("second"));
}

#[test]
fn a_worker_does_not_complete_a_command_it_cannot_run() {
    let office = Office::open();
    office.queue("approve", "proposal.status_set");
    let report = office.query::<client::SchedulerTickEndpoint>(json!({"worker_id": "worker"}));
    assert_eq!(report.failed.len(), 1);
    assert_eq!(office.operation("op-approve").status, "failed");
}

/// An older version recorded only the selection of a world, and the next opening brought the
/// starter rooms back. The player may have moved to one of them since.
#[test]
fn a_lost_world_recovers() {
    for (moved_to, player) in [("whiteboard", "garage-bay"), ("debug-bench", "debug-bench")] {
        let office = Office::open();
        office.record(vec![
            (
                "world.starter_office_selected",
                BlimsEventPayload::StarterOfficeSelected {
                    template_id: "hacker-garage".to_string(),
                    theme: "Hacker Garage".to_string(),
                    player_room_id: "garage-bay".to_string(),
                },
            ),
            (
                "player.moved",
                BlimsEventPayload::PlayerMoved {
                    room_id: moved_to.to_string(),
                },
            ),
        ]);
        office.forget_stamp();
        let world = office.query::<client::ProjectionWorldGetEndpoint>(json!({}));
        assert_eq!(world.template_id, "hacker-garage");
        assert_eq!(world.rooms.len(), 4);
        assert!(world.rooms.iter().any(|room| room.id == "garage-bay"));
        let interactions = office.query::<client::WorldAvailableInteractionsEndpoint>(json!({}));
        assert_eq!(interactions.room_id, player);

        let recovered = office.latest_event_id();
        assert_eq!(office.latest_event_id(), recovered, "it recovers once");
        office.assert_rebuilds("recovery");
    }
}

/// The `bcode` binary of older versions wrote the database with Turso, which leaves its rows in a
/// write-ahead log.
#[test]
fn a_database_that_turso_wrote_recovers() {
    let office = Office::empty();
    let path = office
        .directory
        .join(DEFAULT_STATE_ROOT)
        .join(DATABASE_FILE_NAME);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let database = switchy_database_connection::init_turso_local(Some(&path))
                .await
                .unwrap();
            create_core_tables(database.as_ref()).await.unwrap();
            let transaction = database.begin_transaction().await.unwrap();
            seed_core_rows(&*transaction).await.unwrap();
            let context = EventContext::of_operation("older");
            let selected = BlimsEventPayload::StarterOfficeSelected {
                template_id: "hacker-garage".to_string(),
                theme: "Hacker Garage".to_string(),
                player_room_id: "garage-bay".to_string(),
            };
            for (kind, payload) in [
                ("world.starter_office_selected", selected),
                submitted("waiting", "company.tick.scheduled"),
            ] {
                insert_event(&*transaction, &context, kind, kind.to_string(), &payload)
                    .await
                    .unwrap();
            }
            transaction.commit().await.unwrap();
        });
    assert!(path.with_extension("sqlite-wal").exists());

    let world = office.query::<client::ProjectionWorldGetEndpoint>(json!({}));
    assert_eq!(world.template_id, "hacker-garage");
    assert_eq!(world.rooms.len(), 4);
    assert_eq!(world.agents.len(), 3);
    office.submit("move", move_to("debug-bench")).unwrap();
    assert_eq!(office.operation("op-waiting").status, "queued");
    office.assert_rebuilds("Turso");
}

/// An older version left a failed command running without a lease, and changed the rows of claimed
/// operations without an event.
#[test]
fn stuck_operations_recover_and_unrecorded_ones_keep_their_state() {
    let office = Office::open();
    let running = (
        "operation.status_set",
        BlimsEventPayload::OperationStatusSet {
            operation_id: "op-stuck".to_string(),
            status: "running".to_string(),
            error: None,
        },
    );
    office.record(vec![
        submitted("stuck", "world.move_player"),
        running,
        submitted("done", "company.tick.scheduled"),
        submitted("claimed", "company.tick.scheduled"),
        submitted("waiting", "company.tick.scheduled"),
    ]);
    connected(Some(&office.directory), async |database| {
        for (id, status) in [("op-done", "completed"), ("op-claimed", "running")] {
            database
                .update("operations")
                .value("status", status)
                .filter(Box::new(where_eq("id", id)))
                .execute(database)
                .await
                .unwrap();
        }
        database
            .insert("operation_leases")
            .value("operation_id", "op-claimed")
            .value("worker_id", "worker")
            .value("lease_expires_at_ms", i64::MAX)
            .value("heartbeat_at_ms", 0_i64)
            .execute(database)
            .await
            .unwrap();
    });
    office.forget_stamp();

    let stuck = office.operation("op-stuck");
    assert_eq!(stuck.status, "failed");
    assert_ne!(stuck.error, "");
    assert_eq!(office.operation("op-done").status, "completed");
    assert_eq!(office.operation("op-claimed").status, "running");
    assert_eq!(office.operation("op-waiting").status, "queued");
    office.assert_rebuilds("recovery");

    let claimed = office.query::<client::OperationClaimNextEndpoint>(json!({"worker_id": "other"}));
    assert_eq!(claimed.unwrap().id, "op-waiting");
}

/// The projections of a long event log are read and kept up to date without replaying it.
#[test]
fn many_operations_are_replayed_only_when_the_projections_are_behind_or_on_request() {
    const OPERATIONS: usize = 3000;
    let office = Office::open();
    office.record(
        (0..OPERATIONS)
            .map(|number| submitted(&format!("tick-{number}"), "world.tick"))
            .collect(),
    );

    // A rebuild would undo this change, which no stamp shows.
    office.alter("operations", "op-tick-7", "actor", "altered");
    let actor = || {
        connected(Some(&office.directory), async |database| {
            let operation = database
                .select("operations")
                .filter(Box::new(where_eq("id", "op-tick-7")))
                .execute_first(database)
                .await
                .unwrap()
                .unwrap();
            operation
                .get("actor")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
    };
    office.query::<client::OperationListEndpoint>(json!({}));
    office.submit("move", move_to("review")).unwrap();
    office.command::<client::WorldTickEndpoint, _>(json!({"tick_id": "one"}));
    create_company_state(&office.directory).unwrap();
    assert_eq!(office.operation("op-move").status, "completed");
    assert_eq!(actor(), "altered", "a call replayed the event log");

    office.query::<client::EventRebuildProjectionsEndpoint>(json!({}));
    assert_eq!(actor(), "ceo");
    office.assert_rebuilds("many operations");
}

#[test]
fn a_rebuild_writes_only_rows_that_differ() {
    let office = furnished_office();
    office.submit("kept", move_to("review")).unwrap();
    connected(Some(&office.directory), async |database| {
        for table in PROJECTIONS {
            let guard = |event: &str| create_trigger(format!("{table}_{event}"), table);
            for guard in [
                guard("insert").before_insert(),
                guard("update").before_update(),
                guard("delete").before_delete(),
            ] {
                guard
                    .raise_abort("a row was written")
                    .execute(database)
                    .await
                    .unwrap();
            }
        }
    });
    office.query::<client::EventRebuildProjectionsEndpoint>(json!({}));

    // The guards do refuse a write.
    let refused = client::CompanyPauseEndpoint::serve(Command::new(office.request(json!({}))));
    assert!(refused.is_err());
}

#[test]
fn projections_that_are_behind_or_damaged_are_rebuilt() {
    let office = Office::with_plan();
    let whole = office.rows();
    let restored = |damage: &str| {
        office.query::<client::TaskListEndpoint>(json!({}));
        assert_eq!(office.rows(), whole, "after {damage}");
    };
    for table in ["tasks", "world_rooms", "worlds", ProjectionStamp::TABLE] {
        connected(Some(&office.directory), async |database| {
            database.delete(table).execute(database).await.unwrap();
        });
        restored(&format!("losing the rows of `{table}`"));
    }

    // An older version writes every row anew, by its own rules.
    office.alter("tasks", "launch-build", "status", "lost");
    office.alter(
        "memories",
        &first_memory(&whole),
        "created_at",
        "2030-01-01T00:00:00.000",
    );
    restored("an older version opened the database");

    // It also records events that the projections of this version do not have.
    connected(Some(&office.directory), async |database| {
        let context = EventContext::of_operation("older");
        let (kind, payload) = submitted("older", "world.tick");
        insert_event(database, &context, kind, kind.to_string(), &payload)
            .await
            .unwrap();
    });
    assert_eq!(office.operation("op-older").status, "queued");
    office.assert_rebuilds("an event of an older version");
}

/// The id of the memory whose time the stamp keeps.
fn first_memory(rows: &Tables) -> String {
    rows["memories"]
        .iter()
        .map(|row| row[0].1.as_str().unwrap().to_string())
        .min()
        .unwrap()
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
    office.assert_rebuilds("calls at once");
}
