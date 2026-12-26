//! `blims/v1`: what each operation does with the company's state, and its provider.

use std::time::Duration;

use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::TypedServiceEndpoint as _;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};

use crate::contract::{self, client};
use crate::wire::{Command, CommandContext, Operation, Wire as _};
use crate::{
    AgentRecord, AgentReport, AgentReportRequest, AgentSnapshot, BlimsStateError, CompanyStatus,
    DepartmentReport, DepartmentReportRequest, EventContext, MorningReport, WorkspaceRequest,
    WorldSnapshot, WorldTemplateSummary, agent_report, available_interactions,
    build_agent_talk_prompt, build_initiative_plan_prompt, build_task_work_prompt,
    claim_next_operation, company_status, complete_claimed_operation, create_artifact,
    create_company_state, create_initiative, dashboard_projection, department_report,
    fail_claimed_operation, fallback_morning_report, fallback_world_snapshot,
    generate_morning_report, hire_agent, import_initiative_plan, inspect_agent,
    inspect_agent_permission, inspect_artifact, inspect_initiative, inspect_proposal, inspect_task,
    list_activity_items, list_artifacts, list_ceo_inbox_items, list_events, list_guidance,
    list_initiatives, list_operations, list_prepared_ai_work, list_proposals, list_tasks,
    load_company_data, move_agent, move_player, rebuild_projections, record_conversation,
    record_proposal_patch, record_task_outcome, register_proposal, request_permission_escalation,
    run_claimed_operation, scheduler_tick, select_world_template, set_agent_permission,
    set_agent_status, set_artifact_status, set_company_lifecycle, set_guidance,
    set_initiative_guidance, set_initiative_status, set_proposal_status, starter_world_templates,
    submit_command, tick_world, update_agent_contract, world_snapshot,
};

/// Blims company simulator plugin.
#[derive(Default)]
pub struct BlimsPlugin {
    /// State is read and written here, off the host's executor.
    runtime: RetainedRuntime,
}

impl Plugin for BlimsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Blims>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl BlimsPlugin {
    /// Answer `request` with the operation's domain work.
    async fn answer<E: Serve>(&self, request: E::Request) -> author::Result<E::Response>
    where
        E::Request: Send + 'static,
        E::Response: Send + 'static,
    {
        self.runtime
            .run_blocking(move || E::serve(E::asked(request)).map(E::Answer::to_wire))
            .await
            .map_err(|_| author::Error::service("unavailable", "Blims runtime unavailable"))?
    }
}

/// How the plugin serves one operation, in the domain's types.
trait Serve: Operation {
    /// Answer `asked`.
    ///
    /// # Errors
    /// The service error the client receives.
    fn serve(asked: Self::Asked) -> author::Result<Self::Answer>;
}

/// The service error `code` for a failed operation.
fn failure(code: &'static str) -> impl FnOnce(BlimsStateError) -> author::Error {
    move |error| author::Error::service(code, error.to_string())
}

/// The context a command's events are recorded under: the one its caller names, or the
/// operation's own.
fn event_context(
    operation: &bmux_plugin_sdk::OperationId,
    context: Option<CommandContext>,
) -> author::Result<EventContext> {
    let Some(context) = context else {
        return Ok(EventContext::of_operation(operation.as_str()));
    };
    for (field, value) in [
        ("command_id", &context.command_id),
        ("actor", &context.actor),
    ] {
        if value.trim().is_empty() {
            return Err(failure("invalid_request")(
                BlimsStateError::InvalidCommandEnvelope(format!("{field} cannot be empty")),
            ));
        }
    }
    Ok(EventContext {
        causation: context
            .session_id
            .unwrap_or_else(|| context.command_id.clone()),
        correlation: context.command_id,
        expected_latest: context.expected_latest_event_id,
    })
}

/// Operations without a command context, each with the code its failures carry.
macro_rules! queries {
    ($($endpoint:ident => |$request:ident| $work:expr, $code:literal;)+) => {
        $(
            impl Serve for client::$endpoint {
                fn serve($request: Self::Asked) -> author::Result<Self::Answer> {
                    $work.map_err(failure($code))
                }
            }
        )+

        /// What [`state_tests`] runs, so that no operation is left out of them.
        #[cfg(test)]
        const QUERIES: &[bmux_plugin_sdk::OperationId] = &[$(client::$endpoint::OPERATION),+];
    };
}

