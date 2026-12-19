//! Conversions between the Blims domain types and `blims/v1`'s generated wire types, and the
//! operations that carry them.
//!
//! The company keeps the domain types: the event log stores several of them as JSON
//! (initiatives, guidance, proposals, tasks, artifacts, conversations, plans and agent stats),
//! and that stored form is unchanged. The service contract carries the generated types, and
//! each side converts at the boundary. The per-type conversions are mechanical, generated from
//! the domain types.

#[allow(clippy::wildcard_imports)]
use crate::*;

use crate::bpdl::blims as wire;
use crate::bpdl::blims::client;

pub use crate::bpdl::blims::CommandContext;

impl From<CeoInboxItem> for wire::CeoInboxItem {
    fn from(value: CeoInboxItem) -> Self {
        Self {
            id: value.id,
            kind: value.kind,
            title: value.title,
            summary: value.summary,
            priority: value.priority,
            actor_id: value.actor_id,
            action_label: value.action_label,
            action_command: value.action_command,
        }
    }
}

impl From<wire::CeoInboxItem> for CeoInboxItem {
    fn from(value: wire::CeoInboxItem) -> Self {
        Self {
            id: value.id,
            kind: value.kind,
            title: value.title,
            summary: value.summary,
            priority: value.priority,
            actor_id: value.actor_id,
            action_label: value.action_label,
            action_command: value.action_command,
        }
    }
}

impl From<CeoInboxRequest> for wire::CeoInboxRequest {
    fn from(value: CeoInboxRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            limit: value.limit,
        }
    }
}

impl From<wire::CeoInboxRequest> for CeoInboxRequest {
    fn from(value: wire::CeoInboxRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            limit: value.limit,
        }
    }
}

impl From<ActivityItem> for wire::ActivityItem {
    fn from(value: ActivityItem) -> Self {
        Self {
            id: value.id,
            event_id: value.event_id,
            kind: value.kind,
            title: value.title,
            body: value.body,
            actor_id: value.actor_id,
            room_id: value.room_id,
            severity: value.severity,
            action_hint: value.action_hint,
        }
    }
}

impl From<wire::ActivityItem> for ActivityItem {
    fn from(value: wire::ActivityItem) -> Self {
        Self {
            id: value.id,
            event_id: value.event_id,
            kind: value.kind,
            title: value.title,
            body: value.body,
            actor_id: value.actor_id,
            room_id: value.room_id,
            severity: value.severity,
            action_hint: value.action_hint,
        }
    }
}

impl From<ActivityListRequest> for wire::ActivityListRequest {
    fn from(value: ActivityListRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            limit: value.limit,
        }
    }
}

impl From<wire::ActivityListRequest> for ActivityListRequest {
    fn from(value: wire::ActivityListRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            limit: value.limit,
        }
    }
}

impl From<PreparedAiWorkItem> for wire::PreparedAiWorkItem {
    fn from(value: PreparedAiWorkItem) -> Self {
        Self {
            id: value.id,
            operation_id: value.operation_id,
            kind: value.kind,
            agent_id: value.agent_id,
            task_id: value.task_id,
            prompt: value.prompt,
        }
    }
}

impl From<wire::PreparedAiWorkItem> for PreparedAiWorkItem {
    fn from(value: wire::PreparedAiWorkItem) -> Self {
        Self {
            id: value.id,
            operation_id: value.operation_id,
            kind: value.kind,
            agent_id: value.agent_id,
            task_id: value.task_id,
            prompt: value.prompt,
        }
    }
}

impl From<AiWorkListRequest> for wire::AiWorkListRequest {
    fn from(value: AiWorkListRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            limit: value.limit,
        }
    }
}

impl From<wire::AiWorkListRequest> for AiWorkListRequest {
    fn from(value: wire::AiWorkListRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            limit: value.limit,
        }
    }
}

impl From<DashboardProjection> for wire::DashboardProjection {
    fn from(value: DashboardProjection) -> Self {
        Self {
            initiatives: value.initiatives.into_iter().map(Into::into).collect(),
            tasks: value.tasks.into_iter().map(Into::into).collect(),
            proposals: value.proposals.into_iter().map(Into::into).collect(),
            artifacts: value.artifacts.into_iter().map(Into::into).collect(),
            guidance: value.guidance.into_iter().map(Into::into).collect(),
            latest_event_id: value.latest_event_id,
            refreshed_by_operation_id: value.refreshed_by_operation_id,
        }
    }
}

impl From<wire::DashboardProjection> for DashboardProjection {
    fn from(value: wire::DashboardProjection) -> Self {
        Self {
            initiatives: value.initiatives.into_iter().map(Into::into).collect(),
            tasks: value.tasks.into_iter().map(Into::into).collect(),
            proposals: value.proposals.into_iter().map(Into::into).collect(),
            artifacts: value.artifacts.into_iter().map(Into::into).collect(),
            guidance: value.guidance.into_iter().map(Into::into).collect(),
            latest_event_id: value.latest_event_id,
            refreshed_by_operation_id: value.refreshed_by_operation_id,
        }
    }
}

impl From<GuidanceSummary> for wire::GuidanceSummary {
    fn from(value: GuidanceSummary) -> Self {
        Self {
            id: value.id,
            guidance: value.guidance,
            strength: value.strength,
            active: value.active,
        }
    }
}

impl From<wire::GuidanceSummary> for GuidanceSummary {
    fn from(value: wire::GuidanceSummary) -> Self {
        Self {
            id: value.id,
            guidance: value.guidance,
            strength: value.strength,
            active: value.active,
        }
    }
}

impl From<ArtifactSummary> for wire::ArtifactSummary {
    fn from(value: ArtifactSummary) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            status: value.status,
        }
    }
}

impl From<wire::ArtifactSummary> for ArtifactSummary {
    fn from(value: wire::ArtifactSummary) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            status: value.status,
        }
    }
}

impl From<WorkProposalSummary> for wire::WorkProposalSummary {
    fn from(value: WorkProposalSummary) -> Self {
        Self {
            id: value.id,
            task_id: value.task_id,
            initiative_id: value.initiative_id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            worktree_path: value.worktree_path,
            branch: value.branch,
            status: value.status,
            summary: value.summary,
            validation_notes: value.validation_notes,
        }
    }
}

impl From<wire::WorkProposalSummary> for WorkProposalSummary {
    fn from(value: wire::WorkProposalSummary) -> Self {
        Self {
            id: value.id,
            task_id: value.task_id,
            initiative_id: value.initiative_id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            worktree_path: value.worktree_path,
            branch: value.branch,
            status: value.status,
            summary: value.summary,
            validation_notes: value.validation_notes,
        }
    }
}

impl From<TaskSummary> for wire::TaskSummary {
    fn from(value: TaskSummary) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            title: value.title,
            description: value.description,
            status: value.status,
            assigned_agent_id: value.assigned_agent_id,
            rationale: value.rationale,
            blocker: value.blocker,
            priority: value.priority,
        }
    }
}

impl From<wire::TaskSummary> for TaskSummary {
    fn from(value: wire::TaskSummary) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            title: value.title,
            description: value.description,
            status: value.status,
            assigned_agent_id: value.assigned_agent_id,
            rationale: value.rationale,
            blocker: value.blocker,
            priority: value.priority,
        }
    }
}

impl From<InitiativeSummary> for wire::InitiativeSummary {
    fn from(value: InitiativeSummary) -> Self {
        Self {
            id: value.id,
            title: value.title,
            description: value.description,
            status: value.status,
            priority: value.priority,
        }
    }
}

impl From<wire::InitiativeSummary> for InitiativeSummary {
    fn from(value: wire::InitiativeSummary) -> Self {
        Self {
            id: value.id,
            title: value.title,
            description: value.description,
            status: value.status,
            priority: value.priority,
        }
    }
}

impl From<SchedulerTickReport> for wire::SchedulerTickReport {
    fn from(value: SchedulerTickReport) -> Self {
        Self {
            claimed: value.claimed.into_iter().map(Into::into).collect(),
            completed: value.completed.into_iter().map(Into::into).collect(),
            failed: value.failed.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<wire::SchedulerTickReport> for SchedulerTickReport {
    fn from(value: wire::SchedulerTickReport) -> Self {
        Self {
            claimed: value.claimed.into_iter().map(Into::into).collect(),
            completed: value.completed.into_iter().map(Into::into).collect(),
            failed: value.failed.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<BlimsOperationSummary> for wire::BlimsOperationSummary {
    fn from(value: BlimsOperationSummary) -> Self {
        Self {
            id: value.id,
            command_id: value.command_id,
            actor: value.actor,
            frontend_id: value.frontend_id,
            kind: value.kind,
            priority: value.priority,
            status: value.status,
            result_event_id: value.result_event_id,
            error: value.error,
        }
    }
}

impl From<wire::BlimsOperationSummary> for BlimsOperationSummary {
    fn from(value: wire::BlimsOperationSummary) -> Self {
        Self {
            id: value.id,
            command_id: value.command_id,
            actor: value.actor,
            frontend_id: value.frontend_id,
            kind: value.kind,
            priority: value.priority,
            status: value.status,
            result_event_id: value.result_event_id,
            error: value.error,
        }
    }
}

impl From<SchedulerTickRequest> for wire::SchedulerTickRequest {
    fn from(value: SchedulerTickRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            worker_id: value.worker_id,
            limit: value.limit,
            lease_ms: value.lease_ms,
        }
    }
}

impl From<wire::SchedulerTickRequest> for SchedulerTickRequest {
    fn from(value: wire::SchedulerTickRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            worker_id: value.worker_id,
            limit: value.limit,
            lease_ms: value.lease_ms,
        }
    }
}

impl From<OperationRunClaimedRequest> for wire::OperationRunClaimedRequest {
    fn from(value: OperationRunClaimedRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            operation_id: value.operation_id,
        }
    }
}

impl From<wire::OperationRunClaimedRequest> for OperationRunClaimedRequest {
    fn from(value: wire::OperationRunClaimedRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            operation_id: value.operation_id,
        }
    }
}

impl From<OperationFailRequest> for wire::OperationFailRequest {
    fn from(value: OperationFailRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            operation_id: value.operation_id,
            error: value.error,
        }
    }
}

impl From<wire::OperationFailRequest> for OperationFailRequest {
    fn from(value: wire::OperationFailRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            operation_id: value.operation_id,
            error: value.error,
        }
    }
}

impl From<OperationCompleteRequest> for wire::OperationCompleteRequest {
    fn from(value: OperationCompleteRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            operation_id: value.operation_id,
        }
    }
}

impl From<wire::OperationCompleteRequest> for OperationCompleteRequest {
    fn from(value: wire::OperationCompleteRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            operation_id: value.operation_id,
        }
    }
}

impl From<OperationClaimNextRequest> for wire::OperationClaimNextRequest {
    fn from(value: OperationClaimNextRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            worker_id: value.worker_id,
            lease_ms: value.lease_ms,
        }
    }
}

impl From<wire::OperationClaimNextRequest> for OperationClaimNextRequest {
    fn from(value: wire::OperationClaimNextRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            worker_id: value.worker_id,
            lease_ms: value.lease_ms,
        }
    }
}

impl From<OperationListRequest> for wire::OperationListRequest {
    fn from(value: OperationListRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            limit: value.limit,
        }
    }
}

impl From<wire::OperationListRequest> for OperationListRequest {
    fn from(value: wire::OperationListRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            limit: value.limit,
        }
    }
}

impl From<CommandSubmitResponse> for wire::CommandSubmitResponse {
    fn from(value: CommandSubmitResponse) -> Self {
        Self {
            command_id: value.command_id,
            operation_id: value.operation_id,
            status: value.status.into(),
            priority: value.priority.into(),
        }
    }
}

impl From<wire::CommandSubmitResponse> for CommandSubmitResponse {
    fn from(value: wire::CommandSubmitResponse) -> Self {
        Self {
            command_id: value.command_id,
            operation_id: value.operation_id,
            status: value.status.into(),
            priority: value.priority.into(),
        }
    }
}

impl From<BlimsOperationPriority> for wire::BlimsOperationPriority {
    fn from(value: BlimsOperationPriority) -> Self {
        match value {
            BlimsOperationPriority::Interactive => Self::Interactive,
            BlimsOperationPriority::Foreground => Self::Foreground,
            BlimsOperationPriority::Background => Self::Background,
            BlimsOperationPriority::Maintenance => Self::Maintenance,
        }
    }
}

impl From<wire::BlimsOperationPriority> for BlimsOperationPriority {
    fn from(value: wire::BlimsOperationPriority) -> Self {
        match value {
            wire::BlimsOperationPriority::Interactive => Self::Interactive,
            wire::BlimsOperationPriority::Foreground => Self::Foreground,
            wire::BlimsOperationPriority::Background => Self::Background,
            wire::BlimsOperationPriority::Maintenance => Self::Maintenance,
        }
    }
}

