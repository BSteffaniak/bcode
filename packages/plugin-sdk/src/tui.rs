//! Native Tokio-backed TUI surface host APIs for plugins.

pub mod focused_input;
/// Invocation-bound typed product TUI host callbacks.
pub mod host;
pub mod keymap;
pub mod portable;

pub use focused_input::{
    FocusedTextFieldAdapter, FocusedTextFieldEdit, FocusedTextFieldEditResult,
    FocusedTextFieldIdentity, FocusedTextFieldSnapshot,
};

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use crate::interaction::{InteractionInput, InteractionOutput, PluginInteraction};
use bcode_session_models::{ProjectionWindowRequest, SessionId};
use bcode_session_view_models::{ReasoningPresentationPolicy, SessionViewSnapshot};
use bmux_keyboard::KeyStroke;
use bmux_text_edit::{TextEditCommand, TextMotion};
use bmux_tui::event::{Event, EventOutcome};
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
#[cfg(test)]
use bmux_tui::paint::LocalRect;
use bmux_tui::paint::PaintCx;
use bmux_tui::prelude::{Line, Style};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::mpsc;

/// Asynchronous result of rechecking one exact judgement selection before launch.
pub type PluginJudgementValidationFuture =
    Pin<Box<dyn Future<Output = Result<bool, PluginTuiHostError>> + Send + 'static>>;

/// Asynchronous, bounded judgement setup discovery result.
pub type PluginJudgementSetupFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_model::judgement::SetupCatalog, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Boxed error returned by native TUI plugin surface factories.
pub type PluginTuiError = Box<dyn Error + Send + Sync>;

/// Boxed native TUI plugin surface.
pub type BoxedPluginTuiSurface = Box<dyn PluginTuiSurface>;

/// Boxed native TUI plugin surface future.
pub type PluginTuiSurfaceFuture =
    Pin<Box<dyn Future<Output = Result<BoxedPluginTuiSurface, PluginTuiError>> + Send + 'static>>;

/// Boxed asynchronous task accepted by a plugin host.
pub type PluginTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Errors returned by TUI host capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginTuiHostError {
    /// This host does not support the requested capability.
    Unsupported(String),
    /// The plugin is not permitted to use the requested capability.
    PermissionDenied(String),
    /// The plugin requested an invalid host operation.
    InvalidRequest(String),
    /// The host failed while preparing the operation.
    Internal(String),
}

impl fmt::Display for PluginTuiHostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(message)
            | Self::PermissionDenied(message)
            | Self::InvalidRequest(message)
            | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl Error for PluginTuiHostError {}

/// Renderer-neutral durable workflow binding supplied by the owning plugin.
///
/// The fields are deliberately bounded and generic. Domain data belongs in the typed workflow
/// input and compiled definition rather than in an opaque metadata payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowBinding {
    /// Plugin that owns product presentation and lifecycle vocabulary.
    pub owner_plugin_id: String,
    /// Stable product-facing workflow kind within the owner plugin.
    pub workflow_kind: String,
    /// Stable scope key used for bounded associated-run lookup, such as a session identity.
    pub scope_key: String,
    /// Optional compact user-facing label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_label: Option<String>,
    /// Whether at most one non-terminal run may exist for this owner/kind/scope.
    #[serde(default)]
    pub single_active: bool,
}

impl PluginWorkflowBinding {
    /// Return the exact generic lookup key carried across plugin host boundaries.
    #[must_use]
    pub fn lookup(&self) -> PluginWorkflowLookup {
        PluginWorkflowLookup {
            owner_plugin_id: self.owner_plugin_id.clone(),
            workflow_kind: self.workflow_kind.clone(),
            scope_key: self.scope_key.clone(),
        }
    }
}

/// Exact generic workflow association key available to plugin surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowLookup {
    pub owner_plugin_id: String,
    pub workflow_kind: String,
    pub scope_key: String,
}

/// Durable workflow status exposed without coupling the plugin SDK to persistence internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginWorkflowStatus {
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
    RepairRequired,
}

/// Bounded associated workflow summary exposed to plugin-owned surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowSummary {
    pub run_id: String,
    pub definition_id: String,
    pub definition_version: u32,
    pub status: PluginWorkflowStatus,
    /// Whether durable cancellation has been requested but the run is not yet terminal.
    #[serde(default)]
    pub cancellation_requested: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Bounded associated workflow inspection exposed to plugin-owned surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowInspection {
    pub run: PluginWorkflowSummary,
    pub definition: bcode_workflow::WorkflowDefinition,
    pub waits: Vec<serde_json::Value>,
    pub attempts: Vec<serde_json::Value>,
    pub events: Vec<serde_json::Value>,
    pub grants: Vec<serde_json::Value>,
    pub resource_leases: Vec<serde_json::Value>,
    pub outputs: Vec<serde_json::Value>,
    pub child_session_ids: Vec<SessionId>,
}

/// Lifecycle transition available through generic plugin host workflow routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginWorkflowControlAction {
    Pause,
    Resume,
    Cancel,
}

/// Result of applying one associated workflow lifecycle transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowControlResult {
    pub run: Option<PluginWorkflowSummary>,
    pub changed: bool,
}

/// Async associated workflow lookup result.
pub type PluginWorkflowLookupFuture = Pin<
    Box<
        dyn Future<Output = Result<Option<PluginWorkflowSummary>, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async associated workflow inspection result.
pub type PluginWorkflowInspectionFuture = Pin<
    Box<
        dyn Future<Output = Result<Option<PluginWorkflowInspection>, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async associated workflow lifecycle result.
pub type PluginWorkflowControlFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowControlResult, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async portable workflow-authoring catalog result.
pub type PluginWorkflowAuthoringCatalogFuture = Pin<
    Box<
        dyn Future<
                Output = Result<
                    bcode_workflow::WorkflowAuthoringCatalogSnapshot,
                    PluginTuiHostError,
                >,
            > + Send
            + 'static,
    >,
>;

/// Async portable workflow launch-catalog result.
pub type PluginWorkflowLaunchCatalogFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowLaunchCatalogPage, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async exact workflow launch-detail result.
pub type PluginWorkflowLaunchDetailFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowLaunchDetail, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Portable authored draft used by plugin-owned authoring surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowAuthoringDraft {
    pub workflow_id: String,
    pub draft_id: String,
    pub base_revision: Option<u64>,
    pub generation: u64,
    pub document: bcode_workflow::WorkflowAuthoringDocument,
    pub producer: bcode_workflow::WorkflowProducerProvenance,
}

/// Result of applying one optimistic semantic draft edit batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginWorkflowAuthoringEditResult {
    Updated(Box<PluginWorkflowAuthoringDraft>),
    Conflict {
        expected_generation: u64,
        current_generation: u64,
    },
    Rejected {
        diagnostics: Vec<bcode_workflow::WorkflowValidationDiagnostic>,
    },
}

/// Result of publishing one exact draft generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginWorkflowAuthoringPublishResult {
    Published {
        revision: u64,
        activated: bool,
    },
    Conflict {
        expected_generation: u64,
        current_generation: u64,
    },
}

/// Async workflow-authoring draft result.
pub type PluginWorkflowAuthoringDraftFuture = Pin<
    Box<
        dyn Future<Output = Result<Option<PluginWorkflowAuthoringDraft>, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async canonical fork of one exact immutable authored revision.
pub type PluginWorkflowAuthoringForkFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowAuthoringDraft, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Portable immutable revision document used for semantic authoring review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowAuthoringRevision {
    pub workflow_id: String,
    pub revision: u64,
    pub document: bcode_workflow::WorkflowAuthoringDocument,
}

/// Result of preparing a fresh session for a plugin setup surface.
pub type PluginCreateSessionFuture =
    Pin<Box<dyn Future<Output = Result<SessionId, PluginTuiHostError>> + Send + 'static>>;

/// Bounded session working-document operation result.
pub type PluginWorkingDocumentFuture = Pin<
    Box<
        dyn Future<
                Output = Result<
                    Option<bcode_session_models::SessionWorkingDocument>,
                    PluginTuiHostError,
                >,
            > + Send
            + 'static,
    >,
>;

pub use crate::generation::{
    PluginStructuredGenerationControl, PluginStructuredGenerationRequest,
    PluginStructuredGenerationResult,
};

/// Async structured model-generation result.
pub type PluginStructuredGenerationFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginStructuredGenerationResult, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Result of explicitly accepting one generated workflow candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginWorkflowGeneratedCandidateAcceptance {
    Created(Box<PluginWorkflowAuthoringDraft>),
    Updated(Box<PluginWorkflowAuthoringDraft>),
    Conflict {
        expected_generation: u64,
        current_generation: u64,
    },
    Rejected {
        diagnostics: Vec<bcode_workflow::WorkflowValidationDiagnostic>,
    },
}

/// Async generated-candidate acceptance result.
pub type PluginWorkflowGeneratedCandidateAcceptanceFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowGeneratedCandidateAcceptance, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Exact existing draft target for generated candidate replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkflowGeneratedCandidateTarget {
    pub workflow_id: String,
    pub draft_id: String,
    pub expected_generation: u64,
}

/// Renderer-neutral generated candidate awaiting explicit user acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkflowGeneratedCandidate {
    pub document: bcode_workflow::WorkflowAuthoringDocument,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<PluginWorkflowGeneratedCandidateTarget>,
    pub draft_id: String,
    pub repair_attempts: u32,
}

/// Async workflow-template instantiation result.
pub type PluginWorkflowTemplateInstantiationFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowAuthoringDraft, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Renderer-neutral request to instantiate one exact maintainable template as a mutable draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkflowTemplateInstantiationRequest {
    pub owner_plugin_id: String,
    pub template_id: String,
    pub template_version: u32,
    pub workflow_id: String,
    pub draft_id: String,
}

/// Renderer-neutral request to start one exact enabled workflow template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkflowTemplateStartRequest {
    pub owner_plugin_id: String,
    pub template_id: String,
    pub template_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub parent_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_snapshot: Option<String>,
    pub configuration: serde_json::Value,
    pub limits: bcode_workflow::WorkflowRunLimitPolicy,
}

/// Async workflow-authoring revision result.
pub type PluginWorkflowAuthoringRevisionFuture = Pin<
    Box<
        dyn Future<Output = Result<Option<PluginWorkflowAuthoringRevision>, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async workflow-authoring edit result.
pub type PluginWorkflowAuthoringEditFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowAuthoringEditResult, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async workflow-authoring validation result.
pub type PluginWorkflowAuthoringValidationFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowValidationReport, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async advisory delegation-prerequisite inspection; never an execution grant.
pub type PluginWorkflowDelegationPreflightFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowDelegationPreflight, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async workflow-source apply result.
pub type PluginWorkflowAuthoringApplyFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowSourceApplyResult, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async workflow-authoring preview result.
pub type PluginWorkflowAuthoringPreviewFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_workflow::WorkflowCompilationPreview, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Async workflow-authoring publication result.
pub type PluginWorkflowAuthoringPublishFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowAuthoringPublishResult, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Renderer-neutral request to start one exact published workflow-package export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkflowPackageExportStartRequest {
    pub package_export: bcode_workflow::WorkflowPackageExportIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub parent_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
}

/// Async workflow-authoring start result.
pub type PluginWorkflowAuthoringStartFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowStartResponse, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Renderer-neutral request for a plugin surface to start one durable workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowStartRequest {
    /// Logical and exact identities derived from the validated compiled definition.
    pub identity: bcode_workflow::WorkflowDefinitionIdentity,
    pub definition: bcode_workflow::WorkflowDefinition,
    /// Optional stable run identity chosen by the plugin for crash-safe start retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub parent_session_id: SessionId,
    pub input: serde_json::Value,
    pub binding: PluginWorkflowBinding,
    /// Plugin-owned execution budgets, preserved by frontend adapters.
    #[serde(default)]
    pub limits: bcode_workflow::WorkflowRunLimitPolicy,
}

impl PluginWorkflowStartRequest {
    /// Build a renderer-neutral start request from a typed durable specification and typed input.
    ///
    /// # Errors
    ///
    /// Returns an error when the input cannot be serialized or fails its generated schema.
    pub fn typed<I>(
        spec: &bcode_workflow::WorkflowSpec<I>,
        input: &I,
        parent_session_id: SessionId,
        binding: PluginWorkflowBinding,
        run_id: Option<String>,
    ) -> Result<Self, bcode_workflow::WorkflowError>
    where
        I: Serialize + DeserializeOwned + schemars::JsonSchema + Send + 'static,
    {
        Ok(Self {
            identity: spec.identity().clone(),
            definition: spec.definition().clone(),
            run_id,
            parent_session_id,
            input: spec.serialize_input(input)?,
            binding,
            limits: bcode_workflow::WorkflowRunLimitPolicy::default(),
        })
    }
}

/// Async workflow-start result returned by a native TUI host.
pub type PluginWorkflowStartFuture = Pin<
    Box<
        dyn Future<Output = Result<PluginWorkflowStartResponse, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Renderer-neutral durable workflow-start result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginWorkflowStartResponse {
    pub run_id: String,
    pub runtime_work_id: String,
}

/// Request to observe renderer-neutral semantic state for one explicit Bcode session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSessionViewSubscriptionRequest {
    /// Session to observe.
    pub session_id: SessionId,
    /// Bounded projection window used for initial attachment and authoritative resynchronization.
    pub projection: ProjectionWindowRequest,
    /// Renderer-local reasoning presentation policy. This never changes provider requests or
    /// durable session history.
    pub reasoning_policy: ReasoningPresentationPolicy,
    /// Requested snapshot channel buffer size. Hosts may clamp this value.
    pub buffer: usize,
}

/// Semantic session-view updates delivered to plugin-owned TUI surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginSessionViewUpdate {
    /// Complete authoritative state. Consumers replace prior state by session id.
    Snapshot(Box<SessionViewSnapshot>),
    /// The observer stopped because attachment or daemon connectivity failed.
    Disconnected {
        /// Human-readable failure message.
        message: String,
    },
}

/// Active subscription to renderer-neutral semantic session state.
#[derive(Debug)]
pub struct PluginSessionViewSubscription {
    /// Receiver for complete authoritative snapshots and terminal observer failures.
    pub receiver: mpsc::Receiver<PluginSessionViewUpdate>,
}

/// Async bounded usage query result.
pub type PluginUsageReportFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_usage_models::UsageReport, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;
/// Async explicit usage collection result.
pub type PluginUsageCollectFuture = Pin<
    Box<
        dyn Future<Output = Result<bcode_session_models::SessionUsagePage, PluginTuiHostError>>
            + Send
            + 'static,
    >,
>;