/// Commands, recorded under their caller's context, each with the code its failures carry.
macro_rules! commands {
    ($($endpoint:ident => |$request:ident, $context:ident| $work:expr, $code:literal;)+) => {
        $(
            impl Serve for client::$endpoint {
                fn serve(command: Self::Asked) -> author::Result<Self::Answer> {
                    let $context = event_context(&Self::OPERATION, command.context)?;
                    let $request = command.request;
                    $work.map_err(failure($code))
                }
            }
        )+

        /// What [`state_tests`] runs, so that no operation is left out of them.
        #[cfg(test)]
        const COMMANDS: &[bmux_plugin_sdk::OperationId] = &[$(client::$endpoint::OPERATION),+];
    };
}

queries! {
    CompanyCreateEndpoint => |request| create_company_state(&request.working_directory), "state_initialization_failed";
    CompanyLoadEndpoint => |request| create_company_state(&request.working_directory), "state_initialization_failed";
    AgentInspectEndpoint => |request| inspect_agent(&request), "agent_inspect_failed";
    AgentGetPermissionEndpoint => |request| inspect_agent_permission(&request), "agent_permission_read_failed";
    AgentTalkPromptEndpoint => |request| build_agent_talk_prompt(&request), "agent_talk_prompt_failed";
    InitiativeListEndpoint => |request| list_initiatives(&request.working_directory), "initiative_list_failed";
    InitiativeInspectEndpoint => |request| inspect_initiative(&request), "initiative_inspect_failed";
    InitiativePlanPromptEndpoint => |request| build_initiative_plan_prompt(&request), "initiative_prompt_failed";
    GuidanceListEndpoint => |request| list_guidance(&request.working_directory), "guidance_list_failed";
    TaskListEndpoint => |request| list_tasks(&request.working_directory), "task_list_failed";
    TaskInspectEndpoint => |request| inspect_task(&request), "task_inspect_failed";
    TaskWorkPromptEndpoint => |request| build_task_work_prompt(&request), "task_work_prompt_failed";
    ArtifactListEndpoint => |request| list_artifacts(&request.working_directory), "artifact_list_failed";
    ArtifactInspectEndpoint => |request| inspect_artifact(&request), "artifact_inspect_failed";
    ProposalListEndpoint => |request| list_proposals(&request.working_directory), "proposal_list_failed";
    ProposalInspectEndpoint => |request| inspect_proposal(&request), "proposal_inspect_failed";
    WorldAvailableInteractionsEndpoint => |request| available_interactions(&request.working_directory), "world_interactions_failed";
    EventListEndpoint => |request| list_events(&request), "event_list_failed";
    EventRebuildProjectionsEndpoint => |request| rebuild_projections(&request.working_directory), "event_projection_rebuild_failed";
    CommandSubmitEndpoint => |request| submit_command(&request), "command_submit_failed";
    OperationListEndpoint => |request| list_operations(&request), "operation_list_failed";
    OperationClaimNextEndpoint => |request| claim_next_operation(&request), "operation_claim_next_failed";
    OperationCompleteEndpoint => |request| complete_claimed_operation(&request), "operation_complete_failed";
    OperationFailEndpoint => |request| fail_claimed_operation(&request), "operation_fail_failed";
    OperationRunClaimedEndpoint => |request| run_claimed_operation(&request), "operation_run_claimed_failed";
    SchedulerTickEndpoint => |request| scheduler_tick(&request), "scheduler_tick_failed";
    ProjectionDashboardGetEndpoint => |request| dashboard_projection(&request.working_directory), "dashboard_projection_failed";
    ProjectionWorldGetEndpoint => |request| world_snapshot(&request.working_directory), "world_projection_failed";
    ProjectionAiWorkGetEndpoint => |request| list_prepared_ai_work(&request), "ai_work_projection_failed";
    ProjectionActivityGetEndpoint => |request| list_activity_items(&request), "activity_projection_failed";
    ProjectionCeoInboxGetEndpoint => |request| list_ceo_inbox_items(&request), "ceo_inbox_projection_failed";
}

