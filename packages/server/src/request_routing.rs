//! Type-enforced routing of IPC requests to the dispatcher that owns them.
//!
//! `Request` is one flat enum spanning every product area. Dispatchers used to be chained by
//! fall-through, so a request walked through unrelated dispatchers before reaching its own.
//! Each dispatcher is an `async fn` whose future stays live for the whole call, so those
//! unrelated frames accumulated on the stack: one fall-through hop measured 1.24 MiB.
//!
//! [`RoutedRequest::from_request`] binds a request to its owning domain in a single exhaustive
//! `match` with no wildcard arm, so adding a `Request` variant fails to compile until it is
//! placed. Each dispatcher then takes its own domain type and therefore holds no `Request` to
//! forward, which makes fall-through unrepresentable rather than merely avoided.

// Variant blocks are copied verbatim from `Request`, so the field types here are exactly
// those the wire enum already names.
use bcode_ipc::{
    ArtifactId, ClientRuntimeContext, ComposerDraftScope, PromptPlacement, Request, ServerStopMode,
    SessionBulkMigrationStartRequest, SessionCompatibilityInventoryRequest, WorktreeCreateRequest,
    WorktreeListRequest, WorktreeRemoveRequest,
};
use bcode_session_models::{
    ProjectionWindowRequest, SessionHistoryAroundQuery, SessionHistoryQuery, SessionId,
    SessionInspectionQuery, SessionOpenOperationId, WorkId,
};
use bcode_skill_models::SkillId;
use std::path::PathBuf;

/// Requests owned by the `SessionLifecycle` dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLifecycleRequest {
    OpenSessionActivityWatch {
        scope: bcode_session_models::SessionActivityWatchScope,
    },
    PullSessionActivityWatch {
        handle: bcode_session_models::SessionActivityWatchHandle,
    },
    CloseSessionActivityWatch {
        handle: bcode_session_models::SessionActivityWatchHandle,
    },
    OpenSessionObservation {
        request: bcode_session_models::observation::SessionObservationRequest,
    },
    PullSessionObservation {
        request: bcode_session_models::observation::SessionObservationPullRequest,
    },
    CloseSessionObservation {
        handle: bcode_session_models::observation::SessionObservationHandle,
    },
    SpawnSession {
        request: bcode_session_models::SessionSpawnRequest,
    },
    Hello {
        client_name: String,
        runtime_context: Option<ClientRuntimeContext>,
        daemon_namespace: String,
        artifact_id: Option<ArtifactId>,
        build_fingerprint: String,
        state_location_id: Option<String>,
    },
    UpdateClientRuntimeContext {
        runtime_context: Option<ClientRuntimeContext>,
    },
    Ping,
    /// Submit bounded client-side TUI telemetry to the daemon-owned metrics registry.
    IngestClientMetrics {
        /// Validated-at-ingress metric observations.
        batch: bcode_metrics::ClientMetricBatch,
    },
    ServerStatus {
        /// Client working directory used to scope repository-local status.
        working_directory: Option<PathBuf>,
    },
    /// Inspect effective model catalog and refresh state.
    ModelCatalogDiagnostics,
    RuntimeQuiescence {
        expected_instance: bcode_ipc::RuntimeInstanceIdentity,
        after: Option<bcode_ipc::RuntimeQuiescence>,
        wait_ms: u32,
    },
    StopQuiescentRuntime {
        expected: bcode_ipc::RuntimeQuiescence,
    },
    RuntimeStatus,
    ModelCatalogSnapshot,
    RefreshModelCatalog,
    ServerStop {
        mode: ServerStopMode,
    },
    /// Ask this daemon to release runtime ownership when the session is quiescent.
    ReleaseSessionOwnership {
        session_id: SessionId,
    },
    SetComposerDraft {
        scope: ComposerDraftScope,
        text: String,
    },
    ComposerDraft {
        scope: ComposerDraftScope,
    },
    CreateSession {
        name: Option<String>,
        working_directory: PathBuf,
        origin: Option<bcode_session_models::SessionOrigin>,
    },
    CreateChildSession {
        request: bcode_session_models::SessionChildCreateRequest,
    },
    SessionSummary {
        session_id: SessionId,
    },
    SessionProgressSnapshot {
        session_id: SessionId,
    },
    SessionActivity {
        session_id: SessionId,
        query: bcode_session_models::SessionActivityQuery,
    },
    SessionGlance {
        request: bcode_session_models::SessionGlanceRequest,
    },
    OpenSessionSubscriptions {
        budgets: bcode_session_models::SessionSubscriptionBudgets,
    },
    SessionSubscribe {
        subscription_id: u64,
        target: bcode_session_models::SessionSubscriptionTarget,
    },
    SessionUnsubscribe {
        subscription_id: u64,
    },
    SessionSubtreeProbe {
        request: bcode_session_models::SessionSubtreeProbeRequest,
    },
    ReconcileSessionChildren {
        parent_id: SessionId,
        apply: bool,
    },
    SessionChildren {
        query: bcode_session_models::SessionChildQuery,
    },
    ListSessions {
        working_directory: PathBuf,
    },
    ListSessionsWithScope {
        scope: bcode_session_models::SessionDiscoveryScope,
    },
    ListSessionsPageWithScope {
        scope: bcode_session_models::SessionDiscoveryScope,
        query: bcode_session_models::SessionCatalogQuery,
        cursor: Option<bcode_session_models::SessionCatalogCursor>,
        limit: usize,
    },
    SubscribeCatalogUpdates,
    ChangeSessionWorkingDirectory {
        session_id: SessionId,
        working_directory: PathBuf,
    },
    ListWorktrees(WorktreeListRequest),
    WorktreeCreateStart {
        operation_id: String,
        request: WorktreeCreateRequest,
    },
    WorktreeCreateStatus {
        operation_id: String,
    },
    WorktreeCreateWait {
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    },
    RemoveWorktree(WorktreeRemoveRequest),
    RenameSession {
        session_id: SessionId,
        name: Option<String>,
    },
    DeleteSession {
        session_id: SessionId,
    },
    PrepareContextGeneration(bcode_session_models::PrepareContextGeneration),
    SessionWorkingDocument(bcode_session_models::SessionWorkingDocumentRequest),
    OpenXrayEndpoint {
        session_id: SessionId,
        deep_capture: bool,
        origin_grant: Option<bcode_ipc::XrayOriginGrantRequest>,
    },
    CloseXrayEndpoint {
        endpoint_id: String,
    },
    ReadSessionTraceBlob(bcode_session_models::ReadSessionTraceBlobRequest),
    /// Read a bounded byte range from a generic session artifact reference.
    ReadSessionArtifact {
        session_id: SessionId,
        artifact_id: String,
        reference_key: String,
        offset: u64,
        length: u32,
    },
    /// Deliver opaque schema-versioned input to an active invocation.
    InvocationInput {
        session_id: SessionId,
        input: bcode_tool::ToolInvocationInput,
    },
    GenerateSessionMilestone {
        session_id: SessionId,
    },
    SessionMilestones {
        session_id: SessionId,
        query: bcode_session_models::SessionMilestoneQuery,
    },
    InputHistoryBefore {
        session_id: SessionId,
        before: u64,
    },
    SessionDerivationSnapshot {
        session_id: SessionId,
    },
    SessionDerivationPrompts {
        session_id: SessionId,
        query: bcode_session_models::SessionDerivationPromptQuery,
    },
    DeriveSession {
        request: Box<bcode_session_models::SessionDerivationRequest>,
    },
    SessionDerivationStatus {
        operation_id: bcode_session_models::SessionDerivationOperationId,
    },
    CancelSessionDerivation {
        operation_id: bcode_session_models::SessionDerivationOperationId,
    },
    /// Explicit complete-history request for export/debug/history commands only.
    ///
    /// This request may force the server to read every canonical event for the session.
    /// Normal runtime flows must use `SessionHistoryPage`, projection-window requests, or
    /// typed read-model endpoints instead.
    SessionHistory {
        session_id: SessionId,
    },
    /// Explicit cost projection maintenance with a caller-supplied catalog snapshot.
    RepriceSession {
        session_id: SessionId,
        range: bcode_session_models::SessionCostRange,
        catalog: Box<bcode_model_catalog_models::CatalogDocument>,
    },
    UsageCatalog {
        after: Option<SessionId>,
    },
    UsageReport {
        query: bcode_usage_models::UsageQuery,
    },
    SessionUsage {
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    },
    UsageCollect {
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    },
    SessionAdmission {
        session_id: SessionId,
        apply: bool,
    },
    SessionCompress {
        request: bcode_session_models::StorageCompressionRequest,
    },
    SessionStorageUsage {
        session_id: SessionId,
        entry_budget: u32,
    },
    SessionHistoryPage {
        session_id: SessionId,
        query: SessionHistoryQuery,
    },
    SessionProjectionHistoryPage {
        session_id: SessionId,
        request: Box<bcode_session_models::ProjectionWindowRequest>,
    },
    SessionHistoryAround {
        session_id: SessionId,
        query: SessionHistoryAroundQuery,
    },
    SessionCategorization {
        session_id: SessionId,
    },
    SessionCompactionInspection {
        session_id: SessionId,
        query: bcode_session_models::SessionCompactionInspectionQuery,
    },
    PrepareSessionCompactionRecovery {
        request: bcode_session_models::SessionCompactionRecoveryDiscoveryRequest,
    },
    SessionInspection {
        session_id: SessionId,
        query: SessionInspectionQuery,
    },
    /// Read one bounded non-mutating compatibility inventory page.
    SessionCompatibilityInventory {
        request: SessionCompatibilityInventoryRequest,
    },
    /// Explicitly inventory or start bounded canonical migration for selected sessions.
    SessionBulkMigrationStart {
        request: SessionBulkMigrationStartRequest,
    },
    /// Read transient aggregate migration operation state.
    SessionBulkMigrationStatus {
        operation_id: String,
    },
    /// Wait for a newer transient aggregate migration operation revision.
    SessionBulkMigrationWait {
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    },
    /// Request cooperative cancellation between per-session migration units.
    SessionBulkMigrationCancel {
        operation_id: String,
    },
}