/// Host services available to native TUI plugin surfaces.
pub trait PluginTuiHost: Send + Sync {
    /// Clone only the actual local product host for selected frontend callbacks.
    /// This is Rust-local authority; it is never serialized or inferred from plugin metadata.
    fn retained_product_host(&self) -> Option<Arc<dyn PluginTuiHost>> {
        None
    }
    /// Read one revision-pinned scheduling observation page through the application boundary.
    fn workflow_scheduling_page(
        &self,
        _request: bcode_workflow::WorkflowSchedulingPageRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        bcode_workflow::WorkflowSchedulingPage<
                            bcode_workflow_view_models::WorkflowSchedulingView,
                        >,
                        PluginTuiHostError,
                    >,
                > + Send,
        >,
    > {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "scheduling pagination unavailable".into(),
            ))
        })
    }

    /// Recheck one exact evaluator/account selection immediately before workflow launch.
    fn validate_judgement_setup(
        &self,
        _selection: bcode_model::judgement::SetupSelection,
    ) -> PluginJudgementValidationFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "judgement validation unavailable".into(),
            ))
        })
    }

    /// Discover secret-free, enabled judgement evaluator options through the application.
    fn judgement_setup(&self) -> PluginJudgementSetupFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "judgement setup unavailable".into(),
            ))
        })
    }

    /// Query a bounded, normalized reporting snapshot.
    fn usage_report(&self, _query: bcode_usage_models::UsageQuery) -> PluginUsageReportFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "usage reporting unavailable".into(),
            ))
        })
    }
    /// Explicitly collect a bounded page of one session's accounting projection.
    fn collect_usage(
        &self,
        _session_id: SessionId,
        _query: bcode_session_models::SessionUsageQuery,
    ) -> PluginUsageCollectFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "usage collection unavailable".into(),
            ))
        })
    }
    /// Spawn an async task on Bcode's native Tokio runtime.
    fn spawn(&self, task: PluginTask);

    /// Spawn blocking work on Bcode's Tokio blocking pool.
    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>);

    /// Request another terminal redraw.
    fn request_redraw(&self);

    /// Copy plain text to the host clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error when the host does not support clipboard writes or the platform clipboard
    /// cannot be opened or updated.
    fn copy_text(&self, _text: String) -> Result<(), PluginTuiHostError> {
        Err(PluginTuiHostError::Unsupported(
            "clipboard writes are not available from this host".to_string(),
        ))
    }

    /// Contributor action resolution in an explicitly active input scope.
    fn keymap_action(&self, _scope: &str, _stroke: KeyStroke) -> Option<String> {
        None
    }

    /// Explicit configured stroke ownership, including unbound and unresolved actions.
    /// Hosts should override this alongside action resolution to prevent text fallback bypasses.
    fn keymap_is_overridden(&self, _scope: &str, _stroke: KeyStroke) -> bool {
        false
    }

    /// Effective shortcuts for presentation. An empty list means unbound or unavailable.
    fn keymap_keys(&self, _scope: &str, _action: &str) -> Vec<String> {
        Vec::new()
    }

    /// Effective diff layout preference of the host (the user's diff viewer configuration,
    /// including any in-session override), for surfaces that render diffs.
    ///
    /// Presentation only: it never affects routing or persisted outcomes. `None` means the host
    /// does not provide one and the surface keeps its own default.
    fn diff_layout(&self) -> Option<PluginTuiDiffLayout> {
        None
    }

    /// Resolve a key stroke to one host-configured text edit command.
    fn text_edit_command(&self, _stroke: KeyStroke) -> Option<TextEditCommand> {
        None
    }

    /// Resolve a key stroke to one host-configured selection motion.
    fn text_selection_motion(&self, _stroke: KeyStroke) -> Option<TextMotion> {
        None
    }

    /// Return whether a key stroke is configured to submit composer-like input.
    fn text_submit(&self, _stroke: KeyStroke) -> bool {
        false
    }

    /// Inspect configured delegation prerequisites through the application boundary.
    /// This is advisory and never grants graph-edit or tool execution authority.
    fn workflow_delegation_preflight(
        &self,
        _plugin_id: String,
    ) -> PluginWorkflowDelegationPreflightFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow delegation preflight is not available from this host".into(),
            ))
        })
    }

    /// Start one durable workflow through the host's generic workflow service.
    ///
    /// # Errors
    ///
    /// Returns an error when the host does not expose workflow start, permission is denied, or the
    /// daemon rejects registration/run admission.
    fn start_workflow(&self, _request: PluginWorkflowStartRequest) -> PluginWorkflowStartFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow start is not available from this host".to_string(),
            ))
        })
    }

    /// Return the newest workflow associated with one exact generic binding.
    fn associated_workflow(&self, _lookup: PluginWorkflowLookup) -> PluginWorkflowLookupFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow lookup is not available from this host".to_string(),
            ))
        })
    }

    /// Return a bounded aggregate inspection for the newest associated workflow.
    fn inspect_associated_workflow(
        &self,
        _lookup: PluginWorkflowLookup,
        _limit: usize,
    ) -> PluginWorkflowInspectionFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow inspection is not available from this host".to_string(),
            ))
        })
    }

    /// Apply one lifecycle transition to the newest associated workflow.
    fn control_associated_workflow(
        &self,
        _lookup: PluginWorkflowLookup,
        _action: PluginWorkflowControlAction,
    ) -> PluginWorkflowControlFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow lifecycle control is not available from this host".to_string(),
            ))
        })
    }

    /// Load the current bounded portable workflow-authoring catalog.
    ///
    /// The returned catalog contains only public workflow contracts. It does not expose daemon,
    /// plugin-runtime, or persistence implementation state.
    fn workflow_authoring_catalog(&self) -> PluginWorkflowAuthoringCatalogFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Discover one bounded renderer-neutral workflow launch catalog.
    fn workflow_launch_catalog(
        &self,
        _request: bcode_workflow::WorkflowLaunchCatalogRequest,
    ) -> PluginWorkflowLaunchCatalogFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow launch discovery is not available from this host".to_string(),
            ))
        })
    }

    /// Inspect one exact renderer-neutral workflow launch target.
    fn workflow_launch_detail(
        &self,
        _request: bcode_workflow::WorkflowLaunchDetailRequest,
    ) -> PluginWorkflowLaunchDetailFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow launch detail is not available from this host".to_string(),
            ))
        })
    }

    /// Create a fresh session using the current frontend draft settings, or finish configuring
    /// a previously created session after a failed attempt. Never submits a model turn.
    fn prepare_fresh_session(&self, _existing: Option<SessionId>) -> PluginCreateSessionFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "fresh session setup is unavailable".into(),
            ))
        })
    }

    /// Explicitly prepare or inspect a confined, mutable session working document.
    fn session_working_document(
        &self,
        _request: bcode_session_models::SessionWorkingDocumentRequest,
    ) -> PluginWorkingDocumentFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "session working documents are unavailable".into(),
            ))
        })
    }

    /// Run one bounded, tool-free, structured model turn through the normal session boundary.
    fn generate_structured_output(
        &self,
        _request: PluginStructuredGenerationRequest,
    ) -> PluginStructuredGenerationFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "structured generation is not available from this host".to_string(),
            ))
        })
    }

    /// Run structured generation with explicit observation and cancellation.
    /// Hosts without live support reject this request rather than silently ignoring cancellation.
    fn generate_observable_structured_output(
        &self,
        _request: PluginStructuredGenerationRequest,
        _control: PluginStructuredGenerationControl,
    ) -> PluginStructuredGenerationFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "observable generation is unavailable".into(),
            ))
        })
    }

    /// Persist one explicitly accepted generated candidate as a new or existing mutable draft.
    ///
    /// This operation cannot publish, activate, start, or grant permissions. Existing draft
    /// replacement remains guarded by exact optimistic generation.
    fn accept_generated_workflow_candidate(
        &self,
        _candidate: PluginWorkflowGeneratedCandidate,
    ) -> PluginWorkflowGeneratedCandidateAcceptanceFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "generated workflow candidate acceptance is not available from this host"
                    .to_string(),
            ))
        })
    }

    /// Instantiate one exact maintainable plugin template as normal mutable authored state.
    fn instantiate_workflow_template(
        &self,
        _request: PluginWorkflowTemplateInstantiationRequest,
    ) -> PluginWorkflowTemplateInstantiationFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow template instantiation is not available from this host".to_string(),
            ))
        })
    }

    /// Load one exact mutable authored-workflow draft.
    fn workflow_authoring_draft(
        &self,
        _workflow_id: String,
        _draft_id: String,
    ) -> PluginWorkflowAuthoringDraftFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Fork one exact immutable authored revision into a new mutable draft.
    fn fork_workflow_authoring_revision(
        &self,
        _workflow_id: String,
        _revision: u64,
        _draft_id: String,
        _producer: bcode_workflow::WorkflowProducerProvenance,
    ) -> PluginWorkflowAuthoringForkFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring revision forking is not available from this host".to_string(),
            ))
        })
    }

    /// Load one exact immutable authored-workflow revision for semantic review.
    fn workflow_authoring_revision(
        &self,
        _workflow_id: String,
        _revision: u64,
    ) -> PluginWorkflowAuthoringRevisionFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Apply one generation-checked renderer-neutral semantic edit batch.
    fn apply_workflow_authoring_edits(
        &self,
        _workflow_id: String,
        _draft_id: String,
        _batch: bcode_workflow::WorkflowAuthoringEditBatch,
        _producer: bcode_workflow::WorkflowProducerProvenance,
    ) -> PluginWorkflowAuthoringEditFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Validate one portable authoring document without mutation.
    fn validate_workflow_authoring(
        &self,
        _document: bcode_workflow::WorkflowAuthoringDocument,
    ) -> PluginWorkflowAuthoringValidationFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Apply one exact source document through the canonical source-aware lifecycle.
    fn apply_workflow_source(
        &self,
        _source_format: bcode_workflow::WorkflowSourceFormat,
        _source: String,
        _draft_id: String,
    ) -> PluginWorkflowAuthoringApplyFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow source apply is not available from this host".to_string(),
            ))
        })
    }

    /// Compile and preview one portable authoring document without mutation.
    fn preview_workflow_authoring(
        &self,
        _document: bcode_workflow::WorkflowAuthoringDocument,
        _configuration: Option<serde_json::Value>,
    ) -> PluginWorkflowAuthoringPreviewFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Publish one exact draft generation as an immutable authored revision.
    fn publish_workflow_authoring_draft(
        &self,
        _workflow_id: String,
        _draft_id: String,
        _expected_generation: u64,
        _activate: bool,
    ) -> PluginWorkflowAuthoringPublishFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Explicitly start one immutable authored-workflow revision.
    fn start_authored_workflow_revision(
        &self,
        _workflow_id: String,
        _revision: u64,
        _parent_session_id: SessionId,
        _workspace_snapshot: Option<String>,
        _configuration: Option<serde_json::Value>,
    ) -> PluginWorkflowAuthoringStartFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow authoring is not available from this host".to_string(),
            ))
        })
    }

    /// Start one exact immutable published package export through the portable application contract.
    fn start_workflow_package_export(
        &self,
        _request: PluginWorkflowPackageExportStartRequest,
    ) -> PluginWorkflowAuthoringStartFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow package export start is not available from this host".to_string(),
            ))
        })
    }

    /// Start one exact enabled plugin-owned workflow template.
    fn start_workflow_template(
        &self,
        _request: PluginWorkflowTemplateStartRequest,
    ) -> PluginWorkflowAuthoringStartFuture {
        Box::pin(async {
            Err(PluginTuiHostError::Unsupported(
                "workflow template start is not available from this host".to_string(),
            ))
        })
    }

    /// Observe renderer-neutral semantic state for one explicit Bcode session.
    ///
    /// The host owns bounded attachment, event projection, reconnect, and resynchronization. Every
    /// update is a complete `SessionViewSnapshot`, so consumers replace prior state instead of
    /// interpreting raw durable or live events.
    ///
    /// # Errors
    ///
    /// Returns an error when the host does not support semantic session observation, permission is
    /// denied, or the request is invalid.
    fn subscribe_session_view(
        &self,
        _request: PluginSessionViewSubscriptionRequest,
    ) -> Result<PluginSessionViewSubscription, PluginTuiHostError> {
        Err(PluginTuiHostError::Unsupported(
            "semantic session observation is not available from this host".to_string(),
        ))
    }
}

/// Text returned by a plugin-owned TUI surface.
///
/// Legacy string values deserialize as plain text. Rich text is opt-in through the formatted
/// object shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PluginTuiText {
    /// Backward-compatible untyped text, interpreted literally.
    Plain(String),
    /// Explicitly formatted text.
    Formatted {
        /// Text content.
        text: String,
        /// Renderer-neutral format.
        #[serde(default)]
        format: bcode_command::CommandTextFormat,
    },
}

impl PluginTuiText {
    /// Split this value into text and its explicit renderer-neutral format.
    #[must_use]
    pub fn into_parts(self) -> (String, bcode_command::CommandTextFormat) {
        match self {
            Self::Plain(text) => (text, bcode_command::CommandTextFormat::PlainText),
            Self::Formatted { text, format } => (text, format),
        }
    }
}

/// Typed outcome returned when a plugin-owned TUI surface closes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiSurfaceOutcome {
    /// Optional host status text.
    #[serde(default)]
    pub status: Option<String>,
    /// Optional transcript text. Legacy strings remain plain text.
    #[serde(default)]
    pub append_text: Option<PluginTuiText>,
    /// Optional plugin command to invoke after this surface closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoke_command: Option<bcode_command::CommandAction>,
    /// Arguments supplied to `invoke_command`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub command_args: std::collections::BTreeMap<String, String>,
    /// Optional working directory to attach to the active session.
    #[serde(default)]
    pub set_session_working_directory: Option<String>,
}

/// Renderer-neutral update delivered to a plugin-owned surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginTuiSurfaceUpdate {
    /// Report that the catalog is being fetched. Stale content may remain visible.
    WorkflowCatalogLoading { stale: bool },
    /// Replace workflow presentation from one authoritative bounded projection.
    WorkflowRun(Box<bcode_workflow_view_models::WorkflowRunView>),
    /// Replace workflow catalog presentation from one authoritative bounded projection.
    WorkflowCatalog(bcode_workflow_view_models::WorkflowCatalogView),
    /// Append one exact continuation page to the current catalog query.
    WorkflowCatalogPage(bcode_workflow_view_models::WorkflowCatalogView),
    /// Report a bounded catalog request failure without implying observer disconnection.
    WorkflowCatalogError { message: String },
    /// Report that selected-run detail is being fetched.
    WorkflowRunLoading { run_id: String },
    /// Report a selected-run detail failure without implying observer disconnection.
    WorkflowRunError { run_id: String, message: String },
    /// Select one exact run whose bounded detail should be loaded by the host.
    SelectWorkflowRun { run_id: String },
    /// The observer requires bounded snapshot replacement.
    /// Canonical state replacement is underway after a bounded live gap.
    Resyncing,
    /// Live observation stopped or entered a degraded state.
    Disconnected { message: String },
}

/// Sender retained by a host observer for one plugin surface.
pub type PluginTuiSurfaceUpdateSender = mpsc::Sender<PluginTuiSurfaceUpdate>;

/// Receiver owned by one plugin surface.
pub type PluginTuiSurfaceUpdateReceiver = mpsc::Receiver<PluginTuiSurfaceUpdate>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginTuiAction {
    /// No host action is needed.
    None,
    /// Redraw the terminal.
    Redraw,
    /// Close the current surface.
    Close { outcome: Option<serde_json::Value> },
    /// Open an ordinary Bcode session and resume this surface when the native viewer returns.
    OpenSession { session_id: SessionId },
    /// Open another registered surface with renderer-neutral options.
    OpenSurface {
        plugin_id: String,
        surface_id: String,
        options: serde_json::Value,
    },
    /// Subscribe this retained surface to bounded workflow snapshots and live invalidation.
    SubscribeWorkflowRuns,
    /// Load bounded detail for one exact selected workflow run.
    SelectWorkflowRun { run_id: String },
    /// Replace the active workflow catalog query and fetch its first bounded page.
    UpdateWorkflowCatalogQuery {
        filter: bcode_workflow_view_models::WorkflowCatalogFilter,
        sort: bcode_workflow_view_models::WorkflowCatalogSort,
        group: bcode_workflow_view_models::WorkflowCatalogGroup,
        search: Option<String>,
    },
    /// Request another bounded workflow catalog page.
    LoadMoreWorkflowRuns {
        cursor: bcode_workflow_view_models::WorkflowCatalogCursor,
    },
    /// Invoke a plugin-owned command through the host application without closing this surface.
    InvokePluginCommand {
        plugin_id: String,
        command_id: String,
        arguments: Option<String>,
    },
    /// Run a host command.
    RunCommand { command: String },
}

impl PluginTuiAction {
    /// Return whether this action requests a redraw.
    #[must_use]
    pub const fn requests_redraw(&self) -> bool {
        matches!(self, Self::Redraw | Self::OpenSession { .. })
    }
}

/// Host-owned transcript header hints supplied by a plugin visual adapter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiTranscriptHeader {
    /// Plugin-selected title for host transcript chrome.
    pub title: Option<String>,
    /// Configured invocation timeout in milliseconds, when known.
    pub timeout_ms: Option<u64>,
}

/// How a visual adapter's rows should be composed into the host transcript block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginTuiVisualRenderMode {
    /// Rows are rendered inside the host-provided transcript block chrome/header.
    Inline,
    /// Rows are rendered inside host transcript block chrome with a plugin-selected title.
    TranscriptBlock,
    /// Rows replace the host-provided transcript block chrome/header.
    FullBlock,
}

/// Diff layout preference supplied by the TUI host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginTuiDiffLayout {
    Auto { breakpoint: u16 },
    Unified,
    SideBySide,
}

/// Compact terminal syntax color supplied by the TUI host without palette conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiSyntaxColor(u32);

impl PluginTuiSyntaxColor {
    const DEFAULT: u32 = 0;
    const ANSI_BASE: u32 = 1;
    const INDEXED_BASE: u32 = 17;
    const RGB_BASE: u32 = 273;

    /// Preserve a terminal backend color in the plugin presentation contract.
    #[must_use]
    pub const fn from_tui(color: bmux_tui::style::Color) -> Self {
        use bmux_tui::style::Color;
        let value = match color {
            Color::Default => Self::DEFAULT,
            Color::Black => Self::ANSI_BASE,
            Color::Red => Self::ANSI_BASE + 1,
            Color::Green => Self::ANSI_BASE + 2,
            Color::Yellow => Self::ANSI_BASE + 3,
            Color::Blue => Self::ANSI_BASE + 4,
            Color::Magenta => Self::ANSI_BASE + 5,
            Color::Cyan => Self::ANSI_BASE + 6,
            Color::White => Self::ANSI_BASE + 7,
            Color::BrightBlack => Self::ANSI_BASE + 8,
            Color::BrightRed => Self::ANSI_BASE + 9,
            Color::BrightGreen => Self::ANSI_BASE + 10,
            Color::BrightYellow => Self::ANSI_BASE + 11,
            Color::BrightBlue => Self::ANSI_BASE + 12,
            Color::BrightMagenta => Self::ANSI_BASE + 13,
            Color::BrightCyan => Self::ANSI_BASE + 14,
            Color::BrightWhite => Self::ANSI_BASE + 15,
            Color::Indexed(index) => Self::INDEXED_BASE + index as u32,
            Color::Rgb(r, g, b) => {
                Self::RGB_BASE + ((r as u32) << 16) + ((g as u32) << 8) + b as u32
            }
        };
        Self(value)
    }

    /// Construct an explicit RGB syntax color.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::from_tui(bmux_tui::style::Color::Rgb(r, g, b))
    }

    /// Restore the exact terminal backend color.
    #[must_use]
    pub fn to_tui(self) -> bmux_tui::style::Color {
        use bmux_tui::style::Color;
        match self.0 {
            Self::DEFAULT => Color::Default,
            1 => Color::Black,
            2 => Color::Red,
            3 => Color::Green,
            4 => Color::Yellow,
            5 => Color::Blue,
            6 => Color::Magenta,
            7 => Color::Cyan,
            8 => Color::White,
            9 => Color::BrightBlack,
            10 => Color::BrightRed,
            11 => Color::BrightGreen,
            12 => Color::BrightYellow,
            13 => Color::BrightBlue,
            14 => Color::BrightMagenta,
            15 => Color::BrightCyan,
            16 => Color::BrightWhite,
            value if value < Self::RGB_BASE => {
                Color::Indexed(u8::try_from(value - Self::INDEXED_BASE).unwrap_or(u8::MAX))
            }
            value => {
                let rgb = value - Self::RGB_BASE;
                Color::Rgb(
                    u8::try_from((rgb >> 16) & 0xff).unwrap_or_default(),
                    u8::try_from((rgb >> 8) & 0xff).unwrap_or_default(),
                    u8::try_from(rgb & 0xff).unwrap_or_default(),
                )
            }
        }
    }
}

impl From<PluginTuiSyntaxColor> for bmux_tui::style::Color {
    fn from(color: PluginTuiSyntaxColor) -> Self {
        color.to_tui()
    }
}

/// Semantic syntax palette supplied by the TUI host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiSyntaxTheme {
    pub text: PluginTuiSyntaxColor,
    pub comment: PluginTuiSyntaxColor,
    pub keyword: PluginTuiSyntaxColor,
    pub function: PluginTuiSyntaxColor,
    pub variable: PluginTuiSyntaxColor,
    pub string: PluginTuiSyntaxColor,
    pub number: PluginTuiSyntaxColor,
    pub type_name: PluginTuiSyntaxColor,
    pub operator: PluginTuiSyntaxColor,
    pub punctuation: PluginTuiSyntaxColor,
    /// Markup section headings.
    pub heading: PluginTuiSyntaxColor,
    /// Markup link destinations.
    pub link: PluginTuiSyntaxColor,
    /// Markup literal spans such as inline code.
    pub raw: PluginTuiSyntaxColor,
    /// Named constants; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<PluginTuiSyntaxColor>,
    /// Function parameters; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameter: Option<PluginTuiSyntaxColor>,
    /// Properties, fields, and mapping keys; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub property: Option<PluginTuiSyntaxColor>,
    /// Language and runtime builtins; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<PluginTuiSyntaxColor>,
    /// Markup tag names; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<PluginTuiSyntaxColor>,
    /// Markup attribute names; `None` paints them with their base role color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute: Option<PluginTuiSyntaxColor>,
}

/// Semantic styles for source-code cards supplied by the TUI host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiSourceTheme {
    pub source: Style,
    pub border: Style,
    pub gutter: Style,
    pub truncated: Style,
}

/// Semantic styles for diff presentation supplied by the TUI host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiDiffTheme {
    pub text: Style,
    pub muted: Style,
    pub title: Style,
    pub label: Style,
    pub added: Style,
    pub removed: Style,
    pub hunk: Style,
    pub added_row: Style,
    pub removed_row: Style,
    pub added_emphasis: Style,
    pub removed_emphasis: Style,
}

/// Generic component theme carried by [`PluginTuiTheme`].
pub use bmux_tui_components::theme::ComponentTheme;

/// Current host component-theme contract version.
///
/// Version 2 carries the host's complete [`PluginTuiTheme::component`] theme,
/// including state colors, surfaces, and chrome.
pub const PLUGIN_TUI_COMPONENT_THEME_VERSION: u16 = 2;

/// Renderer-owned semantic presentation passed to native TUI plugin adapters.
///
/// This context contains presentation only. It must not affect plugin routing,
/// authorization, dispatch, or persisted outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiTheme {
    /// Version of the host component-theme contract.
    pub component_theme_version: u16,
    /// Base canvas style.
    pub canvas: Style,
    /// Primary text style.
    pub text: Style,
    /// Secondary text style.
    pub muted: Style,
    /// Default border/separator style.
    pub border: Style,
    /// Focused control/accent style.
    pub focused: Style,
    /// Active selection style.
    pub selection: Style,
    /// Source-code card presentation.
    pub source: PluginTuiSourceTheme,
    /// Diff presentation.
    pub diff: PluginTuiDiffTheme,
    /// Syntax presentation.
    pub syntax: PluginTuiSyntaxTheme,
    /// Complete host component theme: state colors, surfaces, accents, and chrome.
    ///
    /// Meaningful only when [`Self::component_theme_version`] matches
    /// [`PLUGIN_TUI_COMPONENT_THEME_VERSION`]; read it through
    /// [`Self::component_theme`].
    #[serde(with = "component_theme_wire")]
    pub component: bmux_tui_components::theme::ComponentTheme,
    /// Colors for terminal output (ANSI 0-15 and optional defaults); `None` keeps the
    /// terminal's own colors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<PluginTuiTerminalPalette>,
}

/// Terminal-output palette supplied by the TUI host: the theme's ANSI colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiTerminalPalette {
    /// Colors for ANSI indices 0-15: black, red, green, yellow, blue, magenta, cyan, white,
    /// then their bright variants.
    pub ansi: [bmux_tui::style::Color; 16],
    /// Foreground for text left in the default color; `None` keeps the host default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<bmux_tui::style::Color>,
    /// Background for cells left in the default color; `None` keeps the host default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bmux_tui::style::Color>,
}

