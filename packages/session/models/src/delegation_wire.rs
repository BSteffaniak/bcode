//! Conversions between the native delegation domain types and `native-delegation/v1`'s
//! generated wire types, and the operations that carry them.
//!
//! The host, the harness plugin and the session store keep the domain types: their validation
//! and methods, and the forms the session stores. A delegation request is stored inside the
//! queue event that enqueues it, and the queue and ledger are stored whole, so the domain types
//! keep their serde forms and only the contract carries the generated types. Every conversion
//! is total; a path that is not UTF-8 crosses as its lossy text (JSON cannot carry it either).

use std::path::{Path, PathBuf};

use crate::SessionId;
use crate::native_delegation_bpdl::native_delegation as wire;

fn into_all<T, U: From<T>>(values: Vec<T>) -> Vec<U> {
    values.into_iter().map(U::from).collect()
}

fn path_text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

impl From<crate::delegation::SessionDelegationPermissions> for wire::SessionDelegationPermissions {
    fn from(value: crate::delegation::SessionDelegationPermissions) -> Self {
        match value {
            crate::delegation::SessionDelegationPermissions::Inherit => Self::Inherit,
            crate::delegation::SessionDelegationPermissions::AgentProfile => Self::AgentProfile,
            crate::delegation::SessionDelegationPermissions::AlwaysAsk => Self::AlwaysAsk,
        }
    }
}

impl From<wire::SessionDelegationPermissions> for crate::delegation::SessionDelegationPermissions {
    fn from(value: wire::SessionDelegationPermissions) -> Self {
        match value {
            wire::SessionDelegationPermissions::Inherit => Self::Inherit,
            wire::SessionDelegationPermissions::AgentProfile => Self::AgentProfile,
            wire::SessionDelegationPermissions::AlwaysAsk => Self::AlwaysAsk,
        }
    }
}

impl From<crate::delegation::NativeWaitUntil> for wire::NativeWaitUntil {
    fn from(value: crate::delegation::NativeWaitUntil) -> Self {
        match value {
            crate::delegation::NativeWaitUntil::Any => Self::Any,
            crate::delegation::NativeWaitUntil::All => Self::All,
        }
    }
}

impl From<wire::NativeWaitUntil> for crate::delegation::NativeWaitUntil {
    fn from(value: wire::NativeWaitUntil) -> Self {
        match value {
            wire::NativeWaitUntil::Any => Self::Any,
            wire::NativeWaitUntil::All => Self::All,
        }
    }
}