commands! {
    CompanyPauseEndpoint => |request, context| set_company_lifecycle(&request.working_directory, &context.merge_workspace_request(&request), "paused"), "company_lifecycle_failed";
    CompanyResumeEndpoint => |request, context| set_company_lifecycle(&request.working_directory, &context.merge_workspace_request(&request), "running"), "company_lifecycle_failed";
    CompanyShutdownEndpoint => |request, context| set_company_lifecycle(&request.working_directory, &context.merge_workspace_request(&request), "shutdown"), "company_lifecycle_failed";
    AgentSetPermissionEndpoint => |request, context| set_agent_permission(&request, &context), "agent_permission_update_failed";
    AgentRequestPermissionEndpoint => |request, context| request_permission_escalation(&request, &context), "permission_escalation_failed";
    AgentRecordConversationEndpoint => |request, context| record_conversation(&request, &context), "conversation_record_failed";
    AgentHireEndpoint => |request, context| hire_agent(&request, &context), "agent_hire_failed";
    AgentSuspendEndpoint => |request, context| set_agent_status(&request, &context, "suspended"), "agent_employment_failed";
    AgentFireEndpoint => |request, context| set_agent_status(&request, &context, "fired"), "agent_employment_failed";
    AgentMoveEndpoint => |request, context| move_agent(&request, &context), "agent_move_failed";
    AgentUpdateContractEndpoint => |request, context| update_agent_contract(&request, &context), "agent_contract_update_failed";
    InitiativeCreateEndpoint => |request, context| create_initiative(&request, &context), "initiative_create_failed";
    InitiativeSetGuidanceEndpoint => |request, context| set_initiative_guidance(&request, &context), "initiative_guidance_failed";
    InitiativePauseEndpoint => |request, context| set_initiative_status(&request, &context, "paused"), "initiative_status_failed";
    InitiativeResumeEndpoint => |request, context| set_initiative_status(&request, &context, "active"), "initiative_status_failed";
    InitiativeImportPlanEndpoint => |request, context| import_initiative_plan(&request, &context), "initiative_import_failed";
    GuidanceSetEndpoint => |request, context| set_guidance(&request, &context), "guidance_set_failed";
    TaskRecordOutcomeEndpoint => |request, context| record_task_outcome(&request, &context), "task_record_outcome_failed";
    ArtifactCreateEndpoint => |request, context| create_artifact(&request, &context), "artifact_create_failed";
    ArtifactApproveEndpoint => |request, context| set_artifact_status(&request, &context, "approved"), "artifact_status_failed";
    ArtifactRejectEndpoint => |request, context| set_artifact_status(&request, &context, "rejected"), "artifact_status_failed";
    ArtifactDeferEndpoint => |request, context| set_artifact_status(&request, &context, "deferred"), "artifact_status_failed";
    ProposalRegisterEndpoint => |request, context| register_proposal(&request, &context), "proposal_register_failed";
    ProposalMarkReadyEndpoint => |request, context| set_proposal_status(&request, &context, "ready_for_review"), "proposal_status_failed";
    ProposalApproveEndpoint => |request, context| set_proposal_status(&request, &context, "approved"), "proposal_status_failed";
    ProposalRejectEndpoint => |request, context| set_proposal_status(&request, &context, "rejected"), "proposal_status_failed";
    ProposalDeferEndpoint => |request, context| set_proposal_status(&request, &context, "deferred"), "proposal_status_failed";
    ProposalRecordPatchEndpoint => |request, context| record_proposal_patch(&request, &context), "proposal_record_patch_failed";
    WorldMovePlayerEndpoint => |request, context| move_player(&request, &context), "world_move_player_failed";
    WorldTickEndpoint => |request, context| tick_world(&request, &context), "world_tick_failed";
    WorldSelectTemplateEndpoint => |request, context| select_world_template(&request, &context), "world_select_template_failed";
}

impl Serve for client::CompanyStatusEndpoint {
    fn serve(request: WorkspaceRequest) -> author::Result<CompanyStatus> {
        Ok(company_status(&request.working_directory))
    }
}