impl PluginTuiTheme {
    /// Replace [`Self::component`] with a theme derived from the legacy
    /// semantic fields, for fixtures and hosts that only populate those fields.
    #[must_use]
    pub const fn with_legacy_component(mut self) -> Self {
        let selected = self.selection;
        self.component = bmux_tui_components::theme::ComponentTheme {
            canvas: self.canvas,
            surfaces: bmux_tui_components::theme::ComponentSurfaces {
                normal: self.canvas,
                raised: self.canvas,
                overlay: self.canvas,
                scrim: None,
            },
            text: self.text,
            accent: self.focused,
            title: self.focused,
            focused: self.focused,
            hover: self.focused,
            selected,
            selected_inactive: selected,
            disabled: self.muted.add_modifier(bmux_tui::style::Modifier::DIM),
            muted: self.muted,
            link: self.focused,
            info: self.focused,
            success: self.focused,
            warning: self.focused,
            error: self.focused,
            state_surfaces: bmux_tui_components::theme::ComponentStateSurfaces::NONE,
            border: self.border,
            border_focused: self.focused,
            chrome: bmux_tui_components::theme::ComponentChrome::DEFAULT,
        };
        self
    }

    /// Return the host component theme when the contract version matches.
    ///
    /// Older or incompatible hosts return `None`; adapters then keep using the
    /// legacy semantic fields without changing rendering semantics.
    #[must_use]
    pub const fn component_theme(&self) -> Option<bmux_tui_components::theme::ComponentTheme> {
        if self.component_theme_version == PLUGIN_TUI_COMPONENT_THEME_VERSION {
            Some(self.component)
        } else {
            None
        }
    }
}

/// Portable serde representation of the host [`ComponentTheme`].
///
/// `bmux_tui_components` keeps its theme types serde-free, while
/// [`PluginTuiTheme`] crosses the portable plugin boundary as neutral data.
/// These mirrors give the component theme an explicit, field-for-field wire
/// shape without changing the generic component crate.
mod component_theme_wire {
    use bmux_tui::chrome::BorderSet;
    use bmux_tui::gradient::ColorGradient;
    use bmux_tui::prelude::Style;
    use bmux_tui::style::Color;
    use bmux_tui_components::theme::{
        ComponentChrome, ComponentStateSurfaces, ComponentSurfaces, ComponentTheme,
    };
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        theme: &ComponentTheme,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ComponentThemeWire::from(*theme).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ComponentTheme, D::Error> {
        ComponentThemeWire::deserialize(deserializer).map(ComponentTheme::from)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ComponentThemeWire {
        canvas: Style,
        surfaces: ComponentSurfacesWire,
        text: Style,
        accent: Style,
        title: Style,
        focused: Style,
        hover: Style,
        selected: Style,
        selected_inactive: Style,
        disabled: Style,
        muted: Style,
        link: Style,
        info: Style,
        success: Style,
        warning: Style,
        error: Style,
        state_surfaces: ComponentStateSurfacesWire,
        border: Style,
        border_focused: Style,
        chrome: ComponentChromeWire,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ComponentSurfacesWire {
        normal: Style,
        raised: Style,
        overlay: Style,
        scrim: Option<Style>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ComponentStateSurfacesWire {
        info: Style,
        success: Style,
        warning: Style,
        error: Style,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ComponentChromeWire {
        border_set: Option<BorderSetWire>,
        focus_gradient: Option<ColorGradientWire>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BorderSetWire {
        top_left: char,
        top_right: char,
        bottom_left: char,
        bottom_right: char,
        horizontal: char,
        vertical: char,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ColorGradientWire {
        from: RgbWire,
        to: RgbWire,
        phase: u16,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RgbWire {
        r: u8,
        g: u8,
        b: u8,
    }

    impl From<ComponentTheme> for ComponentThemeWire {
        fn from(theme: ComponentTheme) -> Self {
            Self {
                canvas: theme.canvas,
                surfaces: ComponentSurfacesWire {
                    normal: theme.surfaces.normal,
                    raised: theme.surfaces.raised,
                    overlay: theme.surfaces.overlay,
                    scrim: theme.surfaces.scrim,
                },
                text: theme.text,
                accent: theme.accent,
                title: theme.title,
                focused: theme.focused,
                hover: theme.hover,
                selected: theme.selected,
                selected_inactive: theme.selected_inactive,
                disabled: theme.disabled,
                muted: theme.muted,
                link: theme.link,
                info: theme.info,
                success: theme.success,
                warning: theme.warning,
                error: theme.error,
                state_surfaces: ComponentStateSurfacesWire {
                    info: theme.state_surfaces.info,
                    success: theme.state_surfaces.success,
                    warning: theme.state_surfaces.warning,
                    error: theme.state_surfaces.error,
                },
                border: theme.border,
                border_focused: theme.border_focused,
                chrome: ComponentChromeWire {
                    border_set: theme.chrome.border_set.map(|set| BorderSetWire {
                        top_left: set.top_left,
                        top_right: set.top_right,
                        bottom_left: set.bottom_left,
                        bottom_right: set.bottom_right,
                        horizontal: set.horizontal,
                        vertical: set.vertical,
                    }),
                    focus_gradient: theme
                        .chrome
                        .focus_gradient
                        .map(|gradient| ColorGradientWire {
                            from: RgbWire {
                                r: gradient.from.r,
                                g: gradient.from.g,
                                b: gradient.from.b,
                            },
                            to: RgbWire {
                                r: gradient.to.r,
                                g: gradient.to.g,
                                b: gradient.to.b,
                            },
                            phase: gradient.phase,
                        }),
                },
            }
        }
    }

    impl From<ColorGradientWire> for ColorGradient {
        fn from(wire: ColorGradientWire) -> Self {
            // Rebuild the opaque `Rgb` channels without depending on
            // `bmux_color` directly. `Color::rgb` is `Some` for every
            // `Color::Rgb`, so the default is unreachable.
            let from = Color::Rgb(wire.from.r, wire.from.g, wire.from.b)
                .rgb()
                .unwrap_or_default();
            let to = Color::Rgb(wire.to.r, wire.to.g, wire.to.b)
                .rgb()
                .unwrap_or_default();
            Self::new(from, to).with_phase(wire.phase)
        }
    }

    impl From<ComponentThemeWire> for ComponentTheme {
        fn from(wire: ComponentThemeWire) -> Self {
            Self {
                canvas: wire.canvas,
                surfaces: ComponentSurfaces {
                    normal: wire.surfaces.normal,
                    raised: wire.surfaces.raised,
                    overlay: wire.surfaces.overlay,
                    scrim: wire.surfaces.scrim,
                },
                text: wire.text,
                accent: wire.accent,
                title: wire.title,
                focused: wire.focused,
                hover: wire.hover,
                selected: wire.selected,
                selected_inactive: wire.selected_inactive,
                disabled: wire.disabled,
                muted: wire.muted,
                link: wire.link,
                info: wire.info,
                success: wire.success,
                warning: wire.warning,
                error: wire.error,
                state_surfaces: ComponentStateSurfaces {
                    info: wire.state_surfaces.info,
                    success: wire.state_surfaces.success,
                    warning: wire.state_surfaces.warning,
                    error: wire.state_surfaces.error,
                },
                border: wire.border,
                border_focused: wire.border_focused,
                chrome: ComponentChrome {
                    border_set: wire.chrome.border_set.map(|set| BorderSet {
                        top_left: set.top_left,
                        top_right: set.top_right,
                        bottom_left: set.bottom_left,
                        bottom_right: set.bottom_right,
                        horizontal: set.horizontal,
                        vertical: set.vertical,
                    }),
                    focus_gradient: wire.chrome.focus_gradient.map(ColorGradient::from),
                },
            }
        }
    }
}

#[cfg(test)]
mod component_theme_tests {
    use super::*;

    fn theme(version: u16) -> PluginTuiTheme {
        let style = Style::new();
        let syntax = PluginTuiSyntaxTheme {
            text: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            comment: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            keyword: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            function: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            variable: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            string: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            number: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            type_name: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            operator: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            punctuation: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            heading: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            link: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            raw: PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default),
            constant: None,
            parameter: None,
            property: None,
            builtin: None,
            tag: None,
            attribute: None,
        };
        PluginTuiTheme {
            component_theme_version: version,
            terminal: None,
            canvas: style,
            text: style,
            muted: style,
            border: style,
            focused: style,
            selection: style,
            source: PluginTuiSourceTheme {
                source: style,
                border: style,
                gutter: style,
                truncated: style,
            },
            diff: PluginTuiDiffTheme {
                text: style,
                muted: style,
                title: style,
                label: style,
                added: style,
                removed: style,
                hunk: style,
                added_row: style,
                removed_row: style,
                added_emphasis: style,
                removed_emphasis: style,
            },
            syntax,
            component: bmux_tui_components::theme::ComponentTheme::opaque_dark(),
        }
    }

    #[test]
    fn component_theme_is_available_only_for_matching_contract_version() {
        assert_eq!(
            theme(PLUGIN_TUI_COMPONENT_THEME_VERSION).component_theme(),
            Some(bmux_tui_components::theme::ComponentTheme::opaque_dark())
        );
        assert_eq!(theme(1).component_theme(), None);
        assert_eq!(theme(u16::MAX).component_theme(), None);
    }

    #[test]
    fn component_theme_round_trips_through_portable_serde() {
        let mut original = theme(PLUGIN_TUI_COMPONENT_THEME_VERSION);
        let rgb = |color: bmux_tui::style::Color| color.rgb().expect("explicit rgb color");
        let gradient = bmux_tui::gradient::ColorGradient::new(
            rgb(bmux_tui::style::Color::Rgb(0xff, 0x00, 0xaa)),
            rgb(bmux_tui::style::Color::Rgb(0x00, 0xff, 0xff)),
        )
        .with_phase(17);
        original.component.chrome = bmux_tui_components::theme::ComponentChrome {
            border_set: Some(bmux_tui::chrome::BorderSet::ROUNDED),
            focus_gradient: Some(gradient),
        };
        let encoded = serde_json::to_string(&original).expect("serialize theme");
        let decoded: PluginTuiTheme = serde_json::from_str(&encoded).expect("deserialize theme");
        assert_eq!(decoded, original);
    }

    #[test]
    fn host_state_colors_reach_plugins_distinctly() {
        let component = theme(PLUGIN_TUI_COMPONENT_THEME_VERSION)
            .component_theme()
            .expect("current contract");
        let states = [
            component.info,
            component.success,
            component.warning,
            component.error,
        ];
        for (index, state) in states.iter().enumerate() {
            assert!(states[index + 1..].iter().all(|other| other != state));
            assert_ne!(*state, component.focused);
        }
    }
}

#[cfg(test)]
mod tool_presentation_tests {
    use super::*;

    struct SectionedAdapter {
        presentation: PluginTuiToolPresentation,
    }

    impl PluginTuiVisualAdapter for SectionedAdapter {
        fn supports(&self, kind: &str) -> bool {
            kind == "test.sectioned"
        }

        fn tool_presentation(
            &self,
            _kind: &str,
            _payload: &serde_json::Value,
            context: &PluginTuiVisualRenderContext,
        ) -> PluginTuiToolPresentation {
            let mut presentation = self.presentation.clone();
            if let Some(resolved) = context.presentation() {
                presentation.summary = Some(format!("{:?}", resolved.disclosure));
            }
            presentation
        }

        fn rows(
            &self,
            _kind: &str,
            _payload: &serde_json::Value,
            _context: &PluginTuiVisualRenderContext,
        ) -> Vec<Line> {
            vec![Line::from("body")]
        }
    }

    fn section(name: &str, rows: usize) -> PluginTuiToolSection {
        PluginTuiToolSection {
            name: name.to_owned(),
            label: None,
            rows: (0..rows)
                .map(|index| Line::from(index.to_string()))
                .collect(),
        }
    }

    fn registry(presentation: PluginTuiToolPresentation) -> PluginTuiRegistry {
        let mut registry = PluginTuiRegistry::default();
        registry
            .register_visual_adapter(["sectioned"], Box::new(SectionedAdapter { presentation }));
        registry
    }

    fn context() -> PluginTuiVisualRenderContext {
        PluginTuiVisualRenderContext::new(40, PluginTuiDiffLayout::Unified, None)
    }

    #[test]
    fn native_tool_presentation_is_bounded_and_sees_resolved_presentation() {
        use crate::tui_visual::TuiVisualPresentation;
        let registry = registry(PluginTuiToolPresentation {
            summary: None,
            target: Some(format!("{}\nignored", "界".repeat(100))),
            sections: vec![
                PluginTuiToolSection {
                    label: Some("  Output  ".to_owned()),
                    ..section("output", 2)
                },
                section("bcode.git.files", 0),
            ],
        });
        let payload = serde_json::json!({});
        let plain = registry
            .visual_tool_presentation("sectioned", "test.sectioned", &payload, &context())
            .expect("valid presentation");
        assert_eq!(plain.summary, None);
        assert_eq!(plain.target, Some("界".repeat(85)));
        assert_eq!(plain.sections[0].label.as_deref(), Some("Output"));
        assert_eq!(plain.sections[1].name, "bcode.git.files");

        let resolved = TuiVisualPresentation {
            disclosure: crate::tui_visual::Disclosure::Collapsed,
            preview: crate::tui_visual::Preview {
                lines: 4,
                keep: crate::tui_visual::PreviewKeep::Head,
            },
            sections: std::collections::BTreeMap::new(),
            header_fields: Vec::new(),
            properties: std::collections::BTreeMap::new(),
        };
        let with_presentation = context().with_presentation(resolved.clone());
        assert_eq!(with_presentation.presentation(), Some(&resolved));
        let summarized = registry
            .visual_tool_presentation("sectioned", "test.sectioned", &payload, &with_presentation)
            .expect("valid presentation");
        assert_eq!(summarized.summary.as_deref(), Some("Collapsed"));
        assert_eq!(
            registry.visual_tool_presentation("sectioned", "other", &payload, &context()),
            None
        );
    }

    #[test]
    fn invalid_native_tool_presentations_are_ignored() {
        let payload = serde_json::json!({});
        let invalid = [
            vec![section("output", 1), section("output", 1)],
            vec![section("Not Valid", 0)],
            vec![section(
                "output",
                crate::tui_visual::MAX_TUI_VISUAL_SECTION_ROWS + 1,
            )],
            (0..=crate::tui_visual::MAX_TUI_VISUAL_SECTIONS)
                .map(|index| section(&format!("s{index}"), 0))
                .collect(),
        ];
        for sections in invalid {
            let registry = registry(PluginTuiToolPresentation {
                sections,
                ..PluginTuiToolPresentation::default()
            });
            assert_eq!(
                registry.visual_tool_presentation(
                    "sectioned",
                    "test.sectioned",
                    &payload,
                    &context()
                ),
                None
            );
        }
        let empty = registry(PluginTuiToolPresentation::default())
            .visual_tool_presentation("sectioned", "test.sectioned", &payload, &context())
            .expect("empty presentation is valid");
        assert!(empty.is_empty());
    }
}

/// Host-owned presentation context for visual adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTuiVisualRenderContext {
    width: u16,
    diff_layout: PluginTuiDiffLayout,
    working_directory: Option<PathBuf>,
    theme: Option<PluginTuiTheme>,
    presentation: Option<crate::tui_visual::TuiVisualPresentation>,
    streaming_live: Option<crate::tui_visual::TuiVisualStreamingLive>,
}

impl PluginTuiVisualRenderContext {
    /// Construct a complete visual presentation context.
    #[must_use]
    pub const fn new(
        width: u16,
        diff_layout: PluginTuiDiffLayout,
        working_directory: Option<PathBuf>,
    ) -> Self {
        Self {
            width,
            diff_layout,
            working_directory,
            theme: None,
            presentation: None,
            streaming_live: None,
        }
    }

    /// Attach the live mode of a request draft whose arguments are still streaming.
    #[must_use]
    pub const fn with_streaming_live(
        mut self,
        live: crate::tui_visual::TuiVisualStreamingLive,
    ) -> Self {
        self.streaming_live = Some(live);
        self
    }

    /// The live mode of a request draft whose arguments are still streaming; `None` for
    /// completed requests and other visuals. Adapters receive `source` or `hidden` only when
    /// their tool presentation declares it.
    #[must_use]
    pub const fn streaming_live(&self) -> Option<crate::tui_visual::TuiVisualStreamingLive> {
        self.streaming_live
    }

    /// Attach the host-resolved structural presentation for the unit being rendered.
    #[must_use]
    pub fn with_presentation(
        mut self,
        presentation: crate::tui_visual::TuiVisualPresentation,
    ) -> Self {
        self.presentation = Some(presentation);
        self
    }

    /// Return the host-resolved structural presentation, when supplied.
    ///
    /// Adapters render what the host resolved and never evaluate presentation rules.
    #[must_use]
    pub const fn presentation(&self) -> Option<&crate::tui_visual::TuiVisualPresentation> {
        self.presentation.as_ref()
    }

    /// Attach renderer-owned semantic presentation to the context.
    #[must_use]
    pub const fn with_theme(mut self, theme: PluginTuiTheme) -> Self {
        self.theme = Some(theme);
        self
    }

    /// Return the renderer-owned semantic presentation, when supplied.
    #[must_use]
    pub const fn theme(&self) -> Option<PluginTuiTheme> {
        self.theme
    }

    /// Return the width assigned to the visual.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Return the effective diff viewer policy.
    #[must_use]
    pub const fn diff_layout(&self) -> PluginTuiDiffLayout {
        self.diff_layout
    }

    /// Return the invocation working directory supplied by the host.
    #[must_use]
    pub fn working_directory(&self) -> Option<&Path> {
        self.working_directory.as_deref()
    }

    /// Format a path against the invocation working directory when known.
    #[must_use]
    pub fn display_path(&self, path: impl AsRef<Path>) -> crate::path::DisplayPath {
        self.working_directory.as_deref().map_or_else(
            || crate::path::display_without_base(path.as_ref()),
            |working_directory| crate::path::display(path.as_ref(), working_directory),
        )
    }
}

/// Opaque bounded artifact bytes delivered asynchronously to a plugin-owned visual adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiArtifactChunk {
    pub tool_call_id: String,
    pub artifact_id: String,
    pub reference_key: String,
    pub producer_plugin_id: String,
    pub schema: String,
    pub schema_version: u32,
    pub content_type: Option<String>,
    pub offset: u64,
    pub total_bytes: u64,
    pub revision: u64,
    pub finalized: bool,
    pub bytes: Vec<u8>,
}

/// Maximum diagnostic observations drained from one adapter at a time.
pub const MAX_PLUGIN_TUI_DIAGNOSTICS_PER_DRAIN: usize = 64;

/// One bounded numeric diagnostic emitted by a plugin-owned visual adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTuiDiagnostic {
    /// Stable adapter-owned diagnostic name.
    pub name: String,
    /// Non-negative observation value.
    pub value: u64,
}

pub use bcode_plugin_models::tui_selection::{PluginTuiSelectionCell, PluginTuiSelectionRow};

#[cfg(test)]
#[test]
fn selection_metadata_rejects_invalid_source_and_cell_boundaries() {
    let mut row = PluginTuiSelectionRow {
        identity: "source".to_owned(),
        byte_start: 8,
        text: "界".to_owned(),
        revision: 1,
        cells: vec![PluginTuiSelectionCell {
            column: 4,
            width: 2,
            bytes: 8..11,
        }],
    };
    assert!(row.is_valid());
    row.cells[0].bytes.start = 9;
    assert!(!row.is_valid());
    row.cells[0].bytes = 8..12;
    assert!(!row.is_valid());
    row.cells[0].bytes = 8..11;
    row.cells[0].column = u16::MAX;
    assert!(!row.is_valid());
    row.cells[0].column = 4;
    row.byte_start = usize::MAX;
    assert!(!row.is_valid());
}

/// One native projection owns its rows, correspondence, and source selection together.
#[derive(Debug, Clone, Default)]
pub struct PluginTuiVisualProjection {
    pub rows: Vec<Line>,
    pub anchors: Vec<crate::tui_visual::TuiVisualAnchor>,
    pub selection: Vec<(usize, PluginTuiSelectionRow)>,
}

/// One named, adapter-rendered body of a tool unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginTuiToolSection {
    /// Host section name (`output`, `diff`, ...) or a namespaced plugin name.
    pub name: String,
    /// Display label; `None` lets the renderer derive one from the name.
    pub label: Option<String>,
    /// Section body rows.
    pub rows: Vec<Line>,
}

/// Adapter-supplied structural presentation of one tool unit.
///
/// Adapters that supply nothing render their projection as one `visual` section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginTuiToolPresentation {
    /// One-line summary, at most [`crate::tui_visual::MAX_TUI_VISUAL_SUMMARY_BYTES`].
    pub summary: Option<String>,
    /// Operation target, at most [`crate::tui_visual::MAX_TUI_VISUAL_TARGET_BYTES`].
    pub target: Option<String>,
    /// Ordered named sections.
    pub sections: Vec<PluginTuiToolSection>,
}

impl PluginTuiToolPresentation {
    /// Whether no presentation field is supplied.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.summary.is_none() && self.target.is_none() && self.sections.is_empty()
    }