impl From<crate::delegation::NativeChildStatus> for wire::NativeChildStatus {
    fn from(value: crate::delegation::NativeChildStatus) -> Self {
        match value {
            crate::delegation::NativeChildStatus::Running => Self::Running,
            crate::delegation::NativeChildStatus::NeedsAttention => Self::NeedsAttention,
            crate::delegation::NativeChildStatus::Settled => Self::Settled,
            crate::delegation::NativeChildStatus::Failed => Self::Failed,
            crate::delegation::NativeChildStatus::FailedTransient => Self::FailedTransient,
            crate::delegation::NativeChildStatus::Interrupted => Self::Interrupted,
            crate::delegation::NativeChildStatus::Unknown => Self::Unknown,
            crate::delegation::NativeChildStatus::Queued => Self::Queued,
            crate::delegation::NativeChildStatus::Blocked => Self::Blocked,
            crate::delegation::NativeChildStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<wire::NativeChildStatus> for crate::delegation::NativeChildStatus {
    fn from(value: wire::NativeChildStatus) -> Self {
        match value {
            wire::NativeChildStatus::Running => Self::Running,
            wire::NativeChildStatus::NeedsAttention => Self::NeedsAttention,
            wire::NativeChildStatus::Settled => Self::Settled,
            wire::NativeChildStatus::Failed => Self::Failed,
            wire::NativeChildStatus::FailedTransient => Self::FailedTransient,
            wire::NativeChildStatus::Interrupted => Self::Interrupted,
            wire::NativeChildStatus::Unknown => Self::Unknown,
            wire::NativeChildStatus::Queued => Self::Queued,
            wire::NativeChildStatus::Blocked => Self::Blocked,
            wire::NativeChildStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<crate::delegation::NativePendingKind> for wire::NativePendingKind {
    fn from(value: crate::delegation::NativePendingKind) -> Self {
        match value {
            crate::delegation::NativePendingKind::Permission => Self::Permission,
            crate::delegation::NativePendingKind::Question => Self::Question,
        }
    }
}

impl From<wire::NativePendingKind> for crate::delegation::NativePendingKind {
    fn from(value: wire::NativePendingKind) -> Self {
        match value {
            wire::NativePendingKind::Permission => Self::Permission,
            wire::NativePendingKind::Question => Self::Question,
        }
    }
}

impl From<crate::outcome_ledger::OutcomeState> for wire::OutcomeState {
    fn from(value: crate::outcome_ledger::OutcomeState) -> Self {
        match value {
            crate::outcome_ledger::OutcomeState::NotStarted => Self::NotStarted,
            crate::outcome_ledger::OutcomeState::InProgress => Self::InProgress,
            crate::outcome_ledger::OutcomeState::Delivered => Self::Delivered,
            crate::outcome_ledger::OutcomeState::Blocked => Self::Blocked,
        }
    }
}

impl From<wire::OutcomeState> for crate::outcome_ledger::OutcomeState {
    fn from(value: wire::OutcomeState) -> Self {
        match value {
            wire::OutcomeState::NotStarted => Self::NotStarted,
            wire::OutcomeState::InProgress => Self::InProgress,
            wire::OutcomeState::Delivered => Self::Delivered,
            wire::OutcomeState::Blocked => Self::Blocked,
        }
    }
}

impl From<crate::delegation_queue::NativeDequeueAction> for wire::NativeDequeueAction {
    fn from(value: crate::delegation_queue::NativeDequeueAction) -> Self {
        match value {
            crate::delegation_queue::NativeDequeueAction::Cancel => Self::Cancel,
            crate::delegation_queue::NativeDequeueAction::Reprioritize => Self::Reprioritize,
        }
    }
}

impl From<wire::NativeDequeueAction> for crate::delegation_queue::NativeDequeueAction {
    fn from(value: wire::NativeDequeueAction) -> Self {
        match value {
            wire::NativeDequeueAction::Cancel => Self::Cancel,
            wire::NativeDequeueAction::Reprioritize => Self::Reprioritize,
        }
    }
}

impl From<crate::delegation_queue::DelegationTaskState> for wire::DelegationTaskState {
    fn from(value: crate::delegation_queue::DelegationTaskState) -> Self {
        match value {
            crate::delegation_queue::DelegationTaskState::Queued => Self::Queued,
            crate::delegation_queue::DelegationTaskState::Blocked => Self::Blocked,
            crate::delegation_queue::DelegationTaskState::Started => Self::Started,
            crate::delegation_queue::DelegationTaskState::Cancelled => Self::Cancelled,
        }
    }
}

impl From<wire::DelegationTaskState> for crate::delegation_queue::DelegationTaskState {
    fn from(value: wire::DelegationTaskState) -> Self {
        match value {
            wire::DelegationTaskState::Queued => Self::Queued,
            wire::DelegationTaskState::Blocked => Self::Blocked,
            wire::DelegationTaskState::Started => Self::Started,
            wire::DelegationTaskState::Cancelled => Self::Cancelled,
        }
    }
}

impl From<crate::delegation::NativeDelegationLimits> for wire::NativeDelegationLimits {
    fn from(value: crate::delegation::NativeDelegationLimits) -> Self {
        Self {
            max_depth: value.max_depth,
            max_active_children: value.max_active_children,
            min_free_disk_bytes: value.min_free_disk_bytes,
        }
    }
}

impl From<wire::NativeDelegationLimits> for crate::delegation::NativeDelegationLimits {
    fn from(value: wire::NativeDelegationLimits) -> Self {
        Self {
            max_depth: value.max_depth,
            max_active_children: value.max_active_children,
            min_free_disk_bytes: value.min_free_disk_bytes,
        }
    }
}

impl From<crate::delegation::NativeWorktreeCreation> for wire::NativeWorktreeCreation {
    fn from(value: crate::delegation::NativeWorktreeCreation) -> Self {
        Self { name: value.name }
    }
}

impl From<wire::NativeWorktreeCreation> for crate::delegation::NativeWorktreeCreation {
    fn from(value: wire::NativeWorktreeCreation) -> Self {
        Self { name: value.name }
    }
}

impl From<crate::delegation::NativeDelegateRequest> for wire::NativeDelegateRequest {
    fn from(value: crate::delegation::NativeDelegateRequest) -> Self {
        Self {
            child_id: value.child_id.into(),
            title: value.title,
            prompt: value.prompt,
            agent: value.agent,
            model: value.model,
            working_directory: value.working_directory.map(path_text),
            worktree: value.worktree,
            create_worktree: value.create_worktree.map(Into::into),
            permissions: value.permissions.into(),
            cancel_with_turn: value.cancel_with_turn,
            notify_parent: value.notify_parent,
            limits: value.limits.into(),
        }
    }
}

impl From<wire::NativeDelegateRequest> for crate::delegation::NativeDelegateRequest {
    fn from(value: wire::NativeDelegateRequest) -> Self {
        Self {
            child_id: SessionId::from(value.child_id),
            title: value.title,
            prompt: value.prompt,
            agent: value.agent,
            model: value.model,
            working_directory: value.working_directory.map(PathBuf::from),
            worktree: value.worktree,
            create_worktree: value.create_worktree.map(Into::into),
            permissions: value.permissions.into(),
            cancel_with_turn: value.cancel_with_turn,
            notify_parent: value.notify_parent,
            limits: value.limits.into(),
        }
    }
}

impl From<crate::delegation::NativeContinueRequest> for wire::NativeContinueRequest {
    fn from(value: crate::delegation::NativeContinueRequest) -> Self {
        Self {
            session_id: value.session_id.into(),
            prompt: value.prompt,
            idempotency_key: value.idempotency_key,
            steer: value.steer,
        }
    }
}

impl From<wire::NativeContinueRequest> for crate::delegation::NativeContinueRequest {
    fn from(value: wire::NativeContinueRequest) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
            prompt: value.prompt,
            idempotency_key: value.idempotency_key,
            steer: value.steer,
        }
    }
}

impl From<crate::delegation::NativeRespondRequest> for wire::NativeRespondRequest {
    fn from(value: crate::delegation::NativeRespondRequest) -> Self {
        Self {
            session_id: value.session_id.into(),
            request_id: value.request_id,
            approve: value.approve,
            reason: value.reason,
            response_json: value.response_json,
        }
    }
}

impl From<wire::NativeRespondRequest> for crate::delegation::NativeRespondRequest {
    fn from(value: wire::NativeRespondRequest) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
            request_id: value.request_id,
            approve: value.approve,
            reason: value.reason,
            response_json: value.response_json,
        }
    }
}

impl From<crate::delegation::NativeResultRequest> for wire::NativeResultRequest {
    fn from(value: crate::delegation::NativeResultRequest) -> Self {
        Self {
            session_ids: into_all(value.session_ids),
        }
    }
}

impl From<wire::NativeResultRequest> for crate::delegation::NativeResultRequest {
    fn from(value: wire::NativeResultRequest) -> Self {
        Self {
            session_ids: into_all(value.session_ids),
        }
    }
}

impl From<crate::delegation::NativeWaitRequest> for wire::NativeWaitRequest {
    fn from(value: crate::delegation::NativeWaitRequest) -> Self {
        Self {
            session_ids: into_all(value.session_ids),
            until: value.until.into(),
            timeout_ms: value.timeout_ms,
        }
    }
}

impl From<wire::NativeWaitRequest> for crate::delegation::NativeWaitRequest {
    fn from(value: wire::NativeWaitRequest) -> Self {
        Self {
            session_ids: into_all(value.session_ids),
            until: value.until.into(),
            timeout_ms: value.timeout_ms,
        }
    }
}

impl From<crate::delegation::NativeInterruptRequest> for wire::NativeInterruptRequest {
    fn from(value: crate::delegation::NativeInterruptRequest) -> Self {
        Self {
            session_id: value.session_id.into(),
        }
    }
}

impl From<wire::NativeInterruptRequest> for crate::delegation::NativeInterruptRequest {
    fn from(value: wire::NativeInterruptRequest) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
        }
    }
}