/// Requests owned by the `SessionSearchAttach` dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSearchAttachRequest {
    SessionSearch {
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
        hydrate: bool,
    },
    SessionSearchProviders,
    SessionSearchExplain {
        request: bcode_session_search::SessionSearchRequest,
        policy: bcode_session_search::SessionSearchPlanPolicy,
        routes: Vec<bcode_session_search::SessionSearchContentRoute>,
    },
    /// Explicitly purge one provider's derived session-search state.
    SessionSearchPurge {
        provider_id: String,
        confirmation: String,
    },
    /// Explicitly recreate one provider's empty derived session-search state.
    SessionSearchRebuild {
        provider_id: String,
        confirmation: String,
    },
    /// Start an addressable complete historical backfill operation.
    SessionSearchCompleteBackfillStart {
        request: bcode_session_search::CompleteSessionSearchBackfillRequest,
    },
    /// Start an addressable bounded single-provider historical backfill operation.
    SessionSearchBackfillStart {
        request: bcode_session_search::BackfillSessionSearchRequest,
    },
    /// Read bounded state for an addressable historical backfill operation.
    SessionSearchBackfillStatus {
        operation_id: String,
    },
    /// Wait for a newer revision or timeout for an addressable historical backfill operation.
    SessionSearchBackfillWait {
        operation_id: String,
        after_revision: u64,
        timeout_ms: u64,
    },
    /// Request cancellation of an addressable historical backfill operation.
    SessionSearchBackfillCancel {
        operation_id: String,
    },
    /// Explicitly backfill selected or bounded catalog sessions into one provider.
    SessionSearchBackfill {
        request: bcode_session_search::BackfillSessionSearchRequest,
    },
    /// Classify a session for open and start or join required legacy migration.
    PrepareSessionOpen {
        session_id: SessionId,
    },
    /// Wait for a newer session-open operation snapshot or a bounded timeout.
    WaitSessionOpenProgress {
        session_id: SessionId,
        operation_id: SessionOpenOperationId,
        after_revision: u64,
        timeout_ms: u64,
    },
    AttachSession {
        session_id: SessionId,
    },
    AttachSessionRecent {
        session_id: SessionId,
        limit: usize,
    },
    AttachSessionProjectionWindow {
        session_id: SessionId,
        request: ProjectionWindowRequest,
    },
    ImportExternalSession {
        source_id: String,
        external_session_id: String,
        /// Client working directory used when the imported source has no cwd metadata.
        working_directory: Option<PathBuf>,
    },
    ImportSessionFile {
        source_id: String,
        path: PathBuf,
        external_session_id: Option<String>,
        working_directory: PathBuf,
        origin: Option<bcode_session_models::SessionOrigin>,
    },
    RefreshSessionCatalog {
        working_directory: Option<PathBuf>,
        sources: Option<Vec<String>>,
    },
}