    /// Bound text fields and validate structure.
    ///
    /// Summary, target, and labels become single lines truncated on UTF-8 boundaries.
    ///
    /// # Errors
    ///
    /// Returns an error when:
    /// * sections violate [`crate::tui_visual::validate_tool_sections`];
    /// * section rows exceed the serialized span or text limits.
    pub fn into_bounded(mut self) -> Result<Self, String> {
        use crate::tui_visual::{
            MAX_SERIALIZED_TUI_VISUAL_SPANS, MAX_SERIALIZED_TUI_VISUAL_TEXT_BYTES,
            MAX_TUI_VISUAL_SECTION_LABEL_BYTES, MAX_TUI_VISUAL_SUMMARY_BYTES,
            MAX_TUI_VISUAL_TARGET_BYTES, bounded_optional_line,
        };
        self.summary = bounded_optional_line(self.summary.as_deref(), MAX_TUI_VISUAL_SUMMARY_BYTES);
        self.target = bounded_optional_line(self.target.as_deref(), MAX_TUI_VISUAL_TARGET_BYTES);
        crate::tui_visual::validate_tool_sections(
            self.sections
                .iter()
                .map(|section| (section.name.as_str(), section.rows.len())),
        )?;
        let (spans, bytes) = self
            .sections
            .iter()
            .flat_map(|section| &section.rows)
            .flat_map(|row| &row.spans)
            .fold((0_usize, 0_usize), |(spans, bytes), span| {
                (spans + 1, bytes.saturating_add(span.content.len()))
            });
        if spans > MAX_SERIALIZED_TUI_VISUAL_SPANS || bytes > MAX_SERIALIZED_TUI_VISUAL_TEXT_BYTES {
            return Err("tool presentation content limit exceeded".to_owned());
        }
        for section in &mut self.sections {
            section.label =
                bounded_optional_line(section.label.as_deref(), MAX_TUI_VISUAL_SECTION_LABEL_BYTES);
        }
        Ok(self)
    }
}

/// Versioned generic presentation configuration delivered by the host.
///
/// The host includes only explicitly approved, secret-free presentation fields. Plugins own
/// interpretation of `config`; this envelope never authorizes execution or changes permission facts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginTuiPresentationConfiguration {
    /// Independently evolving envelope version. Only v1 is currently supported.
    pub version: u32,
    /// Plugin-owned presentation configuration, an object bounded to 64 KiB serialized JSON.
    pub config: serde_json::Value,
}

impl Default for PluginTuiPresentationConfiguration {
    fn default() -> Self {
        Self {
            version: 1,
            config: serde_json::json!({}),
        }
    }
}

impl PluginTuiPresentationConfiguration {
    /// Validate compatibility and bounded payload size before invoking plugin code.
    ///
    /// # Errors
    /// Rejects unsupported versions, non-object payloads, or payloads exceeding 64 KiB.
    pub fn validate(&self) -> Result<(), String> {
        struct BudgetWriter(usize);
        impl std::io::Write for BudgetWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                    std::io::Error::other("presentation configuration exceeds budget")
                })?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        if self.version != 1 || !self.config.is_object() {
            return Err("unsupported presentation configuration envelope".to_owned());
        }
        serde_json::to_writer(BudgetWriter(64 * 1024), &self.config)
            .map_err(|_| "presentation configuration exceeds budget".to_owned())?;
        Ok(())
    }
}

/// Native Rust plugin artifact/view renderer for inline transcript content.
pub trait PluginTuiVisualAdapter: Send + Sync {
    /// Apply host-delivered presentation configuration to retained renderer-local state.
    /// Older adapters retain their defaults. Execution and permissions are unaffected.
    ///
    /// # Errors
    /// Returns an error when plugin-owned configuration is unsupported or invalid.
    fn configure(&self, configuration: &PluginTuiPresentationConfiguration) -> Result<(), String> {
        configuration.validate()
    }

    /// Return whether this adapter can render the artifact/view kind.
    fn supports(&self, kind: &str) -> bool;

    /// Return how this visual should be composed by the host.
    fn render_mode(&self, _kind: &str, _payload: &serde_json::Value) -> PluginTuiVisualRenderMode {
        PluginTuiVisualRenderMode::Inline
    }

    /// Return plugin-owned hints for the host transcript header.
    fn transcript_header(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
    ) -> PluginTuiTranscriptHeader {
        PluginTuiTranscriptHeader::default()
    }

    /// Propose producer-owned execution input for an allocated terminal viewport.
    /// Called outside painting; the host must authorize and dispatch the proposal.
    fn viewport_input(
        &self,
        _invocation_id: &str,
        _kind: &str,
        _columns: u16,
        _rows: u16,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        None
    }

    /// Convert a renderer event into neutral input for an active invocation.
    fn invocation_event_input(
        &self,
        _invocation_id: &str,
        _kind: &str,
        _payload: &serde_json::Value,
        _event: &Event,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        None
    }

    /// Return whether this adapter consumes streamed bytes for one artifact reference.
    ///
    /// Hosts use this before scheduling range reads so unrelated references on the same artifact
    /// are not fetched or retried through an adapter that cannot interpret them.
    fn accepts_artifact_reference(
        &self,
        _kind: &str,
        _reference_key: &str,
        _content_type: Option<&str>,
    ) -> bool {
        false
    }

    /// Consume one ordered opaque artifact range fetched by the host outside rendering.
    ///
    /// The host may redeliver metadata revisions but does not redeliver byte ranges. Adapters must
    /// interpret bytes only for artifact schemas they own.
    ///
    /// # Errors
    ///
    /// Returns an error when the chunk metadata, byte range, or plugin-owned payload is invalid.
    fn artifact_chunk(&self, _chunk: &PluginTuiArtifactChunk) -> Result<(), String> {
        Ok(())
    }

    /// Drain a bounded snapshot of adapter-owned work diagnostics.
    ///
    /// The default implementation emits no diagnostics. Hosts validate names and cap every drain;
    /// adapters must report only low-cardinality numeric work observations.
    fn drain_diagnostics(&self) -> Vec<PluginTuiDiagnostic> {
        Vec::new()
    }

    /// Return source-aware selection for one currently projected anchor.
    fn selection_row(&self, _identity: &str, _offset: usize) -> Option<PluginTuiSelectionRow> {
        None
    }

    /// Restore a renderer-local content position before the next layout.
    /// This never dispatches invocation input or changes canonical state.
    fn retain_content_position(&self, _identity: &str, _offset: usize) {}

    /// Clear local anchor requests when the view follows its newest content.
    fn clear_content_positions(&self) {}

    /// Handle focused presentation navigation only. Returning true requests
    /// layout invalidation; execution input must use its separate contract.
    fn content_event(&self, _identity: &str, _event: &Event) -> bool {
        false
    }

    /// Turn an event for focused content into execution input for the invocation that content
    /// shows, such as keys typed into a running command. `None` leaves the event to
    /// [`Self::content_event_with_host`]. The host authorizes and dispatches the input, in order.
    fn content_invocation_input(
        &self,
        _identity: &str,
        _event: &Event,
        _host: &dyn PluginTuiHost,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        None
    }

    /// Handle presentation navigation with current effective host bindings.
    /// Existing adapters retain their original handler by default.
    fn content_event_with_host(
        &self,
        identity: &str,
        event: &Event,
        _host: &dyn PluginTuiHost,
    ) -> bool {
        self.content_event(identity, event)
    }

    /// Return correspondence for exactly the rows just prepared by this adapter.
    /// The default keeps older adapters usable with host item-level fallback.
    fn anchors(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
        _context: &PluginTuiVisualRenderContext,
        _rows: &[Line],
    ) -> Vec<crate::tui_visual::TuiVisualAnchor> {
        Vec::new()
    }

    /// Prepare a coherent row/correspondence pair. Adapters with source-aware
    /// components override this instead of inferring identity from painted rows.
    fn layout(
        &self,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> (Vec<Line>, Vec<crate::tui_visual::TuiVisualAnchor>) {
        let rows = self.rows(kind, payload, context);
        let anchors = self.anchors(kind, payload, context, &rows);
        (rows, anchors)
    }

    /// Prepare an owned projection. Source-aware adapters should override this
    /// to return selection directly from the same measurement as the rows.
    /// The default preserves the existing native adapter contract.
    fn projection(
        &self,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> PluginTuiVisualProjection {
        let (rows, anchors) = self.layout(kind, payload, context);
        let selection = anchors
            .iter()
            .filter_map(|anchor| {
                let source = anchor.source.as_ref()?;
                Some((
                    anchor.row,
                    self.selection_row(&source.identity, source.start)?,
                ))
            })
            .collect();
        PluginTuiVisualProjection {
            rows,
            anchors,
            selection,
        }
    }

    /// Prepare a visual projection with effective shortcut metadata available.
    /// The default preserves the coherent existing projection and source mappings.
    fn projection_with_host(
        &self,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiVisualProjection {
        self.projection(kind, payload, context)
    }

    /// Return a structural presentation (summary, target, named sections) for this payload.
    ///
    /// The default supplies none, so the host renders the projection as one `visual` section.
    /// The host bounds and validates the result; invalid presentations are ignored.
    fn tool_presentation(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
        _context: &PluginTuiVisualRenderContext,
    ) -> PluginTuiToolPresentation {
        PluginTuiToolPresentation::default()
    }

    /// Return a page this visual embeds, rendered by the host's native page renderer after
    /// the adapter's rows (the rows stay the renderer-neutral fallback).
    ///
    /// The host bounds and lays the page out outside drawing; pages never authorize
    /// anything. The default embeds none.
    fn page(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
    ) -> Option<bcode_session_view_models::pages::PageRef> {
        None
    }

    /// Build transcript rows for the artifact/view payload at the given width.
    fn rows(
        &self,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Vec<Line>;
}

/// Deterministic work-shape counters for one native TUI interaction surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiWorkShape {
    /// Renderer-neutral snapshots materialized by the typed surface.
    pub snapshot_materializations: u64,
    /// Preferred-height measurements performed by the typed surface.
    pub preferred_height_measurements: u64,
    /// Focused-row measurements performed by the typed surface.
    pub focused_row_measurements: u64,
    /// Wrapped logical rows visited by the renderer's latest presentation.
    pub wrapped_rows_visited: u64,
}

/// Explicit terminal consumption, independent of the plugin's resulting effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiEventResult {
    /// Whether routing stops, and whether terminal presentation needs redraw.
    #[serde(with = "portable::wire::EventOutcome")]
    pub outcome: EventOutcome,
    /// Plugin-owned effect; `None` does not imply that input was ignored.
    pub action: PluginTuiAction,
}

impl PluginTuiEventResult {
    /// Adapt a legacy effect-only result. A legacy `None` remains ignored.
    #[must_use]
    pub const fn from_legacy(action: PluginTuiAction) -> Self {
        let outcome = match &action {
            PluginTuiAction::None => EventOutcome::Ignored,
            PluginTuiAction::Redraw => EventOutcome::Redraw,
            _ => EventOutcome::Handled,
        };
        Self { outcome, action }
    }

    /// Consume input without a plugin effect, including rejected/no-op completion edits.
    #[must_use]
    pub const fn consumed() -> Self {
        Self {
            outcome: EventOutcome::Handled,
            action: PluginTuiAction::None,
        }
    }
}

/// Completion result with semantic mutation separate from terminal routing and effects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiFocusedTextFieldEditResult {
    /// Explicit live editor mutation outcome; never inferred from redraw.
    pub edit_result: FocusedTextFieldEditResult,
    /// Independent consumption, presentation and plugin effects.
    pub event: PluginTuiEventResult,
}

impl PluginTuiFocusedTextFieldEditResult {
    /// Reject unsupported or stale completion without falling through to submission.
    #[must_use]
    pub const fn rejected(error: bcode_plugin_models::composer::ComposerValidationError) -> Self {
        Self {
            edit_result: FocusedTextFieldEditResult::Rejected(error),
            event: PluginTuiEventResult::consumed(),
        }
    }
}

/// A page a plugin surface mounts in its region.
///
/// The host lays it out and paints it with its native page renderer, routes input to it, and
/// keeps the surface's own rendering as the renderer-neutral fallback (hosts without page
/// rendering, pages too large to carry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiPageSurface {
    /// The page rendering: identity, policy (scripts, network, storage), fallback text and
    /// the self-contained HTML.
    pub page: bcode_session_view_models::pages::PageRef,
}

/// A message from the page a surface mounts, made by the user's own input.
///
/// It is a `window.bcode.<method>(payload)` call, or a submitted form as method `submit`.
/// Presentation never authorizes anything: the surface decides what the message means.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiPageMessage {
    /// The page.
    pub page_id: String,
    /// `send`, or `submit` for a submitted form.
    pub method: String,
    /// The argument as JSON (`null` when absent); a form's fields as a JSON array of
    /// `[name, value]` pairs.
    pub payload: String,
}

/// Native Rust plugin surface rendered directly with `bmux_tui`.
pub trait PluginTuiSurface: Send {
    /// The page this surface mounts in its region, if any ([`PluginTuiPageSurface`]).
    ///
    /// Hosts that render pages paint it instead of [`Self::render`] and route keys, clicks
    /// and paste to it; `esc` still reaches [`Self::handle_event`] so the surface can close.
    /// The default mounts none.
    fn page_surface(&self) -> Option<PluginTuiPageSurface> {
        None
    }

    /// Handle a message the mounted page sent ([`PluginTuiPageMessage`]). The default
    /// ignores it.
    fn page_message(
        &mut self,
        _message: &PluginTuiPageMessage,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiAction {
        PluginTuiAction::None
    }

    /// Take semantic input queued by an explicitly canonical terminal adapter.
    fn take_canonical_input(&mut self) -> Option<InteractionInput> {
        None
    }

    /// Replace presentation with a committed producer snapshot; never execute a controller.
    ///
    /// # Errors
    /// Returns an error unless the surface explicitly supports canonical presentation.
    fn apply_canonical_snapshot(&mut self, _snapshot: serde_json::Value) -> Result<(), String> {
        Err("canonical terminal presentation unsupported".to_owned())
    }

    /// Transfer the original correlated completion responsibility after producing an action.
    /// Ordinary surfaces return absent. Optional settlement-mode consumers must reject absent
    /// authority before commitment; they must never reconstruct a handle from serialized IDs.
    /// Forwarders must move this handle without cloning, acknowledging, or dropping it.
    ///
    /// # Errors
    /// Returns recovery-required or capacity when the original owner cannot transfer safely.
    fn take_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        Ok(None)
    }

    /// Move only a focused-edit completion; ordinary action polling must not settle pending edits.
    ///
    /// # Errors
    /// Returns recovery-required when the original edit cannot transfer safely.
    fn take_focused_edit_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        Ok(None)
    }

    /// Require opt-in ownership before a new-mode consumer accepts effects or commits.
    /// Ordinary frontend-v2 consumers need not call this method.
    ///
    /// # Errors
    /// Absence fails closed; serialized correlation cannot replace the actual handle.
    fn require_completion_responsibility(
        &mut self,
    ) -> Result<
        Box<dyn portable::settlement::FrontendCompletionResponsibility>,
        portable::settlement::CompletionResponsibilityError,
    > {
        self.take_completion_responsibility()?
            .ok_or(portable::settlement::CompletionResponsibilityError::Missing)
    }

    /// Stable surface identifier.
    fn id(&self) -> &str;

    /// Human-readable surface title.
    fn title(&self) -> &str;

    /// Classify an explicit gesture to retry delivery of a retained close proposal.
    ///
    /// This must not mutate or reopen the owner, create a new proposal, or perform
    /// delivery. The host retains the exact proposal and checks its active identity.
    /// Existing surfaces opt out by default; no raw-key fallback is implied.
    #[must_use]
    fn retry_resolution_event(&self, _event: &Event, _host: &dyn PluginTuiHost) -> bool {
        false
    }

    /// Prepare effective binding presentation before any geometry measurement or painting.
    /// Hosts call this before preferred height and focused row range queries, including reloads.
    fn prepare_keymap(&mut self, _host: &dyn PluginTuiHost) {}

    /// Return preferred height for this surface at the given width.
    #[must_use]
    fn preferred_height(&mut self, _width: u16) -> u16 {
        1
    }

    /// Render this surface inside the host-assigned area.
    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>);

    /// Render one bounded logical row slice into a host-assigned destination.
    ///
    /// The default treats the destination as a complete standalone surface. Surfaces whose logical
    /// extent can exceed the destination should override this method and preserve logical
    /// coordinates across slices.
    fn render_slice(
        &mut self,
        _logical_height: u16,
        _logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        self.render(destination, frame);
    }

    /// Render a retained logical slice with current effective host bindings.
    /// The default preserves existing slice geometry and rendering.
    fn render_slice_with_host(
        &mut self,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
        _host: &dyn PluginTuiHost,
    ) {
        self.render_slice(logical_height, logical_row_offset, destination, frame);
    }

    /// Return the focused control's logical row range, when the surface can provide one.
    #[must_use]
    fn focused_row_range(&mut self, _width: u16) -> Option<std::ops::Range<u16>> {
        None
    }

    /// Render this surface with optional renderer-owned semantic presentation.
    ///
    /// The default preserves compatibility for surfaces that do not consume themes.
    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        _theme: Option<&PluginTuiTheme>,
    ) {
        self.render(area, frame);
    }

    /// Render using the current effective host bindings, including on the initial frame.
    /// Existing surfaces retain their theme-aware rendering by default.
    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        _host: &dyn PluginTuiHost,
    ) {
        self.render_with_theme(area, frame, theme);
    }

    /// Logical source text emitted with retained selection fragments. Keys must match the
    /// caller-local content IDs painted by this surface; cells are never used as source text.
    fn retained_selection_text(&self) -> BTreeMap<bmux_tui::selection::SelectionContentId, String> {
        BTreeMap::new()
    }

    /// Ordered caller-local modal scopes painted by this surface. The receiving compositor
    /// reconciles its own focus history; producer focus state is never imported as authority.
    fn retained_modal_scopes(&self) -> Vec<bmux_tui::focus::FocusScopeId> {
        Vec::new()
    }

    /// Handle routed terminal input.
    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction;

    /// Handle input with explicit consumption. Legacy `None` remains ignored;
    /// surfaces handling no-op input should override this hook.
    fn handle_event_result(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        PluginTuiEventResult::from_legacy(self.handle_event(event, host))
    }

    /// Opt in to completion for one currently focused, visible, non-secret field.
    /// The bounded snapshot is immutable; absence disables the capability.
    #[must_use]
    fn focused_text_field(&self) -> Option<FocusedTextFieldSnapshot> {
        None
    }

    /// Consume-only legacy completion hook. New hosts use
    /// `apply_focused_text_field_edit_result`; legacy-only overrides do not opt in.
    /// Rejections and no-ops are consumed, never submission.
    fn apply_focused_text_field_edit(
        &mut self,
        _edit: &FocusedTextFieldEdit,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        PluginTuiEventResult::consumed()
    }

    /// Route ordinary focused-editor input before surface fallback. Opted-in owners
    /// must remove that editor routing from fallback so ignored input is not retried.
    fn focused_text_field_event(
        &mut self,
        _event: &Event,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        PluginTuiEventResult::from_legacy(PluginTuiAction::None)
    }

    /// Apply completion with an explicit mutation outcome. Unsupported legacy-only
    /// surfaces fail closed; legacy redraw or effects cannot prove an edit occurred.
    fn apply_focused_text_field_edit_result(
        &mut self,
        _edit: &FocusedTextFieldEdit,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiFocusedTextFieldEditResult {
        PluginTuiFocusedTextFieldEditResult::rejected(
            bcode_plugin_models::composer::ComposerValidationError::Stale,
        )
    }

    /// Take the terminal result of one previously admitted asynchronous focused edit.
    /// Returning `Pending` here is invalid; callers wait only on an explicit admission.
    fn take_focused_text_field_edit_result(
        &mut self,
    ) -> Option<PluginTuiFocusedTextFieldEditResult> {
        None
    }

    /// Attach a renderer-neutral update stream to this retained surface.
    ///
    /// The default drops the stream, preserving compatibility for static surfaces.
    fn attach_updates(&mut self, _updates: PluginTuiSurfaceUpdateReceiver) {}

    /// Notify a retained surface that native-session navigation finished or failed.
    fn session_navigation_finished(&mut self, _session_id: SessionId, _result: Result<(), String>) {
    }

    /// Return deterministic work-shape counters when the surface provides them.
    #[must_use]
    fn work_shape(&self) -> PluginTuiWorkShape {
        PluginTuiWorkShape::default()
    }

    /// Poll internal async completions without blocking.
    fn poll(&mut self, _host: &dyn PluginTuiHost) -> PluginTuiAction {
        PluginTuiAction::None
    }

    /// Whether [`Self::drain_effects`] has queued work to run.
    ///
    /// Hosts lend the surface to `drain_effects` only when this returns true, so a surface
    /// whose asynchronous work runs elsewhere (host tasks observed through [`Self::poll`])
    /// keeps receiving input and painting without the exclusive hand-off. The default is
    /// conservative: hosts drain after accepted input.
    #[must_use]
    fn has_pending_effects(&self) -> bool {
        true
    }

    /// Drain effectful asynchronous work that was queued by synchronous input handling.
    ///
    /// This compatibility hook borrows the surface for the duration of the future. Hosts must
    /// await it while retaining exclusive surface ownership; it cannot be scheduled as an owned
    /// BMUX runtime command. Runtime-driven surfaces should instead model effect work as owned
    /// request/result messages so application mutation remains serialized in `Program::update`.
    fn drain_effects<'a>(
        &'a mut self,
        _host: &'a dyn PluginTuiHost,
    ) -> Pin<Box<dyn Future<Output = PluginTuiAction> + Send + 'a>> {
        Box::pin(async { PluginTuiAction::None })
    }
}