impl From<crate::delegation::NativeContextRequest> for wire::NativeContextRequest {
    fn from(value: crate::delegation::NativeContextRequest) -> Self {
        Self {
            limits: value.limits.into(),
            delegate_tool: value.delegate_tool,
            children_after: value.children_after.map(Into::into),
            children_limit: value.children_limit,
            compact: value.compact,
        }
    }
}

impl From<wire::NativeContextRequest> for crate::delegation::NativeContextRequest {
    fn from(value: wire::NativeContextRequest) -> Self {
        Self {
            limits: value.limits.into(),
            delegate_tool: value.delegate_tool,
            children_after: value.children_after.map(SessionId::from),
            children_limit: value.children_limit,
            compact: value.compact,
        }
    }
}

impl From<crate::delegation::NativePendingInteraction> for wire::NativePendingInteraction {
    fn from(value: crate::delegation::NativePendingInteraction) -> Self {
        Self {
            request_id: value.request_id,
            kind: value.kind.into(),
            tool_name: value.tool_name,
            prompt: value.prompt,
            arguments_preview: value.arguments_preview,
            policy_reason: value.policy_reason,
            resources: value.resources,
            request_schema: value.request_schema,
            request_json: value.request_json,
        }
    }
}

impl From<wire::NativePendingInteraction> for crate::delegation::NativePendingInteraction {
    fn from(value: wire::NativePendingInteraction) -> Self {
        Self {
            request_id: value.request_id,
            kind: value.kind.into(),
            tool_name: value.tool_name,
            prompt: value.prompt,
            arguments_preview: value.arguments_preview,
            policy_reason: value.policy_reason,
            resources: value.resources,
            request_schema: value.request_schema,
            request_json: value.request_json,
        }
    }
}

impl From<crate::delegation::NativeChildSummary> for wire::NativeChildSummary {
    fn from(value: crate::delegation::NativeChildSummary) -> Self {
        Self {
            session_id: value.session_id.into(),
            title: value.title,
            status: value.status.into(),
            latest_result: value.latest_result,
            latest_result_truncated: value.latest_result_truncated,
            failure: value.failure,
            pending: into_all(value.pending),
            issue: value.issue,
            working_directory: value.working_directory.map(path_text),
        }
    }
}