/// Requests owned by the `SessionTurn` dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTurnRequest {
    SendUserMessage {
        session_id: SessionId,
        text: String,
    },
    SendUserMessageWithPlacement {
        session_id: SessionId,
        text: String,
        placement: PromptPlacement,
    },
    /// Send an ordinary user message with immutable execution options for its admitted turn.
    SendUserMessageWithExecution {
        session_id: SessionId,
        text: String,
        placement: PromptPlacement,
        execution: bcode_session_models::TurnExecutionOptions,
    },
    /// Accept conversational input independently of turn execution.
    SubmitPrompt {
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        text: String,
        placement: bcode_session_models::SubmissionPlacement,
        admission: bcode_session_models::TurnAdmissionMetadata,
        require_active_turn: bool,
    },
    /// Read one durable submission by identity.
    GetSubmission {
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
    },
    /// Read one bounded page of pending input without recovery or replay.
    PendingSubmissions {
        session_id: SessionId,
        after: Option<u64>,
        limit: u32,
    },
    /// Read the oldest queued item and its blocker.
    SubmissionQueueStatus {
        session_id: SessionId,
    },
    PrepareSubmissionResume {
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
    },
    ResumeSubmission {
        session_id: SessionId,
        confirmation: bcode_session_models::SubmissionResumeConfirmation,
        operation_id: String,
    },
    CancelPendingSubmission {
        session_id: SessionId,
        submission_id: bcode_session_models::SubmissionId,
        expected_accepted_sequence: u64,
        operation_id: String,
    },
    /// Submit an ordinary turn through generic admission metadata.
    SubmitTurn {
        session_id: SessionId,
        text: String,
        admission: bcode_session_models::TurnAdmissionMetadata,
    },
    InvokeSkill {
        session_id: SessionId,
        skill_id: SkillId,
        arguments: String,
        display_text: String,
    },
    /// Invoke a skill with immutable execution options for its admitted turn.
    InvokeSkillWithExecution {
        session_id: SessionId,
        skill_id: SkillId,
        arguments: String,
        display_text: String,
        execution: bcode_session_models::TurnExecutionOptions,
    },
    CancelSessionTurn {
        session_id: SessionId,
        expected_turn_id: Option<String>,
        clear_queue: bool,
    },
    CancelRuntimeWork {
        session_id: SessionId,
        work_id: WorkId,
    },
}

/// Requests of a person about a session's background jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundJobRequest {
    List {
        session_id: SessionId,
    },
    Read {
        request: bcode_session_models::BackgroundJobReadRequest,
    },
    Stop {
        session_id: SessionId,
        job: bcode_session_models::BackgroundJobRef,
    },
    LeaveRunning {
        session_id: SessionId,
        job: bcode_session_models::BackgroundJobRef,
    },
}

/// Requests owned by core session runtime, model selection, and auth configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreRuntimeRequest {
    RuntimeWorkObservations {
        session_id: SessionId,
        after: Option<WorkId>,
        limit: usize,
    },
    RuntimeWorkPage {
        request: bcode_session_models::RuntimeWorkPageRequest,
    },
    ListRuntimeWork {
        session_id: SessionId,
    },
    BackgroundJob(BackgroundJobRequest),
    RuntimeWorkHistory {
        session_id: SessionId,
        limit: usize,
    },
    SubscribeRuntimeWork {
        session_id: SessionId,
    },
    RestartSessionCompaction {
        request: bcode_session_models::SessionCompactionRestartRequest,
    },
    /// Explicit bounded canonical summary reconstruction.
    RebuildSessionSummary {
        request: bcode_session_models::SessionSummaryRebuildRequest,
    },
    CompactSession {
        session_id: SessionId,
    },
    ProviderAccountModels,
    SessionPermissionMode {
        session_id: SessionId,
    },
    SetSessionPermissionMode {
        session_id: SessionId,
        mode: bcode_session_models::TurnPermissionMode,
    },
    SessionModelRevision {
        session_id: SessionId,
    },
    SetSessionModelChecked {
        session_id: SessionId,
        expected_revision: u64,
        provider_plugin_id: Option<String>,
        model_id: String,
        account_reference: Option<String>,
        external_auth_binding: Option<String>,
    },
    SetSessionModelWithAccount {
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        account_reference: String,
    },
    SetSessionModel {
        session_id: SessionId,
        provider_plugin_id: Option<String>,
        model_id: String,
        external_auth_binding: Option<String>,
    },
    SetSessionReasoning {
        session_id: SessionId,
        effort: Option<String>,
        summary: Option<String>,
    },
    AppendPresentationNote {
        session_id: SessionId,
        source_id: String,
        note_id: String,
        text: String,
        format: bcode_command::CommandTextFormat,
    },
    SessionModelStatus {
        session_id: SessionId,
    },
    DefaultModelStatus,
    SessionModelList {
        provider_plugin_id: Option<String>,
    },
    CheckModels {
        check_id: String,
        session_id: Option<SessionId>,
        provider_plugin_id: Option<String>,
        model_ids: Vec<String>,
        timeout_seconds: u64,
        allow_provider_requests: bool,
    },
    CancelModelCheck {
        check_id: String,
    },
    GenerateStructuredOutput {
        session_id: SessionId,
        request_json: String,
    },
    SessionModelListForSession {
        session_id: SessionId,
        provider_plugin_id: Option<String>,
    },
    JudgementSetup,
    JudgementSetupValidate {
        selection_json: String,
    },
    SelectOptionalContext {
        request_json: String,
    },
    TurnJudgementObservation {
        session_id: SessionId,
        turn_id: String,
    },
    OptionalJudge {
        request_json: String,
    },
    JudgementVerify {
        selection_json: String,
    },
    Judge {
        provider_plugin_id: String,
        auth_profile: String,
        request_json: String,
    },
    ListApplicationCommands {
        plugin_id: String,
    },
    InvokeApplicationCommand {
        request: Box<bcode_command::application::CommandInvocationRequest>,
    },
    CancelApplicationCommand {
        invocation_id: String,
    },
    AccountLifecycleCatalog,
    PreviewAccountLifecycle {
        request: bcode_provider_auth_models::account_lifecycle::AccountLifecycleRequest,
        revoke: bool,
    },
    ExecuteAccountLifecycle {
        plan_id: String,
    },
    DiscoverExternalAuth,
    ApproveExternalAuth {
        candidate: bcode_provider_auth_models::external::ExternalAuthCandidate,
    },
    ListExternalAuth,
    RevokeExternalAuth {
        binding_id: String,
    },
    ExternalAuthStatus,
    AuthPoolList,
    /// Read account-first next-turn routing in the session configuration.
    AccountRouting {
        session_id: SessionId,
    },
    /// Set next-turn routing and/or new-session defaults.
    SetAccountRouting {
        session_id: SessionId,
        request: bcode_provider_auth_models::SetAccountRoutingRequest,
    },
    /// Pause/resume across pools in the session configuration.
    SetAccountPause {
        session_id: SessionId,
        request: bcode_provider_auth_models::SetAccountPauseRequest,
    },
    /// Rename display metadata only.
    RenameAccount {
        session_id: SessionId,
        request: bcode_provider_auth_models::RenameAccountRequest,
    },
    SetAuthPoolPreference {
        pool: String,
        profile: Option<String>,
    },
}