impl From<BlimsOperationStatus> for wire::BlimsOperationStatus {
    fn from(value: BlimsOperationStatus) -> Self {
        match value {
            BlimsOperationStatus::Queued => Self::Queued,
            BlimsOperationStatus::Running => Self::Running,
            BlimsOperationStatus::Completed => Self::Completed,
            BlimsOperationStatus::Failed => Self::Failed,
            BlimsOperationStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<wire::BlimsOperationStatus> for BlimsOperationStatus {
    fn from(value: wire::BlimsOperationStatus) -> Self {
        match value {
            wire::BlimsOperationStatus::Queued => Self::Queued,
            wire::BlimsOperationStatus::Running => Self::Running,
            wire::BlimsOperationStatus::Completed => Self::Completed,
            wire::BlimsOperationStatus::Failed => Self::Failed,
            wire::BlimsOperationStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<CommandSubmitRequest> for wire::CommandSubmitRequest {
    fn from(value: CommandSubmitRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            command_id: value.command_id,
            actor: value.actor,
            frontend_id: value.frontend_id,
            session_id: value.session_id,
            expected_latest_event_id: value.expected_latest_event_id,
            command: value.command.into(),
        }
    }
}

impl From<wire::CommandSubmitRequest> for CommandSubmitRequest {
    fn from(value: wire::CommandSubmitRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            command_id: value.command_id,
            actor: value.actor,
            frontend_id: value.frontend_id,
            session_id: value.session_id,
            expected_latest_event_id: value.expected_latest_event_id,
            command: value.command.into(),
        }
    }
}

impl From<BlimsCommand> for wire::BlimsCommand {
    fn from(value: BlimsCommand) -> Self {
        match value {
            BlimsCommand::RefreshDashboard => Self::RefreshDashboard,
            BlimsCommand::MovePlayer { room_id } => Self::MovePlayer { room_id },
            BlimsCommand::TickWorld { tick_id, now_ms } => Self::TickWorld { tick_id, now_ms },
            BlimsCommand::SelectWorldTemplate { template_id } => {
                Self::SelectWorldTemplate { template_id }
            }
            BlimsCommand::SetProposalStatus {
                proposal_id,
                status,
            } => Self::SetProposalStatus {
                proposal_id,
                status,
            },
            BlimsCommand::SetArtifactStatus {
                artifact_id,
                status,
            } => Self::SetArtifactStatus {
                artifact_id,
                status,
            },
            BlimsCommand::OpenAgentConversation {
                agent_id,
                conversation_id,
                session_id,
                summary,
            } => Self::OpenAgentConversation {
                agent_id,
                conversation_id,
                session_id,
                summary,
            },
            BlimsCommand::RecordConversationMessage {
                conversation_id,
                agent_id,
                speaker,
                message,
            } => Self::RecordConversationMessage {
                conversation_id,
                agent_id,
                speaker,
                message,
            },
            BlimsCommand::ScheduleCompanyTick { tick_id, now_ms } => {
                Self::ScheduleCompanyTick { tick_id, now_ms }
            }
            BlimsCommand::ScheduleAgentPlanning { agent_id } => {
                Self::ScheduleAgentPlanning { agent_id }
            }
            BlimsCommand::ScheduleTaskWork { task_id } => Self::ScheduleTaskWork { task_id },
            BlimsCommand::OpenDashboardView => Self::OpenDashboardView,
            BlimsCommand::CloseDashboardView => Self::CloseDashboardView,
        }
    }
}

impl From<wire::BlimsCommand> for BlimsCommand {
    fn from(value: wire::BlimsCommand) -> Self {
        match value {
            wire::BlimsCommand::RefreshDashboard => Self::RefreshDashboard,
            wire::BlimsCommand::MovePlayer { room_id } => Self::MovePlayer { room_id },
            wire::BlimsCommand::TickWorld { tick_id, now_ms } => {
                Self::TickWorld { tick_id, now_ms }
            }
            wire::BlimsCommand::SelectWorldTemplate { template_id } => {
                Self::SelectWorldTemplate { template_id }
            }
            wire::BlimsCommand::SetProposalStatus {
                proposal_id,
                status,
            } => Self::SetProposalStatus {
                proposal_id,
                status,
            },
            wire::BlimsCommand::SetArtifactStatus {
                artifact_id,
                status,
            } => Self::SetArtifactStatus {
                artifact_id,
                status,
            },
            wire::BlimsCommand::OpenAgentConversation {
                agent_id,
                conversation_id,
                session_id,
                summary,
            } => Self::OpenAgentConversation {
                agent_id,
                conversation_id,
                session_id,
                summary,
            },
            wire::BlimsCommand::RecordConversationMessage {
                conversation_id,
                agent_id,
                speaker,
                message,
            } => Self::RecordConversationMessage {
                conversation_id,
                agent_id,
                speaker,
                message,
            },
            wire::BlimsCommand::ScheduleCompanyTick { tick_id, now_ms } => {
                Self::ScheduleCompanyTick { tick_id, now_ms }
            }
            wire::BlimsCommand::ScheduleAgentPlanning { agent_id } => {
                Self::ScheduleAgentPlanning { agent_id }
            }
            wire::BlimsCommand::ScheduleTaskWork { task_id } => Self::ScheduleTaskWork { task_id },
            wire::BlimsCommand::OpenDashboardView => Self::OpenDashboardView,
            wire::BlimsCommand::CloseDashboardView => Self::CloseDashboardView,
        }
    }
}

impl From<ProjectionRebuildReport> for wire::ProjectionRebuildReport {
    fn from(value: ProjectionRebuildReport) -> Self {
        Self {
            events_replayed: u64::try_from(value.events_replayed).unwrap_or(u64::MAX),
            initiatives_projected: u64::try_from(value.initiatives_projected).unwrap_or(u64::MAX),
            guidance_projected: u64::try_from(value.guidance_projected).unwrap_or(u64::MAX),
            artifacts_projected: u64::try_from(value.artifacts_projected).unwrap_or(u64::MAX),
            proposals_projected: u64::try_from(value.proposals_projected).unwrap_or(u64::MAX),
            tasks_projected: u64::try_from(value.tasks_projected).unwrap_or(u64::MAX),
            agents_projected: u64::try_from(value.agents_projected).unwrap_or(u64::MAX),
            departments_projected: u64::try_from(value.departments_projected).unwrap_or(u64::MAX),
            teams_projected: u64::try_from(value.teams_projected).unwrap_or(u64::MAX),
            rooms_projected: u64::try_from(value.rooms_projected).unwrap_or(u64::MAX),
            lifecycle_status: value.lifecycle_status,
        }
    }
}

impl From<wire::ProjectionRebuildReport> for ProjectionRebuildReport {
    fn from(value: wire::ProjectionRebuildReport) -> Self {
        Self {
            events_replayed: usize::try_from(value.events_replayed).unwrap_or(usize::MAX),
            initiatives_projected: usize::try_from(value.initiatives_projected)
                .unwrap_or(usize::MAX),
            guidance_projected: usize::try_from(value.guidance_projected).unwrap_or(usize::MAX),
            artifacts_projected: usize::try_from(value.artifacts_projected).unwrap_or(usize::MAX),
            proposals_projected: usize::try_from(value.proposals_projected).unwrap_or(usize::MAX),
            tasks_projected: usize::try_from(value.tasks_projected).unwrap_or(usize::MAX),
            agents_projected: usize::try_from(value.agents_projected).unwrap_or(usize::MAX),
            departments_projected: usize::try_from(value.departments_projected)
                .unwrap_or(usize::MAX),
            teams_projected: usize::try_from(value.teams_projected).unwrap_or(usize::MAX),
            rooms_projected: usize::try_from(value.rooms_projected).unwrap_or(usize::MAX),
            lifecycle_status: value.lifecycle_status,
        }
    }
}

impl From<BlimsEventSummary> for wire::BlimsEventSummary {
    fn from(value: BlimsEventSummary) -> Self {
        Self {
            id: value.id,
            event_version: value.event_version,
            company_id: value.company_id,
            kind: value.kind,
            summary: value.summary,
            payload_json: value.payload_json,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
        }
    }
}

impl From<wire::BlimsEventSummary> for BlimsEventSummary {
    fn from(value: wire::BlimsEventSummary) -> Self {
        Self {
            id: value.id,
            event_version: value.event_version,
            company_id: value.company_id,
            kind: value.kind,
            summary: value.summary,
            payload_json: value.payload_json,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
        }
    }
}

impl From<EventListRequest> for wire::EventListRequest {
    fn from(value: EventListRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            limit: value.limit,
        }
    }
}

impl From<wire::EventListRequest> for EventListRequest {
    fn from(value: wire::EventListRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            limit: value.limit,
        }
    }
}

impl From<AgentReport> for wire::AgentReport {
    fn from(value: AgentReport) -> Self {
        Self {
            title: value.title,
            agent_id: value.agent_id,
            bullets: value.bullets,
        }
    }
}

impl From<wire::AgentReport> for AgentReport {
    fn from(value: wire::AgentReport) -> Self {
        Self {
            title: value.title,
            agent_id: value.agent_id,
            bullets: value.bullets,
        }
    }
}

impl From<AgentReportRequest> for wire::AgentReportRequest {
    fn from(value: AgentReportRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
        }
    }
}

impl From<wire::AgentReportRequest> for AgentReportRequest {
    fn from(value: wire::AgentReportRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
        }
    }
}

impl From<DepartmentReport> for wire::DepartmentReport {
    fn from(value: DepartmentReport) -> Self {
        Self {
            title: value.title,
            department_id: value.department_id,
            bullets: value.bullets,
        }
    }
}

impl From<wire::DepartmentReport> for DepartmentReport {
    fn from(value: wire::DepartmentReport) -> Self {
        Self {
            title: value.title,
            department_id: value.department_id,
            bullets: value.bullets,
        }
    }
}

impl From<DepartmentReportRequest> for wire::DepartmentReportRequest {
    fn from(value: DepartmentReportRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            department_id: value.department_id,
        }
    }
}

impl From<wire::DepartmentReportRequest> for DepartmentReportRequest {
    fn from(value: wire::DepartmentReportRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            department_id: value.department_id,
        }
    }
}

impl From<MorningReport> for wire::MorningReport {
    fn from(value: MorningReport) -> Self {
        Self {
            title: value.title,
            bullets: value.bullets,
        }
    }
}

impl From<wire::MorningReport> for MorningReport {
    fn from(value: wire::MorningReport) -> Self {
        Self {
            title: value.title,
            bullets: value.bullets,
        }
    }
}