impl From<wire::NativeChildSummary> for crate::delegation::NativeChildSummary {
    fn from(value: wire::NativeChildSummary) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
            title: value.title,
            status: value.status.into(),
            latest_result: value.latest_result,
            latest_result_truncated: value.latest_result_truncated,
            failure: value.failure,
            pending: into_all(value.pending),
            issue: value.issue,
            working_directory: value.working_directory.map(PathBuf::from),
        }
    }
}

impl From<crate::delegation::NativeDelegationWorktree> for wire::NativeDelegationWorktree {
    fn from(value: crate::delegation::NativeDelegationWorktree) -> Self {
        Self {
            path: path_text(value.path),
            branch: value.branch,
            base_commit: value.base_commit,
            created: value.created,
        }
    }
}

impl From<wire::NativeDelegationWorktree> for crate::delegation::NativeDelegationWorktree {
    fn from(value: wire::NativeDelegationWorktree) -> Self {
        Self {
            path: PathBuf::from(value.path),
            branch: value.branch,
            base_commit: value.base_commit,
            created: value.created,
        }
    }
}

impl From<crate::delegation::NativeAdmissionResponse> for wire::NativeAdmissionResponse {
    fn from(value: crate::delegation::NativeAdmissionResponse) -> Self {
        Self {
            child: value.child.into(),
            reused: value.reused,
            worktree: value.worktree.map(Into::into),
        }
    }
}

impl From<wire::NativeAdmissionResponse> for crate::delegation::NativeAdmissionResponse {
    fn from(value: wire::NativeAdmissionResponse) -> Self {
        Self {
            child: value.child.into(),
            reused: value.reused,
            worktree: value.worktree.map(Into::into),
        }
    }
}

impl From<crate::outcome_ledger::LedgerSummaryItem> for wire::LedgerSummaryItem {
    fn from(value: crate::outcome_ledger::LedgerSummaryItem) -> Self {
        Self {
            id: value.id,
            text: value.text,
            state: value.state.into(),
            reason: value.reason,
        }
    }
}

impl From<wire::LedgerSummaryItem> for crate::outcome_ledger::LedgerSummaryItem {
    fn from(value: wire::LedgerSummaryItem) -> Self {
        Self {
            id: value.id,
            text: value.text,
            state: value.state.into(),
            reason: value.reason,
        }
    }
}

impl From<crate::delegation::NativeLaneFacts> for wire::NativeLaneFacts {
    fn from(value: crate::delegation::NativeLaneFacts) -> Self {
        Self {
            running_children: value.running_children,
            queued_tasks: value.queued_tasks,
            queue_paused: value.queue_paused,
            target_concurrency: value.target_concurrency,
            actionable: value.actionable,
            uncovered: value.uncovered,
            uncovered_items: into_all(value.uncovered_items),
        }
    }
}

impl From<wire::NativeLaneFacts> for crate::delegation::NativeLaneFacts {
    fn from(value: wire::NativeLaneFacts) -> Self {
        Self {
            running_children: value.running_children,
            queued_tasks: value.queued_tasks,
            queue_paused: value.queue_paused,
            target_concurrency: value.target_concurrency,
            actionable: value.actionable,
            uncovered: value.uncovered,
            uncovered_items: into_all(value.uncovered_items),
        }
    }
}

impl From<crate::delegation::NativeSummariesResponse> for wire::NativeSummariesResponse {
    fn from(value: crate::delegation::NativeSummariesResponse) -> Self {
        Self {
            children: into_all(value.children),
            timed_out: value.timed_out,
            lanes: value.lanes.map(Into::into),
            user_waiting: value.user_waiting,
        }
    }
}

impl From<wire::NativeSummariesResponse> for crate::delegation::NativeSummariesResponse {
    fn from(value: wire::NativeSummariesResponse) -> Self {
        Self {
            children: into_all(value.children),
            timed_out: value.timed_out,
            lanes: value.lanes.map(Into::into),
            user_waiting: value.user_waiting,
        }
    }
}

impl From<crate::delegation::NativeControlResponse> for wire::NativeControlResponse {
    fn from(value: crate::delegation::NativeControlResponse) -> Self {
        Self {
            child: value.child.into(),
        }
    }
}

impl From<wire::NativeControlResponse> for crate::delegation::NativeControlResponse {
    fn from(value: wire::NativeControlResponse) -> Self {
        Self {
            child: value.child.into(),
        }
    }
}

impl From<crate::delegation::NativeDelegationAgent> for wire::NativeDelegationAgent {
    fn from(value: crate::delegation::NativeDelegationAgent) -> Self {
        Self {
            id: value.id,
            default: value.default,
        }
    }
}

impl From<wire::NativeDelegationAgent> for crate::delegation::NativeDelegationAgent {
    fn from(value: wire::NativeDelegationAgent) -> Self {
        Self {
            id: value.id,
            default: value.default,
        }
    }
}

impl From<crate::delegation::NativeDiskSpace> for wire::NativeDiskSpace {
    fn from(value: crate::delegation::NativeDiskSpace) -> Self {
        Self {
            workspace_available_bytes: value.workspace_available_bytes,
            worktree_root: value.worktree_root.map(path_text),
            worktree_available_bytes: value.worktree_available_bytes,
            min_free_bytes: value.min_free_bytes,
            worktree_creation_refused: value.worktree_creation_refused,
        }
    }
}