impl Serve for client::AgentListEndpoint {
    fn serve(request: WorkspaceRequest) -> author::Result<Vec<AgentSnapshot>> {
        let data =
            load_company_data(&request.working_directory).map_err(failure("state_read_failed"))?;
        Ok(data.agents.into_iter().map(AgentRecord::snapshot).collect())
    }
}

/// The company's world, or the starter office on any failure, such as before a company exists.
impl Serve for client::WorldSnapshotEndpoint {
    fn serve(request: WorkspaceRequest) -> author::Result<WorldSnapshot> {
        Ok(
            world_snapshot(&request.working_directory)
                .unwrap_or_else(|_| fallback_world_snapshot()),
        )
    }
}

impl Serve for client::WorldTemplateListEndpoint {
    fn serve((): ()) -> author::Result<Vec<WorldTemplateSummary>> {
        Ok(starter_world_templates())
    }
}

/// The company's report, or an introduction on any failure, such as before a company exists. It
/// is recorded under the operation's own context.
impl Serve for client::ReportMorningEndpoint {
    fn serve(command: Command<WorkspaceRequest>) -> author::Result<MorningReport> {
        let context = EventContext::of_operation(Self::OPERATION.as_str());
        Ok(generate_morning_report(&command.request, &context)
            .unwrap_or_else(|_| fallback_morning_report()))
    }
}

impl Serve for client::ReportDepartmentEndpoint {
    fn serve(request: DepartmentReportRequest) -> author::Result<DepartmentReport> {
        let data =
            load_company_data(&request.working_directory).map_err(failure("state_read_failed"))?;
        department_report(&data, &request.department_id)
            .map_err(failure("department_report_failed"))
    }
}

impl Serve for client::ReportAgentEndpoint {
    fn serve(request: AgentReportRequest) -> author::Result<AgentReport> {
        let data =
            load_company_data(&request.working_directory).map_err(failure("state_read_failed"))?;
        agent_report(&data, &request.agent_id).map_err(failure("agent_report_failed"))
    }
}

impl contract::v1::Blims for BlimsPlugin {
    async fn company_status(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyStatusEndpoint>(client::CompanyStatusRequest { request })
            .await
    }

    async fn company_create(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyCreateEndpoint>(client::CompanyCreateRequest { request })
            .await
    }

    async fn company_load(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyLoadEndpoint>(client::CompanyLoadRequest { request })
            .await
    }

    async fn company_pause(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyPauseEndpoint>(client::CompanyPauseRequest {
            request,
            context,
        })
        .await
    }

    async fn company_resume(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyResumeEndpoint>(client::CompanyResumeRequest {
            request,
            context,
        })
        .await
    }