/// Requests owned by the `PermissionInteraction` dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionInteractionRequest {
    DurableInteractionControllers {
        session_id: SessionId,
        query: bcode_plugin_models::interaction_controller::DurableInteractionQuery,
    },
    OpenDurableInteractionController {
        version: u32,
        binding: bcode_plugin_models::interaction_controller::DurableInteractionBinding,
    },
    DurableInteractionControllerView {
        version: u32,
        binding: bcode_plugin_models::interaction_controller::DurableInteractionBinding,
    },
    DurableInteractionControllerInput {
        input: bcode_plugin_models::interaction_controller::DurableInteractionInput,
    },
    OpenInteractionController {
        version: u32,
        exchange_id: String,
    },
    InteractionControllerSnapshot {
        exchange_id: String,
    },
    InteractionControllerInput {
        input: bcode_plugin_models::interaction_controller::InteractionControllerInput,
    },
    ScopedPermissions {
        query: bcode_session_models::ScopedPermissionQuery,
    },
    ResolvePermissionsConditional {
        decision: bcode_session_models::ConditionalPermissionDecision,
    },
    ListPermissions,
    RequestFenceApproval {
        session_id: SessionId,
        page_id: String,
        source_digest: String,
    },
    ResolvePermission {
        permission_id: String,
        approved: bool,
        remember: bool,
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    },
    /// Resolve every currently pending checkpoint in one exact authorization batch.
    ResolvePermissionBatch {
        batch_id: String,
        approved: bool,
    },
    ListPendingToolExchanges,
    ResolveToolExchange {
        exchange_id: String,
        resolution_json: serde_json::Value,
    },
    RegisterClientTools {
        provider_id: String,
        tools: Vec<bcode_tool::client_tool::ClientToolDescriptor>,
    },
    ClaimClientToolSession {
        session_id: SessionId,
    },
    ReleaseClientToolSession {
        session_id: SessionId,
    },
    ClientToolResult {
        invocation_id: String,
        outcome: bcode_tool::client_tool::ClientToolOutcome,
    },
    RegisterClientAgentProfiles {
        profiles: Vec<bcode_agent_profile::client_profile::ClientAgentProfile>,
    },
}

/// Requests owned by the `AgentSkillPlugin` dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSkillPluginRequest {
    ListAgents,
    ListSkills {
        session_id: Option<SessionId>,
    },
    DescribeSkill {
        session_id: Option<SessionId>,
        skill_id: SkillId,
    },
    ActivateSkill {
        session_id: SessionId,
        skill_id: SkillId,
    },
    DeactivateSkill {
        session_id: SessionId,
        skill_id: SkillId,
    },
    ActiveSkills {
        session_id: SessionId,
    },
    AgentPolicyStatus,
    SetSessionAgent {
        session_id: SessionId,
        agent_id: String,
    },
    AddPermissionRule {
        agent_id: String,
        category: String,
        pattern: String,
        action: String,
    },
    ListPluginServices,
    ListPluginContributions,
    InvokePluginServiceContextual {
        context: bcode_ipc::PluginServiceContext,
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    },
    CancelPluginServiceInvocation {
        invocation_id: String,
    },
    InvokePluginService {
        plugin_id: String,
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    },
    CallPluginService {
        interface_id: String,
        operation: String,
        payload: Vec<u8>,
    },
    PublishPluginEvent {
        topic: String,
        payload: Vec<u8>,
    },
}

/// A request bound to the domain that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedRequest {
    ManagedSession(Box<bcode_ipc::ManagedSessionRequest>),
    SessionLifecycle(Box<SessionLifecycleRequest>),
    SessionSearchAttach(SessionSearchAttachRequest),
    SessionTurn(SessionTurnRequest),
    CoreRuntime(Box<CoreRuntimeRequest>),
    PermissionInteraction(PermissionInteractionRequest),
    AgentSkillPlugin(AgentSkillPluginRequest),
}

impl RoutedRequest {
    fn background_job(request: BackgroundJobRequest) -> Self {
        Self::CoreRuntime(Box::new(CoreRuntimeRequest::BackgroundJob(request)))
    }