impl From<wire::NativeDiskSpace> for crate::delegation::NativeDiskSpace {
    fn from(value: wire::NativeDiskSpace) -> Self {
        Self {
            workspace_available_bytes: value.workspace_available_bytes,
            worktree_root: value.worktree_root.map(PathBuf::from),
            worktree_available_bytes: value.worktree_available_bytes,
            min_free_bytes: value.min_free_bytes,
            worktree_creation_refused: value.worktree_creation_refused,
        }
    }
}

impl From<crate::delegation::NativeContextResponse> for wire::NativeContextResponse {
    fn from(value: crate::delegation::NativeContextResponse) -> Self {
        Self {
            session_id: value.session_id.into(),
            parent_id: value.parent_id.map(Into::into),
            depth: value.depth,
            working_directory: path_text(value.working_directory),
            model: value.model,
            agents: into_all(value.agents),
            children: into_all(value.children),
            children_truncated: value.children_truncated,
            children_after: value.children_after.map(Into::into),
            limits: value.limits.into(),
            can_delegate: value.can_delegate,
            remaining_depth: value.remaining_depth,
            active_children: value.active_children,
            active_children_headroom: value.active_children_headroom,
            disk: value.disk.map(Into::into),
        }
    }
}

impl From<wire::NativeContextResponse> for crate::delegation::NativeContextResponse {
    fn from(value: wire::NativeContextResponse) -> Self {
        Self {
            session_id: SessionId::from(value.session_id),
            parent_id: value.parent_id.map(SessionId::from),
            depth: value.depth,
            working_directory: PathBuf::from(value.working_directory),
            model: value.model,
            agents: into_all(value.agents),
            children: into_all(value.children),
            children_truncated: value.children_truncated,
            children_after: value.children_after.map(SessionId::from),
            limits: value.limits.into(),
            can_delegate: value.can_delegate,
            remaining_depth: value.remaining_depth,
            active_children: value.active_children,
            active_children_headroom: value.active_children_headroom,
            disk: value.disk.map(Into::into),
        }
    }
}

impl From<crate::delegation_queue::NativeEnqueueTask> for wire::NativeEnqueueTask {
    fn from(value: crate::delegation_queue::NativeEnqueueTask) -> Self {
        Self {
            request: value.request.into(),
            key: value.key,
            priority: value.priority,
            depends_on: value.depends_on,
            ledger_refs: value.ledger_refs,
        }
    }
}

impl From<wire::NativeEnqueueTask> for crate::delegation_queue::NativeEnqueueTask {
    fn from(value: wire::NativeEnqueueTask) -> Self {
        Self {
            request: value.request.into(),
            key: value.key,
            priority: value.priority,
            depends_on: value.depends_on,
            ledger_refs: value.ledger_refs,
        }
    }
}

impl From<crate::delegation_queue::NativeEnqueueRequest> for wire::NativeEnqueueRequest {
    fn from(value: crate::delegation_queue::NativeEnqueueRequest) -> Self {
        Self {
            tasks: into_all(value.tasks),
            default_concurrency: value.default_concurrency,
        }
    }
}

impl From<wire::NativeEnqueueRequest> for crate::delegation_queue::NativeEnqueueRequest {
    fn from(value: wire::NativeEnqueueRequest) -> Self {
        Self {
            tasks: into_all(value.tasks),
            default_concurrency: value.default_concurrency,
        }
    }
}

impl From<crate::delegation_queue::NativeQueueRequest> for wire::NativeQueueRequest {
    fn from(value: crate::delegation_queue::NativeQueueRequest) -> Self {
        Self {
            limits: value.limits.into(),
        }
    }
}

impl From<wire::NativeQueueRequest> for crate::delegation_queue::NativeQueueRequest {
    fn from(value: wire::NativeQueueRequest) -> Self {
        Self {
            limits: value.limits.into(),
        }
    }
}

impl From<crate::delegation_queue::NativeDequeueRequest> for wire::NativeDequeueRequest {
    fn from(value: crate::delegation_queue::NativeDequeueRequest) -> Self {
        Self {
            tasks: value.tasks,
            action: value.action.into(),
            priority: value.priority,
        }
    }
}

impl From<wire::NativeDequeueRequest> for crate::delegation_queue::NativeDequeueRequest {
    fn from(value: wire::NativeDequeueRequest) -> Self {
        Self {
            tasks: value.tasks,
            action: value.action.into(),
            priority: value.priority,
        }
    }
}

impl From<crate::delegation_queue::NativeDispatchRequest> for wire::NativeDispatchRequest {
    fn from(value: crate::delegation_queue::NativeDispatchRequest) -> Self {
        Self {
            target_concurrency: value.target_concurrency,
            paused: value.paused,
            limits: value.limits.into(),
            default_concurrency: value.default_concurrency,
        }
    }
}