impl From<WorldTemplateSelectRequest> for wire::WorldTemplateSelectRequest {
    fn from(value: WorldTemplateSelectRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            template_id: value.template_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::WorldTemplateSelectRequest> for WorldTemplateSelectRequest {
    fn from(value: wire::WorldTemplateSelectRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            template_id: value.template_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<WorldTemplateSummary> for wire::WorldTemplateSummary {
    fn from(value: WorldTemplateSummary) -> Self {
        Self {
            id: value.id,
            name: value.name,
            description: value.description,
            rooms: u64::try_from(value.rooms).unwrap_or(u64::MAX),
            flavor: value.flavor,
        }
    }
}

impl From<wire::WorldTemplateSummary> for WorldTemplateSummary {
    fn from(value: wire::WorldTemplateSummary) -> Self {
        Self {
            id: value.id,
            name: value.name,
            description: value.description,
            rooms: usize::try_from(value.rooms).unwrap_or(usize::MAX),
            flavor: value.flavor,
        }
    }
}

impl From<WorldTickRequest> for wire::WorldTickRequest {
    fn from(value: WorldTickRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            tick_id: value.tick_id,
            now_ms: value.now_ms,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::WorldTickRequest> for WorldTickRequest {
    fn from(value: wire::WorldTickRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            tick_id: value.tick_id,
            now_ms: value.now_ms,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AvailableInteractions> for wire::AvailableInteractions {
    fn from(value: AvailableInteractions) -> Self {
        Self {
            room_id: value.room_id,
            interactions: value.interactions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<wire::AvailableInteractions> for AvailableInteractions {
    fn from(value: wire::AvailableInteractions) -> Self {
        Self {
            room_id: value.room_id,
            interactions: value.interactions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<WorldInteraction> for wire::WorldInteraction {
    fn from(value: WorldInteraction) -> Self {
        Self {
            id: value.id,
            label: value.label,
            command: value.command,
            source: value.source,
        }
    }
}

impl From<wire::WorldInteraction> for WorldInteraction {
    fn from(value: wire::WorldInteraction) -> Self {
        Self {
            id: value.id,
            label: value.label,
            command: value.command,
            source: value.source,
        }
    }
}

impl From<WorldMovePlayerRequest> for wire::WorldMovePlayerRequest {
    fn from(value: WorldMovePlayerRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::WorldMovePlayerRequest> for WorldMovePlayerRequest {
    fn from(value: wire::WorldMovePlayerRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<WorldSnapshot> for wire::WorldSnapshot {
    fn from(value: WorldSnapshot) -> Self {
        Self {
            theme: value.theme,
            template_id: value.template_id,
            width: value.width,
            height: value.height,
            player_name: value.player_name,
            rooms: value.rooms.into_iter().map(Into::into).collect(),
            agents: value.agents.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<wire::WorldSnapshot> for WorldSnapshot {
    fn from(value: wire::WorldSnapshot) -> Self {
        Self {
            theme: value.theme,
            template_id: value.template_id,
            width: value.width,
            height: value.height,
            player_name: value.player_name,
            rooms: value.rooms.into_iter().map(Into::into).collect(),
            agents: value.agents.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<AgentSnapshot> for wire::AgentSnapshot {
    fn from(value: AgentSnapshot) -> Self {
        Self {
            id: value.id,
            name: value.name,
            role: value.role,
            status: value.status,
            room_id: value.room_id,
        }
    }
}

impl From<wire::AgentSnapshot> for AgentSnapshot {
    fn from(value: wire::AgentSnapshot) -> Self {
        Self {
            id: value.id,
            name: value.name,
            role: value.role,
            status: value.status,
            room_id: value.room_id,
        }
    }
}

impl From<RoomSnapshot> for wire::RoomSnapshot {
    fn from(value: RoomSnapshot) -> Self {
        Self {
            id: value.id,
            name: value.name,
            purpose: value.purpose,
            room_kind: value.room_kind,
            productivity_modifier: value.productivity_modifier,
            x: value.x,
            y: value.y,
            symbol: value.symbol,
            color: value.color,
        }
    }
}

impl From<wire::RoomSnapshot> for RoomSnapshot {
    fn from(value: wire::RoomSnapshot) -> Self {
        Self {
            id: value.id,
            name: value.name,
            purpose: value.purpose,
            room_kind: value.room_kind,
            productivity_modifier: value.productivity_modifier,
            x: value.x,
            y: value.y,
            symbol: value.symbol,
            color: value.color,
        }
    }
}

impl From<ProposalRecordPatchRequest> for wire::ProposalRecordPatchRequest {
    fn from(value: ProposalRecordPatchRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            proposal_id: value.proposal_id,
            patch: value.patch,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ProposalRecordPatchRequest> for ProposalRecordPatchRequest {
    fn from(value: wire::ProposalRecordPatchRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            proposal_id: value.proposal_id,
            patch: value.patch,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<ProposalRequest> for wire::ProposalRequest {
    fn from(value: ProposalRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            proposal_id: value.proposal_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ProposalRequest> for ProposalRequest {
    fn from(value: wire::ProposalRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            proposal_id: value.proposal_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<ProposalRegisterRequest> for wire::ProposalRegisterRequest {
    fn from(value: ProposalRegisterRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            task_id: value.task_id,
            session_id: value.session_id,
            worktree_path: value.worktree_path.to_string_lossy().into_owned(),
            branch: value.branch,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ProposalRegisterRequest> for ProposalRegisterRequest {
    fn from(value: wire::ProposalRegisterRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            task_id: value.task_id,
            session_id: value.session_id,
            worktree_path: std::path::PathBuf::from(value.worktree_path),
            branch: value.branch,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<ArtifactInspectRequest> for wire::ArtifactInspectRequest {
    fn from(value: ArtifactInspectRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            artifact_id: value.artifact_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ArtifactInspectRequest> for ArtifactInspectRequest {
    fn from(value: wire::ArtifactInspectRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            artifact_id: value.artifact_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<ArtifactDetail> for wire::ArtifactDetail {
    fn from(value: ArtifactDetail) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            status: value.status,
            payload_json: value.payload_json,
        }
    }
}

impl From<wire::ArtifactDetail> for ArtifactDetail {
    fn from(value: wire::ArtifactDetail) -> Self {
        Self {
            id: value.id,
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            status: value.status,
            payload_json: value.payload_json,
        }
    }
}

impl From<ArtifactCreateRequest> for wire::ArtifactCreateRequest {
    fn from(value: ArtifactCreateRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            payload_json: value.payload_json,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ArtifactCreateRequest> for ArtifactCreateRequest {
    fn from(value: wire::ArtifactCreateRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            initiative_id: value.initiative_id,
            kind: value.kind,
            title: value.title,
            payload_json: value.payload_json,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentStatsRecord> for wire::AgentStatsRecord {
    fn from(value: AgentStatsRecord) -> Self {
        Self {
            agent_id: value.agent_id,
            traits: value.traits,
            skills: value.skills,
            energy: value.energy,
            morale: value.morale,
            focus: value.focus,
            confidence: value.confidence,
            speed_modifier: value.speed_modifier,
            quality_modifier: value.quality_modifier,
            risk_modifier: value.risk_modifier,
            creativity_modifier: value.creativity_modifier,
            persistence_modifier: value.persistence_modifier,
            collaboration_modifier: value.collaboration_modifier,
        }
    }
}

impl From<wire::AgentStatsRecord> for AgentStatsRecord {
    fn from(value: wire::AgentStatsRecord) -> Self {
        Self {
            agent_id: value.agent_id,
            traits: value.traits,
            skills: value.skills,
            energy: value.energy,
            morale: value.morale,
            focus: value.focus,
            confidence: value.confidence,
            speed_modifier: value.speed_modifier,
            quality_modifier: value.quality_modifier,
            risk_modifier: value.risk_modifier,
            creativity_modifier: value.creativity_modifier,
            persistence_modifier: value.persistence_modifier,
            collaboration_modifier: value.collaboration_modifier,
        }
    }
}

impl From<TaskOutcomeRequest> for wire::TaskOutcomeRequest {
    fn from(value: TaskOutcomeRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            task_id: value.task_id,
            success: value.success,
            summary: value.summary,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::TaskOutcomeRequest> for TaskOutcomeRequest {
    fn from(value: wire::TaskOutcomeRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            task_id: value.task_id,
            success: value.success,
            summary: value.summary,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<TaskWorkPrompt> for wire::TaskWorkPrompt {
    fn from(value: TaskWorkPrompt) -> Self {
        Self {
            task_id: value.task_id,
            agent_id: value.agent_id,
            prompt: value.prompt,
        }
    }
}

impl From<wire::TaskWorkPrompt> for TaskWorkPrompt {
    fn from(value: wire::TaskWorkPrompt) -> Self {
        Self {
            task_id: value.task_id,
            agent_id: value.agent_id,
            prompt: value.prompt,
        }
    }
}

impl From<TaskInspectRequest> for wire::TaskInspectRequest {
    fn from(value: TaskInspectRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            task_id: value.task_id,
        }
    }
}

impl From<wire::TaskInspectRequest> for TaskInspectRequest {
    fn from(value: wire::TaskInspectRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            task_id: value.task_id,
        }
    }
}

impl From<GuidanceSetRequest> for wire::GuidanceSetRequest {
    fn from(value: GuidanceSetRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            guidance: value.guidance,
            strength: value.strength,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::GuidanceSetRequest> for GuidanceSetRequest {
    fn from(value: wire::GuidanceSetRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            guidance: value.guidance,
            strength: value.strength,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AiInitiativePlan> for wire::AiInitiativePlan {
    fn from(value: AiInitiativePlan) -> Self {
        Self {
            summary: value.summary,
            acceptance_criteria: value.acceptance_criteria,
            tasks: value.tasks.into_iter().map(Into::into).collect(),
            risks: value.risks,
            questions: value.questions,
            cozy_game_opportunities: value.cozy_game_opportunities,
        }
    }
}

impl From<wire::AiInitiativePlan> for AiInitiativePlan {
    fn from(value: wire::AiInitiativePlan) -> Self {
        Self {
            summary: value.summary,
            acceptance_criteria: value.acceptance_criteria,
            tasks: value.tasks.into_iter().map(Into::into).collect(),
            risks: value.risks,
            questions: value.questions,
            cozy_game_opportunities: value.cozy_game_opportunities,
        }
    }
}

impl From<AiTaskProposal> for wire::AiTaskProposal {
    fn from(value: AiTaskProposal) -> Self {
        Self {
            title: value.title,
            description: value.description,
            suggested_agent_id: value.suggested_agent_id,
            rationale: value.rationale,
            priority: value.priority,
        }
    }
}

impl From<wire::AiTaskProposal> for AiTaskProposal {
    fn from(value: wire::AiTaskProposal) -> Self {
        Self {
            title: value.title,
            description: value.description,
            suggested_agent_id: value.suggested_agent_id,
            rationale: value.rationale,
            priority: value.priority,
        }
    }
}

impl From<InitiativeImportPlanRequest> for wire::InitiativeImportPlanRequest {
    fn from(value: InitiativeImportPlanRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            initiative_id: value.initiative_id,
            plan: value.plan.into(),
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::InitiativeImportPlanRequest> for InitiativeImportPlanRequest {
    fn from(value: wire::InitiativeImportPlanRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            initiative_id: value.initiative_id,
            plan: value.plan.into(),
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<InitiativePlanningPrompt> for wire::InitiativePlanningPrompt {
    fn from(value: InitiativePlanningPrompt) -> Self {
        Self {
            initiative_id: value.initiative_id,
            prompt: value.prompt,
        }
    }
}

impl From<wire::InitiativePlanningPrompt> for InitiativePlanningPrompt {
    fn from(value: wire::InitiativePlanningPrompt) -> Self {
        Self {
            initiative_id: value.initiative_id,
            prompt: value.prompt,
        }
    }
}

impl From<InitiativePlanPromptRequest> for wire::InitiativePlanPromptRequest {
    fn from(value: InitiativePlanPromptRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            initiative_id: value.initiative_id,
        }
    }
}

impl From<wire::InitiativePlanPromptRequest> for InitiativePlanPromptRequest {
    fn from(value: wire::InitiativePlanPromptRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            initiative_id: value.initiative_id,
        }
    }
}

impl From<InitiativeGuidanceRequest> for wire::InitiativeGuidanceRequest {
    fn from(value: InitiativeGuidanceRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            initiative_id: value.initiative_id,
            guidance: value.guidance,
            strength: value.strength,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::InitiativeGuidanceRequest> for InitiativeGuidanceRequest {
    fn from(value: wire::InitiativeGuidanceRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            initiative_id: value.initiative_id,
            guidance: value.guidance,
            strength: value.strength,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<InitiativeInspectRequest> for wire::InitiativeInspectRequest {
    fn from(value: InitiativeInspectRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            initiative_id: value.initiative_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::InitiativeInspectRequest> for InitiativeInspectRequest {
    fn from(value: wire::InitiativeInspectRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            initiative_id: value.initiative_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<InitiativeCreateRequest> for wire::InitiativeCreateRequest {
    fn from(value: InitiativeCreateRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            title: value.title,
            description: value.description,
            priority: value.priority,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::InitiativeCreateRequest> for InitiativeCreateRequest {
    fn from(value: wire::InitiativeCreateRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            title: value.title,
            description: value.description,
            priority: value.priority,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentTalkPrompt> for wire::AgentTalkPrompt {
    fn from(value: AgentTalkPrompt) -> Self {
        Self {
            agent_id: value.agent_id,
            conversation_id: value.conversation_id,
            prompt: value.prompt,
        }
    }
}

impl From<wire::AgentTalkPrompt> for AgentTalkPrompt {
    fn from(value: wire::AgentTalkPrompt) -> Self {
        Self {
            agent_id: value.agent_id,
            conversation_id: value.conversation_id,
            prompt: value.prompt,
        }
    }
}

impl From<AgentTalkPromptRequest> for wire::AgentTalkPromptRequest {
    fn from(value: AgentTalkPromptRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
        }
    }
}

impl From<wire::AgentTalkPromptRequest> for AgentTalkPromptRequest {
    fn from(value: wire::AgentTalkPromptRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
        }
    }
}

impl From<AgentContractUpdateRequest> for wire::AgentContractUpdateRequest {
    fn from(value: AgentContractUpdateRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            responsibilities: value.responsibilities,
            restrictions: value.restrictions,
            escalation: value.escalation,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::AgentContractUpdateRequest> for AgentContractUpdateRequest {
    fn from(value: wire::AgentContractUpdateRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            responsibilities: value.responsibilities,
            restrictions: value.restrictions,
            escalation: value.escalation,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentMoveRequest> for wire::AgentMoveRequest {
    fn from(value: AgentMoveRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::AgentMoveRequest> for AgentMoveRequest {
    fn from(value: wire::AgentMoveRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentHireRequest> for wire::AgentHireRequest {
    fn from(value: AgentHireRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            name: value.name,
            role: value.role,
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::AgentHireRequest> for AgentHireRequest {
    fn from(value: wire::AgentHireRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            name: value.name,
            role: value.role,
            room_id: value.room_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<ConversationRecord> for wire::ConversationRecord {
    fn from(value: ConversationRecord) -> Self {
        Self {
            id: value.id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            status: value.status,
            summary: value.summary,
        }
    }
}

impl From<wire::ConversationRecord> for ConversationRecord {
    fn from(value: wire::ConversationRecord) -> Self {
        Self {
            id: value.id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            status: value.status,
            summary: value.summary,
        }
    }
}

impl From<ConversationRecordRequest> for wire::ConversationRecordRequest {
    fn from(value: ConversationRecordRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            conversation_id: value.conversation_id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            summary: value.summary,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::ConversationRecordRequest> for ConversationRecordRequest {
    fn from(value: wire::ConversationRecordRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            conversation_id: value.conversation_id,
            agent_id: value.agent_id,
            session_id: value.session_id,
            summary: value.summary,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<PermissionEscalationRecord> for wire::PermissionEscalationRecord {
    fn from(value: PermissionEscalationRecord) -> Self {
        Self {
            id: value.id,
            agent_id: value.agent_id,
            category: value.category,
            requested_policy: value.requested_policy,
            reason: value.reason,
            status: value.status,
        }
    }
}

impl From<wire::PermissionEscalationRecord> for PermissionEscalationRecord {
    fn from(value: wire::PermissionEscalationRecord) -> Self {
        Self {
            id: value.id,
            agent_id: value.agent_id,
            category: value.category,
            requested_policy: value.requested_policy,
            reason: value.reason,
            status: value.status,
        }
    }
}

impl From<PermissionEscalationRequest> for wire::PermissionEscalationRequest {
    fn from(value: PermissionEscalationRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            category: value.category,
            requested_policy: value.requested_policy,
            reason: value.reason,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::PermissionEscalationRequest> for PermissionEscalationRequest {
    fn from(value: wire::PermissionEscalationRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            category: value.category,
            requested_policy: value.requested_policy,
            reason: value.reason,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentPermissionUpdateRequest> for wire::AgentPermissionUpdateRequest {
    fn from(value: AgentPermissionUpdateRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            bcode_agent_id: value.bcode_agent_id,
            command: value.command,
            read: value.read,
            write: value.write,
            edit: value.edit,
            external_directory: value.external_directory,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::AgentPermissionUpdateRequest> for AgentPermissionUpdateRequest {
    fn from(value: wire::AgentPermissionUpdateRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            bcode_agent_id: value.bcode_agent_id,
            command: value.command,
            read: value.read,
            write: value.write,
            edit: value.edit,
            external_directory: value.external_directory,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<AgentPermissionRecord> for wire::AgentPermissionRecord {
    fn from(value: AgentPermissionRecord) -> Self {
        Self {
            agent_id: value.agent_id,
            bcode_agent_id: value.bcode_agent_id,
            command: value.command,
            read: value.read,
            write: value.write,
            edit: value.edit,
            external_directory: value.external_directory,
        }
    }
}

impl From<wire::AgentPermissionRecord> for AgentPermissionRecord {
    fn from(value: wire::AgentPermissionRecord) -> Self {
        Self {
            agent_id: value.agent_id,
            bcode_agent_id: value.bcode_agent_id,
            command: value.command,
            read: value.read,
            write: value.write,
            edit: value.edit,
            external_directory: value.external_directory,
        }
    }
}

impl From<AgentRequest> for wire::AgentRequest {
    fn from(value: AgentRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            agent_id: value.agent_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<wire::AgentRequest> for AgentRequest {
    fn from(value: wire::AgentRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            agent_id: value.agent_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
            expected_latest_event_id: value.expected_latest_event_id,
        }
    }
}

impl From<CompanyStatus> for wire::CompanyStatus {
    fn from(value: CompanyStatus) -> Self {
        Self {
            state: value.state.into(),
            message: value.message,
            daemon_connected: value.daemon_connected,
            state_root: value.state_root.to_string_lossy().into_owned(),
            database_path: value.database_path.to_string_lossy().into_owned(),
            lifecycle_status: value.lifecycle_status,
            daemon_namespace: value.daemon_namespace,
            daemon_metadata_path: value.daemon_metadata_path.to_string_lossy().into_owned(),
            compatibility: value.compatibility,
        }
    }
}

impl From<wire::CompanyStatus> for CompanyStatus {
    fn from(value: wire::CompanyStatus) -> Self {
        Self {
            state: value.state.into(),
            message: value.message,
            daemon_connected: value.daemon_connected,
            state_root: std::path::PathBuf::from(value.state_root),
            database_path: std::path::PathBuf::from(value.database_path),
            lifecycle_status: value.lifecycle_status,
            daemon_namespace: value.daemon_namespace,
            daemon_metadata_path: std::path::PathBuf::from(value.daemon_metadata_path),
            compatibility: value.compatibility,
        }
    }
}

impl From<CompanyLifecycleState> for wire::CompanyLifecycleState {
    fn from(value: CompanyLifecycleState) -> Self {
        match value {
            CompanyLifecycleState::NotStarted => Self::NotStarted,
            CompanyLifecycleState::Created => Self::Created,
            CompanyLifecycleState::Paused => Self::Paused,
            CompanyLifecycleState::Shutdown => Self::Shutdown,
        }
    }
}

impl From<wire::CompanyLifecycleState> for CompanyLifecycleState {
    fn from(value: wire::CompanyLifecycleState) -> Self {
        match value {
            wire::CompanyLifecycleState::NotStarted => Self::NotStarted,
            wire::CompanyLifecycleState::Created => Self::Created,
            wire::CompanyLifecycleState::Paused => Self::Paused,
            wire::CompanyLifecycleState::Shutdown => Self::Shutdown,
        }
    }
}

impl From<WorkspaceRequest> for wire::WorkspaceRequest {
    fn from(value: WorkspaceRequest) -> Self {
        Self {
            working_directory: value.working_directory.to_string_lossy().into_owned(),
            expected_latest_event_id: value.expected_latest_event_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
        }
    }
}

impl From<wire::WorkspaceRequest> for WorkspaceRequest {
    fn from(value: wire::WorkspaceRequest) -> Self {
        Self {
            working_directory: std::path::PathBuf::from(value.working_directory),
            expected_latest_event_id: value.expected_latest_event_id,
            correlation_id: value.correlation_id,
            causation_id: value.causation_id,
        }
    }
}

/// A command's domain request and the optional context naming who issued it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command<T> {
    /// The request.
    pub request: T,
    /// Who issued the command, when the caller says.
    pub context: Option<CommandContext>,
}

impl<T> Command<T> {
    /// A command without context.
    pub const fn new(request: T) -> Self {
        Self {
            request,
            context: None,
        }
    }
}

impl<T> From<T> for Command<T> {
    fn from(request: T) -> Self {
        Self::new(request)
    }
}

/// A domain value and the generated type it crosses the contract as.
pub(crate) trait Wire: Sized {
    /// The generated type.
    type Wire;

    /// The value as it crosses the contract.
    fn to_wire(self) -> Self::Wire;

    /// Read a value that crossed the contract.
    fn from_wire(value: Self::Wire) -> Self;
}

impl Wire for () {
    type Wire = ();

    fn to_wire(self) {}

    fn from_wire((): ()) -> Self {}
}

impl<T: Wire> Wire for Option<T> {
    type Wire = Option<T::Wire>;

    fn to_wire(self) -> Self::Wire {
        self.map(T::to_wire)
    }

    fn from_wire(value: Self::Wire) -> Self {
        value.map(T::from_wire)
    }
}

impl<T: Wire> Wire for Vec<T> {
    type Wire = Vec<T::Wire>;

    fn to_wire(self) -> Self::Wire {
        self.into_iter().map(T::to_wire).collect()
    }

    fn from_wire(value: Self::Wire) -> Self {
        value.into_iter().map(T::from_wire).collect()
    }
}

macro_rules! wire_types {
    ($($domain:ident),+ $(,)?) => {
        $(
            impl Wire for $domain {
                type Wire = wire::$domain;

                fn to_wire(self) -> Self::Wire {
                    self.into()
                }

                fn from_wire(value: Self::Wire) -> Self {
                    value.into()
                }
            }
        )+
    };
}

wire_types!(
    WorkspaceRequest,
    CompanyStatus,
    AgentSnapshot,
    AgentRequest,
    AgentPermissionRecord,
    AgentPermissionUpdateRequest,
    PermissionEscalationRequest,
    PermissionEscalationRecord,
    ConversationRecordRequest,
    ConversationRecord,
    AgentHireRequest,
    AgentMoveRequest,
    AgentContractUpdateRequest,
    AgentTalkPromptRequest,
    AgentTalkPrompt,
    InitiativeCreateRequest,
    InitiativeSummary,
    InitiativeInspectRequest,
    InitiativeGuidanceRequest,
    GuidanceSummary,
    InitiativePlanPromptRequest,
    InitiativePlanningPrompt,
    InitiativeImportPlanRequest,
    AiInitiativePlan,
    GuidanceSetRequest,
    TaskSummary,
    TaskInspectRequest,
    TaskWorkPrompt,
    TaskOutcomeRequest,
    AgentStatsRecord,
    ArtifactSummary,
    ArtifactCreateRequest,
    ArtifactDetail,
    ArtifactInspectRequest,
    ProposalRegisterRequest,
    WorkProposalSummary,
    ProposalRequest,
    ProposalRecordPatchRequest,
    WorldSnapshot,
    WorldMovePlayerRequest,
    AvailableInteractions,
    WorldTickRequest,
    WorldTemplateSummary,
    WorldTemplateSelectRequest,
    MorningReport,
    DepartmentReportRequest,
    DepartmentReport,
    AgentReportRequest,
    AgentReport,
    EventListRequest,
    BlimsEventSummary,
    ProjectionRebuildReport,
    CommandSubmitRequest,
    CommandSubmitResponse,
    OperationListRequest,
    BlimsOperationSummary,
    OperationClaimNextRequest,
    OperationCompleteRequest,
    OperationFailRequest,
    OperationRunClaimedRequest,
    SchedulerTickRequest,
    SchedulerTickReport,
    DashboardProjection,
    AiWorkListRequest,
    PreparedAiWorkItem,
    ActivityListRequest,
    ActivityItem,
    CeoInboxRequest,
    CeoInboxItem
);

/// One `blims/v1` operation: its generated endpoint and the domain request and response it
/// carries.
pub(crate) trait Operation: bmux_plugin_sdk::TypedServiceEndpoint {
    /// The domain request.
    type Asked;
    /// The domain response.
    type Answer: Wire<Wire = Self::Response>;

    /// The endpoint's request carrying `asked`.
    fn request(asked: Self::Asked) -> Self::Request;

    /// The domain request an endpoint request carries.
    fn asked(request: Self::Request) -> Self::Asked;
}

impl Operation for client::CompanyStatusEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = CompanyStatus;

    fn request(asked: WorkspaceRequest) -> client::CompanyStatusRequest {
        client::CompanyStatusRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::CompanyStatusRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::CompanyCreateEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = CompanyStatus;

    fn request(asked: WorkspaceRequest) -> client::CompanyCreateRequest {
        client::CompanyCreateRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::CompanyCreateRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::CompanyLoadEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = CompanyStatus;

    fn request(asked: WorkspaceRequest) -> client::CompanyLoadRequest {
        client::CompanyLoadRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::CompanyLoadRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::CompanyPauseEndpoint {
    type Asked = Command<WorkspaceRequest>;
    type Answer = CompanyStatus;

    fn request(asked: Command<WorkspaceRequest>) -> client::CompanyPauseRequest {
        client::CompanyPauseRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::CompanyPauseRequest) -> Command<WorkspaceRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::CompanyResumeEndpoint {
    type Asked = Command<WorkspaceRequest>;
    type Answer = CompanyStatus;

    fn request(asked: Command<WorkspaceRequest>) -> client::CompanyResumeRequest {
        client::CompanyResumeRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::CompanyResumeRequest) -> Command<WorkspaceRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::CompanyShutdownEndpoint {
    type Asked = Command<WorkspaceRequest>;
    type Answer = CompanyStatus;

    fn request(asked: Command<WorkspaceRequest>) -> client::CompanyShutdownRequest {
        client::CompanyShutdownRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::CompanyShutdownRequest) -> Command<WorkspaceRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<AgentSnapshot>;

    fn request(asked: WorkspaceRequest) -> client::AgentListRequest {
        client::AgentListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::AgentListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::AgentInspectEndpoint {
    type Asked = AgentRequest;
    type Answer = AgentSnapshot;

    fn request(asked: AgentRequest) -> client::AgentInspectRequest {
        client::AgentInspectRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::AgentInspectRequest) -> AgentRequest {
        request.request.into()
    }
}

impl Operation for client::AgentGetPermissionEndpoint {
    type Asked = AgentRequest;
    type Answer = AgentPermissionRecord;

    fn request(asked: AgentRequest) -> client::AgentGetPermissionRequest {
        client::AgentGetPermissionRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::AgentGetPermissionRequest) -> AgentRequest {
        request.request.into()
    }
}

impl Operation for client::AgentSetPermissionEndpoint {
    type Asked = Command<AgentPermissionUpdateRequest>;
    type Answer = AgentPermissionRecord;

    fn request(asked: Command<AgentPermissionUpdateRequest>) -> client::AgentSetPermissionRequest {
        client::AgentSetPermissionRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentSetPermissionRequest) -> Command<AgentPermissionUpdateRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentRequestPermissionEndpoint {
    type Asked = Command<PermissionEscalationRequest>;
    type Answer = PermissionEscalationRecord;

    fn request(
        asked: Command<PermissionEscalationRequest>,
    ) -> client::AgentRequestPermissionRequest {
        client::AgentRequestPermissionRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(
        request: client::AgentRequestPermissionRequest,
    ) -> Command<PermissionEscalationRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentRecordConversationEndpoint {
    type Asked = Command<ConversationRecordRequest>;
    type Answer = ConversationRecord;

    fn request(
        asked: Command<ConversationRecordRequest>,
    ) -> client::AgentRecordConversationRequest {
        client::AgentRecordConversationRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(
        request: client::AgentRecordConversationRequest,
    ) -> Command<ConversationRecordRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentHireEndpoint {
    type Asked = Command<AgentHireRequest>;
    type Answer = AgentSnapshot;

    fn request(asked: Command<AgentHireRequest>) -> client::AgentHireRequest {
        client::AgentHireRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentHireRequest) -> Command<AgentHireRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentSuspendEndpoint {
    type Asked = Command<AgentRequest>;
    type Answer = AgentSnapshot;

    fn request(asked: Command<AgentRequest>) -> client::AgentSuspendRequest {
        client::AgentSuspendRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentSuspendRequest) -> Command<AgentRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentFireEndpoint {
    type Asked = Command<AgentRequest>;
    type Answer = AgentSnapshot;

    fn request(asked: Command<AgentRequest>) -> client::AgentFireRequest {
        client::AgentFireRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentFireRequest) -> Command<AgentRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentMoveEndpoint {
    type Asked = Command<AgentMoveRequest>;
    type Answer = AgentSnapshot;

    fn request(asked: Command<AgentMoveRequest>) -> client::AgentMoveRequest {
        client::AgentMoveRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentMoveRequest) -> Command<AgentMoveRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentUpdateContractEndpoint {
    type Asked = Command<AgentContractUpdateRequest>;
    type Answer = AgentContractUpdateRequest;

    fn request(asked: Command<AgentContractUpdateRequest>) -> client::AgentUpdateContractRequest {
        client::AgentUpdateContractRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::AgentUpdateContractRequest) -> Command<AgentContractUpdateRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::AgentTalkPromptEndpoint {
    type Asked = AgentTalkPromptRequest;
    type Answer = AgentTalkPrompt;

    fn request(asked: AgentTalkPromptRequest) -> client::AgentTalkPromptRequest {
        client::AgentTalkPromptRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::AgentTalkPromptRequest) -> AgentTalkPromptRequest {
        request.request.into()
    }
}

impl Operation for client::InitiativeCreateEndpoint {
    type Asked = Command<InitiativeCreateRequest>;
    type Answer = InitiativeSummary;

    fn request(asked: Command<InitiativeCreateRequest>) -> client::InitiativeCreateRequest {
        client::InitiativeCreateRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::InitiativeCreateRequest) -> Command<InitiativeCreateRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::InitiativeListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<InitiativeSummary>;

    fn request(asked: WorkspaceRequest) -> client::InitiativeListRequest {
        client::InitiativeListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::InitiativeListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::InitiativeInspectEndpoint {
    type Asked = InitiativeInspectRequest;
    type Answer = InitiativeSummary;

    fn request(asked: InitiativeInspectRequest) -> client::InitiativeInspectRequest {
        client::InitiativeInspectRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::InitiativeInspectRequest) -> InitiativeInspectRequest {
        request.request.into()
    }
}

impl Operation for client::InitiativeSetGuidanceEndpoint {
    type Asked = Command<InitiativeGuidanceRequest>;
    type Answer = GuidanceSummary;

    fn request(asked: Command<InitiativeGuidanceRequest>) -> client::InitiativeSetGuidanceRequest {
        client::InitiativeSetGuidanceRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::InitiativeSetGuidanceRequest) -> Command<InitiativeGuidanceRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::InitiativePauseEndpoint {
    type Asked = Command<InitiativeInspectRequest>;
    type Answer = InitiativeSummary;

    fn request(asked: Command<InitiativeInspectRequest>) -> client::InitiativePauseRequest {
        client::InitiativePauseRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::InitiativePauseRequest) -> Command<InitiativeInspectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::InitiativeResumeEndpoint {
    type Asked = Command<InitiativeInspectRequest>;
    type Answer = InitiativeSummary;

    fn request(asked: Command<InitiativeInspectRequest>) -> client::InitiativeResumeRequest {
        client::InitiativeResumeRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::InitiativeResumeRequest) -> Command<InitiativeInspectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::InitiativePlanPromptEndpoint {
    type Asked = InitiativePlanPromptRequest;
    type Answer = InitiativePlanningPrompt;

    fn request(asked: InitiativePlanPromptRequest) -> client::InitiativePlanPromptRequest {
        client::InitiativePlanPromptRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::InitiativePlanPromptRequest) -> InitiativePlanPromptRequest {
        request.request.into()
    }
}

impl Operation for client::InitiativeImportPlanEndpoint {
    type Asked = Command<InitiativeImportPlanRequest>;
    type Answer = AiInitiativePlan;

    fn request(asked: Command<InitiativeImportPlanRequest>) -> client::InitiativeImportPlanRequest {
        client::InitiativeImportPlanRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::InitiativeImportPlanRequest) -> Command<InitiativeImportPlanRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::GuidanceSetEndpoint {
    type Asked = Command<GuidanceSetRequest>;
    type Answer = GuidanceSummary;

    fn request(asked: Command<GuidanceSetRequest>) -> client::GuidanceSetRequest {
        client::GuidanceSetRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::GuidanceSetRequest) -> Command<GuidanceSetRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::GuidanceListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<GuidanceSummary>;

    fn request(asked: WorkspaceRequest) -> client::GuidanceListRequest {
        client::GuidanceListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::GuidanceListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::TaskListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<TaskSummary>;

    fn request(asked: WorkspaceRequest) -> client::TaskListRequest {
        client::TaskListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::TaskListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::TaskInspectEndpoint {
    type Asked = TaskInspectRequest;
    type Answer = TaskSummary;

    fn request(asked: TaskInspectRequest) -> client::TaskInspectRequest {
        client::TaskInspectRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::TaskInspectRequest) -> TaskInspectRequest {
        request.request.into()
    }
}

impl Operation for client::TaskWorkPromptEndpoint {
    type Asked = TaskInspectRequest;
    type Answer = TaskWorkPrompt;

    fn request(asked: TaskInspectRequest) -> client::TaskWorkPromptRequest {
        client::TaskWorkPromptRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::TaskWorkPromptRequest) -> TaskInspectRequest {
        request.request.into()
    }
}

impl Operation for client::TaskRecordOutcomeEndpoint {
    type Asked = Command<TaskOutcomeRequest>;
    type Answer = AgentStatsRecord;

    fn request(asked: Command<TaskOutcomeRequest>) -> client::TaskRecordOutcomeRequest {
        client::TaskRecordOutcomeRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::TaskRecordOutcomeRequest) -> Command<TaskOutcomeRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ArtifactListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<ArtifactSummary>;

    fn request(asked: WorkspaceRequest) -> client::ArtifactListRequest {
        client::ArtifactListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ArtifactListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::ArtifactCreateEndpoint {
    type Asked = Command<ArtifactCreateRequest>;
    type Answer = ArtifactDetail;

    fn request(asked: Command<ArtifactCreateRequest>) -> client::ArtifactCreateRequest {
        client::ArtifactCreateRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ArtifactCreateRequest) -> Command<ArtifactCreateRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ArtifactInspectEndpoint {
    type Asked = ArtifactInspectRequest;
    type Answer = ArtifactDetail;

    fn request(asked: ArtifactInspectRequest) -> client::ArtifactInspectRequest {
        client::ArtifactInspectRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ArtifactInspectRequest) -> ArtifactInspectRequest {
        request.request.into()
    }
}

impl Operation for client::ArtifactApproveEndpoint {
    type Asked = Command<ArtifactInspectRequest>;
    type Answer = ArtifactDetail;

    fn request(asked: Command<ArtifactInspectRequest>) -> client::ArtifactApproveRequest {
        client::ArtifactApproveRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ArtifactApproveRequest) -> Command<ArtifactInspectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ArtifactRejectEndpoint {
    type Asked = Command<ArtifactInspectRequest>;
    type Answer = ArtifactDetail;

    fn request(asked: Command<ArtifactInspectRequest>) -> client::ArtifactRejectRequest {
        client::ArtifactRejectRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ArtifactRejectRequest) -> Command<ArtifactInspectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ArtifactDeferEndpoint {
    type Asked = Command<ArtifactInspectRequest>;
    type Answer = ArtifactDetail;

    fn request(asked: Command<ArtifactInspectRequest>) -> client::ArtifactDeferRequest {
        client::ArtifactDeferRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ArtifactDeferRequest) -> Command<ArtifactInspectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalRegisterEndpoint {
    type Asked = Command<ProposalRegisterRequest>;
    type Answer = WorkProposalSummary;

    fn request(asked: Command<ProposalRegisterRequest>) -> client::ProposalRegisterRequest {
        client::ProposalRegisterRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalRegisterRequest) -> Command<ProposalRegisterRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalListEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = Vec<WorkProposalSummary>;

    fn request(asked: WorkspaceRequest) -> client::ProposalListRequest {
        client::ProposalListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProposalListRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::ProposalInspectEndpoint {
    type Asked = ProposalRequest;
    type Answer = WorkProposalSummary;

    fn request(asked: ProposalRequest) -> client::ProposalInspectRequest {
        client::ProposalInspectRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProposalInspectRequest) -> ProposalRequest {
        request.request.into()
    }
}

impl Operation for client::ProposalMarkReadyEndpoint {
    type Asked = Command<ProposalRequest>;
    type Answer = WorkProposalSummary;

    fn request(asked: Command<ProposalRequest>) -> client::ProposalMarkReadyRequest {
        client::ProposalMarkReadyRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalMarkReadyRequest) -> Command<ProposalRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalApproveEndpoint {
    type Asked = Command<ProposalRequest>;
    type Answer = WorkProposalSummary;

    fn request(asked: Command<ProposalRequest>) -> client::ProposalApproveRequest {
        client::ProposalApproveRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalApproveRequest) -> Command<ProposalRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalRejectEndpoint {
    type Asked = Command<ProposalRequest>;
    type Answer = WorkProposalSummary;

    fn request(asked: Command<ProposalRequest>) -> client::ProposalRejectRequest {
        client::ProposalRejectRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalRejectRequest) -> Command<ProposalRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalDeferEndpoint {
    type Asked = Command<ProposalRequest>;
    type Answer = WorkProposalSummary;

    fn request(asked: Command<ProposalRequest>) -> client::ProposalDeferRequest {
        client::ProposalDeferRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalDeferRequest) -> Command<ProposalRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ProposalRecordPatchEndpoint {
    type Asked = Command<ProposalRecordPatchRequest>;
    type Answer = ArtifactDetail;

    fn request(asked: Command<ProposalRecordPatchRequest>) -> client::ProposalRecordPatchRequest {
        client::ProposalRecordPatchRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ProposalRecordPatchRequest) -> Command<ProposalRecordPatchRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::WorldSnapshotEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = WorldSnapshot;

    fn request(asked: WorkspaceRequest) -> client::WorldSnapshotRequest {
        client::WorldSnapshotRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::WorldSnapshotRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::WorldMovePlayerEndpoint {
    type Asked = Command<WorldMovePlayerRequest>;
    type Answer = WorldSnapshot;

    fn request(asked: Command<WorldMovePlayerRequest>) -> client::WorldMovePlayerRequest {
        client::WorldMovePlayerRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::WorldMovePlayerRequest) -> Command<WorldMovePlayerRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::WorldAvailableInteractionsEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = AvailableInteractions;

    fn request(asked: WorkspaceRequest) -> client::WorldAvailableInteractionsRequest {
        client::WorldAvailableInteractionsRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::WorldAvailableInteractionsRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::WorldTickEndpoint {
    type Asked = Command<WorldTickRequest>;
    type Answer = WorldSnapshot;

    fn request(asked: Command<WorldTickRequest>) -> client::WorldTickRequest {
        client::WorldTickRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::WorldTickRequest) -> Command<WorldTickRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::WorldTemplateListEndpoint {
    type Asked = ();
    type Answer = Vec<WorldTemplateSummary>;

    fn request((): ()) {}

    fn asked((): ()) {}
}

impl Operation for client::WorldSelectTemplateEndpoint {
    type Asked = Command<WorldTemplateSelectRequest>;
    type Answer = WorldSnapshot;

    fn request(asked: Command<WorldTemplateSelectRequest>) -> client::WorldSelectTemplateRequest {
        client::WorldSelectTemplateRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::WorldSelectTemplateRequest) -> Command<WorldTemplateSelectRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ReportMorningEndpoint {
    type Asked = Command<WorkspaceRequest>;
    type Answer = MorningReport;

    fn request(asked: Command<WorkspaceRequest>) -> client::ReportMorningRequest {
        client::ReportMorningRequest {
            request: asked.request.into(),
            context: asked.context,
        }
    }

    fn asked(request: client::ReportMorningRequest) -> Command<WorkspaceRequest> {
        Command {
            request: request.request.into(),
            context: request.context,
        }
    }
}

impl Operation for client::ReportDepartmentEndpoint {
    type Asked = DepartmentReportRequest;
    type Answer = DepartmentReport;

    fn request(asked: DepartmentReportRequest) -> client::ReportDepartmentRequest {
        client::ReportDepartmentRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ReportDepartmentRequest) -> DepartmentReportRequest {
        request.request.into()
    }
}

impl Operation for client::ReportAgentEndpoint {
    type Asked = AgentReportRequest;
    type Answer = AgentReport;

    fn request(asked: AgentReportRequest) -> client::ReportAgentRequest {
        client::ReportAgentRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ReportAgentRequest) -> AgentReportRequest {
        request.request.into()
    }
}

impl Operation for client::EventListEndpoint {
    type Asked = EventListRequest;
    type Answer = Vec<BlimsEventSummary>;

    fn request(asked: EventListRequest) -> client::EventListRequest {
        client::EventListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::EventListRequest) -> EventListRequest {
        request.request.into()
    }
}

impl Operation for client::EventRebuildProjectionsEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = ProjectionRebuildReport;

    fn request(asked: WorkspaceRequest) -> client::EventRebuildProjectionsRequest {
        client::EventRebuildProjectionsRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::EventRebuildProjectionsRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::CommandSubmitEndpoint {
    type Asked = CommandSubmitRequest;
    type Answer = CommandSubmitResponse;

    fn request(asked: CommandSubmitRequest) -> client::CommandSubmitRequest {
        client::CommandSubmitRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::CommandSubmitRequest) -> CommandSubmitRequest {
        request.request.into()
    }
}

impl Operation for client::OperationListEndpoint {
    type Asked = OperationListRequest;
    type Answer = Vec<BlimsOperationSummary>;

    fn request(asked: OperationListRequest) -> client::OperationListRequest {
        client::OperationListRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::OperationListRequest) -> OperationListRequest {
        request.request.into()
    }
}

impl Operation for client::OperationClaimNextEndpoint {
    type Asked = OperationClaimNextRequest;
    type Answer = Option<BlimsOperationSummary>;

    fn request(asked: OperationClaimNextRequest) -> client::OperationClaimNextRequest {
        client::OperationClaimNextRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::OperationClaimNextRequest) -> OperationClaimNextRequest {
        request.request.into()
    }
}

impl Operation for client::OperationCompleteEndpoint {
    type Asked = OperationCompleteRequest;
    type Answer = BlimsOperationSummary;

    fn request(asked: OperationCompleteRequest) -> client::OperationCompleteRequest {
        client::OperationCompleteRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::OperationCompleteRequest) -> OperationCompleteRequest {
        request.request.into()
    }
}

impl Operation for client::OperationFailEndpoint {
    type Asked = OperationFailRequest;
    type Answer = BlimsOperationSummary;

    fn request(asked: OperationFailRequest) -> client::OperationFailRequest {
        client::OperationFailRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::OperationFailRequest) -> OperationFailRequest {
        request.request.into()
    }
}

impl Operation for client::OperationRunClaimedEndpoint {
    type Asked = OperationRunClaimedRequest;
    type Answer = BlimsOperationSummary;

    fn request(asked: OperationRunClaimedRequest) -> client::OperationRunClaimedRequest {
        client::OperationRunClaimedRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::OperationRunClaimedRequest) -> OperationRunClaimedRequest {
        request.request.into()
    }
}

impl Operation for client::SchedulerTickEndpoint {
    type Asked = SchedulerTickRequest;
    type Answer = SchedulerTickReport;

    fn request(asked: SchedulerTickRequest) -> client::SchedulerTickRequest {
        client::SchedulerTickRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::SchedulerTickRequest) -> SchedulerTickRequest {
        request.request.into()
    }
}

impl Operation for client::ProjectionDashboardGetEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = DashboardProjection;

    fn request(asked: WorkspaceRequest) -> client::ProjectionDashboardGetRequest {
        client::ProjectionDashboardGetRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProjectionDashboardGetRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::ProjectionWorldGetEndpoint {
    type Asked = WorkspaceRequest;
    type Answer = WorldSnapshot;

    fn request(asked: WorkspaceRequest) -> client::ProjectionWorldGetRequest {
        client::ProjectionWorldGetRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProjectionWorldGetRequest) -> WorkspaceRequest {
        request.request.into()
    }
}

impl Operation for client::ProjectionAiWorkGetEndpoint {
    type Asked = AiWorkListRequest;
    type Answer = Vec<PreparedAiWorkItem>;

    fn request(asked: AiWorkListRequest) -> client::ProjectionAiWorkGetRequest {
        client::ProjectionAiWorkGetRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProjectionAiWorkGetRequest) -> AiWorkListRequest {
        request.request.into()
    }
}

impl Operation for client::ProjectionActivityGetEndpoint {
    type Asked = ActivityListRequest;
    type Answer = Vec<ActivityItem>;

    fn request(asked: ActivityListRequest) -> client::ProjectionActivityGetRequest {
        client::ProjectionActivityGetRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProjectionActivityGetRequest) -> ActivityListRequest {
        request.request.into()
    }
}

impl Operation for client::ProjectionCeoInboxGetEndpoint {
    type Asked = CeoInboxRequest;
    type Answer = Vec<CeoInboxItem>;

    fn request(asked: CeoInboxRequest) -> client::ProjectionCeoInboxGetRequest {
        client::ProjectionCeoInboxGetRequest {
            request: asked.into(),
        }
    }

    fn asked(request: client::ProjectionCeoInboxGetRequest) -> CeoInboxRequest {
        request.request.into()
    }
}

/// A domain request decoded from the checked frame of whichever operation carries it, with
/// the command context when the operation is a command.
pub(crate) trait Request: Sized {
    /// Decode the request `request`'s operation carries.
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse>;
}

fn unsupported_operation() -> bcode_plugin_sdk::ServiceResponse {
    bcode_plugin_sdk::ServiceResponse::error("unsupported_operation", "unsupported Blims operation")
}

fn query<E, T>(
    request: &bcode_plugin_sdk::ServiceRequest,
) -> Result<(T, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse>
where
    E: Operation<Asked = T>,
    E::Request: serde::de::DeserializeOwned,
{
    let request = bcode_plugin_sdk::decode_endpoint_request::<E>(request)?;
    Ok((E::asked(request), None))
}

fn command<E, T>(
    request: &bcode_plugin_sdk::ServiceRequest,
) -> Result<(T, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse>
where
    E: Operation<Asked = Command<T>>,
    E::Request: serde::de::DeserializeOwned,
{
    let request = bcode_plugin_sdk::decode_endpoint_request::<E>(request)?;
    let command = E::asked(request);
    Ok((command.request, command.context))
}

impl Request for WorkspaceRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_COMPANY_STATUS.as_str() {
            return query::<client::CompanyStatusEndpoint, _>(request);
        }
        if operation == wire::OP_COMPANY_CREATE.as_str() {
            return query::<client::CompanyCreateEndpoint, _>(request);
        }
        if operation == wire::OP_COMPANY_LOAD.as_str() {
            return query::<client::CompanyLoadEndpoint, _>(request);
        }
        if operation == wire::OP_COMPANY_PAUSE.as_str() {
            return command::<client::CompanyPauseEndpoint, _>(request);
        }
        if operation == wire::OP_COMPANY_RESUME.as_str() {
            return command::<client::CompanyResumeEndpoint, _>(request);
        }
        if operation == wire::OP_COMPANY_SHUTDOWN.as_str() {
            return command::<client::CompanyShutdownEndpoint, _>(request);
        }
        if operation == wire::OP_AGENT_LIST.as_str() {
            return query::<client::AgentListEndpoint, _>(request);
        }
        if operation == wire::OP_INITIATIVE_LIST.as_str() {
            return query::<client::InitiativeListEndpoint, _>(request);
        }
        if operation == wire::OP_GUIDANCE_LIST.as_str() {
            return query::<client::GuidanceListEndpoint, _>(request);
        }
        if operation == wire::OP_TASK_LIST.as_str() {
            return query::<client::TaskListEndpoint, _>(request);
        }
        if operation == wire::OP_ARTIFACT_LIST.as_str() {
            return query::<client::ArtifactListEndpoint, _>(request);
        }
        if operation == wire::OP_PROPOSAL_LIST.as_str() {
            return query::<client::ProposalListEndpoint, _>(request);
        }
        if operation == wire::OP_WORLD_SNAPSHOT.as_str() {
            return query::<client::WorldSnapshotEndpoint, _>(request);
        }
        if operation == wire::OP_WORLD_AVAILABLE_INTERACTIONS.as_str() {
            return query::<client::WorldAvailableInteractionsEndpoint, _>(request);
        }
        if operation == wire::OP_REPORT_MORNING.as_str() {
            return command::<client::ReportMorningEndpoint, _>(request);
        }
        if operation == wire::OP_EVENT_REBUILD_PROJECTIONS.as_str() {
            return query::<client::EventRebuildProjectionsEndpoint, _>(request);
        }
        if operation == wire::OP_PROJECTION_DASHBOARD_GET.as_str() {
            return query::<client::ProjectionDashboardGetEndpoint, _>(request);
        }
        if operation == wire::OP_PROJECTION_WORLD_GET.as_str() {
            return query::<client::ProjectionWorldGetEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_INSPECT.as_str() {
            return query::<client::AgentInspectEndpoint, _>(request);
        }
        if operation == wire::OP_AGENT_GET_PERMISSION.as_str() {
            return query::<client::AgentGetPermissionEndpoint, _>(request);
        }
        if operation == wire::OP_AGENT_SUSPEND.as_str() {
            return command::<client::AgentSuspendEndpoint, _>(request);
        }
        if operation == wire::OP_AGENT_FIRE.as_str() {
            return command::<client::AgentFireEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentPermissionUpdateRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_SET_PERMISSION.as_str() {
            return command::<client::AgentSetPermissionEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for PermissionEscalationRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_REQUEST_PERMISSION.as_str() {
            return command::<client::AgentRequestPermissionEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ConversationRecordRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_RECORD_CONVERSATION.as_str() {
            return command::<client::AgentRecordConversationEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentHireRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_HIRE.as_str() {
            return command::<client::AgentHireEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentMoveRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_MOVE.as_str() {
            return command::<client::AgentMoveEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentContractUpdateRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_UPDATE_CONTRACT.as_str() {
            return command::<client::AgentUpdateContractEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentTalkPromptRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_AGENT_TALK_PROMPT.as_str() {
            return query::<client::AgentTalkPromptEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for InitiativeCreateRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_INITIATIVE_CREATE.as_str() {
            return command::<client::InitiativeCreateEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for InitiativeInspectRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_INITIATIVE_INSPECT.as_str() {
            return query::<client::InitiativeInspectEndpoint, _>(request);
        }
        if operation == wire::OP_INITIATIVE_PAUSE.as_str() {
            return command::<client::InitiativePauseEndpoint, _>(request);
        }
        if operation == wire::OP_INITIATIVE_RESUME.as_str() {
            return command::<client::InitiativeResumeEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for InitiativeGuidanceRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_INITIATIVE_SET_GUIDANCE.as_str() {
            return command::<client::InitiativeSetGuidanceEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for InitiativePlanPromptRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_INITIATIVE_PLAN_PROMPT.as_str() {
            return query::<client::InitiativePlanPromptEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for InitiativeImportPlanRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_INITIATIVE_IMPORT_PLAN.as_str() {
            return command::<client::InitiativeImportPlanEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for GuidanceSetRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_GUIDANCE_SET.as_str() {
            return command::<client::GuidanceSetEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for TaskInspectRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_TASK_INSPECT.as_str() {
            return query::<client::TaskInspectEndpoint, _>(request);
        }
        if operation == wire::OP_TASK_WORK_PROMPT.as_str() {
            return query::<client::TaskWorkPromptEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for TaskOutcomeRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_TASK_RECORD_OUTCOME.as_str() {
            return command::<client::TaskRecordOutcomeEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ArtifactCreateRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_ARTIFACT_CREATE.as_str() {
            return command::<client::ArtifactCreateEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ArtifactInspectRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_ARTIFACT_INSPECT.as_str() {
            return query::<client::ArtifactInspectEndpoint, _>(request);
        }
        if operation == wire::OP_ARTIFACT_APPROVE.as_str() {
            return command::<client::ArtifactApproveEndpoint, _>(request);
        }
        if operation == wire::OP_ARTIFACT_REJECT.as_str() {
            return command::<client::ArtifactRejectEndpoint, _>(request);
        }
        if operation == wire::OP_ARTIFACT_DEFER.as_str() {
            return command::<client::ArtifactDeferEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ProposalRegisterRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROPOSAL_REGISTER.as_str() {
            return command::<client::ProposalRegisterEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ProposalRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROPOSAL_INSPECT.as_str() {
            return query::<client::ProposalInspectEndpoint, _>(request);
        }
        if operation == wire::OP_PROPOSAL_MARK_READY.as_str() {
            return command::<client::ProposalMarkReadyEndpoint, _>(request);
        }
        if operation == wire::OP_PROPOSAL_APPROVE.as_str() {
            return command::<client::ProposalApproveEndpoint, _>(request);
        }
        if operation == wire::OP_PROPOSAL_REJECT.as_str() {
            return command::<client::ProposalRejectEndpoint, _>(request);
        }
        if operation == wire::OP_PROPOSAL_DEFER.as_str() {
            return command::<client::ProposalDeferEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ProposalRecordPatchRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROPOSAL_RECORD_PATCH.as_str() {
            return command::<client::ProposalRecordPatchEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for WorldMovePlayerRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_WORLD_MOVE_PLAYER.as_str() {
            return command::<client::WorldMovePlayerEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for WorldTickRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_WORLD_TICK.as_str() {
            return command::<client::WorldTickEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for WorldTemplateSelectRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_WORLD_SELECT_TEMPLATE.as_str() {
            return command::<client::WorldSelectTemplateEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for DepartmentReportRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_REPORT_DEPARTMENT.as_str() {
            return query::<client::ReportDepartmentEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AgentReportRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_REPORT_AGENT.as_str() {
            return query::<client::ReportAgentEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for EventListRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_EVENT_LIST.as_str() {
            return query::<client::EventListEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for CommandSubmitRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_COMMAND_SUBMIT.as_str() {
            return query::<client::CommandSubmitEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for OperationListRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_OPERATION_LIST.as_str() {
            return query::<client::OperationListEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for OperationClaimNextRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_OPERATION_CLAIM_NEXT.as_str() {
            return query::<client::OperationClaimNextEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for OperationCompleteRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_OPERATION_COMPLETE.as_str() {
            return query::<client::OperationCompleteEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for OperationFailRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_OPERATION_FAIL.as_str() {
            return query::<client::OperationFailEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for OperationRunClaimedRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_OPERATION_RUN_CLAIMED.as_str() {
            return query::<client::OperationRunClaimedEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for SchedulerTickRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_SCHEDULER_TICK.as_str() {
            return query::<client::SchedulerTickEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for AiWorkListRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROJECTION_AI_WORK_GET.as_str() {
            return query::<client::ProjectionAiWorkGetEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for ActivityListRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROJECTION_ACTIVITY_GET.as_str() {
            return query::<client::ProjectionActivityGetEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

impl Request for CeoInboxRequest {
    fn from_frame(
        request: &bcode_plugin_sdk::ServiceRequest,
    ) -> Result<(Self, Option<CommandContext>), bcode_plugin_sdk::ServiceResponse> {
        let operation = request.operation.as_str();
        if operation == wire::OP_PROJECTION_CEO_INBOX_GET.as_str() {
            return query::<client::ProjectionCeoInboxGetEndpoint, _>(request);
        }
        Err(unsupported_operation())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceo_inbox_item_crosses_the_contract_unchanged() {
        let value: CeoInboxItem = serde_json::from_value(serde_json::json!({"id": "sample", "kind": "sample", "title": "sample", "summary": "sample", "priority": 7, "actor_id": "sample", "action_label": "sample", "action_command": "sample"})).unwrap();
        let wire = wire::CeoInboxItem::from(value.clone());
        assert_eq!(CeoInboxItem::from(wire), value);
    }

    #[test]
    fn ceo_inbox_request_crosses_the_contract_unchanged() {
        let value: CeoInboxRequest =
            serde_json::from_value(serde_json::json!({"working_directory": "sample", "limit": 7}))
                .unwrap();
        let wire = wire::CeoInboxRequest::from(value.clone());
        assert_eq!(CeoInboxRequest::from(wire), value);
    }

    #[test]
    fn activity_item_crosses_the_contract_unchanged() {
        let value: ActivityItem = serde_json::from_value(serde_json::json!({"id": "sample", "event_id": 7, "kind": "sample", "title": "sample", "body": "sample", "actor_id": "sample", "room_id": "sample", "severity": "sample", "action_hint": "sample"})).unwrap();
        let wire = wire::ActivityItem::from(value.clone());
        assert_eq!(ActivityItem::from(wire), value);
    }

    #[test]
    fn activity_list_request_crosses_the_contract_unchanged() {
        let value: ActivityListRequest =
            serde_json::from_value(serde_json::json!({"working_directory": "sample", "limit": 7}))
                .unwrap();
        let wire = wire::ActivityListRequest::from(value.clone());
        assert_eq!(ActivityListRequest::from(wire), value);
    }

    #[test]
    fn prepared_ai_work_item_crosses_the_contract_unchanged() {
        let value: PreparedAiWorkItem = serde_json::from_value(serde_json::json!({"id": "sample", "operation_id": "sample", "kind": "sample", "agent_id": "sample", "task_id": "sample", "prompt": "sample"})).unwrap();
        let wire = wire::PreparedAiWorkItem::from(value.clone());
        assert_eq!(PreparedAiWorkItem::from(wire), value);
    }

    #[test]
    fn ai_work_list_request_crosses_the_contract_unchanged() {
        let value: AiWorkListRequest =
            serde_json::from_value(serde_json::json!({"working_directory": "sample", "limit": 7}))
                .unwrap();
        let wire = wire::AiWorkListRequest::from(value.clone());
        assert_eq!(AiWorkListRequest::from(wire), value);
    }

    #[test]
    fn dashboard_projection_crosses_the_contract_unchanged() {
        let value: DashboardProjection = serde_json::from_value(serde_json::json!({"initiatives": [{"id": "sample", "title": "sample", "description": "sample", "status": "sample", "priority": 7}], "tasks": [{"id": "sample", "initiative_id": "sample", "title": "sample", "description": "sample", "status": "sample", "assigned_agent_id": "sample", "rationale": "sample", "blocker": "sample", "priority": 7}], "proposals": [{"id": "sample", "task_id": "sample", "initiative_id": "sample", "agent_id": "sample", "session_id": "sample", "worktree_path": "sample", "branch": "sample", "status": "sample", "summary": "sample", "validation_notes": "sample"}], "artifacts": [{"id": "sample", "initiative_id": "sample", "kind": "sample", "title": "sample", "status": "sample"}], "guidance": [{"id": "sample", "guidance": "sample", "strength": "sample", "active": true}], "latest_event_id": 7, "refreshed_by_operation_id": "sample"})).unwrap();
        let wire = wire::DashboardProjection::from(value.clone());
        assert_eq!(DashboardProjection::from(wire), value);
    }

    #[test]
    fn guidance_summary_crosses_the_contract_unchanged() {
        let value: GuidanceSummary = serde_json::from_value(serde_json::json!({"id": "sample", "guidance": "sample", "strength": "sample", "active": true})).unwrap();
        let wire = wire::GuidanceSummary::from(value.clone());
        assert_eq!(GuidanceSummary::from(wire), value);
    }

    #[test]
    fn artifact_summary_crosses_the_contract_unchanged() {
        let value: ArtifactSummary = serde_json::from_value(serde_json::json!({"id": "sample", "initiative_id": "sample", "kind": "sample", "title": "sample", "status": "sample"})).unwrap();
        let wire = wire::ArtifactSummary::from(value.clone());
        assert_eq!(ArtifactSummary::from(wire), value);
    }

    #[test]
    fn work_proposal_summary_crosses_the_contract_unchanged() {
        let value: WorkProposalSummary = serde_json::from_value(serde_json::json!({"id": "sample", "task_id": "sample", "initiative_id": "sample", "agent_id": "sample", "session_id": "sample", "worktree_path": "sample", "branch": "sample", "status": "sample", "summary": "sample", "validation_notes": "sample"})).unwrap();
        let wire = wire::WorkProposalSummary::from(value.clone());
        assert_eq!(WorkProposalSummary::from(wire), value);
    }

    #[test]
    fn task_summary_crosses_the_contract_unchanged() {
        let value: TaskSummary = serde_json::from_value(serde_json::json!({"id": "sample", "initiative_id": "sample", "title": "sample", "description": "sample", "status": "sample", "assigned_agent_id": "sample", "rationale": "sample", "blocker": "sample", "priority": 7})).unwrap();
        let wire = wire::TaskSummary::from(value.clone());
        assert_eq!(TaskSummary::from(wire), value);
    }

    #[test]
    fn initiative_summary_crosses_the_contract_unchanged() {
        let value: InitiativeSummary = serde_json::from_value(serde_json::json!({"id": "sample", "title": "sample", "description": "sample", "status": "sample", "priority": 7})).unwrap();
        let wire = wire::InitiativeSummary::from(value.clone());
        assert_eq!(InitiativeSummary::from(wire), value);
    }

    #[test]
    fn scheduler_tick_report_crosses_the_contract_unchanged() {
        let value: SchedulerTickReport = serde_json::from_value(serde_json::json!({"claimed": [{"id": "sample", "command_id": "sample", "actor": "sample", "frontend_id": "sample", "kind": "sample", "priority": "sample", "status": "sample", "result_event_id": 7, "error": "sample"}], "completed": [{"id": "sample", "command_id": "sample", "actor": "sample", "frontend_id": "sample", "kind": "sample", "priority": "sample", "status": "sample", "result_event_id": 7, "error": "sample"}], "failed": [{"id": "sample", "command_id": "sample", "actor": "sample", "frontend_id": "sample", "kind": "sample", "priority": "sample", "status": "sample", "result_event_id": 7, "error": "sample"}]})).unwrap();
        let wire = wire::SchedulerTickReport::from(value.clone());
        assert_eq!(SchedulerTickReport::from(wire), value);
    }

    #[test]
    fn blims_operation_summary_crosses_the_contract_unchanged() {
        let value: BlimsOperationSummary = serde_json::from_value(serde_json::json!({"id": "sample", "command_id": "sample", "actor": "sample", "frontend_id": "sample", "kind": "sample", "priority": "sample", "status": "sample", "result_event_id": 7, "error": "sample"})).unwrap();
        let wire = wire::BlimsOperationSummary::from(value.clone());
        assert_eq!(BlimsOperationSummary::from(wire), value);
    }

    #[test]
    fn scheduler_tick_request_crosses_the_contract_unchanged() {
        let value: SchedulerTickRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "worker_id": "sample", "limit": 7, "lease_ms": 7})).unwrap();
        let wire = wire::SchedulerTickRequest::from(value.clone());
        assert_eq!(SchedulerTickRequest::from(wire), value);
    }

    #[test]
    fn operation_run_claimed_request_crosses_the_contract_unchanged() {
        let value: OperationRunClaimedRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "operation_id": "sample"}),
        )
        .unwrap();
        let wire = wire::OperationRunClaimedRequest::from(value.clone());
        assert_eq!(OperationRunClaimedRequest::from(wire), value);
    }

    #[test]
    fn operation_fail_request_crosses_the_contract_unchanged() {
        let value: OperationFailRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "operation_id": "sample", "error": "sample"})).unwrap();
        let wire = wire::OperationFailRequest::from(value.clone());
        assert_eq!(OperationFailRequest::from(wire), value);
    }

    #[test]
    fn operation_complete_request_crosses_the_contract_unchanged() {
        let value: OperationCompleteRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "operation_id": "sample"}),
        )
        .unwrap();
        let wire = wire::OperationCompleteRequest::from(value.clone());
        assert_eq!(OperationCompleteRequest::from(wire), value);
    }

    #[test]
    fn operation_claim_next_request_crosses_the_contract_unchanged() {
        let value: OperationClaimNextRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "worker_id": "sample", "lease_ms": 7})).unwrap();
        let wire = wire::OperationClaimNextRequest::from(value.clone());
        assert_eq!(OperationClaimNextRequest::from(wire), value);
    }

    #[test]
    fn operation_list_request_crosses_the_contract_unchanged() {
        let value: OperationListRequest =
            serde_json::from_value(serde_json::json!({"working_directory": "sample", "limit": 7}))
                .unwrap();
        let wire = wire::OperationListRequest::from(value.clone());
        assert_eq!(OperationListRequest::from(wire), value);
    }

    #[test]
    fn command_submit_response_crosses_the_contract_unchanged() {
        let value: CommandSubmitResponse = serde_json::from_value(serde_json::json!({"command_id": "sample", "operation_id": "sample", "status": "queued", "priority": "interactive"})).unwrap();
        let wire = wire::CommandSubmitResponse::from(value.clone());
        assert_eq!(CommandSubmitResponse::from(wire), value);
    }

    #[test]
    fn blims_operation_priority_crosses_the_contract_unchanged() {
        let value: BlimsOperationPriority =
            serde_json::from_value(serde_json::json!("interactive")).unwrap();
        let wire = wire::BlimsOperationPriority::from(value);
        assert_eq!(BlimsOperationPriority::from(wire), value);
    }

    #[test]
    fn blims_operation_status_crosses_the_contract_unchanged() {
        let value: BlimsOperationStatus =
            serde_json::from_value(serde_json::json!("queued")).unwrap();
        let wire = wire::BlimsOperationStatus::from(value);
        assert_eq!(BlimsOperationStatus::from(wire), value);
    }

    #[test]
    fn command_submit_request_crosses_the_contract_unchanged() {
        let value: CommandSubmitRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "command_id": "sample", "actor": "sample", "frontend_id": "sample", "session_id": "sample", "expected_latest_event_id": 7, "command": {"type": "refresh_dashboard"}})).unwrap();
        let wire = wire::CommandSubmitRequest::from(value.clone());
        assert_eq!(CommandSubmitRequest::from(wire), value);
    }

    #[test]
    fn blims_command_crosses_the_contract_unchanged() {
        let value: BlimsCommand =
            serde_json::from_value(serde_json::json!({"type": "refresh_dashboard"})).unwrap();
        let wire = wire::BlimsCommand::from(value.clone());
        assert_eq!(BlimsCommand::from(wire), value);
    }

    #[test]
    fn projection_rebuild_report_crosses_the_contract_unchanged() {
        let value: ProjectionRebuildReport = serde_json::from_value(serde_json::json!({"events_replayed": 7, "initiatives_projected": 7, "guidance_projected": 7, "artifacts_projected": 7, "proposals_projected": 7, "tasks_projected": 7, "agents_projected": 7, "departments_projected": 7, "teams_projected": 7, "rooms_projected": 7, "lifecycle_status": "sample"})).unwrap();
        let wire = wire::ProjectionRebuildReport::from(value.clone());
        assert_eq!(ProjectionRebuildReport::from(wire), value);
    }

    #[test]
    fn blims_event_summary_crosses_the_contract_unchanged() {
        let value: BlimsEventSummary = serde_json::from_value(serde_json::json!({"id": 7, "event_version": 7, "company_id": "sample", "kind": "sample", "summary": "sample", "payload_json": "sample", "correlation_id": "sample", "causation_id": "sample"})).unwrap();
        let wire = wire::BlimsEventSummary::from(value.clone());
        assert_eq!(BlimsEventSummary::from(wire), value);
    }

    #[test]
    fn event_list_request_crosses_the_contract_unchanged() {
        let value: EventListRequest =
            serde_json::from_value(serde_json::json!({"working_directory": "sample", "limit": 7}))
                .unwrap();
        let wire = wire::EventListRequest::from(value.clone());
        assert_eq!(EventListRequest::from(wire), value);
    }

    #[test]
    fn agent_report_crosses_the_contract_unchanged() {
        let value: AgentReport = serde_json::from_value(
            serde_json::json!({"title": "sample", "agent_id": "sample", "bullets": ["sample"]}),
        )
        .unwrap();
        let wire = wire::AgentReport::from(value.clone());
        assert_eq!(AgentReport::from(wire), value);
    }

    #[test]
    fn agent_report_request_crosses_the_contract_unchanged() {
        let value: AgentReportRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "agent_id": "sample"}),
        )
        .unwrap();
        let wire = wire::AgentReportRequest::from(value.clone());
        assert_eq!(AgentReportRequest::from(wire), value);
    }

    #[test]
    fn department_report_crosses_the_contract_unchanged() {
        let value: DepartmentReport = serde_json::from_value(serde_json::json!({"title": "sample", "department_id": "sample", "bullets": ["sample"]})).unwrap();
        let wire = wire::DepartmentReport::from(value.clone());
        assert_eq!(DepartmentReport::from(wire), value);
    }

    #[test]
    fn department_report_request_crosses_the_contract_unchanged() {
        let value: DepartmentReportRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "department_id": "sample"}),
        )
        .unwrap();
        let wire = wire::DepartmentReportRequest::from(value.clone());
        assert_eq!(DepartmentReportRequest::from(wire), value);
    }

    #[test]
    fn morning_report_crosses_the_contract_unchanged() {
        let value: MorningReport =
            serde_json::from_value(serde_json::json!({"title": "sample", "bullets": ["sample"]}))
                .unwrap();
        let wire = wire::MorningReport::from(value.clone());
        assert_eq!(MorningReport::from(wire), value);
    }

    #[test]
    fn world_template_select_request_crosses_the_contract_unchanged() {
        let value: WorldTemplateSelectRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "template_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::WorldTemplateSelectRequest::from(value.clone());
        assert_eq!(WorldTemplateSelectRequest::from(wire), value);
    }

    #[test]
    fn world_template_summary_crosses_the_contract_unchanged() {
        let value: WorldTemplateSummary = serde_json::from_value(serde_json::json!({"id": "sample", "name": "sample", "description": "sample", "rooms": 7, "flavor": "sample"})).unwrap();
        let wire = wire::WorldTemplateSummary::from(value.clone());
        assert_eq!(WorldTemplateSummary::from(wire), value);
    }

    #[test]
    fn world_tick_request_crosses_the_contract_unchanged() {
        let value: WorldTickRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "tick_id": "sample", "now_ms": 7, "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::WorldTickRequest::from(value.clone());
        assert_eq!(WorldTickRequest::from(wire), value);
    }

    #[test]
    fn available_interactions_crosses_the_contract_unchanged() {
        let value: AvailableInteractions = serde_json::from_value(serde_json::json!({"room_id": "sample", "interactions": [{"id": "sample", "label": "sample", "command": "sample", "source": "sample"}]})).unwrap();
        let wire = wire::AvailableInteractions::from(value.clone());
        assert_eq!(AvailableInteractions::from(wire), value);
    }

    #[test]
    fn world_interaction_crosses_the_contract_unchanged() {
        let value: WorldInteraction = serde_json::from_value(serde_json::json!({"id": "sample", "label": "sample", "command": "sample", "source": "sample"})).unwrap();
        let wire = wire::WorldInteraction::from(value.clone());
        assert_eq!(WorldInteraction::from(wire), value);
    }

    #[test]
    fn world_move_player_request_crosses_the_contract_unchanged() {
        let value: WorldMovePlayerRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "room_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::WorldMovePlayerRequest::from(value.clone());
        assert_eq!(WorldMovePlayerRequest::from(wire), value);
    }

    #[test]
    fn world_snapshot_crosses_the_contract_unchanged() {
        let value: WorldSnapshot = serde_json::from_value(serde_json::json!({"theme": "sample", "template_id": "sample", "width": 7, "height": 7, "player_name": "sample", "rooms": [{"id": "sample", "name": "sample", "purpose": "sample", "room_kind": "sample", "productivity_modifier": 7, "x": 7, "y": 7, "symbol": "sample", "color": "sample"}], "agents": [{"id": "sample", "name": "sample", "role": "sample", "status": "sample", "room_id": "sample"}]})).unwrap();
        let wire = wire::WorldSnapshot::from(value.clone());
        assert_eq!(WorldSnapshot::from(wire), value);
    }

    #[test]
    fn agent_snapshot_crosses_the_contract_unchanged() {
        let value: AgentSnapshot = serde_json::from_value(serde_json::json!({"id": "sample", "name": "sample", "role": "sample", "status": "sample", "room_id": "sample"})).unwrap();
        let wire = wire::AgentSnapshot::from(value.clone());
        assert_eq!(AgentSnapshot::from(wire), value);
    }

    #[test]
    fn room_snapshot_crosses_the_contract_unchanged() {
        let value: RoomSnapshot = serde_json::from_value(serde_json::json!({"id": "sample", "name": "sample", "purpose": "sample", "room_kind": "sample", "productivity_modifier": 7, "x": 7, "y": 7, "symbol": "sample", "color": "sample"})).unwrap();
        let wire = wire::RoomSnapshot::from(value.clone());
        assert_eq!(RoomSnapshot::from(wire), value);
    }

    #[test]
    fn proposal_record_patch_request_crosses_the_contract_unchanged() {
        let value: ProposalRecordPatchRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "proposal_id": "sample", "patch": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ProposalRecordPatchRequest::from(value.clone());
        assert_eq!(ProposalRecordPatchRequest::from(wire), value);
    }

    #[test]
    fn proposal_request_crosses_the_contract_unchanged() {
        let value: ProposalRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "proposal_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ProposalRequest::from(value.clone());
        assert_eq!(ProposalRequest::from(wire), value);
    }

    #[test]
    fn proposal_register_request_crosses_the_contract_unchanged() {
        let value: ProposalRegisterRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "task_id": "sample", "session_id": "sample", "worktree_path": "sample", "branch": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ProposalRegisterRequest::from(value.clone());
        assert_eq!(ProposalRegisterRequest::from(wire), value);
    }

    #[test]
    fn artifact_inspect_request_crosses_the_contract_unchanged() {
        let value: ArtifactInspectRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "artifact_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ArtifactInspectRequest::from(value.clone());
        assert_eq!(ArtifactInspectRequest::from(wire), value);
    }

    #[test]
    fn artifact_detail_crosses_the_contract_unchanged() {
        let value: ArtifactDetail = serde_json::from_value(serde_json::json!({"id": "sample", "initiative_id": "sample", "kind": "sample", "title": "sample", "status": "sample", "payload_json": "sample"})).unwrap();
        let wire = wire::ArtifactDetail::from(value.clone());
        assert_eq!(ArtifactDetail::from(wire), value);
    }

    #[test]
    fn artifact_create_request_crosses_the_contract_unchanged() {
        let value: ArtifactCreateRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "initiative_id": "sample", "kind": "sample", "title": "sample", "payload_json": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ArtifactCreateRequest::from(value.clone());
        assert_eq!(ArtifactCreateRequest::from(wire), value);
    }

    #[test]
    fn agent_stats_record_crosses_the_contract_unchanged() {
        let value: AgentStatsRecord = serde_json::from_value(serde_json::json!({"agent_id": "sample", "traits": "sample", "skills": "sample", "energy": 7, "morale": 7, "focus": 7, "confidence": 7, "speed_modifier": 7, "quality_modifier": 7, "risk_modifier": 7, "creativity_modifier": 7, "persistence_modifier": 7, "collaboration_modifier": 7})).unwrap();
        let wire = wire::AgentStatsRecord::from(value.clone());
        assert_eq!(AgentStatsRecord::from(wire), value);
    }

    #[test]
    fn task_outcome_request_crosses_the_contract_unchanged() {
        let value: TaskOutcomeRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "task_id": "sample", "success": true, "summary": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::TaskOutcomeRequest::from(value.clone());
        assert_eq!(TaskOutcomeRequest::from(wire), value);
    }

    #[test]
    fn task_work_prompt_crosses_the_contract_unchanged() {
        let value: TaskWorkPrompt = serde_json::from_value(
            serde_json::json!({"task_id": "sample", "agent_id": "sample", "prompt": "sample"}),
        )
        .unwrap();
        let wire = wire::TaskWorkPrompt::from(value.clone());
        assert_eq!(TaskWorkPrompt::from(wire), value);
    }

    #[test]
    fn task_inspect_request_crosses_the_contract_unchanged() {
        let value: TaskInspectRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "task_id": "sample"}),
        )
        .unwrap();
        let wire = wire::TaskInspectRequest::from(value.clone());
        assert_eq!(TaskInspectRequest::from(wire), value);
    }

    #[test]
    fn guidance_set_request_crosses_the_contract_unchanged() {
        let value: GuidanceSetRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "guidance": "sample", "strength": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::GuidanceSetRequest::from(value.clone());
        assert_eq!(GuidanceSetRequest::from(wire), value);
    }

    #[test]
    fn ai_initiative_plan_crosses_the_contract_unchanged() {
        let value: AiInitiativePlan = serde_json::from_value(serde_json::json!({"summary": "sample", "acceptance_criteria": ["sample"], "tasks": [{"title": "sample", "description": "sample", "suggested_agent_id": "sample", "rationale": "sample", "priority": 7}], "risks": ["sample"], "questions": ["sample"], "cozy_game_opportunities": ["sample"]})).unwrap();
        let wire = wire::AiInitiativePlan::from(value.clone());
        assert_eq!(AiInitiativePlan::from(wire), value);
    }

    #[test]
    fn ai_task_proposal_crosses_the_contract_unchanged() {
        let value: AiTaskProposal = serde_json::from_value(serde_json::json!({"title": "sample", "description": "sample", "suggested_agent_id": "sample", "rationale": "sample", "priority": 7})).unwrap();
        let wire = wire::AiTaskProposal::from(value.clone());
        assert_eq!(AiTaskProposal::from(wire), value);
    }

    #[test]
    fn initiative_import_plan_request_crosses_the_contract_unchanged() {
        let value: InitiativeImportPlanRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "initiative_id": "sample", "plan": {"summary": "sample", "acceptance_criteria": ["sample"], "tasks": [{"title": "sample", "description": "sample", "suggested_agent_id": "sample", "rationale": "sample", "priority": 7}], "risks": ["sample"], "questions": ["sample"], "cozy_game_opportunities": ["sample"]}, "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::InitiativeImportPlanRequest::from(value.clone());
        assert_eq!(InitiativeImportPlanRequest::from(wire), value);
    }

    #[test]
    fn initiative_planning_prompt_crosses_the_contract_unchanged() {
        let value: InitiativePlanningPrompt = serde_json::from_value(
            serde_json::json!({"initiative_id": "sample", "prompt": "sample"}),
        )
        .unwrap();
        let wire = wire::InitiativePlanningPrompt::from(value.clone());
        assert_eq!(InitiativePlanningPrompt::from(wire), value);
    }

    #[test]
    fn initiative_plan_prompt_request_crosses_the_contract_unchanged() {
        let value: InitiativePlanPromptRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "initiative_id": "sample"}),
        )
        .unwrap();
        let wire = wire::InitiativePlanPromptRequest::from(value.clone());
        assert_eq!(InitiativePlanPromptRequest::from(wire), value);
    }

    #[test]
    fn initiative_guidance_request_crosses_the_contract_unchanged() {
        let value: InitiativeGuidanceRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "initiative_id": "sample", "guidance": "sample", "strength": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::InitiativeGuidanceRequest::from(value.clone());
        assert_eq!(InitiativeGuidanceRequest::from(wire), value);
    }

    #[test]
    fn initiative_inspect_request_crosses_the_contract_unchanged() {
        let value: InitiativeInspectRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "initiative_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::InitiativeInspectRequest::from(value.clone());
        assert_eq!(InitiativeInspectRequest::from(wire), value);
    }

    #[test]
    fn initiative_create_request_crosses_the_contract_unchanged() {
        let value: InitiativeCreateRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "title": "sample", "description": "sample", "priority": 7, "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::InitiativeCreateRequest::from(value.clone());
        assert_eq!(InitiativeCreateRequest::from(wire), value);
    }

    #[test]
    fn agent_talk_prompt_crosses_the_contract_unchanged() {
        let value: AgentTalkPrompt = serde_json::from_value(serde_json::json!({"agent_id": "sample", "conversation_id": "sample", "prompt": "sample"})).unwrap();
        let wire = wire::AgentTalkPrompt::from(value.clone());
        assert_eq!(AgentTalkPrompt::from(wire), value);
    }

    #[test]
    fn agent_talk_prompt_request_crosses_the_contract_unchanged() {
        let value: AgentTalkPromptRequest = serde_json::from_value(
            serde_json::json!({"working_directory": "sample", "agent_id": "sample"}),
        )
        .unwrap();
        let wire = wire::AgentTalkPromptRequest::from(value.clone());
        assert_eq!(AgentTalkPromptRequest::from(wire), value);
    }

    #[test]
    fn agent_contract_update_request_crosses_the_contract_unchanged() {
        let value: AgentContractUpdateRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "responsibilities": "sample", "restrictions": "sample", "escalation": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::AgentContractUpdateRequest::from(value.clone());
        assert_eq!(AgentContractUpdateRequest::from(wire), value);
    }

    #[test]
    fn agent_move_request_crosses_the_contract_unchanged() {
        let value: AgentMoveRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "room_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::AgentMoveRequest::from(value.clone());
        assert_eq!(AgentMoveRequest::from(wire), value);
    }

    #[test]
    fn agent_hire_request_crosses_the_contract_unchanged() {
        let value: AgentHireRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "name": "sample", "role": "sample", "room_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::AgentHireRequest::from(value.clone());
        assert_eq!(AgentHireRequest::from(wire), value);
    }

    #[test]
    fn conversation_record_crosses_the_contract_unchanged() {
        let value: ConversationRecord = serde_json::from_value(serde_json::json!({"id": "sample", "agent_id": "sample", "session_id": "sample", "status": "sample", "summary": "sample"})).unwrap();
        let wire = wire::ConversationRecord::from(value.clone());
        assert_eq!(ConversationRecord::from(wire), value);
    }

    #[test]
    fn conversation_record_request_crosses_the_contract_unchanged() {
        let value: ConversationRecordRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "conversation_id": "sample", "agent_id": "sample", "session_id": "sample", "summary": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::ConversationRecordRequest::from(value.clone());
        assert_eq!(ConversationRecordRequest::from(wire), value);
    }

    #[test]
    fn permission_escalation_record_crosses_the_contract_unchanged() {
        let value: PermissionEscalationRecord = serde_json::from_value(serde_json::json!({"id": "sample", "agent_id": "sample", "category": "sample", "requested_policy": "sample", "reason": "sample", "status": "sample"})).unwrap();
        let wire = wire::PermissionEscalationRecord::from(value.clone());
        assert_eq!(PermissionEscalationRecord::from(wire), value);
    }

    #[test]
    fn permission_escalation_request_crosses_the_contract_unchanged() {
        let value: PermissionEscalationRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "category": "sample", "requested_policy": "sample", "reason": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::PermissionEscalationRequest::from(value.clone());
        assert_eq!(PermissionEscalationRequest::from(wire), value);
    }

    #[test]
    fn agent_permission_update_request_crosses_the_contract_unchanged() {
        let value: AgentPermissionUpdateRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "bcode_agent_id": "sample", "command": "sample", "read": "sample", "write": "sample", "edit": "sample", "external_directory": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::AgentPermissionUpdateRequest::from(value.clone());
        assert_eq!(AgentPermissionUpdateRequest::from(wire), value);
    }

    #[test]
    fn agent_permission_record_crosses_the_contract_unchanged() {
        let value: AgentPermissionRecord = serde_json::from_value(serde_json::json!({"agent_id": "sample", "bcode_agent_id": "sample", "command": "sample", "read": "sample", "write": "sample", "edit": "sample", "external_directory": "sample"})).unwrap();
        let wire = wire::AgentPermissionRecord::from(value.clone());
        assert_eq!(AgentPermissionRecord::from(wire), value);
    }

    #[test]
    fn agent_request_crosses_the_contract_unchanged() {
        let value: AgentRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "agent_id": "sample", "correlation_id": "sample", "causation_id": "sample", "expected_latest_event_id": 7})).unwrap();
        let wire = wire::AgentRequest::from(value.clone());
        assert_eq!(AgentRequest::from(wire), value);
    }

    #[test]
    fn company_status_crosses_the_contract_unchanged() {
        let value: CompanyStatus = serde_json::from_value(serde_json::json!({"state": "not_started", "message": "sample", "daemon_connected": true, "state_root": "sample", "database_path": "sample", "lifecycle_status": "sample", "daemon_namespace": "sample", "daemon_metadata_path": "sample", "compatibility": "sample"})).unwrap();
        let wire = wire::CompanyStatus::from(value.clone());
        assert_eq!(CompanyStatus::from(wire), value);
    }

    #[test]
    fn company_lifecycle_state_crosses_the_contract_unchanged() {
        let value: CompanyLifecycleState =
            serde_json::from_value(serde_json::json!("not_started")).unwrap();
        let wire = wire::CompanyLifecycleState::from(value.clone());
        assert_eq!(CompanyLifecycleState::from(wire), value);
    }

    #[test]
    fn workspace_request_crosses_the_contract_unchanged() {
        let value: WorkspaceRequest = serde_json::from_value(serde_json::json!({"working_directory": "sample", "expected_latest_event_id": 7, "correlation_id": "sample", "causation_id": "sample"})).unwrap();
        let wire = wire::WorkspaceRequest::from(value.clone());
        assert_eq!(WorkspaceRequest::from(wire), value);
    }
}