    async fn company_shutdown(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::CompanyStatus> {
        self.answer::<client::CompanyShutdownEndpoint>(client::CompanyShutdownRequest {
            request,
            context,
        })
        .await
    }

    async fn agent_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::AgentSnapshot>> {
        self.answer::<client::AgentListEndpoint>(client::AgentListRequest { request })
            .await
    }

    async fn agent_inspect(
        &self,
        _cx: &Call,
        request: contract::AgentRequest,
    ) -> author::Result<contract::AgentSnapshot> {
        self.answer::<client::AgentInspectEndpoint>(client::AgentInspectRequest { request })
            .await
    }

    async fn agent_get_permission(
        &self,
        _cx: &Call,
        request: contract::AgentRequest,
    ) -> author::Result<contract::AgentPermissionRecord> {
        self.answer::<client::AgentGetPermissionEndpoint>(client::AgentGetPermissionRequest {
            request,
        })
        .await
    }

    async fn agent_set_permission(
        &self,
        _cx: &Call,
        request: contract::AgentPermissionUpdateRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentPermissionRecord> {
        self.answer::<client::AgentSetPermissionEndpoint>(client::AgentSetPermissionRequest {
            request,
            context,
        })
        .await
    }

    async fn agent_request_permission(
        &self,
        _cx: &Call,
        request: contract::PermissionEscalationRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::PermissionEscalationRecord> {
        self.answer::<client::AgentRequestPermissionEndpoint>(
            client::AgentRequestPermissionRequest { request, context },
        )
        .await
    }

    async fn agent_record_conversation(
        &self,
        _cx: &Call,
        request: contract::ConversationRecordRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ConversationRecord> {
        self.answer::<client::AgentRecordConversationEndpoint>(
            client::AgentRecordConversationRequest { request, context },
        )
        .await
    }

    async fn agent_hire(
        &self,
        _cx: &Call,
        request: contract::AgentHireRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentSnapshot> {
        self.answer::<client::AgentHireEndpoint>(client::AgentHireRequest { request, context })
            .await
    }

    async fn agent_suspend(
        &self,
        _cx: &Call,
        request: contract::AgentRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentSnapshot> {
        self.answer::<client::AgentSuspendEndpoint>(client::AgentSuspendRequest {
            request,
            context,
        })
        .await
    }

    async fn agent_fire(
        &self,
        _cx: &Call,
        request: contract::AgentRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentSnapshot> {
        self.answer::<client::AgentFireEndpoint>(client::AgentFireRequest { request, context })
            .await
    }

    async fn agent_move(
        &self,
        _cx: &Call,
        request: contract::AgentMoveRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentSnapshot> {
        self.answer::<client::AgentMoveEndpoint>(client::AgentMoveRequest { request, context })
            .await
    }

    async fn agent_update_contract(
        &self,
        _cx: &Call,
        request: contract::AgentContractUpdateRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentContractUpdateRequest> {
        self.answer::<client::AgentUpdateContractEndpoint>(client::AgentUpdateContractRequest {
            request,
            context,
        })
        .await
    }

    async fn agent_talk_prompt(
        &self,
        _cx: &Call,
        request: contract::AgentTalkPromptRequest,
    ) -> author::Result<contract::AgentTalkPrompt> {
        self.answer::<client::AgentTalkPromptEndpoint>(client::AgentTalkPromptRequest { request })
            .await
    }

    async fn initiative_create(
        &self,
        _cx: &Call,
        request: contract::InitiativeCreateRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::InitiativeSummary> {
        self.answer::<client::InitiativeCreateEndpoint>(client::InitiativeCreateRequest {
            request,
            context,
        })
        .await
    }

    async fn initiative_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::InitiativeSummary>> {
        self.answer::<client::InitiativeListEndpoint>(client::InitiativeListRequest { request })
            .await
    }

    async fn initiative_inspect(
        &self,
        _cx: &Call,
        request: contract::InitiativeInspectRequest,
    ) -> author::Result<contract::InitiativeSummary> {
        self.answer::<client::InitiativeInspectEndpoint>(client::InitiativeInspectRequest {
            request,
        })
        .await
    }

    async fn initiative_set_guidance(
        &self,
        _cx: &Call,
        request: contract::InitiativeGuidanceRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::GuidanceSummary> {
        self.answer::<client::InitiativeSetGuidanceEndpoint>(client::InitiativeSetGuidanceRequest {
            request,
            context,
        })
        .await
    }

    async fn initiative_pause(
        &self,
        _cx: &Call,
        request: contract::InitiativeInspectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::InitiativeSummary> {
        self.answer::<client::InitiativePauseEndpoint>(client::InitiativePauseRequest {
            request,
            context,
        })
        .await
    }

    async fn initiative_resume(
        &self,
        _cx: &Call,
        request: contract::InitiativeInspectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::InitiativeSummary> {
        self.answer::<client::InitiativeResumeEndpoint>(client::InitiativeResumeRequest {
            request,
            context,
        })
        .await
    }

    async fn initiative_plan_prompt(
        &self,
        _cx: &Call,
        request: contract::InitiativePlanPromptRequest,
    ) -> author::Result<contract::InitiativePlanningPrompt> {
        self.answer::<client::InitiativePlanPromptEndpoint>(client::InitiativePlanPromptRequest {
            request,
        })
        .await
    }

    async fn initiative_import_plan(
        &self,
        _cx: &Call,
        request: contract::InitiativeImportPlanRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AiInitiativePlan> {
        self.answer::<client::InitiativeImportPlanEndpoint>(client::InitiativeImportPlanRequest {
            request,
            context,
        })
        .await
    }

    async fn guidance_set(
        &self,
        _cx: &Call,
        request: contract::GuidanceSetRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::GuidanceSummary> {
        self.answer::<client::GuidanceSetEndpoint>(client::GuidanceSetRequest { request, context })
            .await
    }

    async fn guidance_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::GuidanceSummary>> {
        self.answer::<client::GuidanceListEndpoint>(client::GuidanceListRequest { request })
            .await
    }

    async fn task_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::TaskSummary>> {
        self.answer::<client::TaskListEndpoint>(client::TaskListRequest { request })
            .await
    }

    async fn task_inspect(
        &self,
        _cx: &Call,
        request: contract::TaskInspectRequest,
    ) -> author::Result<contract::TaskSummary> {
        self.answer::<client::TaskInspectEndpoint>(client::TaskInspectRequest { request })
            .await
    }

    async fn task_work_prompt(
        &self,
        _cx: &Call,
        request: contract::TaskInspectRequest,
    ) -> author::Result<contract::TaskWorkPrompt> {
        self.answer::<client::TaskWorkPromptEndpoint>(client::TaskWorkPromptRequest { request })
            .await
    }

    async fn task_record_outcome(
        &self,
        _cx: &Call,
        request: contract::TaskOutcomeRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::AgentStatsRecord> {
        self.answer::<client::TaskRecordOutcomeEndpoint>(client::TaskRecordOutcomeRequest {
            request,
            context,
        })
        .await
    }

    async fn artifact_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::ArtifactSummary>> {
        self.answer::<client::ArtifactListEndpoint>(client::ArtifactListRequest { request })
            .await
    }

    async fn artifact_create(
        &self,
        _cx: &Call,
        request: contract::ArtifactCreateRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ArtifactCreateEndpoint>(client::ArtifactCreateRequest {
            request,
            context,
        })
        .await
    }

    async fn artifact_inspect(
        &self,
        _cx: &Call,
        request: contract::ArtifactInspectRequest,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ArtifactInspectEndpoint>(client::ArtifactInspectRequest { request })
            .await
    }

    async fn artifact_approve(
        &self,
        _cx: &Call,
        request: contract::ArtifactInspectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ArtifactApproveEndpoint>(client::ArtifactApproveRequest {
            request,
            context,
        })
        .await
    }

    async fn artifact_reject(
        &self,
        _cx: &Call,
        request: contract::ArtifactInspectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ArtifactRejectEndpoint>(client::ArtifactRejectRequest {
            request,
            context,
        })
        .await
    }

    async fn artifact_defer(
        &self,
        _cx: &Call,
        request: contract::ArtifactInspectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ArtifactDeferEndpoint>(client::ArtifactDeferRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_register(
        &self,
        _cx: &Call,
        request: contract::ProposalRegisterRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalRegisterEndpoint>(client::ProposalRegisterRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_list(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<Vec<contract::WorkProposalSummary>> {
        self.answer::<client::ProposalListEndpoint>(client::ProposalListRequest { request })
            .await
    }

    async fn proposal_inspect(
        &self,
        _cx: &Call,
        request: contract::ProposalRequest,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalInspectEndpoint>(client::ProposalInspectRequest { request })
            .await
    }

    async fn proposal_mark_ready(
        &self,
        _cx: &Call,
        request: contract::ProposalRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalMarkReadyEndpoint>(client::ProposalMarkReadyRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_approve(
        &self,
        _cx: &Call,
        request: contract::ProposalRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalApproveEndpoint>(client::ProposalApproveRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_reject(
        &self,
        _cx: &Call,
        request: contract::ProposalRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalRejectEndpoint>(client::ProposalRejectRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_defer(
        &self,
        _cx: &Call,
        request: contract::ProposalRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorkProposalSummary> {
        self.answer::<client::ProposalDeferEndpoint>(client::ProposalDeferRequest {
            request,
            context,
        })
        .await
    }

    async fn proposal_record_patch(
        &self,
        _cx: &Call,
        request: contract::ProposalRecordPatchRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::ArtifactDetail> {
        self.answer::<client::ProposalRecordPatchEndpoint>(client::ProposalRecordPatchRequest {
            request,
            context,
        })
        .await
    }

    async fn world_snapshot(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::WorldSnapshot> {
        self.answer::<client::WorldSnapshotEndpoint>(client::WorldSnapshotRequest { request })
            .await
    }

    async fn world_move_player(
        &self,
        _cx: &Call,
        request: contract::WorldMovePlayerRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorldSnapshot> {
        self.answer::<client::WorldMovePlayerEndpoint>(client::WorldMovePlayerRequest {
            request,
            context,
        })
        .await
    }

    async fn world_available_interactions(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::AvailableInteractions> {
        self.answer::<client::WorldAvailableInteractionsEndpoint>(
            client::WorldAvailableInteractionsRequest { request },
        )
        .await
    }

    async fn world_tick(
        &self,
        _cx: &Call,
        request: contract::WorldTickRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorldSnapshot> {
        self.answer::<client::WorldTickEndpoint>(client::WorldTickRequest { request, context })
            .await
    }

    async fn world_template_list(
        &self,
        _cx: &Call,
    ) -> author::Result<Vec<contract::WorldTemplateSummary>> {
        self.answer::<client::WorldTemplateListEndpoint>(()).await
    }

    async fn world_select_template(
        &self,
        _cx: &Call,
        request: contract::WorldTemplateSelectRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::WorldSnapshot> {
        self.answer::<client::WorldSelectTemplateEndpoint>(client::WorldSelectTemplateRequest {
            request,
            context,
        })
        .await
    }

    async fn report_morning(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
        context: Option<contract::CommandContext>,
    ) -> author::Result<contract::MorningReport> {
        self.answer::<client::ReportMorningEndpoint>(client::ReportMorningRequest {
            request,
            context,
        })
        .await
    }

    async fn report_department(
        &self,
        _cx: &Call,
        request: contract::DepartmentReportRequest,
    ) -> author::Result<contract::DepartmentReport> {
        self.answer::<client::ReportDepartmentEndpoint>(client::ReportDepartmentRequest { request })
            .await
    }

    async fn report_agent(
        &self,
        _cx: &Call,
        request: contract::AgentReportRequest,
    ) -> author::Result<contract::AgentReport> {
        self.answer::<client::ReportAgentEndpoint>(client::ReportAgentRequest { request })
            .await
    }

    async fn event_list(
        &self,
        _cx: &Call,
        request: contract::EventListRequest,
    ) -> author::Result<Vec<contract::BlimsEventSummary>> {
        self.answer::<client::EventListEndpoint>(client::EventListRequest { request })
            .await
    }

    async fn event_rebuild_projections(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::ProjectionRebuildReport> {
        self.answer::<client::EventRebuildProjectionsEndpoint>(
            client::EventRebuildProjectionsRequest { request },
        )
        .await
    }

    async fn command_submit(
        &self,
        _cx: &Call,
        request: contract::CommandSubmitRequest,
    ) -> author::Result<contract::CommandSubmitResponse> {
        self.answer::<client::CommandSubmitEndpoint>(client::CommandSubmitRequest { request })
            .await
    }

    async fn operation_list(
        &self,
        _cx: &Call,
        request: contract::OperationListRequest,
    ) -> author::Result<Vec<contract::BlimsOperationSummary>> {
        self.answer::<client::OperationListEndpoint>(client::OperationListRequest { request })
            .await
    }

    async fn operation_claim_next(
        &self,
        _cx: &Call,
        request: contract::OperationClaimNextRequest,
    ) -> author::Result<Option<contract::BlimsOperationSummary>> {
        self.answer::<client::OperationClaimNextEndpoint>(client::OperationClaimNextRequest {
            request,
        })
        .await
    }

    async fn operation_complete(
        &self,
        _cx: &Call,
        request: contract::OperationCompleteRequest,
    ) -> author::Result<contract::BlimsOperationSummary> {
        self.answer::<client::OperationCompleteEndpoint>(client::OperationCompleteRequest {
            request,
        })
        .await
    }

    async fn operation_fail(
        &self,
        _cx: &Call,
        request: contract::OperationFailRequest,
    ) -> author::Result<contract::BlimsOperationSummary> {
        self.answer::<client::OperationFailEndpoint>(client::OperationFailRequest { request })
            .await
    }

    async fn operation_run_claimed(
        &self,
        _cx: &Call,
        request: contract::OperationRunClaimedRequest,
    ) -> author::Result<contract::BlimsOperationSummary> {
        self.answer::<client::OperationRunClaimedEndpoint>(client::OperationRunClaimedRequest {
            request,
        })
        .await
    }

    async fn scheduler_tick(
        &self,
        _cx: &Call,
        request: contract::SchedulerTickRequest,
    ) -> author::Result<contract::SchedulerTickReport> {
        self.answer::<client::SchedulerTickEndpoint>(client::SchedulerTickRequest { request })
            .await
    }

    async fn projection_dashboard_get(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::DashboardProjection> {
        self.answer::<client::ProjectionDashboardGetEndpoint>(
            client::ProjectionDashboardGetRequest { request },
        )
        .await
    }

    async fn projection_world_get(
        &self,
        _cx: &Call,
        request: contract::WorkspaceRequest,
    ) -> author::Result<contract::WorldSnapshot> {
        self.answer::<client::ProjectionWorldGetEndpoint>(client::ProjectionWorldGetRequest {
            request,
        })
        .await
    }

    async fn projection_ai_work_get(
        &self,
        _cx: &Call,
        request: contract::AiWorkListRequest,
    ) -> author::Result<Vec<contract::PreparedAiWorkItem>> {
        self.answer::<client::ProjectionAiWorkGetEndpoint>(client::ProjectionAiWorkGetRequest {
            request,
        })
        .await
    }

    async fn projection_activity_get(
        &self,
        _cx: &Call,
        request: contract::ActivityListRequest,
    ) -> author::Result<Vec<contract::ActivityItem>> {
        self.answer::<client::ProjectionActivityGetEndpoint>(client::ProjectionActivityGetRequest {
            request,
        })
        .await
    }

    async fn projection_ceo_inbox_get(
        &self,
        _cx: &Call,
        request: contract::CeoInboxRequest,
    ) -> author::Result<Vec<contract::CeoInboxItem>> {
        self.answer::<client::ProjectionCeoInboxGetEndpoint>(client::ProjectionCeoInboxGetRequest {
            request,
        })
        .await
    }
}

#[cfg(test)]
mod state_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Command;

    fn context(command_id: &str, actor: &str) -> CommandContext {
        CommandContext {
            command_id: command_id.into(),
            actor: actor.into(),
            session_id: Some("session-1".into()),
            expected_latest_event_id: Some(4),
        }
    }

    #[test]
    fn a_command_is_recorded_under_its_callers_context_or_the_operations_own() {
        let named =
            event_context(&contract::OP_COMPANY_PAUSE, Some(context("c-1", "ceo"))).unwrap();
        assert_eq!(named.correlation, "c-1");
        assert_eq!(named.causation, "session-1");
        assert_eq!(named.expected_latest, Some(4));
        let own = event_context(&contract::OP_COMPANY_PAUSE, None).unwrap();
        let operation = format!("service:{}", contract::OP_COMPANY_PAUSE.as_str());
        assert_eq!(own.correlation, operation);
        assert_eq!(own.causation, operation);
        assert_eq!(own.expected_latest, None);
    }

    #[test]
    fn a_command_without_an_id_or_actor_is_refused_before_it_runs() {
        for (command_id, actor) in [(" ", "ceo"), ("c-1", "")] {
            let refused = client::CompanyPauseEndpoint::serve(Command {
                request: WorkspaceRequest {
                    working_directory: "/nonexistent".into(),
                    expected_latest_event_id: None,
                    correlation_id: None,
                    causation_id: None,
                },
                context: Some(context(command_id, actor)),
            })
            .unwrap_err();
            assert_eq!(refused.service_code(), Some("invalid_request"));
        }
    }

    #[test]
    fn a_failure_carries_its_operations_code() {
        let request = || WorkspaceRequest {
            working_directory: "/nonexistent".into(),
            expected_latest_event_id: None,
            correlation_id: None,
            causation_id: None,
        };
        let listed = client::TaskListEndpoint::serve(request()).unwrap_err();
        assert_eq!(listed.service_code(), Some("task_list_failed"));
        let paused = client::CompanyPauseEndpoint::serve(Command::new(request())).unwrap_err();
        assert_eq!(paused.service_code(), Some("company_lifecycle_failed"));
    }
}