impl From<wire::NativeDispatchRequest> for crate::delegation_queue::NativeDispatchRequest {
    fn from(value: wire::NativeDispatchRequest) -> Self {
        Self {
            target_concurrency: value.target_concurrency,
            paused: value.paused,
            limits: value.limits.into(),
            default_concurrency: value.default_concurrency,
        }
    }
}

impl From<crate::delegation_queue::NativeQueueTaskView> for wire::NativeQueueTaskView {
    fn from(value: crate::delegation_queue::NativeQueueTaskView) -> Self {
        Self {
            task_id: value.task_id.into(),
            key: value.key,
            title: value.title,
            priority: value.priority,
            state: value.state.into(),
            child_session_id: value.child_session_id.map(Into::into),
            depends_on: value.depends_on,
            ledger_refs: value.ledger_refs,
            reason: value.reason,
        }
    }
}

impl From<wire::NativeQueueTaskView> for crate::delegation_queue::NativeQueueTaskView {
    fn from(value: wire::NativeQueueTaskView) -> Self {
        Self {
            task_id: SessionId::from(value.task_id),
            key: value.key,
            title: value.title,
            priority: value.priority,
            state: value.state.into(),
            child_session_id: value.child_session_id.map(SessionId::from),
            depends_on: value.depends_on,
            ledger_refs: value.ledger_refs,
            reason: value.reason,
        }
    }
}

impl From<crate::delegation_queue::NativeDequeueSkipped> for wire::NativeDequeueSkipped {
    fn from(value: crate::delegation_queue::NativeDequeueSkipped) -> Self {
        Self {
            task: value.task,
            reason: value.reason,
        }
    }
}

impl From<wire::NativeDequeueSkipped> for crate::delegation_queue::NativeDequeueSkipped {
    fn from(value: wire::NativeDequeueSkipped) -> Self {
        Self {
            task: value.task,
            reason: value.reason,
        }
    }
}

impl From<crate::delegation_queue::NativeQueueResponse> for wire::NativeQueueResponse {
    fn from(value: crate::delegation_queue::NativeQueueResponse) -> Self {
        Self {
            target_concurrency: value.target_concurrency,
            paused: value.paused,
            active_children: value.active_children,
            tasks: into_all(value.tasks),
            enqueued: into_all(value.enqueued),
            skipped: into_all(value.skipped),
        }
    }
}