/// Result of translating one terminal event for a typed interaction renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalInteractionInput {
    /// The renderer did not handle the event, so the host may route it elsewhere.
    Ignored,
    /// The renderer handled local state without producing semantic controller input.
    Consumed,
    /// The renderer translated the event into semantic controller input.
    Semantic(InteractionInput),
}

/// Typed completion result, separating live mutation from semantic controller input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalFocusedTextFieldEditResult {
    /// Live editor mutation outcome.
    pub edit_result: FocusedTextFieldEditResult,
    /// Owner-defined semantic change input; processed only for `Applied`.
    pub input: TerminalInteractionInput,
}

/// Terminal renderer/adapter for a typed renderer-neutral interaction.
pub trait TerminalInteractionRenderer<C>: Default + Send + 'static
where
    C: PluginInteraction,
{
    /// Move optional settlement ownership through the typed surface adapter unchanged.
    ///
    /// # Errors
    /// Returns the original renderer's admission/recovery failure. Absence never grants commitment.
    fn take_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        Ok(None)
    }

    /// Move the original focused-edit completion separately from ordinary actions.
    ///
    /// # Errors
    /// Returns the original renderer's admission/recovery error.
    fn take_focused_edit_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        Ok(None)
    }

    /// Native terminal surface kind.
    const SURFACE_KIND: &'static str;

    /// Stable surface identifier.
    fn id(&self) -> &'static str;

    /// Human-readable surface title.
    fn title(&self) -> &'static str;

    /// Classify a delivery-retry gesture using owner-defined effective bindings.
    /// This read-only predicate must not run controller input or reopen a closed
    /// interaction. The default opts out of delivery retry gestures.
    #[must_use]
    fn retry_resolution_event(
        &self,
        _snapshot: &C::Snapshot,
        _event: &Event,
        _host: &dyn PluginTuiHost,
    ) -> bool {
        false
    }

    /// Return preferred height for a snapshot at the given width.
    #[must_use]
    fn preferred_height(&mut self, snapshot: &C::Snapshot, width: u16) -> u16;

    /// Refresh effective bindings before measuring. Return true when geometry may have changed.
    /// The compatibility default prepares existing renderers and conservatively invalidates
    /// cached measurements. Override to report actual changes when retaining layout caches.
    #[must_use]
    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) -> bool {
        self.prepare_render(host);
        true
    }

    /// Refresh renderer-owned effective hints before host-aware rendering, including slices.
    /// Canonical interaction state must not change; geometry changes require `prepare_keymap`.
    fn prepare_render(&mut self, _host: &dyn PluginTuiHost) {}

    /// Render the snapshot.
    fn render(&mut self, snapshot: &C::Snapshot, area: Rect, frame: &mut PaintCx<'_, '_>);

    /// Render one bounded logical row slice.
    fn render_slice(
        &mut self,
        snapshot: &C::Snapshot,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        let _ = (logical_height, logical_row_offset);
        self.render(snapshot, destination, frame);
    }

    /// Return the focused control's logical row range, when available.
    #[must_use]
    fn focused_row_range(
        &mut self,
        _snapshot: &C::Snapshot,
        _width: u16,
    ) -> Option<std::ops::Range<u16>> {
        None
    }

    /// Render the snapshot with optional renderer-owned semantic presentation.
    ///
    /// The default preserves compatibility for renderers that do not consume themes.
    fn render_with_theme(
        &mut self,
        snapshot: &C::Snapshot,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        _theme: Option<&PluginTuiTheme>,
    ) {
        self.render(snapshot, area, frame);
    }

    /// Render with current bindings while preserving theme rendering by default.
    fn render_with_host(
        &mut self,
        snapshot: &C::Snapshot,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.prepare_render(host);
        self.render_with_theme(snapshot, area, frame, theme);
    }

    /// Render a retained slice with current bindings, preserving logical geometry.
    fn render_slice_with_host(
        &mut self,
        snapshot: &C::Snapshot,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
        host: &dyn PluginTuiHost,
    ) {
        self.prepare_render(host);
        self.render_slice(
            snapshot,
            logical_height,
            logical_row_offset,
            destination,
            frame,
        );
    }

    /// Return renderer-owned deterministic work-shape counters.
    #[must_use]
    fn work_shape(&self) -> PluginTuiWorkShape {
        PluginTuiWorkShape::default()
    }

    /// Opt in to exposing a bounded live focused-field snapshot. Never expose secrets.
    /// Geometry must come from the latest measured visible presentation.
    #[must_use]
    fn focused_text_field(&self, _snapshot: &C::Snapshot) -> Option<FocusedTextFieldSnapshot> {
        None
    }

    /// Legacy consume-only completion hook. Override the explicit-result hook to
    /// opt in; this legacy response cannot establish a live mutation outcome.
    /// Never return submission input for completion acceptance.
    fn apply_focused_text_field_edit(
        &mut self,
        _edit: &FocusedTextFieldEdit,
        _snapshot: &C::Snapshot,
        _host: &dyn PluginTuiHost,
    ) -> TerminalInteractionInput {
        TerminalInteractionInput::Consumed
    }

    /// Route ordinary focused-editor input before the surface's fallback `input`.
    /// Opted-in renderers must not retry editor routing from fallback.
    fn focused_text_field_event(
        &mut self,
        _event: &Event,
        _snapshot: &C::Snapshot,
        _host: &dyn PluginTuiHost,
    ) -> TerminalInteractionInput {
        TerminalInteractionInput::Ignored
    }

    /// Apply completion with explicit live mutation and owner-defined change input.
    /// The compatibility default never invokes or infers success from the legacy hook.
    fn apply_focused_text_field_edit_result(
        &mut self,
        _edit: &FocusedTextFieldEdit,
        _snapshot: &C::Snapshot,
        _host: &dyn PluginTuiHost,
    ) -> TerminalFocusedTextFieldEditResult {
        TerminalFocusedTextFieldEditResult {
            edit_result: FocusedTextFieldEditResult::Rejected(
                bcode_plugin_models::composer::ComposerValidationError::Stale,
            ),
            input: TerminalInteractionInput::Consumed,
        }
    }

    /// Translate terminal input and report whether it was consumed.
    fn input(
        &mut self,
        event: &Event,
        snapshot: &C::Snapshot,
        _host: &dyn PluginTuiHost,
    ) -> TerminalInteractionInput;
}

type CanonicalSnapshotDecoder<T> = fn(serde_json::Value) -> Result<T, serde_json::Error>;

struct TypedTerminalInteractionSurface<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    controller: Option<C>,
    canonical_input: Option<InteractionInput>,
    decode_snapshot: Option<CanonicalSnapshotDecoder<C::Snapshot>>,
    snapshot: C::Snapshot,
    renderer: R,
    preferred_height: Option<(u16, u16)>,
    focused_rows: Option<(u16, Option<std::ops::Range<u16>>)>,
    work_shape: PluginTuiWorkShape,
}

impl<C, R> TypedTerminalInteractionSurface<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    fn new(controller: C, renderer: R) -> Self {
        let snapshot = controller.snapshot();
        Self {
            controller: Some(controller),
            canonical_input: None,
            decode_snapshot: None,
            snapshot,
            renderer,
            preferred_height: None,
            focused_rows: None,
            work_shape: PluginTuiWorkShape {
                snapshot_materializations: 1,
                ..PluginTuiWorkShape::default()
            },
        }
    }

    const fn invalidate_measurement(&mut self) {
        self.preferred_height = None;
        self.focused_rows = None;
    }

    fn apply_input(&mut self, input: InteractionInput) -> PluginTuiAction {
        let Some(controller) = self.controller.as_mut() else {
            if self.canonical_input.is_none() {
                self.canonical_input = Some(input);
            }
            return PluginTuiAction::None;
        };
        let output = controller.handle_input(input);
        self.snapshot = controller.snapshot();
        self.work_shape.snapshot_materializations =
            self.work_shape.snapshot_materializations.saturating_add(1);
        self.invalidate_measurement();
        plugin_tui_action_from_interaction_output(output)
    }

    fn apply_terminal_input(&mut self, input: TerminalInteractionInput) -> PluginTuiEventResult {
        match input {
            TerminalInteractionInput::Ignored => PluginTuiEventResult {
                outcome: EventOutcome::Ignored,
                action: PluginTuiAction::None,
            },
            TerminalInteractionInput::Consumed => {
                self.invalidate_measurement();
                PluginTuiEventResult {
                    outcome: EventOutcome::Redraw,
                    action: PluginTuiAction::Redraw,
                }
            }
            TerminalInteractionInput::Semantic(input) => {
                let action = self.apply_input(input);
                let outcome = if matches!(action, PluginTuiAction::Redraw) {
                    EventOutcome::Redraw
                } else {
                    EventOutcome::Handled
                };
                PluginTuiEventResult { outcome, action }
            }
        }
    }
}

impl<C, R> PluginTuiSurface for TypedTerminalInteractionSurface<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    fn take_canonical_input(&mut self) -> Option<InteractionInput> {
        self.canonical_input.take()
    }

    fn apply_canonical_snapshot(&mut self, snapshot: serde_json::Value) -> Result<(), String> {
        let decode = self
            .decode_snapshot
            .ok_or("canonical terminal presentation unsupported")?;
        self.snapshot = decode(snapshot).map_err(|error| error.to_string())?;
        self.invalidate_measurement();
        Ok(())
    }

    fn take_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        self.renderer.take_completion_responsibility()
    }

    fn take_focused_edit_completion_responsibility(
        &mut self,
    ) -> Result<
        Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
        portable::settlement::CompletionResponsibilityError,
    > {
        self.renderer.take_focused_edit_completion_responsibility()
    }

    fn id(&self) -> &'static str {
        self.renderer.id()
    }

    fn title(&self) -> &'static str {
        self.renderer.title()
    }

    fn retry_resolution_event(&self, event: &Event, host: &dyn PluginTuiHost) -> bool {
        self.renderer
            .retry_resolution_event(&self.snapshot, event, host)
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        if self.renderer.prepare_keymap(host) {
            self.invalidate_measurement();
        }
    }

    fn preferred_height(&mut self, width: u16) -> u16 {
        if let Some((cached_width, height)) = self.preferred_height
            && cached_width == width
        {
            return height;
        }
        let height = self.renderer.preferred_height(&self.snapshot, width);
        self.work_shape.preferred_height_measurements = self
            .work_shape
            .preferred_height_measurements
            .saturating_add(1);
        self.preferred_height = Some((width, height));
        height
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.renderer.render(&self.snapshot, area, frame);
    }

    fn render_slice(
        &mut self,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        self.renderer.render_slice(
            &self.snapshot,
            logical_height,
            logical_row_offset,
            destination,
            frame,
        );
    }

    fn focused_row_range(&mut self, width: u16) -> Option<std::ops::Range<u16>> {
        if let Some((cached_width, rows)) = &self.focused_rows
            && *cached_width == width
        {
            return rows.clone();
        }
        let rows = self.renderer.focused_row_range(&self.snapshot, width);
        self.work_shape.focused_row_measurements =
            self.work_shape.focused_row_measurements.saturating_add(1);
        self.focused_rows = Some((width, rows.clone()));
        rows
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        self.renderer
            .render_with_theme(&self.snapshot, area, frame, theme);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.renderer
            .render_with_host(&self.snapshot, area, frame, theme, host);
    }

    fn render_slice_with_host(
        &mut self,
        logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
        host: &dyn PluginTuiHost,
    ) {
        self.renderer.render_slice_with_host(
            &self.snapshot,
            logical_height,
            logical_row_offset,
            destination,
            frame,
            host,
        );
    }

    fn work_shape(&self) -> PluginTuiWorkShape {
        let mut work_shape = self.work_shape;
        work_shape.wrapped_rows_visited = self.renderer.work_shape().wrapped_rows_visited;
        work_shape
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.handle_event_result(event, host).action
    }

    fn handle_event_result(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        let input = self.renderer.input(event, &self.snapshot, host);
        self.apply_terminal_input(input)
    }

    fn focused_text_field(&self) -> Option<FocusedTextFieldSnapshot> {
        let field = self.renderer.focused_text_field(&self.snapshot)?;
        field.document.validate().ok()?;
        Some(field)
    }

    fn apply_focused_text_field_edit(
        &mut self,
        edit: &FocusedTextFieldEdit,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        self.apply_focused_text_field_edit_result(edit, host).event
    }

    fn focused_text_field_event(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiEventResult {
        let input = self
            .renderer
            .focused_text_field_event(event, &self.snapshot, host);
        self.apply_terminal_input(input)
    }

    fn apply_focused_text_field_edit_result(
        &mut self,
        edit: &FocusedTextFieldEdit,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiFocusedTextFieldEditResult {
        use bcode_plugin_models::composer::ComposerValidationError;
        let Some(current) = self.focused_text_field() else {
            return PluginTuiFocusedTextFieldEditResult::rejected(ComposerValidationError::Stale);
        };
        match edit.validate(&current) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return PluginTuiFocusedTextFieldEditResult {
                    edit_result: FocusedTextFieldEditResult::Noop,
                    event: PluginTuiEventResult::consumed(),
                };
            }
            Err(error) => return PluginTuiFocusedTextFieldEditResult::rejected(error),
        }
        let result = self
            .renderer
            .apply_focused_text_field_edit_result(edit, &self.snapshot, host);
        let event = if result.edit_result == FocusedTextFieldEditResult::Applied
            && !matches!(result.input, TerminalInteractionInput::Ignored)
        {
            self.apply_terminal_input(result.input)
        } else {
            PluginTuiEventResult::consumed()
        };
        PluginTuiFocusedTextFieldEditResult {
            edit_result: result.edit_result,
            event,
        }
    }
}

