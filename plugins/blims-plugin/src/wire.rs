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