impl From<wire::NativeQueueResponse> for crate::delegation_queue::NativeQueueResponse {
    fn from(value: wire::NativeQueueResponse) -> Self {
        Self {
            target_concurrency: value.target_concurrency,
            paused: value.paused,
            active_children: value.active_children,
            tasks: into_all(value.tasks),
            enqueued: into_all(value.enqueued),
            skipped: into_all(value.skipped),
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerRequest> for wire::NativeLedgerRequest {
    fn from(value: crate::outcome_ledger::NativeLedgerRequest) -> Self {
        Self {
            changes: into_all(value.changes),
        }
    }
}

impl From<wire::NativeLedgerRequest> for crate::outcome_ledger::NativeLedgerRequest {
    fn from(value: wire::NativeLedgerRequest) -> Self {
        Self {
            changes: into_all(value.changes),
        }
    }
}

impl From<crate::outcome_ledger::LedgerCounts> for wire::LedgerCounts {
    fn from(value: crate::outcome_ledger::LedgerCounts) -> Self {
        Self {
            not_started: value.not_started,
            in_progress: value.in_progress,
            delivered: value.delivered,
            blocked: value.blocked,
        }
    }
}

impl From<wire::LedgerCounts> for crate::outcome_ledger::LedgerCounts {
    fn from(value: wire::LedgerCounts) -> Self {
        Self {
            not_started: value.not_started,
            in_progress: value.in_progress,
            delivered: value.delivered,
            blocked: value.blocked,
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerTaskLink> for wire::NativeLedgerTaskLink {
    fn from(value: crate::outcome_ledger::NativeLedgerTaskLink) -> Self {
        Self {
            task_id: value.task_id.into(),
            key: value.key,
            state: value.state.into(),
        }
    }
}

impl From<wire::NativeLedgerTaskLink> for crate::outcome_ledger::NativeLedgerTaskLink {
    fn from(value: wire::NativeLedgerTaskLink) -> Self {
        Self {
            task_id: SessionId::from(value.task_id),
            key: value.key,
            state: value.state.into(),
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerItemView> for wire::NativeLedgerItemView {
    fn from(value: crate::outcome_ledger::NativeLedgerItemView) -> Self {
        Self {
            id: value.id,
            text: value.text,
            state: value.state.into(),
            reason: value.reason,
            evidence: value.evidence,
            children: into_all(value.children),
            tasks: into_all(value.tasks),
        }
    }
}

impl From<wire::NativeLedgerItemView> for crate::outcome_ledger::NativeLedgerItemView {
    fn from(value: wire::NativeLedgerItemView) -> Self {
        Self {
            id: value.id,
            text: value.text,
            state: value.state.into(),
            reason: value.reason,
            evidence: value.evidence,
            children: into_all(value.children),
            tasks: into_all(value.tasks),
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerSkipped> for wire::NativeLedgerSkipped {
    fn from(value: crate::outcome_ledger::NativeLedgerSkipped) -> Self {
        Self {
            id: value.id,
            task: value.task,
            reason: value.reason,
        }
    }
}

impl From<wire::NativeLedgerSkipped> for crate::outcome_ledger::NativeLedgerSkipped {
    fn from(value: wire::NativeLedgerSkipped) -> Self {
        Self {
            id: value.id,
            task: value.task,
            reason: value.reason,
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerResponse> for wire::NativeLedgerResponse {
    fn from(value: crate::outcome_ledger::NativeLedgerResponse) -> Self {
        Self {
            items: into_all(value.items),
            counts: value.counts.into(),
            skipped: into_all(value.skipped),
            delegated_worker: value.delegated_worker,
        }
    }
}

impl From<wire::NativeLedgerResponse> for crate::outcome_ledger::NativeLedgerResponse {
    fn from(value: wire::NativeLedgerResponse) -> Self {
        Self {
            items: into_all(value.items),
            counts: value.counts.into(),
            skipped: into_all(value.skipped),
            delegated_worker: value.delegated_worker,
        }
    }
}

impl From<crate::outcome_ledger::NativeLedgerChange> for wire::NativeLedgerChange {
    fn from(value: crate::outcome_ledger::NativeLedgerChange) -> Self {
        use crate::outcome_ledger::NativeLedgerChange as Domain;
        match value {
            Domain::Add {
                id,
                text,
                state,
                reason,
            } => Self::Add {
                id,
                text,
                state: state.map(Into::into),
                reason,
            },
            Domain::Update {
                id,
                state,
                reason,
                evidence,
                text,
            } => Self::Update {
                id,
                state: state.map(Into::into),
                reason,
                evidence,
                text,
            },
            Domain::Link {
                id,
                tasks,
                children,
            } => Self::Link {
                id,
                tasks,
                children: into_all(children),
            },
            Domain::Remove { id } => Self::Remove { id },
        }
    }
}

impl From<wire::NativeLedgerChange> for crate::outcome_ledger::NativeLedgerChange {
    fn from(value: wire::NativeLedgerChange) -> Self {
        match value {
            wire::NativeLedgerChange::Add {
                id,
                text,
                state,
                reason,
            } => Self::Add {
                id,
                text,
                state: state.map(Into::into),
                reason,
            },
            wire::NativeLedgerChange::Update {
                id,
                state,
                reason,
                evidence,
                text,
            } => Self::Update {
                id,
                state: state.map(Into::into),
                reason,
                evidence,
                text,
            },
            wire::NativeLedgerChange::Link {
                id,
                tasks,
                children,
            } => Self::Link {
                id,
                tasks,
                children: into_all(children),
            },
            wire::NativeLedgerChange::Remove { id } => Self::Remove { id },
        }
    }
}

/// One operation of `native-delegation/v1`, tying its generated endpoint to the domain request
/// it asks and the domain response it answers.
#[cfg(not(target_arch = "wasm32"))]
pub trait Operation: bmux_plugin_sdk::TypedServiceEndpoint {
    /// The domain request.
    type Asked;
    /// The domain response.
    type Answer;

    /// The generated request frame carrying `asked`.
    fn request(asked: Self::Asked) -> Self::Request;

    /// The domain request a generated request frame carries.
    fn asked(request: Self::Request) -> Self::Asked;

    /// The generated response carrying `answer`.
    fn response(answer: Self::Answer) -> Self::Response;

    /// The domain response a generated response carries.
    fn answer(response: Self::Response) -> Self::Answer;
}

/// The bridge operation and payload of a call to `E` asking `asked`: its operation name and
/// the JSON of its generated request frame.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded as JSON.
#[cfg(not(target_arch = "wasm32"))]
pub fn bridge_call<E: Operation>(
    asked: E::Asked,
) -> Result<(String, serde_json::Value), serde_json::Error> {
    Ok((
        E::OPERATION.as_str().to_owned(),
        serde_json::to_value(E::request(asked))?,
    ))
}

#[cfg(not(target_arch = "wasm32"))]
macro_rules! operations {
    ($($endpoint:ident($request:ident: $asked:ty) -> $answer:ty;)+) => {
        $(
            impl Operation for wire::client::$endpoint {
                type Asked = $asked;
                type Answer = $answer;

                fn request(asked: $asked) -> wire::client::$request {
                    wire::client::$request {
                        request: asked.into(),
                    }
                }

                fn asked(request: wire::client::$request) -> $asked {
                    request.request.into()
                }

                fn response(answer: $answer) -> Self::Response {
                    answer.into()
                }

                fn answer(response: Self::Response) -> $answer {
                    response.into()
                }
            }
        )+
    };
}

#[cfg(not(target_arch = "wasm32"))]
operations! {
    DelegateEndpoint(DelegateRequest: crate::delegation::NativeDelegateRequest) -> crate::delegation::NativeAdmissionResponse;
    ContinueChildEndpoint(ContinueChildRequest: crate::delegation::NativeContinueRequest) -> crate::delegation::NativeAdmissionResponse;
    ResultEndpoint(ResultRequest: crate::delegation::NativeResultRequest) -> crate::delegation::NativeSummariesResponse;
    WaitEndpoint(WaitRequest: crate::delegation::NativeWaitRequest) -> crate::delegation::NativeSummariesResponse;
    RespondEndpoint(RespondRequest: crate::delegation::NativeRespondRequest) -> crate::delegation::NativeControlResponse;
    InterruptEndpoint(InterruptRequest: crate::delegation::NativeInterruptRequest) -> crate::delegation::NativeControlResponse;
    ContextEndpoint(ContextRequest: crate::delegation::NativeContextRequest) -> crate::delegation::NativeContextResponse;
    EnqueueEndpoint(EnqueueRequest: crate::delegation_queue::NativeEnqueueRequest) -> crate::delegation_queue::NativeQueueResponse;
    QueueEndpoint(QueueRequest: crate::delegation_queue::NativeQueueRequest) -> crate::delegation_queue::NativeQueueResponse;
    DequeueEndpoint(DequeueRequest: crate::delegation_queue::NativeDequeueRequest) -> crate::delegation_queue::NativeQueueResponse;
    DispatchEndpoint(DispatchRequest: crate::delegation_queue::NativeDispatchRequest) -> crate::delegation_queue::NativeQueueResponse;
    LedgerEndpoint(LedgerRequest: crate::outcome_ledger::NativeLedgerRequest) -> crate::outcome_ledger::NativeLedgerResponse;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::{NativeDelegateRequest, NativeDelegationLimits};
    use crate::delegation_queue::DelegationQueuedRequest;
    use crate::outcome_ledger::{NativeLedgerChange, OutcomeState};

    #[test]
    fn a_stored_queued_request_keeps_its_form_and_crosses_the_wire() {
        let task_id = SessionId::new();
        let child_id = SessionId::new();
        // A queue event's request in the current stored form.
        let stored = serde_json::json!({
            "task_id": task_id,
            "request": {
                "child_id": child_id,
                "title": "Child",
                "prompt": "do it",
                "working_directory": "/work",
                "worktree": true,
                "permissions": "always_ask",
                "cancel_with_turn": false,
                "notify_parent": false,
                "limits": {"max_depth": 2, "max_active_children": 3, "min_free_disk_bytes": 0},
            },
        });
        let queued: DelegationQueuedRequest = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(&queued).unwrap(), stored);
        let request = queued.request;
        let crossed = wire::NativeDelegateRequest::from(request.clone());
        let json = serde_json::to_value(&crossed).unwrap();
        assert_eq!(
            NativeDelegateRequest::from(
                serde_json::from_value::<wire::NativeDelegateRequest>(json).unwrap()
            ),
            request
        );
        // Absent defaults read as the domain's defaults.
        let minimal: wire::NativeDelegateRequest =
            serde_json::from_value(serde_json::json!({"child_id": child_id, "prompt": "p"}))
                .unwrap();
        let minimal = NativeDelegateRequest::from(minimal);
        assert!(minimal.notify_parent);
        assert_eq!(minimal.limits, NativeDelegationLimits::default());
    }

    #[test]
    fn ledger_changes_cross_the_wire_in_the_domain_form() {
        let changes = vec![
            NativeLedgerChange::Add {
                id: "a".into(),
                text: "outcome".into(),
                state: Some(OutcomeState::Blocked),
                reason: Some("why".into()),
            },
            NativeLedgerChange::Update {
                id: "a".into(),
                state: Some(OutcomeState::Delivered),
                reason: None,
                evidence: vec!["tests".into()],
                text: Some("new".into()),
            },
            NativeLedgerChange::Link {
                id: "a".into(),
                tasks: vec!["t".into()],
                children: vec![SessionId::new()],
            },
            NativeLedgerChange::Remove { id: "a".into() },
        ];
        for change in changes {
            let crossed = wire::NativeLedgerChange::from(change.clone());
            assert_eq!(
                serde_json::to_value(&crossed).unwrap(),
                serde_json::to_value(&change).unwrap()
            );
            assert_eq!(NativeLedgerChange::from(crossed), change);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn operations_carry_the_domain_request_in_their_frame() {
        let request = crate::delegation::NativeInterruptRequest {
            session_id: SessionId::new(),
        };
        let (operation, payload) =
            bridge_call::<wire::client::InterruptEndpoint>(request.clone()).unwrap();
        assert_eq!(operation, wire::OP_INTERRUPT.as_str());
        let frame: wire::client::InterruptRequest = serde_json::from_value(payload).unwrap();
        assert_eq!(
            <wire::client::InterruptEndpoint as Operation>::asked(frame),
            request
        );
    }
}