#[cfg(test)]
mod typed_interaction_surface_tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static SNAPSHOTS: AtomicUsize = AtomicUsize::new(0);
    static HEIGHTS: AtomicUsize = AtomicUsize::new(0);
    static FOCUSED_ROWS: AtomicUsize = AtomicUsize::new(0);
    static TEST_COUNTERS: Mutex<()> = Mutex::new(());

    struct CountingController {
        value: usize,
    }

    impl PluginInteraction for CountingController {
        const KIND: &'static str = "test.counting";

        type Request = ();
        type Snapshot = usize;

        fn new((): Self::Request) -> Self {
            Self { value: 0 }
        }

        fn snapshot(&self) -> Self::Snapshot {
            SNAPSHOTS.fetch_add(1, Ordering::Relaxed);
            self.value
        }

        fn handle_input(&mut self, _input: InteractionInput) -> InteractionOutput {
            self.value = self.value.saturating_add(1);
            InteractionOutput::Redraw
        }
    }

    #[derive(Default)]
    struct CountingRenderer;

    impl TerminalInteractionRenderer<CountingController> for CountingRenderer {
        const SURFACE_KIND: &'static str = "test.counting.surface";

        fn id(&self) -> &'static str {
            "counting"
        }

        fn title(&self) -> &'static str {
            "Counting"
        }

        fn preferred_height(&mut self, snapshot: &usize, _width: u16) -> u16 {
            HEIGHTS.fetch_add(1, Ordering::Relaxed);
            u16::try_from(snapshot.saturating_add(1)).unwrap_or(u16::MAX)
        }

        fn focused_row_range(
            &mut self,
            snapshot: &usize,
            _width: u16,
        ) -> Option<std::ops::Range<u16>> {
            FOCUSED_ROWS.fetch_add(1, Ordering::Relaxed);
            let row = u16::try_from(*snapshot).unwrap_or(u16::MAX);
            Some(row..row.saturating_add(1))
        }

        fn render(&mut self, snapshot: &usize, area: Rect, frame: &mut PaintCx<'_, '_>) {
            frame.write_line(LocalRect::terminal(area), &Line::from(snapshot.to_string()));
        }

        fn input(
            &mut self,
            event: &Event,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            if matches!(event, Event::Tick) {
                TerminalInteractionInput::Consumed
            } else {
                TerminalInteractionInput::Semantic(InteractionInput::Navigate {
                    direction: bcode_tool::InteractionNavigation::Next,
                })
            }
        }
    }

    #[derive(Debug)]
    struct TestHost;

    impl PluginTuiHost for TestHost {
        fn spawn(&self, _task: PluginTask) {}

        fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}

        fn request_redraw(&self) {}
    }

    #[test]
    fn delegation_preflight_fails_closed_on_hosts_without_support() {
        let mut future = TestHost.workflow_delegation_preflight("bcode.workflow".into());
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(matches!(
            future.as_mut().poll(&mut context),
            std::task::Poll::Ready(Err(PluginTuiHostError::Unsupported(_)))
        ));
    }

    #[derive(Default)]
    struct FallbackRenderer;

    impl TerminalInteractionRenderer<CountingController> for FallbackRenderer {
        const SURFACE_KIND: &'static str = "test.fallback.surface";

        fn id(&self) -> &'static str {
            "fallback"
        }

        fn title(&self) -> &'static str {
            "Fallback"
        }

        fn preferred_height(&mut self, _snapshot: &usize, _width: u16) -> u16 {
            1
        }

        fn render(&mut self, snapshot: &usize, area: Rect, frame: &mut PaintCx<'_, '_>) {
            frame.write_line(
                LocalRect::terminal(area),
                &Line::from(format!("fallback:{snapshot}")),
            );
        }

        fn input(
            &mut self,
            _event: &Event,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            TerminalInteractionInput::Ignored
        }
    }

    struct HintHost(&'static str);

    impl PluginTuiHost for HintHost {
        fn spawn(&self, _task: PluginTask) {}
        fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
        fn request_redraw(&self) {}
        fn keymap_keys(&self, _scope: &str, _action: &str) -> Vec<String> {
            vec![self.0.into()]
        }
    }

    #[derive(Default)]
    struct HintGeometryRenderer {
        keys: Vec<String>,
        measurements: usize,
    }

    impl TerminalInteractionRenderer<CountingController> for HintGeometryRenderer {
        const SURFACE_KIND: &'static str = "test.hint.geometry";
        fn id(&self) -> &'static str {
            "hint.geometry"
        }
        fn title(&self) -> &'static str {
            "Hint geometry"
        }
        fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) -> bool {
            let keys = host.keymap_keys("test", "submit");
            if self.keys == keys {
                return false;
            }
            self.keys = keys;
            true
        }
        fn preferred_height(&mut self, _snapshot: &usize, _width: u16) -> u16 {
            self.measurements += 1;
            if self.keys == ["enter"] { 1 } else { 3 }
        }
        fn focused_row_range(
            &mut self,
            _snapshot: &usize,
            _width: u16,
        ) -> Option<std::ops::Range<u16>> {
            Some(if self.keys == ["enter"] { 0..1 } else { 2..3 })
        }
        fn render(&mut self, _snapshot: &usize, _area: Rect, _frame: &mut PaintCx<'_, '_>) {}
        fn input(
            &mut self,
            _event: &Event,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            TerminalInteractionInput::Ignored
        }
    }

    #[test]
    fn legacy_none_remains_ignored_but_explicit_no_effect_is_consumed() {
        assert_eq!(
            PluginTuiEventResult::from_legacy(PluginTuiAction::None).outcome,
            EventOutcome::Ignored
        );
        assert_eq!(
            PluginTuiEventResult::consumed().outcome,
            EventOutcome::Handled
        );
    }

    struct NoEffectController(usize);

    impl PluginInteraction for NoEffectController {
        const KIND: &'static str = "test.no-effect";
        type Request = ();
        type Snapshot = usize;

        fn new((): Self::Request) -> Self {
            Self(0)
        }

        fn snapshot(&self) -> Self::Snapshot {
            self.0
        }

        fn handle_input(&mut self, _input: InteractionInput) -> InteractionOutput {
            self.0 += 1;
            InteractionOutput::None
        }
    }

    #[derive(Default)]
    struct NoEffectRenderer;

    impl TerminalInteractionRenderer<NoEffectController> for NoEffectRenderer {
        const SURFACE_KIND: &'static str = "test.no-effect.surface";

        fn id(&self) -> &'static str {
            "no-effect"
        }

        fn title(&self) -> &'static str {
            "No effect"
        }

        fn preferred_height(&mut self, _snapshot: &usize, _width: u16) -> u16 {
            1
        }

        fn render(&mut self, _snapshot: &usize, _area: Rect, _frame: &mut PaintCx<'_, '_>) {}

        fn input(
            &mut self,
            _event: &Event,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            TerminalInteractionInput::Ignored
        }
    }

    #[test]
    fn semantic_no_effect_stays_consumed_and_synchronizes_snapshot() {
        let mut surface =
            TypedTerminalInteractionSurface::new(NoEffectController::new(()), NoEffectRenderer);
        let result = surface.apply_terminal_input(TerminalInteractionInput::Semantic(
            InteractionInput::Navigate {
                direction: bcode_tool::InteractionNavigation::Next,
            },
        ));
        assert_eq!(result.outcome, EventOutcome::Handled);
        assert_eq!(result.action, PluginTuiAction::None);
        assert_eq!(surface.snapshot, 1);
        assert_eq!(surface.work_shape().snapshot_materializations, 2);
        assert!(surface.focused_text_field().is_none());

        // Disabled fields consume acceptance without changing or submitting state,
        // including malformed/stale edits.
        let edit = FocusedTextFieldEdit {
            expected: FocusedTextFieldSnapshot {
                identity: FocusedTextFieldIdentity {
                    owner_id: "disabled-owner".into(),
                    field_id: "disabled-field".into(),
                    lifetime: 0,
                },
                generation: 0,
                document: bcode_plugin_models::composer::ComposerDocument {
                    document_id: "disabled-document".into(),
                    revision: 0,
                    text: String::new(),
                    cursor: 0,
                    selection: None,
                },
                eligible: false,
                content_rect: Rect::new(0, 0, 0, 0),
                anchor: Rect::new(0, 0, 0, 0),
            },
            edit: bcode_plugin_models::composer::ComposerEdit {
                document_id: "wrong-document".into(),
                revision: 1,
                range: bcode_plugin_models::composer::ComposerTextRange { start: 0, end: 1 },
                expected_text: String::new(),
                replacement: "not submitted".into(),
                cursor: 13,
            },
        };
        let result = surface.apply_focused_text_field_edit_result(&edit, &TestHost);
        assert_eq!(
            result.edit_result,
            FocusedTextFieldEditResult::Rejected(
                bcode_plugin_models::composer::ComposerValidationError::Stale
            )
        );
        assert_eq!(result.event, PluginTuiEventResult::consumed());
        let result = surface.apply_focused_text_field_edit(&edit, &TestHost);
        assert_eq!(result, PluginTuiEventResult::consumed());
        assert_eq!(surface.snapshot, 1);
        assert_eq!(surface.work_shape().snapshot_materializations, 2);
    }

    #[derive(Default)]
    struct CompletionRenderer {
        result: Option<FocusedTextFieldEditResult>,
    }

    impl TerminalInteractionRenderer<NoEffectController> for CompletionRenderer {
        const SURFACE_KIND: &'static str = "test.completion";

        fn id(&self) -> &'static str {
            "completion"
        }
        fn title(&self) -> &'static str {
            "Completion"
        }
        fn preferred_height(&mut self, _snapshot: &usize, _width: u16) -> u16 {
            1
        }
        fn render(&mut self, _snapshot: &usize, _area: Rect, _frame: &mut PaintCx<'_, '_>) {}
        fn input(
            &mut self,
            _event: &Event,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            TerminalInteractionInput::Ignored
        }

        fn focused_text_field(&self, _snapshot: &usize) -> Option<FocusedTextFieldSnapshot> {
            Some(FocusedTextFieldSnapshot {
                identity: FocusedTextFieldIdentity {
                    owner_id: "test".into(),
                    field_id: "field".into(),
                    lifetime: 1,
                },
                generation: 1,
                document: bcode_plugin_models::composer::ComposerDocument {
                    document_id: "test-document".into(),
                    revision: 1,
                    text: "#é".into(),
                    cursor: 3,
                    selection: None,
                },
                eligible: true,
                content_rect: Rect::new(1, 1, 10, 1),
                anchor: Rect::new(3, 1, 1, 1),
            })
        }

        fn apply_focused_text_field_edit(
            &mut self,
            _edit: &FocusedTextFieldEdit,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalInteractionInput {
            panic!("legacy edit cannot establish explicit success");
        }

        fn apply_focused_text_field_edit_result(
            &mut self,
            _edit: &FocusedTextFieldEdit,
            _snapshot: &usize,
            _host: &dyn PluginTuiHost,
        ) -> TerminalFocusedTextFieldEditResult {
            TerminalFocusedTextFieldEditResult {
                edit_result: self.result.unwrap_or(FocusedTextFieldEditResult::Rejected(
                    bcode_plugin_models::composer::ComposerValidationError::Stale,
                )),
                input: TerminalInteractionInput::Semantic(InteractionInput::Navigate {
                    direction: bcode_tool::InteractionNavigation::Next,
                }),
            }
        }
    }

    #[test]
    fn typed_boxed_surface_preserves_completion_boundary_failure() {
        #[derive(Default)]
        struct DeniedRenderer;
        impl TerminalInteractionRenderer<NoEffectController> for DeniedRenderer {
            const SURFACE_KIND: &'static str = "test.denied-completion";
            fn id(&self) -> &'static str {
                "denied-completion"
            }
            fn title(&self) -> &'static str {
                "Denied completion"
            }
            fn preferred_height(&mut self, _: &usize, _: u16) -> u16 {
                1
            }
            fn render(&mut self, _: &usize, _: Rect, _: &mut PaintCx<'_, '_>) {}
            fn input(
                &mut self,
                _: &Event,
                _: &usize,
                _: &dyn PluginTuiHost,
            ) -> TerminalInteractionInput {
                TerminalInteractionInput::Ignored
            }
            fn take_completion_responsibility(
                &mut self,
            ) -> Result<
                Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
                portable::settlement::CompletionResponsibilityError,
            > {
                Err(portable::settlement::CompletionResponsibilityError::RecoveryRequired)
            }
        }
        let mut surface: BoxedPluginTuiSurface = Box::new(TypedTerminalInteractionSurface::new(
            NoEffectController::new(()),
            DeniedRenderer,
        ));
        assert!(matches!(
            surface.require_completion_responsibility(),
            Err(portable::settlement::CompletionResponsibilityError::RecoveryRequired)
        ));
    }

    #[test]
    fn ordinary_boxed_surface_has_no_optional_completion_authority() {
        let mut surface: BoxedPluginTuiSurface = Box::new(LegacyCompletionSurface);
        assert!(surface.take_completion_responsibility().unwrap().is_none());
        assert!(matches!(
            surface.require_completion_responsibility(),
            Err(portable::settlement::CompletionResponsibilityError::Missing)
        ));
    }

    struct LegacyCompletionSurface;

    impl PluginTuiSurface for LegacyCompletionSurface {
        fn id(&self) -> &'static str {
            "legacy-completion"
        }
        fn title(&self) -> &'static str {
            "Legacy completion"
        }
        fn render(&mut self, _area: Rect, _frame: &mut PaintCx<'_, '_>) {}
        fn handle_event(&mut self, _event: &Event, _host: &dyn PluginTuiHost) -> PluginTuiAction {
            PluginTuiAction::Redraw
        }
        fn apply_focused_text_field_edit(
            &mut self,
            _edit: &FocusedTextFieldEdit,
            _host: &dyn PluginTuiHost,
        ) -> PluginTuiEventResult {
            panic!("explicit default must not infer success from legacy hook");
        }
    }

    #[test]
    fn direct_and_typed_unsupported_completion_defaults_agree() {
        let renderer = CompletionRenderer::default();
        let expected = renderer.focused_text_field(&0).unwrap();
        let edit = FocusedTextFieldEdit {
            edit: bcode_plugin_models::composer::ComposerEdit {
                document_id: expected.document.document_id.clone(),
                revision: 1,
                range: bcode_plugin_models::composer::ComposerTextRange { start: 0, end: 3 },
                expected_text: "#é".into(),
                replacement: "topic".into(),
                cursor: 5,
            },
            expected,
        };
        let mut direct = LegacyCompletionSurface;
        let mut typed = TypedTerminalInteractionSurface::new(NoEffectController::new(()), renderer);
        let direct = direct.apply_focused_text_field_edit_result(&edit, &TestHost);
        let typed = typed.apply_focused_text_field_edit_result(&edit, &TestHost);
        assert_eq!(direct, typed);
        assert_eq!(direct.event, PluginTuiEventResult::consumed());
        assert_eq!(
            direct.edit_result,
            FocusedTextFieldEditResult::Rejected(
                bcode_plugin_models::composer::ComposerValidationError::Stale
            )
        );
    }

    #[test]
    fn existing_direct_and_typed_surfaces_do_not_opt_into_resolution_retry() {
        let direct = LegacyCompletionSurface;
        let typed = TypedTerminalInteractionSurface::new(
            NoEffectController::new(()),
            CompletionRenderer::default(),
        );
        for event in [
            Event::Tick,
            Event::Key(bmux_keyboard::parse_key_stroke("enter").unwrap()),
        ] {
            assert!(!direct.retry_resolution_event(&event, &TestHost));
            assert!(!typed.retry_resolution_event(&event, &TestHost));
        }
    }

    #[test]
    fn typed_completion_processes_owner_semantics_only_for_explicit_applied() {
        for edit_result in [
            FocusedTextFieldEditResult::Applied,
            FocusedTextFieldEditResult::Noop,
            FocusedTextFieldEditResult::Rejected(
                bcode_plugin_models::composer::ComposerValidationError::Stale,
            ),
        ] {
            let mut surface = TypedTerminalInteractionSurface::new(
                NoEffectController::new(()),
                CompletionRenderer {
                    result: Some(edit_result),
                },
            );
            let expected = surface.focused_text_field().unwrap();
            let edit = FocusedTextFieldEdit {
                edit: bcode_plugin_models::composer::ComposerEdit {
                    document_id: expected.document.document_id.clone(),
                    revision: 1,
                    range: bcode_plugin_models::composer::ComposerTextRange { start: 0, end: 3 },
                    expected_text: "#é".into(),
                    replacement: "topic".into(),
                    cursor: 5,
                },
                expected,
            };
            let result = surface.apply_focused_text_field_edit_result(&edit, &TestHost);
            assert_eq!(result.edit_result, edit_result);
            assert_eq!(result.event.outcome, EventOutcome::Handled);
            assert_eq!(result.event.action, PluginTuiAction::None);
            assert_eq!(
                surface.snapshot,
                usize::from(edit_result == FocusedTextFieldEditResult::Applied)
            );
        }
    }

    #[test]
    fn keymap_preparation_refreshes_geometry_before_measurement_and_retains_unchanged_cache() {
        let _guard = TEST_COUNTERS.lock().expect("test counter lock");
        let mut surface = TypedTerminalInteractionSurface::new(
            CountingController::new(()),
            HintGeometryRenderer::default(),
        );
        surface.prepare_keymap(&HintHost("enter"));
        assert_eq!(surface.preferred_height(4), 1);
        assert_eq!(surface.focused_row_range(4), Some(0..1));
        surface.prepare_keymap(&HintHost("enter"));
        assert_eq!(surface.preferred_height(4), 1);
        assert_eq!(surface.renderer.measurements, 1);
        surface.prepare_keymap(&HintHost("ctrl+alt+shift+enter"));
        assert_eq!(surface.preferred_height(4), 3);
        assert_eq!(surface.focused_row_range(4), Some(2..3));
        assert_eq!(surface.renderer.measurements, 2);
    }

    #[test]
    fn canonical_terminal_registry_uses_exact_kind_and_snapshot_only() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut registry = PluginTuiRegistry::default();
                registry
                    .register_canonical_interactive_surface::<CountingController, CountingRenderer>(
                    );
                assert!(
                    registry
                        .open_canonical("other.producer.kind", serde_json::json!(7))
                        .await
                        .is_err()
                );
                assert!(
                    registry
                        .open_canonical(CountingController::KIND, serde_json::json!({}))
                        .await
                        .is_err()
                );
                let mut surface = registry
                    .open_canonical(CountingController::KIND, serde_json::json!(7))
                    .await
                    .unwrap();
                surface
                    .apply_canonical_snapshot(serde_json::json!(8))
                    .unwrap();
                assert!(
                    surface
                        .apply_canonical_snapshot(serde_json::json!({}))
                        .is_err()
                );
                assert_eq!(surface.take_canonical_input(), None);
            });
    }

    #[test]
    fn canonical_terminal_renderer_restores_acknowledged_snapshot_without_local_transition() {
        let _guard = TEST_COUNTERS.lock().expect("test counter lock");
        let mut surface = TypedTerminalInteractionSurface::<CountingController, CountingRenderer> {
            controller: None,
            canonical_input: None,
            decode_snapshot: Some(serde_json::from_value::<usize>),
            snapshot: 7,
            renderer: CountingRenderer,
            preferred_height: None,
            focused_rows: None,
            work_shape: PluginTuiWorkShape::default(),
        };
        let before = SNAPSHOTS.load(Ordering::Relaxed);
        assert_eq!(
            surface.apply_input(InteractionInput::Submit),
            PluginTuiAction::None
        );
        assert_eq!(surface.snapshot, 7);
        assert_eq!(
            surface.take_canonical_input(),
            Some(InteractionInput::Submit)
        );
        assert_eq!(surface.take_canonical_input(), None);
        surface
            .apply_canonical_snapshot(serde_json::json!(8))
            .unwrap();
        assert_eq!(surface.snapshot, 8);
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), before);
        assert!(
            surface
                .apply_canonical_snapshot(serde_json::json!({}))
                .is_err()
        );
        assert_eq!(surface.snapshot, 8);
    }

    #[test]
    fn typed_surface_preserves_renderer_fallbacks() {
        let _guard = TEST_COUNTERS.lock().expect("test counter lock");
        let mut surface =
            TypedTerminalInteractionSurface::new(CountingController::new(()), FallbackRenderer);
        assert_eq!(surface.focused_row_range(24), None);
        assert_eq!(surface.preferred_height(24), 1);

        let area = Rect::new(0, 0, 24, 1);
        let mut sliced = bmux_tui::buffer::Buffer::empty(area);
        surface.render_slice(8, 7, area, &mut PaintCx::new(&mut Frame::new(&mut sliced)));
        assert_eq!(
            sliced.row_symbols(0).as_deref(),
            Some("fallback:0              ")
        );

        let mut themed = bmux_tui::buffer::Buffer::empty(area);
        surface.render_with_theme(area, &mut PaintCx::new(&mut Frame::new(&mut themed)), None);
        assert_eq!(themed, sliced);
        let mut host_slice = bmux_tui::buffer::Buffer::empty(area);
        surface.render_slice_with_host(
            8,
            7,
            area,
            &mut PaintCx::new(&mut Frame::new(&mut host_slice)),
            &TestHost,
        );
        assert_eq!(host_slice, sliced);
        let mut host_themed = bmux_tui::buffer::Buffer::empty(area);
        surface.render_with_host(
            area,
            &mut PaintCx::new(&mut Frame::new(&mut host_themed)),
            None,
            &TestHost,
        );
        assert_eq!(host_themed, themed);
        assert_eq!(
            surface.handle_event(&Event::Tick, &TestHost),
            PluginTuiAction::None
        );
    }

    #[test]
    fn typed_surface_reuses_one_snapshot_until_semantic_state_changes() {
        let _guard = TEST_COUNTERS.lock().expect("test counter lock");
        SNAPSHOTS.store(0, Ordering::Relaxed);
        HEIGHTS.store(0, Ordering::Relaxed);
        FOCUSED_ROWS.store(0, Ordering::Relaxed);
        let mut surface =
            TypedTerminalInteractionSurface::new(CountingController::new(()), CountingRenderer);
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), 1);
        assert_eq!(surface.preferred_height(80), 1);
        assert_eq!(surface.preferred_height(80), 1);
        assert_eq!(HEIGHTS.load(Ordering::Relaxed), 1);
        assert_eq!(surface.focused_row_range(80), Some(0..1));
        assert_eq!(surface.focused_row_range(80), Some(0..1));
        assert_eq!(FOCUSED_ROWS.load(Ordering::Relaxed), 1);
        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        surface.render(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), 1);

        assert_eq!(
            surface.handle_event(
                &Event::Key(KeyStroke {
                    key: bmux_keyboard::KeyCode::Down,
                    modifiers: bmux_keyboard::Modifiers::NONE,
                }),
                &TestHost,
            ),
            PluginTuiAction::Redraw
        );
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), 2);
        assert_eq!(surface.preferred_height(80), 2);
        assert_eq!(HEIGHTS.load(Ordering::Relaxed), 2);
        assert_eq!(surface.focused_row_range(80), Some(1..2));
        assert_eq!(FOCUSED_ROWS.load(Ordering::Relaxed), 2);
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), 2);

        assert_eq!(
            surface.handle_event(&Event::Tick, &TestHost),
            PluginTuiAction::Redraw
        );
        assert_eq!(SNAPSHOTS.load(Ordering::Relaxed), 2);
        assert_eq!(surface.preferred_height(80), 2);
        assert_eq!(HEIGHTS.load(Ordering::Relaxed), 3);
        assert_eq!(surface.focused_row_range(80), Some(1..2));
        assert_eq!(FOCUSED_ROWS.load(Ordering::Relaxed), 3);
    }
}

/// Factory for typed terminal interaction surfaces.
pub struct TypedTerminalInteractionSurfaceFactory<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    marker: PhantomData<fn() -> (C, R)>,
}

impl<C, R> TypedTerminalInteractionSurfaceFactory<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    /// Create a typed terminal interaction surface factory.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            marker: PhantomData,
        }
    }
}

impl<C, R> Default for TypedTerminalInteractionSurfaceFactory<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<C, R> PluginTuiSurfaceFactory for TypedTerminalInteractionSurfaceFactory<C, R>
where
    C: PluginInteraction,
    R: TerminalInteractionRenderer<C>,
{
    fn surface_kind(&self) -> &'static str {
        R::SURFACE_KIND
    }

    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let request = serde_json::from_value::<C::Request>(request.options)?;
            Ok(Box::new(TypedTerminalInteractionSurface::<C, R>::new(
                C::new(request),
                R::default(),
            )) as BoxedPluginTuiSurface)
        })
    }
}