    /// Bind a request to the domain that owns it.
    ///
    /// This `match` deliberately has no wildcard arm: a new `Request` variant fails to
    /// compile until it is assigned a domain, which is what prevents a variant from
    /// silently falling back to the shared dispatch chain again.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn from_request(request: Request) -> Self {
        match request {
            Request::ManagedSession { request } => Self::ManagedSession(request),
            Request::Hello {
                client_name,
                runtime_context,
                daemon_namespace,
                artifact_id,
                build_fingerprint,
                state_location_id,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::Hello {
                client_name,
                runtime_context,
                daemon_namespace,
                artifact_id,
                build_fingerprint,
                state_location_id,
            })),
            Request::Ping => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::Ping)),
            Request::ServerStatus { working_directory } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ServerStatus {
                    working_directory,
                }))
            }
            Request::RuntimeQuiescence {
                expected_instance,
                after,
                wait_ms,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RuntimeQuiescence {
                expected_instance,
                after,
                wait_ms,
            })),
            Request::StopQuiescentRuntime { expected } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::StopQuiescentRuntime {
                    expected,
                }))
            }
            Request::ServerStop { mode } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ServerStop { mode }))
            }
            Request::CreateSession {
                name,
                working_directory,
                origin,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::CreateSession {
                name,
                working_directory,
                origin,
            })),
            Request::CreateChildSession { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::CreateChildSession {
                    request,
                }))
            }
            Request::SessionSummary { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionSummary {
                    session_id,
                }))
            }
            Request::SessionProgressSnapshot { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionProgressSnapshot {
                    session_id,
                }))
            }
            Request::SessionActivity { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionActivity {
                    session_id,
                    query,
                }))
            }
            Request::SessionSubtreeProbe { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionSubtreeProbe {
                    request,
                }))
            }
            Request::OpenSessionSubscriptions { budgets } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::OpenSessionSubscriptions { budgets },
            )),
            Request::SessionSubscribe {
                subscription_id,
                target,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionSubscribe {
                subscription_id,
                target,
            })),
            Request::SessionUnsubscribe { subscription_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionUnsubscribe {
                    subscription_id,
                }))
            }
            Request::SessionGlance { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionGlance { request }))
            }
            Request::ReconcileSessionChildren { parent_id, apply } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::ReconcileSessionChildren { parent_id, apply }),
            ),
            Request::SessionChildren { query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionChildren { query }))
            }
            Request::ListSessionsWithScope { scope } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ListSessionsWithScope {
                    scope,
                }))
            }
            Request::ListSessionsPageWithScope {
                scope,
                query,
                cursor,
                limit,
            } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::ListSessionsPageWithScope {
                    scope,
                    query,
                    cursor,
                    limit,
                },
            )),
            Request::ListSessions { working_directory } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ListSessions {
                    working_directory,
                }))
            }
            Request::RenameSession { session_id, name } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RenameSession {
                    session_id,
                    name,
                }))
            }
            Request::DeleteSession { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::DeleteSession {
                    session_id,
                }))
            }
            Request::SessionHistory { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionHistory {
                    session_id,
                }))
            }
            Request::RepriceSession {
                session_id,
                range,
                catalog,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RepriceSession {
                session_id,
                range,
                catalog,
            })),
            Request::UsageCatalog { after } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::UsageCatalog { after }))
            }
            Request::UsageReport { query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::UsageReport { query }))
            }
            Request::SessionUsage { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionUsage {
                    session_id,
                    query,
                }))
            }
            Request::UsageCollect { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::UsageCollect {
                    session_id,
                    query,
                }))
            }
            Request::SessionAdmission { session_id, apply } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionAdmission {
                    session_id,
                    apply,
                }))
            }
            Request::SessionCompress { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionCompress {
                    request,
                }))
            }
            Request::SessionStorageUsage {
                session_id,
                entry_budget,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionStorageUsage {
                session_id,
                entry_budget,
            })),
            Request::SessionHistoryPage { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionHistoryPage {
                    session_id,
                    query,
                }))
            }
            Request::SessionProjectionHistoryPage {
                session_id,
                request,
            } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionProjectionHistoryPage {
                    session_id,
                    request,
                },
            )),
            Request::AttachSession { session_id } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::AttachSession { session_id })
            }
            Request::AttachSessionRecent { session_id, limit } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::AttachSessionRecent {
                    session_id,
                    limit,
                })
            }
            Request::SendUserMessage { session_id, text } => {
                Self::SessionTurn(SessionTurnRequest::SendUserMessage { session_id, text })
            }
            Request::SendUserMessageWithPlacement {
                session_id,
                text,
                placement,
            } => Self::SessionTurn(SessionTurnRequest::SendUserMessageWithPlacement {
                session_id,
                text,
                placement,
            }),
            Request::SendUserMessageWithExecution {
                session_id,
                text,
                placement,
                execution,
            } => Self::SessionTurn(SessionTurnRequest::SendUserMessageWithExecution {
                session_id,
                text,
                placement,
                execution,
            }),
            Request::SubmitPrompt {
                session_id,
                submission_id,
                text,
                placement,
                admission,
                require_active_turn,
            } => Self::SessionTurn(SessionTurnRequest::SubmitPrompt {
                session_id,
                submission_id,
                text,
                placement,
                admission,
                require_active_turn,
            }),
            Request::SubmissionQueueStatus { session_id } => {
                Self::SessionTurn(SessionTurnRequest::SubmissionQueueStatus { session_id })
            }
            Request::PrepareSubmissionResume {
                session_id,
                submission_id,
                expected_accepted_sequence,
            } => Self::SessionTurn(SessionTurnRequest::PrepareSubmissionResume {
                session_id,
                submission_id,
                expected_accepted_sequence,
            }),
            Request::ResumeSubmission {
                session_id,
                confirmation,
                operation_id,
            } => Self::SessionTurn(SessionTurnRequest::ResumeSubmission {
                session_id,
                confirmation,
                operation_id,
            }),
            Request::CancelPendingSubmission {
                session_id,
                submission_id,
                expected_accepted_sequence,
                operation_id,
            } => Self::SessionTurn(SessionTurnRequest::CancelPendingSubmission {
                session_id,
                submission_id,
                expected_accepted_sequence,
                operation_id,
            }),
            Request::PendingSubmissions {
                session_id,
                after,
                limit,
            } => Self::SessionTurn(SessionTurnRequest::PendingSubmissions {
                session_id,
                after,
                limit,
            }),
            Request::GetSubmission {
                session_id,
                submission_id,
            } => Self::SessionTurn(SessionTurnRequest::GetSubmission {
                session_id,
                submission_id,
            }),
            Request::SubmitTurn {
                session_id,
                text,
                admission,
            } => Self::SessionTurn(SessionTurnRequest::SubmitTurn {
                session_id,
                text,
                admission,
            }),
            Request::InvokeSkill {
                session_id,
                skill_id,
                arguments,
                display_text,
            } => Self::SessionTurn(SessionTurnRequest::InvokeSkill {
                session_id,
                skill_id,
                arguments,
                display_text,
            }),
            Request::InvokeSkillWithExecution {
                session_id,
                skill_id,
                arguments,
                display_text,
                execution,
            } => Self::SessionTurn(SessionTurnRequest::InvokeSkillWithExecution {
                session_id,
                skill_id,
                arguments,
                display_text,
                execution,
            }),
            Request::CancelSessionTurn {
                session_id,
                expected_turn_id,
                clear_queue,
            } => Self::SessionTurn(SessionTurnRequest::CancelSessionTurn {
                session_id,
                expected_turn_id,
                clear_queue,
            }),
            Request::CancelRuntimeWork {
                session_id,
                work_id,
            } => Self::SessionTurn(SessionTurnRequest::CancelRuntimeWork {
                session_id,
                work_id,
            }),
            Request::RestartSessionCompaction { request } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::RestartSessionCompaction {
                    request,
                }))
            }
            Request::RebuildSessionSummary { request } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::RebuildSessionSummary {
                    request,
                }))
            }
            Request::CompactSession { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::CompactSession { session_id }))
            }
            Request::ProviderAccountModels => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ProviderAccountModels))
            }
            Request::SessionModelRevision { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SessionModelRevision {
                    session_id,
                }))
            }
            Request::SetSessionModelChecked {
                session_id,
                expected_revision,
                provider_plugin_id,
                model_id,
                account_reference,
                external_auth_binding,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetSessionModelChecked {
                session_id,
                expected_revision,
                provider_plugin_id,
                model_id,
                account_reference,
                external_auth_binding,
            })),
            Request::SetSessionModelWithAccount {
                session_id,
                provider_plugin_id,
                model_id,
                account_reference,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetSessionModelWithAccount {
                session_id,
                provider_plugin_id,
                model_id,
                account_reference,
            })),
            Request::SessionPermissionMode { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SessionPermissionMode {
                    session_id,
                }))
            }
            Request::SetSessionPermissionMode { session_id, mode } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetSessionPermissionMode {
                    session_id,
                    mode,
                }))
            }
            Request::SetSessionModel {
                session_id,
                provider_plugin_id,
                model_id,
                external_auth_binding,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetSessionModel {
                session_id,
                provider_plugin_id,
                model_id,
                external_auth_binding,
            })),
            Request::SetSessionReasoning {
                session_id,
                effort,
                summary,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetSessionReasoning {
                session_id,
                effort,
                summary,
            })),
            Request::SessionModelStatus { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SessionModelStatus {
                    session_id,
                }))
            }
            Request::DefaultModelStatus => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::DefaultModelStatus))
            }
            Request::CheckModels {
                check_id,
                session_id,
                provider_plugin_id,
                model_ids,
                timeout_seconds,
                allow_provider_requests,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::CheckModels {
                check_id,
                session_id,
                provider_plugin_id,
                model_ids,
                timeout_seconds,
                allow_provider_requests,
            })),
            Request::GenerateStructuredOutput {
                session_id,
                request_json,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::GenerateStructuredOutput {
                session_id,
                request_json,
            })),
            Request::CancelModelCheck { check_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::CancelModelCheck { check_id }))
            }
            Request::SessionModelListForSession {
                session_id,
                provider_plugin_id,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SessionModelListForSession {
                session_id,
                provider_plugin_id,
            })),
            Request::SessionModelList { provider_plugin_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SessionModelList {
                    provider_plugin_id,
                }))
            }
            Request::JudgementSetup => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::JudgementSetup))
            }
            Request::JudgementSetupValidate { selection_json } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::JudgementSetupValidate {
                    selection_json,
                }))
            }
            Request::SelectOptionalContext { request_json } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SelectOptionalContext {
                    request_json,
                }))
            }
            Request::TurnJudgementObservation {
                session_id,
                turn_id,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::TurnJudgementObservation {
                session_id,
                turn_id,
            })),
            Request::OptionalJudge { request_json } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::OptionalJudge { request_json }))
            }
            Request::JudgementVerify { selection_json } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::JudgementVerify {
                    selection_json,
                }))
            }
            Request::Judge {
                provider_plugin_id,
                auth_profile,
                request_json,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::Judge {
                provider_plugin_id,
                auth_profile,
                request_json,
            })),
            Request::ListAgents => Self::AgentSkillPlugin(AgentSkillPluginRequest::ListAgents),
            Request::ListSkills { session_id } => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::ListSkills { session_id })
            }
            Request::DescribeSkill {
                session_id,
                skill_id,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::DescribeSkill {
                session_id,
                skill_id,
            }),
            Request::ActivateSkill {
                session_id,
                skill_id,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::ActivateSkill {
                session_id,
                skill_id,
            }),
            Request::DeactivateSkill {
                session_id,
                skill_id,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::DeactivateSkill {
                session_id,
                skill_id,
            }),
            Request::ActiveSkills { session_id } => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::ActiveSkills { session_id })
            }
            Request::AgentPolicyStatus => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::AgentPolicyStatus)
            }
            Request::SetSessionAgent {
                session_id,
                agent_id,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::SetSessionAgent {
                session_id,
                agent_id,
            }),
            Request::SessionHistoryAround { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionHistoryAround {
                    session_id,
                    query,
                }))
            }
            Request::ScopedPermissions { query } => {
                Self::PermissionInteraction(PermissionInteractionRequest::ScopedPermissions {
                    query,
                })
            }
            Request::ResolvePermissionsConditional { decision } => Self::PermissionInteraction(
                PermissionInteractionRequest::ResolvePermissionsConditional { decision },
            ),
            Request::ListPermissions => {
                Self::PermissionInteraction(PermissionInteractionRequest::ListPermissions)
            }
            Request::RequestFenceApproval {
                session_id,
                page_id,
                source_digest,
            } => Self::PermissionInteraction(PermissionInteractionRequest::RequestFenceApproval {
                session_id,
                page_id,
                source_digest,
            }),
            Request::ResolvePermission {
                permission_id,
                approved,
                remember,
                remember_scope,
            } => Self::PermissionInteraction(PermissionInteractionRequest::ResolvePermission {
                permission_id,
                approved,
                remember,
                remember_scope,
            }),
            Request::AddPermissionRule {
                agent_id,
                category,
                pattern,
                action,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::AddPermissionRule {
                agent_id,
                category,
                pattern,
                action,
            }),
            Request::ListPluginServices => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::ListPluginServices)
            }
            Request::ListPluginContributions => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::ListPluginContributions)
            }
            Request::InvokePluginServiceContextual {
                context,
                plugin_id,
                interface_id,
                operation,
                payload,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::InvokePluginServiceContextual {
                context,
                plugin_id,
                interface_id,
                operation,
                payload,
            }),
            Request::CancelPluginServiceInvocation { invocation_id } => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::CancelPluginServiceInvocation {
                    invocation_id,
                })
            }
            Request::InvokePluginService {
                plugin_id,
                interface_id,
                operation,
                payload,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::InvokePluginService {
                plugin_id,
                interface_id,
                operation,
                payload,
            }),
            Request::CallPluginService {
                interface_id,
                operation,
                payload,
            } => Self::AgentSkillPlugin(AgentSkillPluginRequest::CallPluginService {
                interface_id,
                operation,
                payload,
            }),
            Request::PublishPluginEvent { topic, payload } => {
                Self::AgentSkillPlugin(AgentSkillPluginRequest::PublishPluginEvent {
                    topic,
                    payload,
                })
            }
            Request::UpdateClientRuntimeContext { runtime_context } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::UpdateClientRuntimeContext { runtime_context }),
            ),
            Request::ChangeSessionWorkingDirectory {
                session_id,
                working_directory,
            } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::ChangeSessionWorkingDirectory {
                    session_id,
                    working_directory,
                },
            )),
            Request::ListWorktrees(payload) => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ListWorktrees(payload)))
            }
            Request::WorktreeCreateStart {
                operation_id,
                request,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::WorktreeCreateStart {
                operation_id,
                request,
            })),
            Request::WorktreeCreateStatus { operation_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::WorktreeCreateStatus {
                    operation_id,
                }))
            }
            Request::WorktreeCreateWait {
                operation_id,
                after_revision,
                timeout_ms,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::WorktreeCreateWait {
                operation_id,
                after_revision,
                timeout_ms,
            })),
            Request::RemoveWorktree(payload) => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RemoveWorktree(payload)))
            }
            Request::PrepareSessionOpen { session_id } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::PrepareSessionOpen {
                    session_id,
                })
            }
            Request::WaitSessionOpenProgress {
                session_id,
                operation_id,
                after_revision,
                timeout_ms,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::WaitSessionOpenProgress {
                session_id,
                operation_id,
                after_revision,
                timeout_ms,
            }),
            Request::ImportExternalSession {
                source_id,
                external_session_id,
                working_directory,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::ImportExternalSession {
                source_id,
                external_session_id,
                working_directory,
            }),
            Request::ImportSessionFile {
                source_id,
                path,
                external_session_id,
                working_directory,
                origin,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::ImportSessionFile {
                source_id,
                path,
                external_session_id,
                working_directory,
                origin,
            }),
            Request::GenerateSessionMilestone { session_id } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::GenerateSessionMilestone { session_id },
            )),
            Request::SessionMilestones { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionMilestones {
                    session_id,
                    query,
                }))
            }
            Request::SessionInputHistoryBefore { session_id, before } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::InputHistoryBefore {
                    session_id,
                    before,
                }))
            }
            Request::SessionDerivationSnapshot { session_id } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionDerivationSnapshot { session_id },
            )),
            Request::SessionDerivationPrompts { session_id, query } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::SessionDerivationPrompts { session_id, query }),
            ),
            Request::DeriveSession { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::DeriveSession { request }))
            }
            Request::SessionDerivationStatus { operation_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionDerivationStatus {
                    operation_id,
                }))
            }
            Request::CancelSessionDerivation { operation_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::CancelSessionDerivation {
                    operation_id,
                }))
            }
            Request::RefreshSessionCatalog {
                working_directory,
                sources,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::RefreshSessionCatalog {
                working_directory,
                sources,
            }),
            Request::RuntimeWorkObservations {
                session_id,
                after,
                limit,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::RuntimeWorkObservations {
                session_id,
                after,
                limit,
            })),
            Request::RuntimeWorkPage { request } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::RuntimeWorkPage { request }))
            }
            Request::ListRuntimeWork { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ListRuntimeWork { session_id }))
            }
            Request::ListBackgroundJobs { session_id } => {
                Self::background_job(BackgroundJobRequest::List { session_id })
            }
            Request::ReadBackgroundJob { request } => {
                Self::background_job(BackgroundJobRequest::Read { request })
            }
            Request::StopBackgroundJob { session_id, job } => {
                Self::background_job(BackgroundJobRequest::Stop { session_id, job })
            }
            Request::LeaveBackgroundJobRunning { session_id, job } => {
                Self::background_job(BackgroundJobRequest::LeaveRunning { session_id, job })
            }
            Request::RuntimeWorkHistory { session_id, limit } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::RuntimeWorkHistory {
                    session_id,
                    limit,
                }))
            }
            Request::SubscribeRuntimeWork { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SubscribeRuntimeWork {
                    session_id,
                }))
            }
            Request::SubscribeCatalogUpdates => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SubscribeCatalogUpdates))
            }
            Request::AttachSessionProjectionWindow {
                session_id,
                request,
            } => Self::SessionSearchAttach(
                SessionSearchAttachRequest::AttachSessionProjectionWindow {
                    session_id,
                    request,
                },
            ),
            Request::SetComposerDraft { scope, text } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SetComposerDraft {
                    scope,
                    text,
                }))
            }
            Request::ComposerDraft { scope } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ComposerDraft { scope }))
            }
            Request::OpenSessionActivityWatch { scope } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::OpenSessionActivityWatch { scope },
            )),
            Request::PullSessionActivityWatch { handle } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::PullSessionActivityWatch { handle },
            )),
            Request::CloseSessionActivityWatch { handle } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::CloseSessionActivityWatch { handle },
            )),
            Request::OpenSessionObservation { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::OpenSessionObservation {
                    request,
                }))
            }
            Request::PullSessionObservation { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::PullSessionObservation {
                    request,
                }))
            }
            Request::CloseSessionObservation { handle } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::CloseSessionObservation {
                    handle,
                }))
            }
            Request::SpawnSession { request } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SpawnSession { request }))
            }
            Request::DurableInteractionControllers { session_id, query } => {
                Self::PermissionInteraction(
                    PermissionInteractionRequest::DurableInteractionControllers {
                        session_id,
                        query,
                    },
                )
            }
            Request::OpenDurableInteractionController { version, binding } => {
                Self::PermissionInteraction(
                    PermissionInteractionRequest::OpenDurableInteractionController {
                        version,
                        binding,
                    },
                )
            }
            Request::DurableInteractionControllerView { version, binding } => {
                Self::PermissionInteraction(
                    PermissionInteractionRequest::DurableInteractionControllerView {
                        version,
                        binding,
                    },
                )
            }
            Request::DurableInteractionControllerInput { input } => Self::PermissionInteraction(
                PermissionInteractionRequest::DurableInteractionControllerInput { input },
            ),
            Request::OpenInteractionController {
                version,
                exchange_id,
            } => Self::PermissionInteraction(
                PermissionInteractionRequest::OpenInteractionController {
                    version,
                    exchange_id,
                },
            ),
            Request::InteractionControllerSnapshot { exchange_id } => Self::PermissionInteraction(
                PermissionInteractionRequest::InteractionControllerSnapshot { exchange_id },
            ),
            Request::InteractionControllerInput { input } => Self::PermissionInteraction(
                PermissionInteractionRequest::InteractionControllerInput { input },
            ),
            Request::ListPendingToolExchanges => {
                Self::PermissionInteraction(PermissionInteractionRequest::ListPendingToolExchanges)
            }
            Request::ResolveToolExchange {
                exchange_id,
                resolution_json,
            } => Self::PermissionInteraction(PermissionInteractionRequest::ResolveToolExchange {
                exchange_id,
                resolution_json,
            }),
            Request::RegisterClientTools { provider_id, tools } => {
                Self::PermissionInteraction(PermissionInteractionRequest::RegisterClientTools {
                    provider_id,
                    tools,
                })
            }
            Request::ClaimClientToolSession { session_id } => {
                Self::PermissionInteraction(PermissionInteractionRequest::ClaimClientToolSession {
                    session_id,
                })
            }
            Request::ReleaseClientToolSession { session_id } => Self::PermissionInteraction(
                PermissionInteractionRequest::ReleaseClientToolSession { session_id },
            ),
            Request::ClientToolResult {
                invocation_id,
                outcome,
            } => Self::PermissionInteraction(PermissionInteractionRequest::ClientToolResult {
                invocation_id,
                outcome,
            }),
            Request::RegisterClientAgentProfiles { profiles } => Self::PermissionInteraction(
                PermissionInteractionRequest::RegisterClientAgentProfiles { profiles },
            ),
            Request::RuntimeStatus => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RuntimeStatus))
            }
            Request::ModelCatalogSnapshot => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ModelCatalogSnapshot))
            }
            Request::RefreshModelCatalog => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::RefreshModelCatalog))
            }
            Request::ModelCatalogDiagnostics => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ModelCatalogDiagnostics))
            }
            Request::PrepareContextGeneration { request } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::PrepareContextGeneration(request),
            )),
            Request::SessionWorkingDocument { request } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionWorkingDocument(request),
            )),
            Request::OpenXrayEndpoint {
                session_id,
                deep_capture,
                origin_grant,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::OpenXrayEndpoint {
                session_id,
                deep_capture,
                origin_grant,
            })),
            Request::CloseXrayEndpoint { endpoint_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::CloseXrayEndpoint {
                    endpoint_id,
                }))
            }
            Request::ReadSessionTraceBlob { request } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::ReadSessionTraceBlob(request),
            )),
            Request::ReadSessionArtifact {
                session_id,
                artifact_id,
                reference_key,
                offset,
                length,
            } => Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ReadSessionArtifact {
                session_id,
                artifact_id,
                reference_key,
                offset,
                length,
            })),
            Request::InvocationInput { session_id, input } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::InvocationInput {
                    session_id,
                    input,
                }))
            }
            Request::ResolvePermissionBatch { batch_id, approved } => {
                Self::PermissionInteraction(PermissionInteractionRequest::ResolvePermissionBatch {
                    batch_id,
                    approved,
                })
            }
            Request::IngestClientMetrics { batch } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::IngestClientMetrics {
                    batch,
                }))
            }
            Request::ListApplicationCommands { plugin_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ListApplicationCommands {
                    plugin_id,
                }))
            }
            Request::InvokeApplicationCommand { request } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::InvokeApplicationCommand {
                    request,
                }))
            }
            Request::CancelApplicationCommand { invocation_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::CancelApplicationCommand {
                    invocation_id,
                }))
            }
            Request::AccountRouting { session_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::AccountRouting { session_id }))
            }
            Request::SetAccountRouting {
                session_id,
                request,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetAccountRouting {
                session_id,
                request,
            })),
            Request::SetAccountPause {
                session_id,
                request,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetAccountPause {
                session_id,
                request,
            })),
            Request::RenameAccount {
                session_id,
                request,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::RenameAccount {
                session_id,
                request,
            })),
            Request::AccountLifecycleCatalog => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::AccountLifecycleCatalog))
            }
            Request::PreviewAccountLifecycle { request, revoke } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::PreviewAccountLifecycle {
                    request,
                    revoke,
                }))
            }
            Request::ExecuteAccountLifecycle { plan_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ExecuteAccountLifecycle {
                    plan_id,
                }))
            }
            Request::DiscoverExternalAuth => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::DiscoverExternalAuth))
            }
            Request::ApproveExternalAuth { candidate } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ApproveExternalAuth {
                    candidate,
                }))
            }
            Request::ListExternalAuth => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ListExternalAuth))
            }
            Request::ExternalAuthStatus => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::ExternalAuthStatus))
            }
            Request::RevokeExternalAuth { binding_id } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::RevokeExternalAuth {
                    binding_id,
                }))
            }
            Request::AuthPoolList => Self::CoreRuntime(Box::new(CoreRuntimeRequest::AuthPoolList)),
            Request::SetAuthPoolPreference { pool, profile } => {
                Self::CoreRuntime(Box::new(CoreRuntimeRequest::SetAuthPoolPreference {
                    pool,
                    profile,
                }))
            }
            Request::ReleaseSessionOwnership { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::ReleaseSessionOwnership {
                    session_id,
                }))
            }
            Request::SessionCategorization { session_id } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionCategorization {
                    session_id,
                }))
            }
            Request::PrepareSessionCompactionRecovery { request } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::PrepareSessionCompactionRecovery { request }),
            ),
            Request::SessionCompactionInspection { session_id, query } => {
                Self::SessionLifecycle(Box::new(
                    SessionLifecycleRequest::SessionCompactionInspection { session_id, query },
                ))
            }
            Request::SessionInspection { session_id, query } => {
                Self::SessionLifecycle(Box::new(SessionLifecycleRequest::SessionInspection {
                    session_id,
                    query,
                }))
            }
            Request::SessionSearch {
                request,
                policy,
                routes,
                hydrate,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearch {
                request,
                policy,
                routes,
                hydrate,
            }),
            Request::SessionSearchProviders => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchProviders)
            }
            Request::SessionSearchExplain {
                request,
                policy,
                routes,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchExplain {
                request,
                policy,
                routes,
            }),
            Request::SessionSearchPurge {
                provider_id,
                confirmation,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchPurge {
                provider_id,
                confirmation,
            }),
            Request::SessionSearchRebuild {
                provider_id,
                confirmation,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchRebuild {
                provider_id,
                confirmation,
            }),
            Request::SessionSearchCompleteBackfillStart { request } => Self::SessionSearchAttach(
                SessionSearchAttachRequest::SessionSearchCompleteBackfillStart { request },
            ),
            Request::SessionSearchBackfillStart { request } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchBackfillStart {
                    request,
                })
            }
            Request::SessionSearchBackfillStatus { operation_id } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchBackfillStatus {
                    operation_id,
                })
            }
            Request::SessionSearchBackfillWait {
                operation_id,
                after_revision,
                timeout_ms,
            } => Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchBackfillWait {
                operation_id,
                after_revision,
                timeout_ms,
            }),
            Request::SessionSearchBackfillCancel { operation_id } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchBackfillCancel {
                    operation_id,
                })
            }
            Request::SessionSearchBackfill { request } => {
                Self::SessionSearchAttach(SessionSearchAttachRequest::SessionSearchBackfill {
                    request,
                })
            }
            Request::SessionCompatibilityInventory { request } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionCompatibilityInventory { request },
            )),
            Request::SessionBulkMigrationStart { request } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionBulkMigrationStart { request },
            )),
            Request::SessionBulkMigrationStatus { operation_id } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::SessionBulkMigrationStatus { operation_id }),
            ),
            Request::SessionBulkMigrationWait {
                operation_id,
                after_revision,
                timeout_ms,
            } => Self::SessionLifecycle(Box::new(
                SessionLifecycleRequest::SessionBulkMigrationWait {
                    operation_id,
                    after_revision,
                    timeout_ms,
                },
            )),
            Request::SessionBulkMigrationCancel { operation_id } => Self::SessionLifecycle(
                Box::new(SessionLifecycleRequest::SessionBulkMigrationCancel { operation_id }),
            ),
            Request::AppendPresentationNote {
                session_id,
                source_id,
                note_id,
                text,
                format,
            } => Self::CoreRuntime(Box::new(CoreRuntimeRequest::AppendPresentationNote {
                session_id,
                source_id,
                note_id,
                text,
                format,
            })),
        }
    }
}