fn plugin_tui_action_from_interaction_output(output: InteractionOutput) -> PluginTuiAction {
    match output {
        InteractionOutput::None => PluginTuiAction::None,
        InteractionOutput::Redraw => PluginTuiAction::Redraw,
        InteractionOutput::Submitted { payload } => PluginTuiAction::Close {
            outcome: Some(payload),
        },
        InteractionOutput::Cancelled => PluginTuiAction::Close { outcome: None },
    }
}

struct CanonicalTerminalFactory<C, R>(PhantomData<fn() -> (C, R)>);

impl<C, R> PluginTuiSurfaceFactory for CanonicalTerminalFactory<C, R>
where
    C: PluginInteraction,
    C::Snapshot: DeserializeOwned,
    R: TerminalInteractionRenderer<C>,
{
    fn surface_kind(&self) -> &'static str {
        R::SURFACE_KIND
    }
    fn canonical_interaction_kind(&self) -> Option<&'static str> {
        Some(C::KIND)
    }
    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        TypedTerminalInteractionSurfaceFactory::<C, R>::new().open(request)
    }
    fn open_canonical(&self, snapshot: serde_json::Value) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let snapshot = serde_json::from_value::<C::Snapshot>(snapshot)?;
            Ok(Box::new(TypedTerminalInteractionSurface::<C, R> {
                controller: None,
                canonical_input: None,
                decode_snapshot: Some(serde_json::from_value::<C::Snapshot>),
                snapshot,
                renderer: R::default(),
                preferred_height: None,
                focused_rows: None,
                work_shape: PluginTuiWorkShape::default(),
            }) as BoxedPluginTuiSurface)
        })
    }
}

/// Parameters used to open a native plugin TUI surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTuiSurfaceOpenRequest {
    /// Host-assigned surface instance id.
    pub instance_id: String,
    /// Repository path or workspace path associated with the surface.
    pub repo_path: Option<PathBuf>,
    /// Active trusted session associated with the invocation, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Plugin-defined target identifier.
    pub target: Option<String>,
    /// Plugin-defined JSON options.
    #[serde(default)]
    pub options: serde_json::Value,
}

/// Factory for plugin-owned native TUI surfaces.
pub trait PluginTuiSurfaceFactory: Send + Sync {
    /// Exact semantic interaction kind, only for explicitly registered canonical adapters.
    fn canonical_interaction_kind(&self) -> Option<&'static str> {
        None
    }

    /// Open renderer-only presentation from an acknowledged canonical snapshot.
    fn open_canonical(&self, _snapshot: serde_json::Value) -> PluginTuiSurfaceFuture {
        Box::pin(async { Err("canonical terminal adapter unavailable".into()) })
    }

    /// Stable surface kind identifier.
    fn surface_kind(&self) -> &str;

    /// Open a new surface instance.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested surface cannot be opened.
    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture;
}

/// Factory for one statically linked plugin TUI registry.
pub type PluginTuiRegistryFactory = fn() -> PluginTuiRegistry;

/// Distribution-provided static TUI extension registration.
#[derive(Clone, Copy)]
pub struct StaticPluginTuiExtension {
    plugin_id: &'static str,
    registry_factory: PluginTuiRegistryFactory,
}

impl std::fmt::Debug for StaticPluginTuiExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaticPluginTuiExtension")
            .field("plugin_id", &self.plugin_id)
            .finish_non_exhaustive()
    }
}

impl StaticPluginTuiExtension {
    /// Register one static plugin's native TUI extension factory.
    #[must_use]
    pub const fn new(plugin_id: &'static str, registry_factory: PluginTuiRegistryFactory) -> Self {
        Self {
            plugin_id,
            registry_factory,
        }
    }

    /// Return the owning plugin ID.
    #[must_use]
    pub const fn plugin_id(self) -> &'static str {
        self.plugin_id
    }

    /// Return the native TUI registry factory.
    #[must_use]
    pub const fn registry_factory(self) -> PluginTuiRegistryFactory {
        self.registry_factory
    }

    /// Construct an independent native TUI registry.
    #[must_use]
    pub fn registry(self) -> PluginTuiRegistry {
        (self.registry_factory)()
    }
}

/// A frontend-local, explicitly user-invoked command contribution.
///
/// Final literal text plus move-only optional ownership from the original response.
/// Ordinary frontend-v2 commands carry no responsibility.
#[derive(Debug)]
pub struct PluginFrontendTextCompletion {
    /// Literal editor insertion, not a command to execute.
    pub text: String,
    /// Original response handle; consumed only after the editor applies the text.
    pub responsibility: Option<Box<dyn portable::settlement::FrontendCompletionResponsibility>>,
}

/// Implementations own their domain workflow.
///
/// The host only invokes actions and applies final literal text to its currently
/// focused editor. Never route these callbacks through a remote daemon or model-tool dispatch.
pub trait PluginFrontendCommand: Send + Sync {
    /// Invoke one explicit user action without blocking on recognition.
    ///
    /// # Errors
    /// Returns a safe diagnostic if local action admission fails.
    fn invoke(&self) -> Result<(), String>;
    /// Consume at most one finalized text contribution. No implicit retries.
    ///
    /// # Errors
    /// Returns a safe diagnostic if completion cannot be observed.
    fn drain_text(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Move a bounded text completion to its actual editor consumer.
    ///
    /// # Errors
    /// Propagates completion uncertainty without replaying invocation.
    fn drain_text_completion(&self) -> Result<Option<PluginFrontendTextCompletion>, String> {
        self.drain_text().map(|text| {
            text.map(|text| PluginFrontendTextCompletion {
                text,
                responsibility: None,
            })
        })
    }
    /// Release this frontend's workflow resources on orderly shutdown.
    fn shutdown(&self) {}
}

/// Registry of native TUI surfaces contributed by one plugin.
#[derive(Default)]
pub struct PluginTuiRegistry {
    frontend_commands: BTreeMap<String, std::sync::Arc<dyn PluginFrontendCommand>>,
    composer_registry: crate::composer::PluginComposerRegistry,
    keymap_actions: Vec<keymap::KeymapAction>,
    factories: BTreeMap<String, Box<dyn PluginTuiSurfaceFactory>>,
    visual_adapters: BTreeMap<String, std::sync::Arc<dyn PluginTuiVisualAdapter>>,
}

impl std::fmt::Debug for PluginTuiRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginTuiRegistry")
            .field(
                "frontend_commands",
                &self.frontend_commands.keys().collect::<Vec<_>>(),
            )
            .field("composer_registry", &self.composer_registry)
            .field("keymap_actions", &self.keymap_actions)
            .field("surface_kinds", &self.factories.keys().collect::<Vec<_>>())
            .field(
                "visual_adapters",
                &self.visual_adapters.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl PluginTuiRegistry {
    /// Register an explicitly user-operated frontend-local command.
    pub fn register_frontend_command(
        &mut self,
        command_id: impl Into<String>,
        command: std::sync::Arc<dyn PluginFrontendCommand>,
    ) {
        self.frontend_commands.insert(command_id.into(), command);
    }
    /// Resolve an exact frontend command, never a remote service.
    #[must_use]
    pub fn frontend_command(
        &self,
        command_id: &str,
    ) -> Option<std::sync::Arc<dyn PluginFrontendCommand>> {
        self.frontend_commands.get(command_id).cloned()
    }
    /// Consume finalized literal text from registered frontend commands.
    ///
    /// # Errors
    /// Returns an adapter's safe completion error. Already drained text is not retried.
    pub fn drain_frontend_text(&self) -> Result<Vec<String>, String> {
        let mut text = Vec::new();
        for command in self.frontend_commands.values() {
            if let Some(value) = command.drain_text()? {
                text.push(value);
            }
        }
        Ok(text)
    }
    /// Move bounded literal completions without dropping their original response ownership.
    ///
    /// # Errors
    /// Returns the command's safe completion error. No invocation is retried.
    pub fn drain_frontend_text_completions(
        &self,
    ) -> Result<Vec<PluginFrontendTextCompletion>, String> {
        let mut completions = Vec::new();
        for command in self.frontend_commands.values() {
            if let Some(completion) = command.drain_text_completion()? {
                completions.push(completion);
            }
        }
        Ok(completions)
    }

    /// Stop resources owned by this frontend registry.
    pub fn shutdown_frontend_commands(&self) {
        for command in self.frontend_commands.values() {
            command.shutdown();
        }
    }
    /// Deliver bounded generic presentation configuration to every retained visual adapter.
    ///
    /// # Errors
    /// Rejects unsupported envelopes before dispatch, or reports secret-safe adapter rejection.
    /// Earlier adapters may have accepted a valid envelope before a later adapter rejects it.
    pub fn configure(
        &self,
        configuration: &PluginTuiPresentationConfiguration,
    ) -> Result<(), String> {
        configuration.validate()?;
        for adapter in self.visual_adapters.values() {
            adapter
                .configure(configuration)
                .map_err(|_| "visual adapter rejected presentation configuration".to_owned())?;
        }
        Ok(())
    }

    /// Register plugin-owned lightweight local composer activation.
    ///
    /// # Errors
    /// Returns an error for invalid or conflicting activation kinds.
    pub fn register_composer_contributor(
        &mut self,
        contributor: Box<dyn crate::composer::PluginComposerContributor>,
    ) -> Result<(), crate::composer::PluginComposerRegistryError> {
        self.composer_registry.register(contributor)
    }

    /// Local adapters owned by this enabled plugin's registry lifetime.
    #[must_use]
    pub const fn composer_registry(&self) -> &crate::composer::PluginComposerRegistry {
        &self.composer_registry
    }

    /// Contribute an action definition to the frontend's effective keymap.
    pub fn register_keymap_action(&mut self, action: keymap::KeymapAction) {
        self.keymap_actions.push(action);
    }

    /// Action definitions owned by this enabled contributor.
    #[must_use]
    pub fn keymap_actions(&self) -> &[keymap::KeymapAction] {
        &self.keymap_actions
    }
    /// Register a native TUI surface factory.
    pub fn register_factory(&mut self, factory: Box<dyn PluginTuiSurfaceFactory>) {
        self.factories
            .insert(factory.surface_kind().to_string(), factory);
    }

    /// Register a typed terminal renderer for a renderer-neutral interaction.
    pub fn register_interactive_surface<C, R>(&mut self)
    where
        C: PluginInteraction,
        R: TerminalInteractionRenderer<C>,
    {
        self.register_factory(Box::new(
            TypedTerminalInteractionSurfaceFactory::<C, R>::new(),
        ));
    }

    /// Register a renderer that can display canonical snapshots without a local controller.
    pub fn register_canonical_interactive_surface<C, R>(&mut self)
    where
        C: PluginInteraction,
        C::Snapshot: DeserializeOwned,
        R: TerminalInteractionRenderer<C>,
    {
        self.register_factory(Box::new(CanonicalTerminalFactory::<C, R>(PhantomData)));
    }

    /// Open only the exact producer interaction kind from public canonical semantics.
    ///
    /// # Errors
    /// Rejects missing adapters or incompatible snapshots without request reconstruction.
    pub async fn open_canonical(
        &self,
        interaction_kind: &str,
        snapshot: serde_json::Value,
    ) -> Result<BoxedPluginTuiSurface, PluginTuiError> {
        let factory = self
            .factories
            .values()
            .find(|factory| factory.canonical_interaction_kind() == Some(interaction_kind))
            .ok_or("canonical terminal adapter unavailable")?;
        factory.open_canonical(snapshot).await
    }

    /// Register a native TUI visual adapter under one or more manifest adapter IDs.
    pub fn register_visual_adapter<I, S>(
        &mut self,
        adapter_ids: I,
        adapter: Box<dyn PluginTuiVisualAdapter>,
    ) where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let adapter: std::sync::Arc<dyn PluginTuiVisualAdapter> = adapter.into();
        for adapter_id in adapter_ids {
            self.visual_adapters
                .insert(adapter_id.into(), std::sync::Arc::clone(&adapter));
        }
    }

    fn visual_adapter(&self, adapter_id: &str, kind: &str) -> Option<&dyn PluginTuiVisualAdapter> {
        self.visual_adapters
            .get(adapter_id)
            .filter(|adapter| adapter.supports(kind))
            .map(std::convert::AsRef::as_ref)
    }

    /// Return the number of native visual adapters in this registry.
    #[must_use]
    pub fn visual_adapter_count(&self) -> usize {
        self.visual_adapters.len()
    }

    /// Return whether the exact registered adapter supports this payload kind.
    #[must_use]
    pub fn supports_visual_adapter(&self, adapter_id: &str, kind: &str) -> bool {
        self.visual_adapter(adapter_id, kind).is_some()
    }

    /// Return whether any native visual adapter supports this payload kind.
    #[must_use]
    pub fn supports_visual(&self, kind: &str) -> bool {
        self.visual_adapters
            .values()
            .any(|adapter| adapter.supports(kind))
    }

    /// Return how a native visual adapter wants this payload composed.
    #[must_use]
    pub fn visual_render_mode(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Option<PluginTuiVisualRenderMode> {
        self.visual_adapter(adapter_id, kind)
            .map(|adapter| adapter.render_mode(kind, payload))
    }

    /// Return host transcript header hints from a matching visual adapter.
    #[must_use]
    pub fn visual_transcript_header(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Option<PluginTuiTranscriptHeader> {
        self.visual_adapter(adapter_id, kind)
            .map(|adapter| adapter.transcript_header(kind, payload))
    }

    /// Return the bounded structural presentation from a matching visual adapter.
    ///
    /// Returns `None` when no adapter matches or the adapter's presentation is invalid.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option already carries must-use semantics"
    )]
    pub fn visual_tool_presentation(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Option<PluginTuiToolPresentation> {
        self.visual_adapter(adapter_id, kind)?
            .tool_presentation(kind, payload, context)
            .into_bounded()
            .ok()
    }

    /// The page a visual adapter embeds for one payload, if any.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option already carries must-use semantics"
    )]
    pub fn visual_page(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Option<bcode_session_view_models::pages::PageRef> {
        self.visual_adapter(adapter_id, kind)?.page(kind, payload)
    }

    /// Propose input for an allocated viewport without executing it.
    #[expect(
        clippy::must_use_candidate,
        reason = "Option already carries must-use semantics"
    )]
    pub fn visual_viewport_input(
        &self,
        adapter_id: &str,
        invocation_id: &str,
        kind: &str,
        columns: u16,
        rows: u16,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        self.visual_adapter(adapter_id, kind)
            .and_then(|adapter| adapter.viewport_input(invocation_id, kind, columns, rows))
    }

    /// Convert a renderer event through a matching visual adapter.
    #[must_use]
    pub fn visual_invocation_event_input(
        &self,
        adapter_id: &str,
        invocation_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        event: &Event,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        self.visual_adapter(adapter_id, kind)
            .and_then(|adapter| adapter.invocation_event_input(invocation_id, kind, payload, event))
    }

    /// Resolve native source-aware selection through the owning adapter.
    #[must_use]
    pub fn visual_selection_row(
        &self,
        identity: &str,
        offset: usize,
    ) -> Option<PluginTuiSelectionRow> {
        self.visual_adapters
            .values()
            .find_map(|adapter| adapter.selection_row(identity, offset))
    }

    /// Offer an opaque position to native presentation adapters. Identities are
    /// adapter-owned; unmatched requests have no effect.
    pub fn retain_visual_content_position(&self, identity: &str, offset: usize) {
        for adapter in self.visual_adapters.values() {
            adapter.retain_content_position(identity, offset);
        }
    }

    /// Clear view-local content restoration requests.
    pub fn clear_visual_content_positions(&self) {
        for adapter in self.visual_adapters.values() {
            adapter.clear_content_positions();
        }
    }

    /// Route focused presentation navigation with current effective host bindings.
    /// Execution input remains a separate contract.
    #[must_use]
    pub fn visual_content_event_with_host(
        &self,
        identity: &str,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> bool {
        self.visual_adapters
            .values()
            .any(|adapter| adapter.content_event_with_host(identity, event, host))
    }

    /// Execution input the owning visual adapter makes of an event for focused content.
    #[must_use]
    pub fn visual_content_invocation_input(
        &self,
        identity: &str,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        self.visual_adapters
            .values()
            .find_map(|adapter| adapter.content_invocation_input(identity, event, host))
    }

    /// Route local visual navigation without invoking tools or services.
    #[must_use]
    pub fn visual_content_event(&self, identity: &str, event: &Event) -> bool {
        self.visual_adapters
            .values()
            .any(|adapter| adapter.content_event(identity, event))
    }

    /// Return whether the owning visual adapter consumes one artifact reference.
    #[must_use]
    pub fn visual_accepts_artifact_reference(
        &self,
        adapter_id: &str,
        kind: &str,
        reference_key: &str,
        content_type: Option<&str>,
    ) -> bool {
        self.visual_adapter(adapter_id, kind)
            .is_some_and(|adapter| {
                adapter.accepts_artifact_reference(kind, reference_key, content_type)
            })
    }

    /// Deliver opaque artifact bytes through the adapter that owns the artifact schema.
    ///
    /// # Errors
    ///
    /// Returns an error when the owning adapter rejects malformed or non-contiguous bytes.
    pub fn visual_artifact_chunk(
        &self,
        adapter_id: &str,
        chunk: &PluginTuiArtifactChunk,
    ) -> Result<bool, String> {
        let Some(adapter) = self.visual_adapter(adapter_id, &chunk.schema) else {
            return Ok(false);
        };
        adapter.artifact_chunk(chunk)?;
        Ok(true)
    }

    /// Drain bounded diagnostics from every registered visual adapter.
    #[must_use]
    pub fn drain_visual_diagnostics(&self) -> Vec<PluginTuiDiagnostic> {
        self.visual_adapters
            .values()
            .flat_map(|adapter| {
                adapter
                    .drain_diagnostics()
                    .into_iter()
                    .take(MAX_PLUGIN_TUI_DIAGNOSTICS_PER_DRAIN)
            })
            .take(MAX_PLUGIN_TUI_DIAGNOSTICS_PER_DRAIN)
            .collect()
    }

    /// Prepare an owned native projection without changing serialized adapter contracts.
    #[must_use]
    pub fn visual_projection(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Option<PluginTuiVisualProjection> {
        let projection = self
            .visual_adapter(adapter_id, kind)?
            .projection(kind, payload, context);
        Self::validate_projection(projection)
    }

    /// Prepare a coherent native projection with effective bindings available to the adapter.
    pub fn visual_projection_with_host(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
        host: &dyn PluginTuiHost,
    ) -> Option<PluginTuiVisualProjection> {
        let projection = self
            .visual_adapter(adapter_id, kind)?
            .projection_with_host(kind, payload, context, host);
        Self::validate_projection(projection)
    }

    fn validate_projection(
        projection: PluginTuiVisualProjection,
    ) -> Option<PluginTuiVisualProjection> {
        crate::tui_visual::validate_visual_anchors(&projection.anchors, projection.rows.len())
            .ok()?;
        let mut selected_rows = std::collections::BTreeSet::new();
        if projection.selection.iter().any(|(row, source)| {
            *row >= projection.rows.len() || !selected_rows.insert(*row) || !source.is_valid()
        }) {
            return None;
        }
        Some(projection)
    }

    /// Prepare rows and correspondence together through one adapter invocation.
    /// Invalid correspondence rejects this candidate without compromising fallback.
    #[allow(clippy::must_use_candidate)] // Option already carries must-use under repository API conventions.
    pub fn visual_layout(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Option<(Vec<Line>, Vec<crate::tui_visual::TuiVisualAnchor>)> {
        let adapter = self.visual_adapter(adapter_id, kind)?;
        let (rows, anchors) = adapter.layout(kind, payload, context);
        crate::tui_visual::validate_visual_anchors(&anchors, rows.len()).ok()?;
        Some((rows, anchors))
    }

    /// Build transcript rows with host-owned presentation preferences.
    #[must_use]
    pub fn visual_rows(
        &self,
        adapter_id: &str,
        kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Option<Vec<Line>> {
        self.visual_adapter(adapter_id, kind)
            .map(|adapter| adapter.rows(kind, payload, context))
    }

    /// Open a registered surface.
    ///
    /// # Errors
    ///
    /// Returns an error when no factory exists or the factory fails to open the surface.
    pub async fn open(
        &self,
        surface_kind: &str,
        request: PluginTuiSurfaceOpenRequest,
    ) -> Result<BoxedPluginTuiSurface, PluginTuiError> {
        let factory = self
            .factories
            .get(surface_kind)
            .ok_or_else(|| format!("unsupported TUI surface kind: {surface_kind}"))?;
        factory.open(request).await
    }
}

#[derive(Clone)]
pub struct TokioPluginTuiHost {
    handle: tokio::runtime::Handle,
    author_tasks: Option<Arc<portable::AuthorTasks>>,
    product_host: Option<host::RemoteHost>,
    redraw_sender: mpsc::Sender<()>,
    text_input: Option<Arc<dyn PluginTuiTextInputResolver>>,
}

impl std::fmt::Debug for TokioPluginTuiHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TokioPluginTuiHost")
            .field(
                "text_input",
                &self.text_input.as_ref().map(|_| "configured"),
            )
            .finish_non_exhaustive()
    }
}

/// Host resolver for configured composer-like text input intent.
pub trait PluginTuiTextInputResolver: Send + Sync {
    /// Resolve a contributor action in its active scope.
    fn action(&self, _scope: &str, _stroke: KeyStroke) -> Option<String> {
        None
    }

    /// Whether an explicit configuration entry owns this stroke, including unbound entries.
    fn is_overridden(&self, _scope: &str, _stroke: KeyStroke) -> bool {
        false
    }

    /// Effective shortcut labels for a registered action.
    fn keys(&self, _scope: &str, _action: &str) -> Vec<String> {
        Vec::new()
    }

    /// Resolve one configured edit command.
    fn edit_command(&self, stroke: KeyStroke) -> Option<TextEditCommand>;

    /// Resolve one configured selection motion.
    fn selection_motion(&self, stroke: KeyStroke) -> Option<TextMotion>;

    /// Return whether this stroke submits composer-like input.
    fn submits(&self, stroke: KeyStroke) -> bool;
}

struct RemoteLease {
    remote: host::RemoteHost,
    close: host::Request,
}
impl Drop for RemoteLease {
    fn drop(&mut self) {
        let _ = self.remote.synchronous(&self.close);
    }
}

impl TokioPluginTuiHost {
    fn remote_session_subscription(
        &self,
        request: PluginSessionViewSubscriptionRequest,
    ) -> Result<PluginSessionViewSubscription, PluginTuiHostError> {
        let remote = self.product_host.clone().ok_or_else(|| {
            PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
        })?;
        let (sender, receiver) = mpsc::channel(request.buffer.clamp(1, 32));
        let host = self.clone();
        self.spawn(Box::pin(async move {
            let opened = remote
                .request(host::Request::SubscribeSession { request })
                .await;
            let Ok(host::Response::Subscribed(Ok(id))) = opened else {
                let _ = sender
                    .send(PluginSessionViewUpdate::Disconnected {
                        message: "session subscription failed".to_owned(),
                    })
                    .await;
                return;
            };
            let _lease = RemoteLease {
                remote: remote.clone(),
                close: host::Request::CloseSession { subscription: id },
            };
            loop {
                if sender.is_closed() {
                    break;
                }
                match remote
                    .request(host::Request::PollSession { subscription: id })
                    .await
                    .map(|response| match response {
                        host::Response::SessionUpdate(result) => result.map(|value| *value),
                        _ => Err(PluginTuiHostError::Internal(
                            "session observation mismatch".to_owned(),
                        )),
                    }) {
                    Ok(Ok(Some(update))) => {
                        if sender.send(update).await.is_err() {
                            break;
                        }
                        host.request_redraw();
                    }
                    Ok(Ok(None)) => {
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    }
                    _ => {
                        let _ = sender
                            .send(PluginSessionViewUpdate::Disconnected {
                                message: "session subscription unavailable".to_owned(),
                            })
                            .await;
                        break;
                    }
                }
            }
            let _ = remote
                .request(host::Request::CloseSession { subscription: id })
                .await;
        }));
        Ok(PluginSessionViewSubscription { receiver })
    }

    /// Create a host handle from the current Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics if called outside a Tokio runtime.
    #[must_use]
    pub fn current(redraw_sender: mpsc::Sender<()>) -> Self {
        Self {
            handle: tokio::runtime::Handle::current(),
            author_tasks: None,
            product_host: None,
            redraw_sender,
            text_input: None,
        }
    }

    pub(super) fn set_product_host(
        &mut self,
        services: Option<bmux_plugin_sdk::definition::PluginHostServices>,
    ) {
        self.product_host = services.map(|services| host::RemoteHost { services });
    }

    fn with_author_tasks(mut self, tasks: Arc<portable::AuthorTasks>) -> Self {
        self.author_tasks = Some(tasks);
        self
    }

    /// Attach a host-configured composer-like text input resolver.
    #[must_use]
    pub fn with_text_input_resolver(
        mut self,
        resolver: Arc<dyn PluginTuiTextInputResolver>,
    ) -> Self {
        self.text_input = Some(resolver);
        self
    }

    /// Replace the host-configured composer-like text input resolver.
    pub fn set_text_input_resolver(&mut self, resolver: Arc<dyn PluginTuiTextInputResolver>) {
        self.text_input = Some(resolver);
    }
}

impl PluginTuiHost for TokioPluginTuiHost {
    fn subscribe_session_view(
        &self,
        request: PluginSessionViewSubscriptionRequest,
    ) -> Result<PluginSessionViewSubscription, PluginTuiHostError> {
        self.remote_session_subscription(request)
    }
    fn generate_observable_structured_output(
        &self,
        request: PluginStructuredGenerationRequest,
        control: PluginStructuredGenerationControl,
    ) -> PluginStructuredGenerationFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            let host::Response::GenerationStarted(result) = remote
                .request(host::Request::StartGeneration { request })
                .await?
            else {
                return Err(PluginTuiHostError::Internal(
                    "generation response mismatch".to_owned(),
                ));
            };
            let id = result?;
            let _lease = RemoteLease {
                remote: remote.clone(),
                close: host::Request::CancelGeneration { generation: id },
            };
            let mut cancellation_sent = false;
            loop {
                if control.is_cancelled() && !cancellation_sent {
                    let host::Response::CancellationRequested(result) = remote
                        .request(host::Request::CancelGeneration { generation: id })
                        .await?
                    else {
                        return Err(PluginTuiHostError::Internal(
                            "cancellation response mismatch".to_owned(),
                        ));
                    };
                    result?;
                    cancellation_sent = true;
                }
                let host::Response::GenerationStatus(status) = remote
                    .request(host::Request::PollGeneration { generation: id })
                    .await?
                else {
                    return Err(PluginTuiHostError::Internal(
                        "generation observation mismatch".to_owned(),
                    ));
                };
                let status = *status?;
                if let Some(session) = status.session_id {
                    control.set_session_id(session);
                }
                if let Some(result) = status.result {
                    return result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
        })
    }
    fn workflow_scheduling_page(
        &self,
        request: bcode_workflow::WorkflowSchedulingPageRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        bcode_workflow::WorkflowSchedulingPage<
                            bcode_workflow_view_models::WorkflowSchedulingView,
                        >,
                        PluginTuiHostError,
                    >,
                > + Send,
        >,
    > {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowSchedulingPage { request })
                .await?
            {
                host::Response::WorkflowSchedulingPage(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn validate_judgement_setup(
        &self,
        selection: bcode_model::judgement::SetupSelection,
    ) -> PluginJudgementValidationFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ValidateJudgementSetup { selection })
                .await?
            {
                host::Response::ValidateJudgementSetup(result) => result,
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn judgement_setup(&self) -> PluginJudgementSetupFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote.request(host::Request::JudgementSetup {}).await? {
                host::Response::JudgementSetup(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn usage_report(&self, query: bcode_usage_models::UsageQuery) -> PluginUsageReportFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote.request(host::Request::UsageReport { query }).await? {
                host::Response::UsageReport(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn collect_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> PluginUsageCollectFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::CollectUsage { session_id, query })
                .await?
            {
                host::Response::CollectUsage(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_delegation_preflight(
        &self,
        plugin_id: String,
    ) -> PluginWorkflowDelegationPreflightFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowDelegationPreflight { plugin_id })
                .await?
            {
                host::Response::WorkflowDelegationPreflight(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn start_workflow(&self, request: PluginWorkflowStartRequest) -> PluginWorkflowStartFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::StartWorkflow { request })
                .await?
            {
                host::Response::StartWorkflow(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn associated_workflow(&self, lookup: PluginWorkflowLookup) -> PluginWorkflowLookupFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::AssociatedWorkflow { lookup })
                .await?
            {
                host::Response::AssociatedWorkflow(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn inspect_associated_workflow(
        &self,
        lookup: PluginWorkflowLookup,
        limit: usize,
    ) -> PluginWorkflowInspectionFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::InspectAssociatedWorkflow { lookup, limit })
                .await?
            {
                host::Response::InspectAssociatedWorkflow(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn control_associated_workflow(
        &self,
        lookup: PluginWorkflowLookup,
        action: PluginWorkflowControlAction,
    ) -> PluginWorkflowControlFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ControlAssociatedWorkflow { lookup, action })
                .await?
            {
                host::Response::ControlAssociatedWorkflow(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_authoring_catalog(&self) -> PluginWorkflowAuthoringCatalogFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowAuthoringCatalog {})
                .await?
            {
                host::Response::WorkflowAuthoringCatalog(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_launch_catalog(
        &self,
        request: bcode_workflow::WorkflowLaunchCatalogRequest,
    ) -> PluginWorkflowLaunchCatalogFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowLaunchCatalog { request })
                .await?
            {
                host::Response::WorkflowLaunchCatalog(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_launch_detail(
        &self,
        request: bcode_workflow::WorkflowLaunchDetailRequest,
    ) -> PluginWorkflowLaunchDetailFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowLaunchDetail { request })
                .await?
            {
                host::Response::WorkflowLaunchDetail(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn prepare_fresh_session(&self, existing: Option<SessionId>) -> PluginCreateSessionFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::PrepareFreshSession { existing })
                .await?
            {
                host::Response::PrepareFreshSession(result) => result,
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn session_working_document(
        &self,
        request: bcode_session_models::SessionWorkingDocumentRequest,
    ) -> PluginWorkingDocumentFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::SessionWorkingDocument { request })
                .await?
            {
                host::Response::SessionWorkingDocument(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn generate_structured_output(
        &self,
        request: PluginStructuredGenerationRequest,
    ) -> PluginStructuredGenerationFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::GenerateStructuredOutput { request })
                .await?
            {
                host::Response::GenerateStructuredOutput(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn accept_generated_workflow_candidate(
        &self,
        candidate: PluginWorkflowGeneratedCandidate,
    ) -> PluginWorkflowGeneratedCandidateAcceptanceFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::AcceptGeneratedWorkflowCandidate { candidate })
                .await?
            {
                host::Response::AcceptGeneratedWorkflowCandidate(result) => {
                    result.map(|value| *value)
                }
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn instantiate_workflow_template(
        &self,
        request: PluginWorkflowTemplateInstantiationRequest,
    ) -> PluginWorkflowTemplateInstantiationFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::InstantiateWorkflowTemplate { request })
                .await?
            {
                host::Response::InstantiateWorkflowTemplate(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_authoring_draft(
        &self,
        workflow_id: String,
        draft_id: String,
    ) -> PluginWorkflowAuthoringDraftFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowAuthoringDraft {
                    workflow_id,
                    draft_id,
                })
                .await?
            {
                host::Response::WorkflowAuthoringDraft(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn fork_workflow_authoring_revision(
        &self,
        workflow_id: String,
        revision: u64,
        draft_id: String,
        producer: bcode_workflow::WorkflowProducerProvenance,
    ) -> PluginWorkflowAuthoringForkFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ForkWorkflowAuthoringRevision {
                    workflow_id,
                    revision,
                    draft_id,
                    producer,
                })
                .await?
            {
                host::Response::ForkWorkflowAuthoringRevision(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn workflow_authoring_revision(
        &self,
        workflow_id: String,
        revision: u64,
    ) -> PluginWorkflowAuthoringRevisionFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::WorkflowAuthoringRevision {
                    workflow_id,
                    revision,
                })
                .await?
            {
                host::Response::WorkflowAuthoringRevision(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn apply_workflow_authoring_edits(
        &self,
        workflow_id: String,
        draft_id: String,
        batch: bcode_workflow::WorkflowAuthoringEditBatch,
        producer: bcode_workflow::WorkflowProducerProvenance,
    ) -> PluginWorkflowAuthoringEditFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ApplyWorkflowAuthoringEdits {
                    workflow_id,
                    draft_id,
                    batch,
                    producer,
                })
                .await?
            {
                host::Response::ApplyWorkflowAuthoringEdits(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn validate_workflow_authoring(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
    ) -> PluginWorkflowAuthoringValidationFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ValidateWorkflowAuthoring { document })
                .await?
            {
                host::Response::ValidateWorkflowAuthoring(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn apply_workflow_source(
        &self,
        source_format: bcode_workflow::WorkflowSourceFormat,
        source: String,
        draft_id: String,
    ) -> PluginWorkflowAuthoringApplyFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::ApplyWorkflowSource {
                    source_format,
                    source,
                    draft_id,
                })
                .await?
            {
                host::Response::ApplyWorkflowSource(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn preview_workflow_authoring(
        &self,
        document: bcode_workflow::WorkflowAuthoringDocument,
        configuration: Option<serde_json::Value>,
    ) -> PluginWorkflowAuthoringPreviewFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::PreviewWorkflowAuthoring {
                    document,
                    configuration,
                })
                .await?
            {
                host::Response::PreviewWorkflowAuthoring(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn publish_workflow_authoring_draft(
        &self,
        workflow_id: String,
        draft_id: String,
        expected_generation: u64,
        activate: bool,
    ) -> PluginWorkflowAuthoringPublishFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::PublishWorkflowAuthoringDraft {
                    workflow_id,
                    draft_id,
                    expected_generation,
                    activate,
                })
                .await?
            {
                host::Response::PublishWorkflowAuthoringDraft(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn start_authored_workflow_revision(
        &self,
        workflow_id: String,
        revision: u64,
        parent_session_id: SessionId,
        workspace_snapshot: Option<String>,
        configuration: Option<serde_json::Value>,
    ) -> PluginWorkflowAuthoringStartFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::StartAuthoredWorkflowRevision {
                    workflow_id,
                    revision,
                    parent_session_id,
                    workspace_snapshot,
                    configuration,
                })
                .await?
            {
                host::Response::StartAuthoredWorkflowRevision(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn start_workflow_package_export(
        &self,
        request: PluginWorkflowPackageExportStartRequest,
    ) -> PluginWorkflowAuthoringStartFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::StartWorkflowPackageExport { request })
                .await?
            {
                host::Response::StartWorkflowPackageExport(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn start_workflow_template(
        &self,
        request: PluginWorkflowTemplateStartRequest,
    ) -> PluginWorkflowAuthoringStartFuture {
        let remote = self.product_host.clone();
        Box::pin(async move {
            let remote = remote.ok_or_else(|| {
                PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
            })?;
            match remote
                .request(host::Request::StartWorkflowTemplate { request })
                .await?
            {
                host::Response::StartWorkflowTemplate(result) => result.map(|value| *value),
                _ => Err(PluginTuiHostError::InvalidRequest(
                    "frontend callback response mismatch".to_owned(),
                )),
            }
        })
    }
    fn spawn(&self, task: PluginTask) {
        let redraw_sender = self.redraw_sender.clone();
        let task = Box::pin(async move {
            task.await;
            let _ = redraw_sender.try_send(());
        });
        if let Some(tasks) = &self.author_tasks {
            tasks.spawn(&self.handle, task);
        } else {
            drop(self.handle.spawn(task));
        }
    }

    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) {
        let redraw_sender = self.redraw_sender.clone();
        if let Some(tasks) = &self.author_tasks {
            tasks.spawn_blocking(
                &self.handle,
                Box::new(move || {
                    task();
                    let _ = redraw_sender.try_send(());
                }),
            );
        } else {
            drop(self.handle.spawn_blocking(move || {
                task();
                let _ = redraw_sender.try_send(());
            }));
        }
    }

    fn request_redraw(&self) {
        let _ = self.redraw_sender.try_send(());
        if let Some(remote) = &self.product_host {
            let _ = remote.synchronous(&host::Request::Redraw {});
        }
    }

    fn copy_text(&self, text: String) -> Result<(), PluginTuiHostError> {
        let remote = self.product_host.as_ref().ok_or_else(|| {
            PluginTuiHostError::Unsupported("frontend host port unavailable".to_owned())
        })?;
        match remote.synchronous(&host::Request::CopyText { text })? {
            host::Response::CopyText(result) => result,
            _ => Err(PluginTuiHostError::Internal(
                "clipboard response mismatch".to_owned(),
            )),
        }
    }

    fn keymap_action(&self, scope: &str, stroke: KeyStroke) -> Option<String> {
        self.text_input.as_ref()?.action(scope, stroke)
    }

    fn keymap_is_overridden(&self, scope: &str, stroke: KeyStroke) -> bool {
        self.text_input
            .as_ref()
            .is_some_and(|resolver| resolver.is_overridden(scope, stroke))
    }

    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.text_input
            .as_ref()
            .map_or_else(Vec::new, |resolver| resolver.keys(scope, action))
    }

    fn text_edit_command(&self, stroke: KeyStroke) -> Option<TextEditCommand> {
        self.text_input.as_ref()?.edit_command(stroke)
    }

    fn text_selection_motion(&self, stroke: KeyStroke) -> Option<TextMotion> {
        self.text_input.as_ref()?.selection_motion(stroke)
    }

    fn text_submit(&self, stroke: KeyStroke) -> bool {
        self.text_input
            .as_ref()
            .is_some_and(|resolver| resolver.submits(stroke))
    }
}

#[cfg(test)]
mod presentation_configuration_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Adapter(Arc<AtomicUsize>);
    impl PluginTuiVisualAdapter for Adapter {
        fn supports(&self, _kind: &str) -> bool {
            true
        }
        fn rows(
            &self,
            _kind: &str,
            _payload: &serde_json::Value,
            _context: &PluginTuiVisualRenderContext,
        ) -> Vec<Line> {
            Vec::new()
        }
        fn configure(
            &self,
            _configuration: &PluginTuiPresentationConfiguration,
        ) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn defaults_and_compatibility_are_validated_before_adapter_dispatch() {
        let configuration = PluginTuiPresentationConfiguration::default();
        assert!(configuration.validate().is_ok());
        assert!(
            serde_json::from_value::<PluginTuiPresentationConfiguration>(
                serde_json::json!({"version": 1, "config": {}, "future": true})
            )
            .is_err()
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let mut registry = PluginTuiRegistry::default();
        registry.register_visual_adapter(["test"], Box::new(Adapter(Arc::clone(&calls))));
        registry.configure(&configuration).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for configuration in [
            PluginTuiPresentationConfiguration {
                version: 2,
                config: serde_json::json!({}),
            },
            PluginTuiPresentationConfiguration {
                version: 1,
                config: serde_json::Value::Null,
            },
            PluginTuiPresentationConfiguration {
                version: 1,
                config: serde_json::json!({"text": "x".repeat(65536)}),
            },
        ] {
            assert!(registry.configure(&configuration).is_err());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod workflow_package_tests {
    use super::*;

    #[test]
    fn portable_package_export_start_round_trips() {
        let request = PluginWorkflowPackageExportStartRequest {
            package_export: bcode_workflow::WorkflowPackageExportIdentity {
                package_id: "example/package".to_string(),
                export: "main".to_string(),
                package_lock_digest_sha256: Some("a".repeat(64)),
            },
            run_id: Some("run-1".to_string()),
            parent_session_id: SessionId::new(),
            workspace_snapshot: Some("workspace".to_string()),
            parent_session_generation: Some(1),
            configuration: Some(serde_json::json!({"mode": "safe"})),
            input: Some(serde_json::json!({"subject": "change"})),
        };
        let encoded = serde_json::to_vec(&request).expect("encode request");
        let decoded: PluginWorkflowPackageExportStartRequest =
            serde_json::from_slice(&encoded).expect("decode request");
        assert_eq!(decoded, request);
    }
}
