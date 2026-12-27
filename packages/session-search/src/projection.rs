//! Projection of finalized canonical session events into bounded search records.

use crate::{
    CURRENT_NORMALIZATION_VERSION, CURRENT_SEARCH_POLICY_VERSION, CURRENT_SEARCH_RECORD_VERSION,
    ContractValidationError, DEFAULT_MAX_TEXT_BYTES_PER_RECORD, SearchContentKind, SearchField,
    SearchMessageRole, SessionSearchFilters, SessionSearchLocator, SessionSearchRecord,
};
use bcode_harness_models::HarnessObservationKind;
use bcode_session_models::{
    CURRENT_SESSION_EVENT_SCHEMA_VERSION, ReasoningActivity, SessionEvent, SessionEventKind,
    ToolInvocationLifecycleStage, ToolInvocationResult,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

const SHELL_RUN_TOOL_NAME: &str = "shell.run";
const SHELL_RUN_SCHEMA: &str = "bcode.shell.run";
const SHELL_RUN_SCHEMA_VERSION: u32 = 1;

/// Whether one sensitive content category is copied into derived search state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionContentPolicy {
    /// Do not copy this content category.
    Exclude,
    /// Copy this content category subject to projection bounds.
    Include,
}

impl ProjectionContentPolicy {
    const fn enabled(self) -> bool {
        matches!(self, Self::Include)
    }
}

/// Policy controlling which sensitive finalized content is copied into derived search records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchProjectionPolicy {
    /// Maximum UTF-8 bytes retained in one projected text record.
    pub max_text_bytes_per_record: usize,
    /// Copy finalized canonical milestone metadata into derived search state.
    pub milestones: ProjectionContentPolicy,
    /// Copy finalized assistant reasoning into derived search state.
    pub reasoning: ProjectionContentPolicy,
    /// Copy shell command text into derived search state.
    pub shell_commands: ProjectionContentPolicy,
    /// Copy finalized bounded shell output into derived search state.
    pub shell_output: ProjectionContentPolicy,
    /// Copy tool argument payloads into derived search state.
    pub tool_arguments: ProjectionContentPolicy,
    /// Copy successful generic tool output into derived search state.
    pub tool_output: ProjectionContentPolicy,
    /// Copy permission request/decision summaries into derived search state.
    pub permissions: ProjectionContentPolicy,
    /// Copy runtime-work labels, progress, and terminal diagnostics into derived search state.
    pub runtime_diagnostics: ProjectionContentPolicy,
    /// Copy allowlisted trace summaries without trace blobs or storage paths.
    pub trace_metadata: ProjectionContentPolicy,
    /// Copy allowlisted tool artifact identity/schema metadata without opaque metadata or URIs.
    ///
    /// This record is independent of the output of the same result: shell output, tool output and
    /// error text follow their own policies whether this metadata is included or not.
    pub artifact_metadata: ProjectionContentPolicy,
}

/// Revision of the records that ingestion derives with [`project_event`].
///
/// It is part of the identity of indexed sessions, so that an index that can lack records is
/// ingested again, one session at a time.
///
/// * Revision 1 kept only the metadata of a tool result with an artifact, and marked events as
///   indexed although their text did not fit the batch. Any content can be missing from it.
/// * Revision 2 projects the output next to the metadata, and ingestion indexes every event.
/// * Revision 3 records the role of messages and the status of tool results.
pub const PROJECTION_REVISION: u16 = 3;

/// The values of the attribute `tool_status`.
pub const TOOL_STATUSES: [&str; 3] = ["completed", "failed", "cancelled"];

/// Whether one record of this content can have all the facts that `filters` compare.
///
/// The host adds the working directory and the import source to every record, so those filters, and
/// the ones for sessions and time, can pass on any content.
#[must_use]
pub fn content_can_pass(kind: SearchContentKind, filters: &SessionSearchFilters) -> bool {
    use SearchContentKind::{
        Permission, ShellCommand, ShellOutput, ToolArguments, ToolError, ToolOutput, TraceMetadata,
    };

    let role = filters.roles.is_empty() || filters.roles.iter().any(|r| r.content_kind() == kind);
    let named_tool = match kind {
        _ if filters.tool_names.is_empty() => true,
        ShellCommand | ShellOutput => filters.tool_names.contains(SHELL_RUN_TOOL_NAME),
        ToolArguments => filters.tool_names.iter().any(|n| n != SHELL_RUN_TOOL_NAME),
        Permission | TraceMetadata => true,
        _ => false,
    };
    let has_status = |values: &[&str]| values.iter().any(|v| filters.tool_statuses.contains(*v));
    let status = match kind {
        _ if filters.tool_statuses.is_empty() => true,
        ShellOutput => has_status(&TOOL_STATUSES),
        ToolOutput => has_status(&["completed"]),
        ToolError => has_status(&["failed", "cancelled"]),
        _ => false,
    };
    // Trace summaries name either a tool, or a model with its provider and agent.
    let model = [&filters.providers, &filters.models, &filters.agents]
        .iter()
        .all(|values| values.is_empty())
        || (kind == TraceMetadata && filters.tool_names.is_empty());
    filters.inspection_categories.is_empty() && role && named_tool && status && model
}

/// Why no record of the `searched` content can pass `filters`, or `None` when one can.
#[must_use]
pub fn unanswerable_filters(
    filters: &SessionSearchFilters,
    searched: &BTreeSet<SearchContentKind>,
) -> Option<String> {
    if searched.iter().any(|kind| content_can_pass(*kind, filters)) {
        return None;
    }
    if !filters.inspection_categories.is_empty() {
        return Some(
            "search does not index inspection categories; inspect the session instead".to_owned(),
        );
    }
    let passing = SearchContentKind::ALL
        .into_iter()
        .filter(|kind| content_can_pass(*kind, filters))
        .collect::<Vec<_>>();
    if passing.is_empty() {
        return Some("no record has all the facts that these filters ask for".to_owned());
    }
    let names = passing.iter().map(|kind| kind.plain_name());
    let hint = if passing.iter().all(|kind| kind.is_large_output()) {
        "; use a deep search"
    } else {
        ""
    };
    Some(format!(
        "only {} can pass these filters, which this search does not cover{hint}",
        names.collect::<Vec<_>>().join(", ")
    ))
}

impl SearchProjectionPolicy {
    /// Build the host projection policy for one provider's advertised content coverage.
    ///
    /// Finalized transcript categories remain structurally projected by [`project_event`]. This
    /// method maps only independently gated sensitive categories; a provider cannot receive a
    /// gated category that it did not advertise.
    #[must_use]
    pub fn for_content_kinds(content_kinds: &BTreeSet<SearchContentKind>) -> Self {
        let enabled = |kind| {
            if content_kinds.contains(&kind) {
                ProjectionContentPolicy::Include
            } else {
                ProjectionContentPolicy::Exclude
            }
        };
        Self {
            milestones: enabled(SearchContentKind::Milestone),
            reasoning: enabled(SearchContentKind::AssistantReasoning),
            shell_commands: enabled(SearchContentKind::ShellCommand),
            shell_output: enabled(SearchContentKind::ShellOutput),
            tool_arguments: enabled(SearchContentKind::ToolArguments),
            tool_output: enabled(SearchContentKind::ToolOutput),
            permissions: enabled(SearchContentKind::Permission),
            runtime_diagnostics: enabled(SearchContentKind::RuntimeDiagnostic),
            trace_metadata: enabled(SearchContentKind::TraceMetadata),
            artifact_metadata: enabled(SearchContentKind::ArtifactMetadata),
            ..Self::default()
        }
    }
}

impl Default for SearchProjectionPolicy {
    fn default() -> Self {
        Self {
            max_text_bytes_per_record: DEFAULT_MAX_TEXT_BYTES_PER_RECORD,
            milestones: ProjectionContentPolicy::Include,
            reasoning: ProjectionContentPolicy::Exclude,
            shell_commands: ProjectionContentPolicy::Include,
            shell_output: ProjectionContentPolicy::Exclude,
            tool_arguments: ProjectionContentPolicy::Exclude,
            tool_output: ProjectionContentPolicy::Exclude,
            permissions: ProjectionContentPolicy::Exclude,
            runtime_diagnostics: ProjectionContentPolicy::Exclude,
            trace_metadata: ProjectionContentPolicy::Exclude,
            artifact_metadata: ProjectionContentPolicy::Exclude,
        }
    }
}

/// Why a finalized event did not produce a search record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionExclusion {
    /// The event contains transient or incremental content rather than a finalized semantic fact.
    NonFinalContent,
    /// The event contains no approved searchable text in the current projection version.
    NoSearchableContent,
    /// The relevant sensitive content category is disabled by policy.
    DisabledByPolicy,
    /// The approved text is empty after normalization.
    EmptyAfterNormalization,
}

/// Projection disposition assigned explicitly to every persisted event variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedEventClassification {
    /// The event has approved finalized text projected by default.
    Searchable,
    /// The event has finalized text that is projected only when its policy gate is enabled.
    PolicyControlled,
    /// The event is an incremental compatibility shape and is never independently indexed.
    NonFinal,
    /// The event is durable metadata but has no text record in the current policy version.
    MetadataOnly,
    /// The event owns opaque, renderer, native-harness, or inert content intentionally excluded
    /// from search.
    Excluded,
}

/// Classify every persisted event variant for the current projection policy version.
///
/// This exhaustive match intentionally has no wildcard so adding a persisted event variant requires
/// an explicit search projection decision.
///
/// The classification does not consider policy or record validity: [`project_event`] may still
/// exclude a `Searchable` event, such as a failed shell result while shell output is disabled or an
/// external record that fails validation.
#[must_use]
// One arm per persisted event variant, so the match grows with the event set.
#[allow(clippy::unnested_or_patterns, clippy::too_many_lines)]
pub const fn classify_persisted_event(kind: &SessionEventKind) -> PersistedEventClassification {
    match kind {
        SessionEventKind::ExternalObservationRecorded { observation, .. } => {
            classify_external_observation(&observation.kind)
        }
        SessionEventKind::AutomaticTitleUpdated { .. }
        | SessionEventKind::SessionCreated { name: Some(_), .. }
        | SessionEventKind::SubmissionAccepted { .. }
        | SessionEventKind::UserMessage { .. }
        | SessionEventKind::AssistantMessage { .. }
        | SessionEventKind::SystemMessage { .. }
        | SessionEventKind::ContextCompacted { .. }
        | SessionEventKind::SessionRenamed { name: Some(_) }
        | SessionEventKind::AssistantResponseSegment { .. }
        | SessionEventKind::PositionedAssistantResponseSegment { .. } => {
            PersistedEventClassification::Searchable
        }
        SessionEventKind::MilestonePublished { .. }
        | SessionEventKind::ToolCallRequested { .. }
        | SessionEventKind::PositionedToolCallRequested { .. }
        | SessionEventKind::PermissionRequested { .. }
        | SessionEventKind::PermissionResolved { .. }
        | SessionEventKind::RuntimeWorkStarted { .. }
        | SessionEventKind::RuntimeWorkFinished { .. }
        | SessionEventKind::RuntimeWorkProgress { .. }
        | SessionEventKind::TraceEvent { .. }
        | SessionEventKind::AssistantReasoningMessage { .. }
        | SessionEventKind::AssistantReasoningActivity { .. }
        | SessionEventKind::PositionedAssistantReasoningActivity { .. } => {
            PersistedEventClassification::PolicyControlled
        }
        SessionEventKind::ToolInvocationResultRecorded { record } => classify_tool_result(record),
        SessionEventKind::ExternalSubmissionAccepted { .. }
        | SessionEventKind::ToolInvocationLifecycle {
            event:
                bcode_session_models::ToolInvocationLifecycleEvent {
                    stage:
                        ToolInvocationLifecycleStage::Failed | ToolInvocationLifecycleStage::Cancelled,
                    message: Some(_),
                    ..
                },
        } => PersistedEventClassification::Searchable,
        SessionEventKind::AssistantDelta { .. }
        | SessionEventKind::AssistantReasoningDelta { .. } => {
            PersistedEventClassification::NonFinal
        }
        SessionEventKind::ExternalHarnessOperation { .. }
        | SessionEventKind::ExternalBackendBound { .. }
        | SessionEventKind::ExternalDeliveryObserved { .. }
        | SessionEventKind::ExternalInteractionResponded { .. }
        | SessionEventKind::MilestoneEvaluationRequested { .. }
        | SessionEventKind::MilestonePublicationRequested { .. }
        | SessionEventKind::MilestoneEvaluationCompleted { .. }
        | SessionEventKind::SubmissionActivated { .. }
        | SessionEventKind::SubmissionContextObserved { .. }
        | SessionEventKind::SubmissionCancelled { .. }
        | SessionEventKind::SubmissionRecoveryAuthorized { .. }
        | SessionEventKind::SubmissionPendingCancelled { .. }
        | SessionEventKind::SessionCreated { name: None, .. }
        | SessionEventKind::ClientAttached { .. }
        | SessionEventKind::ClientDetached { .. }
        | SessionEventKind::ModelChanged { .. }
        | SessionEventKind::AgentChanged { .. }
        | SessionEventKind::ModelTurnStarted { .. }
        | SessionEventKind::ModelTurnFinished { .. }
        | SessionEventKind::ModelUsage { .. }
        | SessionEventKind::SessionRenamed { name: None }
        | SessionEventKind::SkillInvoked { .. }
        | SessionEventKind::SkillSuggested { .. }
        | SessionEventKind::SkillActivated { .. }
        | SessionEventKind::SkillDeactivated { .. }
        | SessionEventKind::SkillContextLoaded { .. }
        | SessionEventKind::SkillInvocationFailed { .. }
        | SessionEventKind::RuntimeWorkCancelRequested { .. }
        | SessionEventKind::ModelTurnCancelRequested { .. }
        | SessionEventKind::ModelFeatureFidelityNegotiated { .. }
        | SessionEventKind::WorkingDirectoryChanged { .. }
        | SessionEventKind::SessionImported { .. }
        | SessionEventKind::SessionDerived { .. }
        | SessionEventKind::RalphLifecycle { .. }
        | SessionEventKind::ReasoningChanged { .. }
        | SessionEventKind::ToolExchangeRequested { .. }
        | SessionEventKind::ToolExchangeResolved { .. }
        | SessionEventKind::DurableInteractionCommitted { .. }
        | SessionEventKind::TurnContinuationCommitted { .. }
        | SessionEventKind::ProviderContextCompacted { .. }
        | SessionEventKind::RequestContextObserved { .. }
        | SessionEventKind::PluginStatusNote { .. }
        | SessionEventKind::ToolInvocationLifecycle { .. }
        | SessionEventKind::ExecutionSessionCreated { .. }
        | SessionEventKind::ChildSessionCreated { .. }
        | SessionEventKind::SessionChildLinked { .. }
        | SessionEventKind::SessionChildPublished { .. }
        | SessionEventKind::SessionChildrenReconciled { .. }
        | SessionEventKind::PageResourcesResolved { .. }
        | SessionEventKind::DelegationQueueChanged { .. }
        | SessionEventKind::OutcomeLedgerChanged { .. }
        | SessionEventKind::WorkSubmissionChanged { .. }
        | SessionEventKind::TurnRoundChanged { .. } => PersistedEventClassification::MetadataOnly,
        SessionEventKind::InertHistory { .. }
        | SessionEventKind::ToolContribution { .. }
        | SessionEventKind::ToolContributionPlaced { .. } => PersistedEventClassification::Excluded,
    }
}

/// Native activity is not a Bcode tool exchange. Interactive prompts and vendor
/// detail have no approved search category and must not leak via generic JSON.
const fn classify_external_observation(
    kind: &HarnessObservationKind,
) -> PersistedEventClassification {
    match kind {
        HarnessObservationKind::Result { .. } => PersistedEventClassification::Searchable,
        HarnessObservationKind::Text { .. } => PersistedEventClassification::NonFinal,
        HarnessObservationKind::Execution { .. }
        | HarnessObservationKind::Reasoning { .. }
        | HarnessObservationKind::ToolResult { .. }
        | HarnessObservationKind::Usage { .. }
        | HarnessObservationKind::SubmissionAccepted { .. }
        | HarnessObservationKind::SubmissionConsumed { .. }
        | HarnessObservationKind::SubmissionResultObserved { .. }
        | HarnessObservationKind::BindingConfirmed { .. }
        | HarnessObservationKind::Tool { .. }
        | HarnessObservationKind::Subagent { .. }
        | HarnessObservationKind::Interaction { .. }
        | HarnessObservationKind::InteractionWithdrawn { .. }
        | HarnessObservationKind::Status { .. }
        | HarnessObservationKind::Diagnostic { .. }
        | HarnessObservationKind::NativeTurnTerminal { .. }
        | HarnessObservationKind::Settlement { .. }
        | HarnessObservationKind::Vendor { .. } => PersistedEventClassification::Excluded,
    }
}

/// Errors are ordinary searchable diagnostics; successful payloads require content policy.
const fn classify_tool_result(
    record: &bcode_session_models::ToolInvocationResultRecord,
) -> PersistedEventClassification {
    if record.is_error {
        return PersistedEventClassification::Searchable;
    }
    match &record.result {
        None
        | Some(
            ToolInvocationResult::Artifact { .. }
            | ToolInvocationResult::Text { .. }
            | ToolInvocationResult::Json { .. },
        ) => PersistedEventClassification::PolicyControlled,
    }
}

/// Result of classifying and projecting one finalized canonical event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventProjection {
    /// The event produced one or more bounded derived records.
    Records(Vec<SessionSearchRecord>),
    /// The event was intentionally excluded.
    Excluded(ProjectionExclusion),
}

/// Result of bounded terminal-text normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedTerminalText {
    /// Sanitized UTF-8 text retained for indexing.
    pub text: String,
    /// Source bytes inspected by the normalizer.
    pub source_bytes_consumed: usize,
    /// UTF-8 length of `text`.
    pub normalized_bytes: usize,
    /// Whether source bytes were omitted because the source inspection bound was reached.
    pub source_truncated: bool,
    /// Whether malformed UTF-8, including a character split by the inspection bound, was
    /// encountered; it is replaced with U+FFFD where the output bound allows.
    pub invalid_utf8_replaced: bool,
}

/// Normalize terminal-like bytes into a bounded deterministic sanitized transcript.
///
/// The source inspection and retained output are both bounded by `maximum_bytes`. ANSI CSI and OSC
/// controls are removed, CRLF and standalone carriage returns become line feeds, backspaces remove
/// preceding retained characters on the same line, tabs and line feeds are preserved, and other
/// controls are removed. Adjacent identical non-empty lines are then collapsed into one, and
/// leading empty lines are dropped. Malformed UTF-8 is replaced with U+FFFD. This is a sanitized
/// stream transcript, not a terminal-screen emulator.
#[must_use]
pub fn normalize_terminal_bytes(source: &[u8], maximum_bytes: usize) -> NormalizedTerminalText {
    let source_limit = source.len().min(maximum_bytes);
    let mut normalized = String::with_capacity(source_limit);
    let mut index = 0;
    let mut invalid_utf8_replaced = false;

    while index < source_limit {
        match source[index] {
            0x1b => consume_escape_bytes(source, &mut index, source_limit),
            b'\r' => {
                index += 1;
                if index < source_limit && source[index] == b'\n' {
                    index += 1;
                }
                push_bounded(&mut normalized, '\n', maximum_bytes);
            }
            b'\n' | b'\t' => {
                push_bounded(&mut normalized, char::from(source[index]), maximum_bytes);
                index += 1;
            }
            0x08 => {
                remove_previous_text_character(&mut normalized);
                index += 1;
            }
            byte if byte < 0x20 || byte == 0x7f => index += 1,
            b' '..=b'~' => {
                push_bounded(&mut normalized, char::from(source[index]), maximum_bytes);
                index += 1;
            }
            _ => {
                let remaining = &source[index..source_limit];
                match std::str::from_utf8(remaining) {
                    Ok(valid) => {
                        if let Some(character) = valid.chars().next() {
                            if !character.is_control() {
                                push_bounded(&mut normalized, character, maximum_bytes);
                            }
                            index += character.len_utf8();
                        } else {
                            index = source_limit;
                        }
                    }
                    Err(error) if error.valid_up_to() > 0 => {
                        let Ok(valid) = std::str::from_utf8(&remaining[..error.valid_up_to()])
                        else {
                            index += 1;
                            continue;
                        };
                        if let Some(character) = valid.chars().next() {
                            if !character.is_control() {
                                push_bounded(&mut normalized, character, maximum_bytes);
                            }
                            index += character.len_utf8();
                        } else {
                            index += error.error_len().unwrap_or(1).min(source_limit - index);
                        }
                    }
                    Err(error) => {
                        push_bounded(&mut normalized, '\u{fffd}', maximum_bytes);
                        invalid_utf8_replaced = true;
                        index += error.error_len().unwrap_or(1).min(source_limit - index);
                    }
                }
            }
        }
    }

    collapse_adjacent_duplicate_lines(&mut normalized, maximum_bytes);
    let normalized_bytes = normalized.len();
    NormalizedTerminalText {
        text: normalized,
        source_bytes_consumed: source_limit,
        normalized_bytes,
        source_truncated: source_limit < source.len(),
        invalid_utf8_replaced,
    }
}

/// Normalize terminal-like text into a deterministic sanitized transcript.
#[must_use]
pub fn normalize_terminal_text(source: &str) -> String {
    normalize_terminal_bytes(source.as_bytes(), source.len()).text
}

const fn validate_projection_request(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Result<(), ContractValidationError> {
    if policy.max_text_bytes_per_record == 0 {
        return Err(ContractValidationError::InvalidProjection(
            "maximum record text bytes must be greater than zero",
        ));
    }
    if event.schema_version > CURRENT_SESSION_EVENT_SCHEMA_VERSION {
        return Err(ContractValidationError::InvalidProjection(
            "future session event schema is unsupported",
        ));
    }
    Ok(())
}

const fn reasoning_activity(kind: &SessionEventKind) -> Option<&ReasoningActivity> {
    match kind {
        SessionEventKind::AssistantReasoningActivity { activity, .. }
        | SessionEventKind::PositionedAssistantReasoningActivity { activity, .. } => Some(activity),
        _ => None,
    }
}

/// Project one decoded canonical event according to an explicit bounded policy.
///
/// Records of messages carry the attribute `role` with [`SearchMessageRole::name`], and records of
/// tool results carry `tool_status` with one of [`TOOL_STATUSES`]. A tool request carries no status,
/// because its event comes before the result. [`content_can_pass`] knows which content carries what.
///
/// # Errors
///
/// Returns an error when the policy has a zero text limit or the event uses a future schema version
/// that this projection does not understand.
pub fn project_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Result<EventProjection, ContractValidationError> {
    validate_projection_request(event, policy)?;
    let _classification = classify_persisted_event(&event.kind);

    if let SessionEventKind::MilestonePublished { milestone } = &event.kind {
        return Ok(project_milestone(event, milestone, policy));
    }
    if let Some(projection) = project_transcript_event(event, policy) {
        return Ok(projection);
    }
    if let Some(projection) = project_sensitive_metadata_event(event, policy) {
        return Ok(projection);
    }
    if let Some(projection) = project_tool_event(event, policy) {
        return Ok(projection);
    }
    if let Some(activity) = reasoning_activity(&event.kind) {
        return Ok(if policy.reasoning.enabled() {
            project_reasoning_activity(event, activity, policy.max_text_bytes_per_record)
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        });
    }

    Ok(project_non_transcript_event(event, policy))
}

// Lists every non-transcript event variant explicitly, so the match grows with the event set.
#[allow(clippy::too_many_lines)]
fn project_non_transcript_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> EventProjection {
    match &event.kind {
        SessionEventKind::AssistantDelta { .. }
        | SessionEventKind::AssistantReasoningDelta { .. } => {
            EventProjection::Excluded(ProjectionExclusion::NonFinalContent)
        }
        SessionEventKind::AssistantReasoningMessage { text } if policy.reasoning.enabled() => {
            project_text(
                event,
                "assistant-reasoning",
                SearchContentKind::AssistantReasoning,
                SearchField::Text,
                text,
                BTreeMap::new(),
                policy.max_text_bytes_per_record,
            )
        }
        SessionEventKind::AssistantReasoningMessage { .. } => {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }
        // Journals retain config/namespace details and duplicate transcript content;
        // auth has no canonical variant. Metadata never receives a JSON fallback.
        SessionEventKind::ExternalHarnessOperation { .. }
        | SessionEventKind::ExternalBackendBound { .. }
        | SessionEventKind::ExternalDeliveryObserved { .. }
        | SessionEventKind::ExternalInteractionResponded { .. }
        | SessionEventKind::MilestoneEvaluationRequested { .. }
        | SessionEventKind::MilestonePublicationRequested { .. }
        | SessionEventKind::MilestoneEvaluationCompleted { .. }
        | SessionEventKind::SubmissionActivated { .. }
        | SessionEventKind::SubmissionContextObserved { .. }
        | SessionEventKind::SubmissionCancelled { .. }
        | SessionEventKind::SubmissionRecoveryAuthorized { .. }
        | SessionEventKind::SubmissionPendingCancelled { .. }
        | SessionEventKind::SessionCreated { name: None, .. }
        | SessionEventKind::SessionRenamed { name: None }
        | SessionEventKind::ClientAttached { .. }
        | SessionEventKind::ClientDetached { .. }
        | SessionEventKind::ModelChanged { .. }
        | SessionEventKind::AgentChanged { .. }
        | SessionEventKind::ModelTurnStarted { .. }
        | SessionEventKind::ModelTurnFinished { .. }
        | SessionEventKind::ModelUsage { .. }
        | SessionEventKind::SkillInvoked { .. }
        | SessionEventKind::SkillSuggested { .. }
        | SessionEventKind::SkillActivated { .. }
        | SessionEventKind::SkillDeactivated { .. }
        | SessionEventKind::SkillContextLoaded { .. }
        | SessionEventKind::SkillInvocationFailed { .. }
        | SessionEventKind::RuntimeWorkCancelRequested { .. }
        | SessionEventKind::ModelTurnCancelRequested { .. }
        | SessionEventKind::ModelFeatureFidelityNegotiated { .. }
        | SessionEventKind::WorkingDirectoryChanged { .. }
        | SessionEventKind::SessionImported { .. }
        | SessionEventKind::SessionDerived { .. }
        | SessionEventKind::RalphLifecycle { .. }
        | SessionEventKind::ReasoningChanged { .. }
        | SessionEventKind::ToolExchangeRequested { .. }
        | SessionEventKind::ToolExchangeResolved { .. }
        | SessionEventKind::DurableInteractionCommitted { .. }
        | SessionEventKind::TurnContinuationCommitted { .. }
        | SessionEventKind::ProviderContextCompacted { .. }
        | SessionEventKind::RequestContextObserved { .. }
        | SessionEventKind::PluginStatusNote { .. }
        | SessionEventKind::InertHistory { .. }
        | SessionEventKind::ToolInvocationLifecycle { .. }
        | SessionEventKind::ToolContribution { .. }
        | SessionEventKind::ToolContributionPlaced { .. }
        | SessionEventKind::ExecutionSessionCreated { .. }
        | SessionEventKind::ChildSessionCreated { .. }
        | SessionEventKind::SessionChildLinked { .. }
        | SessionEventKind::SessionChildPublished { .. }
        | SessionEventKind::SessionChildrenReconciled { .. }
        | SessionEventKind::PageResourcesResolved { .. }
        | SessionEventKind::DelegationQueueChanged { .. }
        | SessionEventKind::OutcomeLedgerChanged { .. }
        | SessionEventKind::WorkSubmissionChanged { .. }
        | SessionEventKind::TurnRoundChanged { .. } => {
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        }
        SessionEventKind::ExternalSubmissionAccepted { .. }
        | SessionEventKind::ExternalObservationRecorded { .. }
        | SessionEventKind::SessionCreated { name: Some(_), .. }
        | SessionEventKind::SessionRenamed { name: Some(_) }
        | SessionEventKind::SubmissionAccepted { .. }
        | SessionEventKind::UserMessage { .. }
        | SessionEventKind::AssistantMessage { .. }
        | SessionEventKind::SystemMessage { .. }
        | SessionEventKind::ContextCompacted { .. }
        | SessionEventKind::PermissionRequested { .. }
        | SessionEventKind::PermissionResolved { .. }
        | SessionEventKind::RuntimeWorkStarted { .. }
        | SessionEventKind::RuntimeWorkFinished { .. }
        | SessionEventKind::RuntimeWorkProgress { .. }
        | SessionEventKind::TraceEvent { .. }
        | SessionEventKind::ToolCallRequested { .. }
        | SessionEventKind::PositionedToolCallRequested { .. }
        | SessionEventKind::ToolInvocationResultRecorded { .. }
        | SessionEventKind::AssistantReasoningActivity { .. }
        | SessionEventKind::PositionedAssistantReasoningActivity { .. }
        | SessionEventKind::AssistantResponseSegment { .. }
        | SessionEventKind::PositionedAssistantResponseSegment { .. }
        | SessionEventKind::MilestonePublished { .. }
        | SessionEventKind::AutomaticTitleUpdated { .. } => {
            unreachable!("searchable event variants must be handled by their focused projector")
        }
    }
}

fn project_milestone(
    event: &SessionEvent,
    milestone: &bcode_session_models::SessionMilestone,
    policy: &SearchProjectionPolicy,
) -> EventProjection {
    if !policy.milestones.enabled() {
        return EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy);
    }
    let attributes = BTreeMap::from([
        ("evaluation_id".to_owned(), milestone.evaluation_id.clone()),
        (
            "source_start_sequence".to_owned(),
            milestone.source.start_sequence.to_string(),
        ),
        (
            "source_end_sequence".to_owned(),
            milestone.source.end_sequence.to_string(),
        ),
        (
            "source_anchor_sequence".to_owned(),
            milestone.source.anchor_sequence.to_string(),
        ),
    ]);
    let mut records = Vec::new();
    for (identity, field, text) in [
        ("milestone-header", SearchField::Title, &milestone.header),
        (
            "milestone-description",
            SearchField::Text,
            &milestone.description,
        ),
    ] {
        if let EventProjection::Records(mut projected) = project_text(
            event,
            identity,
            SearchContentKind::Milestone,
            field,
            text,
            attributes.clone(),
            policy.max_text_bytes_per_record,
        ) {
            records.append(&mut projected);
        }
    }
    if records.is_empty() {
        EventProjection::Excluded(ProjectionExclusion::EmptyAfterNormalization)
    } else {
        EventProjection::Records(records)
    }
}

#[allow(clippy::too_many_lines)]
fn project_sensitive_metadata_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Option<EventProjection> {
    match &event.kind {
        SessionEventKind::PermissionRequested {
            permission_id,
            tool_call_id,
            tool_name,
            policy_source,
            policy_reason,
            ..
        } => Some(if policy.permissions.enabled() {
            let mut text = format!("permission requested for {tool_name}");
            if let Some(reason) = policy_reason {
                text.push_str(": ");
                text.push_str(reason);
            }
            project_text(
                event,
                "permission-requested",
                SearchContentKind::Permission,
                SearchField::Text,
                &text,
                BTreeMap::from([
                    ("permission_id".to_owned(), permission_id.clone()),
                    ("invocation_id".to_owned(), tool_call_id.clone()),
                    ("tool_name".to_owned(), tool_name.clone()),
                    (
                        "policy_source".to_owned(),
                        policy_source.clone().unwrap_or_default(),
                    ),
                ]),
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::PermissionResolved {
            permission_id,
            approved,
        } => Some(if policy.permissions.enabled() {
            project_text(
                event,
                "permission-resolved",
                SearchContentKind::Permission,
                SearchField::Text,
                if *approved {
                    "permission approved"
                } else {
                    "permission denied"
                },
                BTreeMap::from([
                    ("permission_id".to_owned(), permission_id.clone()),
                    ("approved".to_owned(), approved.to_string()),
                ]),
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::RuntimeWorkStarted {
            work_id,
            kind,
            label,
            plugin_id,
            service_interface,
            operation,
            ..
        } => Some(if policy.runtime_diagnostics.enabled() {
            let mut attributes = BTreeMap::from([
                ("work_id".to_owned(), work_id.to_string()),
                ("work_kind".to_owned(), format!("{kind:?}").to_lowercase()),
            ]);
            insert_optional_attribute(&mut attributes, "plugin_id", plugin_id.as_ref());
            insert_optional_attribute(
                &mut attributes,
                "service_interface",
                service_interface.as_ref(),
            );
            insert_optional_attribute(&mut attributes, "operation", operation.as_ref());
            project_text(
                event,
                "runtime-work-started",
                SearchContentKind::RuntimeDiagnostic,
                SearchField::Text,
                label,
                attributes,
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::RuntimeWorkProgress {
            work_id,
            message,
            completed_units,
            total_units,
            ..
        } => Some(if policy.runtime_diagnostics.enabled() {
            let mut attributes = BTreeMap::from([("work_id".to_owned(), work_id.to_string())]);
            insert_optional_display_attribute(
                &mut attributes,
                "completed_units",
                completed_units.as_ref(),
            );
            insert_optional_display_attribute(&mut attributes, "total_units", total_units.as_ref());
            project_text(
                event,
                "runtime-work-progress",
                SearchContentKind::RuntimeDiagnostic,
                SearchField::Text,
                message,
                attributes,
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::RuntimeWorkFinished {
            work_id,
            status,
            message,
            ..
        } => Some(if policy.runtime_diagnostics.enabled() {
            let status_text = format!("{status:?}").to_lowercase();
            let text = message
                .as_ref()
                .map_or_else(|| format!("runtime work {status_text}"), Clone::clone);
            project_text(
                event,
                "runtime-work-finished",
                SearchContentKind::RuntimeDiagnostic,
                SearchField::Text,
                &text,
                BTreeMap::from([
                    ("work_id".to_owned(), work_id.to_string()),
                    ("status".to_owned(), status_text),
                ]),
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::TraceEvent { trace } => Some(if policy.trace_metadata.enabled() {
            project_trace_metadata(event, trace, policy.max_text_bytes_per_record)
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        }),
        SessionEventKind::ToolInvocationResultRecorded { record } => {
            let Some(ToolInvocationResult::Artifact { artifact }) = &record.result else {
                return None;
            };
            if !policy.artifact_metadata.enabled() {
                return None;
            }
            let mut records = Vec::new();
            append_projected_records(
                &mut records,
                project_artifact_metadata(
                    event,
                    &record.invocation_id,
                    artifact,
                    policy.max_text_bytes_per_record,
                ),
            );
            if let Some(output) = project_tool_event(event, policy) {
                append_projected_records(&mut records, output);
            }
            Some(if records.is_empty() {
                EventProjection::Excluded(ProjectionExclusion::EmptyAfterNormalization)
            } else {
                EventProjection::Records(records)
            })
        }
        _ => None,
    }
}

fn insert_optional_attribute(
    attributes: &mut BTreeMap<String, String>,
    key: &str,
    value: Option<&String>,
) {
    if let Some(value) = value {
        attributes.insert(key.to_owned(), value.clone());
    }
}

fn insert_optional_display_attribute<T: std::fmt::Display>(
    attributes: &mut BTreeMap<String, String>,
    key: &str,
    value: Option<&T>,
) {
    if let Some(value) = value {
        attributes.insert(key.to_owned(), value.to_string());
    }
}

#[allow(clippy::too_many_lines)]
fn project_trace_metadata(
    event: &SessionEvent,
    trace: &bcode_session_models::SessionTraceEvent,
    maximum_bytes: usize,
) -> EventProjection {
    use bcode_session_models::SessionTracePayload;

    let (summary, mut attributes) = match &trace.payload {
        SessionTracePayload::ModelRequestBuilt {
            provider,
            model,
            agent_id,
            ..
        } => (
            format!("model request built for {provider} {model}"),
            BTreeMap::from([
                ("provider".to_owned(), provider.clone()),
                ("model".to_owned(), model.clone()),
                ("agent".to_owned(), agent_id.clone()),
            ]),
        ),
        SessionTracePayload::ProviderRound {
            provider,
            stop_reason,
            error,
            ..
        } => (
            error
                .as_ref()
                .map_or_else(|| format!("provider round {provider}"), Clone::clone),
            BTreeMap::from([
                ("provider".to_owned(), provider.clone()),
                (
                    "stop_reason".to_owned(),
                    stop_reason.clone().unwrap_or_default(),
                ),
            ]),
        ),
        SessionTracePayload::ProviderEvent { event_type, detail }
            if event_type == bcode_session_models::REQUEST_CONTEXT_OBSERVATION_EVENT_TYPE =>
        {
            let valid = detail.as_deref().is_some_and(|detail| {
                bcode_session_models::RequestContextObservationReference::parse(event_type, detail)
                    .is_ok()
            });
            (
                if valid {
                    "request context observation"
                } else {
                    "invalid request context observation"
                }
                .to_owned(),
                BTreeMap::new(),
            )
        }
        SessionTracePayload::ProviderEvent { event_type, detail } => (
            detail.clone().unwrap_or_else(|| event_type.clone()),
            BTreeMap::from([("event_type".to_owned(), event_type.clone())]),
        ),
        SessionTracePayload::ToolInvocationStarted {
            tool_call_id,
            plugin_id,
            tool_name,
            ..
        } => (
            format!("tool invocation started: {tool_name}"),
            BTreeMap::from([
                ("invocation_id".to_owned(), tool_call_id.clone()),
                ("plugin_id".to_owned(), plugin_id.clone()),
                ("tool_name".to_owned(), tool_name.clone()),
            ]),
        ),
        SessionTracePayload::ToolPolicyEvaluated {
            tool_call_id,
            agent_id,
            decision,
            reason,
        } => (
            reason.clone().unwrap_or_else(|| decision.clone()),
            BTreeMap::from([
                ("invocation_id".to_owned(), tool_call_id.clone()),
                ("agent".to_owned(), agent_id.clone()),
                ("decision".to_owned(), decision.clone()),
            ]),
        ),
        SessionTracePayload::ToolPermissionWait {
            permission_id,
            tool_call_id,
            approved,
            ..
        } => (
            "tool permission wait".to_owned(),
            BTreeMap::from([
                ("permission_id".to_owned(), permission_id.clone()),
                ("invocation_id".to_owned(), tool_call_id.clone()),
                (
                    "approved".to_owned(),
                    approved.map_or_else(String::new, |value| value.to_string()),
                ),
            ]),
        ),
        SessionTracePayload::ToolInvocationFinished {
            tool_call_id,
            is_error,
            ..
        } => (
            if *is_error {
                "tool invocation failed"
            } else {
                "tool invocation finished"
            }
            .to_owned(),
            BTreeMap::from([
                ("invocation_id".to_owned(), tool_call_id.clone()),
                ("is_error".to_owned(), is_error.to_string()),
            ]),
        ),
        SessionTracePayload::ContextCompaction {
            reason,
            compacted,
            message,
            ..
        } => (
            message.clone().unwrap_or_else(|| reason.clone()),
            BTreeMap::from([("compacted".to_owned(), compacted.to_string())]),
        ),
        SessionTracePayload::ProviderStreamEvent(stream_event) => (
            format!("provider stream event: {stream_event:?}"),
            BTreeMap::new(),
        ),
    };
    attributes.insert("trace_phase".to_owned(), format!("{:?}", trace.phase));
    if let Some(turn_id) = &trace.turn_id {
        attributes.insert("turn_id".to_owned(), turn_id.clone());
    }
    project_text(
        event,
        "trace-metadata",
        SearchContentKind::TraceMetadata,
        SearchField::Text,
        &summary,
        attributes,
        maximum_bytes,
    )
}

fn project_artifact_metadata(
    event: &SessionEvent,
    invocation_id: &str,
    artifact: &bcode_session_models::ToolArtifact,
    maximum_bytes: usize,
) -> EventProjection {
    let summary = artifact.title.as_ref().map_or_else(
        || format!("tool artifact {}", artifact.schema),
        |title| format!("{title} ({})", artifact.schema),
    );
    let mut attributes = BTreeMap::from([
        ("invocation_id".to_owned(), invocation_id.to_owned()),
        ("artifact_id".to_owned(), artifact.artifact_id.clone()),
        (
            "producer_plugin_id".to_owned(),
            artifact.producer_plugin_id.clone(),
        ),
        ("artifact_schema".to_owned(), artifact.schema.clone()),
        (
            "artifact_schema_version".to_owned(),
            artifact.schema_version.to_string(),
        ),
        (
            "artifact_ref_count".to_owned(),
            artifact.refs.len().to_string(),
        ),
    ]);
    insert_optional_attribute(
        &mut attributes,
        "tool_call_id",
        artifact.tool_call_id.as_ref(),
    );
    project_text(
        event,
        "artifact-metadata",
        SearchContentKind::ArtifactMetadata,
        SearchField::Text,
        &summary,
        attributes,
        maximum_bytes,
    )
}

/// Project only approved transcript semantics, never raw protocol or journal payloads.
/// Result text is a finalized message, not an assertion of assignment settlement.
fn project_external_transcript_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Option<EventProjection> {
    let (record_kind, content_kind, text) = match &event.kind {
        SessionEventKind::ExternalSubmissionAccepted {
            version: 1,
            submission,
        } if submission.session_id == event.session_id.to_string()
            && submission.validate().is_ok() =>
        {
            (
                "external-user-message",
                SearchContentKind::UserMessage,
                &submission.text,
            )
        }
        SessionEventKind::ExternalObservationRecorded {
            version: 1,
            observation,
        } if observation.session_id == event.session_id.to_string()
            && observation.validate().is_ok() =>
        {
            match &observation.kind {
                HarnessObservationKind::Result { text } => (
                    "external-assistant-result",
                    SearchContentKind::AssistantMessage,
                    text,
                ),
                HarnessObservationKind::Text { .. } => {
                    return Some(EventProjection::Excluded(
                        ProjectionExclusion::NonFinalContent,
                    ));
                }
                HarnessObservationKind::Execution { .. }
                | HarnessObservationKind::Reasoning { .. }
                | HarnessObservationKind::ToolResult { .. }
                | HarnessObservationKind::Usage { .. }
                | HarnessObservationKind::SubmissionAccepted { .. }
                | HarnessObservationKind::SubmissionConsumed { .. }
                | HarnessObservationKind::SubmissionResultObserved { .. }
                | HarnessObservationKind::BindingConfirmed { .. }
                | HarnessObservationKind::Tool { .. }
                | HarnessObservationKind::Subagent { .. }
                | HarnessObservationKind::Interaction { .. }
                | HarnessObservationKind::InteractionWithdrawn { .. }
                | HarnessObservationKind::Status { .. }
                | HarnessObservationKind::Diagnostic { .. }
                | HarnessObservationKind::NativeTurnTerminal { .. }
                | HarnessObservationKind::Settlement { .. }
                | HarnessObservationKind::Vendor { .. } => {
                    return Some(EventProjection::Excluded(
                        ProjectionExclusion::NoSearchableContent,
                    ));
                }
            }
        }
        SessionEventKind::ExternalSubmissionAccepted { .. }
        | SessionEventKind::ExternalObservationRecorded { .. } => {
            return Some(EventProjection::Excluded(
                ProjectionExclusion::NoSearchableContent,
            ));
        }
        _ => return None,
    };
    Some(project_text(
        event,
        record_kind,
        content_kind,
        SearchField::Text,
        text,
        BTreeMap::from([("source".to_owned(), "external_harness".to_owned())]),
        policy.max_text_bytes_per_record,
    ))
}

fn project_transcript_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Option<EventProjection> {
    if let Some(projection) = project_external_transcript_event(event, policy) {
        return Some(projection);
    }
    let (record_kind, content_kind, field, text) = match &event.kind {
        SessionEventKind::AutomaticTitleUpdated {
            evaluation_id,
            title,
        } => {
            return Some(project_text(
                event,
                "automatic-title",
                SearchContentKind::SessionTitle,
                SearchField::Title,
                title,
                BTreeMap::from([("evaluation_id".to_owned(), evaluation_id.clone())]),
                policy.max_text_bytes_per_record,
            ));
        }
        SessionEventKind::SessionCreated {
            name: Some(name), ..
        }
        | SessionEventKind::SessionRenamed { name: Some(name) } => (
            "title",
            SearchContentKind::SessionTitle,
            SearchField::Title,
            name,
        ),
        SessionEventKind::SubmissionAccepted { submission } => (
            "user-message",
            SearchContentKind::UserMessage,
            SearchField::Text,
            &submission.text,
        ),
        SessionEventKind::UserMessage { text, .. } => (
            "user-message",
            SearchContentKind::UserMessage,
            SearchField::Text,
            text,
        ),
        SessionEventKind::AssistantMessage { text } => (
            "assistant-message",
            SearchContentKind::AssistantMessage,
            SearchField::Text,
            text,
        ),
        SessionEventKind::AssistantResponseSegment {
            turn_id,
            segment_id,
            segment_order,
            text,
        }
        | SessionEventKind::PositionedAssistantResponseSegment {
            turn_id,
            segment_id,
            segment_order,
            text,
            ..
        } => {
            return Some(project_text(
                event,
                &format!("assistant-segment-{segment_order}"),
                SearchContentKind::AssistantMessage,
                SearchField::Text,
                text,
                BTreeMap::from([
                    ("turn_id".to_owned(), turn_id.clone()),
                    ("segment_id".to_owned(), segment_id.clone()),
                    ("segment_order".to_owned(), segment_order.to_string()),
                ]),
                policy.max_text_bytes_per_record,
            ));
        }
        SessionEventKind::SystemMessage { text } => (
            "system-message",
            SearchContentKind::SystemMessage,
            SearchField::Text,
            text,
        ),
        SessionEventKind::ContextCompacted { summary, .. } => (
            "compaction",
            SearchContentKind::Compaction,
            SearchField::Text,
            summary,
        ),
        _ => return None,
    };

    Some(project_text(
        event,
        record_kind,
        content_kind,
        field,
        text,
        submission_search_attributes(&event.kind),
        policy.max_text_bytes_per_record,
    ))
}

fn submission_search_attributes(kind: &SessionEventKind) -> BTreeMap<String, String> {
    match kind {
        SessionEventKind::SubmissionAccepted { submission } => BTreeMap::from([
            ("submission_id".to_owned(), submission.id.0.clone()),
            ("content_stage".to_owned(), "accepted_submission".to_owned()),
        ]),
        _ => BTreeMap::new(),
    }
}

fn tool_request(
    kind: &SessionEventKind,
) -> Option<(&str, &str, &str, Option<&std::path::PathBuf>)> {
    match kind {
        SessionEventKind::ToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        }
        | SessionEventKind::PositionedToolCallRequested {
            tool_call_id,
            tool_name,
            arguments_json,
            working_directory,
            ..
        } => Some((
            tool_call_id,
            tool_name,
            arguments_json,
            working_directory.as_ref(),
        )),
        _ => None,
    }
}

fn project_tool_request(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Option<EventProjection> {
    let (tool_call_id, tool_name, arguments_json, working_directory) = tool_request(&event.kind)?;
    if tool_name == SHELL_RUN_TOOL_NAME {
        return Some(if policy.shell_commands.enabled() {
            project_shell_command(
                event,
                tool_call_id,
                arguments_json,
                working_directory,
                policy.max_text_bytes_per_record,
            )
        } else {
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        });
    }
    Some(if policy.tool_arguments.enabled() {
        let mut attributes = BTreeMap::from([
            ("invocation_id".to_owned(), tool_call_id.to_owned()),
            ("tool_name".to_owned(), tool_name.to_owned()),
        ]);
        if let Some(working_directory) = working_directory {
            attributes.insert(
                "working_directory".to_owned(),
                working_directory.to_string_lossy().into_owned(),
            );
        }
        project_text(
            event,
            "tool-arguments",
            SearchContentKind::ToolArguments,
            SearchField::ToolArguments,
            arguments_json,
            attributes,
            policy.max_text_bytes_per_record,
        )
    } else {
        EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
    })
}

fn project_tool_event(
    event: &SessionEvent,
    policy: &SearchProjectionPolicy,
) -> Option<EventProjection> {
    if let Some(projection) = project_tool_request(event, policy) {
        return Some(projection);
    }
    match &event.kind {
        SessionEventKind::ToolInvocationResultRecorded { record }
            if shell_result_metadata(record).is_some() && policy.shell_output.enabled() =>
        {
            Some(project_shell_result(
                event,
                record,
                policy.max_text_bytes_per_record,
            ))
        }
        SessionEventKind::ToolInvocationResultRecorded { record }
            if shell_result_metadata(record).is_some() =>
        {
            Some(EventProjection::Excluded(
                ProjectionExclusion::DisabledByPolicy,
            ))
        }
        SessionEventKind::ToolInvocationResultRecorded { record }
            if record.is_error || policy.tool_output.enabled() =>
        {
            Some(project_tool_result(event, record, policy))
        }
        SessionEventKind::ToolCallRequested { .. }
        | SessionEventKind::PositionedToolCallRequested { .. }
        | SessionEventKind::ToolInvocationResultRecorded { .. } => Some(EventProjection::Excluded(
            ProjectionExclusion::DisabledByPolicy,
        )),
        SessionEventKind::ToolInvocationLifecycle { event: lifecycle }
            if matches!(
                lifecycle.stage,
                ToolInvocationLifecycleStage::Failed | ToolInvocationLifecycleStage::Cancelled
            ) && lifecycle.message.is_some() =>
        {
            Some(project_text(
                event,
                "tool-lifecycle-error",
                SearchContentKind::ToolError,
                SearchField::ErrorMessage,
                lifecycle.message.as_deref().unwrap_or_default(),
                BTreeMap::from([
                    ("invocation_id".to_owned(), lifecycle.invocation_id.clone()),
                    (
                        "tool_status".to_owned(),
                        tool_status(
                            true,
                            matches!(lifecycle.stage, ToolInvocationLifecycleStage::Cancelled),
                        )
                        .to_owned(),
                    ),
                ]),
                policy.max_text_bytes_per_record,
            ))
        }
        _ => None,
    }
}

/// Status of an invocation that has ended.
const fn tool_status(is_error: bool, cancelled: bool) -> &'static str {
    if cancelled {
        "cancelled"
    } else if is_error {
        "failed"
    } else {
        "completed"
    }
}

#[derive(Deserialize)]
struct ShellRunArgumentsProjection {
    command: String,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum ShellRunResultProjection {
    Terminal {
        exit_code: Option<i32>,
        timed_out: bool,
        cancelled: bool,
        duration_ms: Option<u64>,
        output_tail: String,
        output_truncated: bool,
        output_bytes: Option<u64>,
        retained_output_bytes: Option<u64>,
    },
    Captured {
        exit_code: Option<i32>,
        timed_out: bool,
        cancelled: bool,
        duration_ms: Option<u64>,
        stdout: String,
        stderr: String,
        stdout_truncated: bool,
        stderr_truncated: bool,
        stdout_bytes: Option<u64>,
        stderr_bytes: Option<u64>,
    },
}

fn project_shell_command(
    event: &SessionEvent,
    invocation_id: &str,
    arguments_json: &str,
    working_directory: Option<&std::path::PathBuf>,
    maximum_bytes: usize,
) -> EventProjection {
    let Ok(arguments) = serde_json::from_str::<ShellRunArgumentsProjection>(arguments_json) else {
        return EventProjection::Excluded(ProjectionExclusion::NoSearchableContent);
    };
    let mut attributes = BTreeMap::from([
        ("invocation_id".to_owned(), invocation_id.to_owned()),
        ("tool_name".to_owned(), SHELL_RUN_TOOL_NAME.to_owned()),
    ]);
    if let Some(working_directory) = working_directory {
        attributes.insert(
            "working_directory".to_owned(),
            working_directory.to_string_lossy().into_owned(),
        );
    }
    project_text(
        event,
        "shell-command",
        SearchContentKind::ShellCommand,
        SearchField::Command,
        &arguments.command,
        attributes,
        maximum_bytes,
    )
}

fn shell_result_metadata(
    record: &bcode_session_models::ToolInvocationResultRecord,
) -> Option<ShellRunResultProjection> {
    let Some(ToolInvocationResult::Artifact { artifact }) = &record.result else {
        return None;
    };
    if artifact.schema != SHELL_RUN_SCHEMA || artifact.schema_version != SHELL_RUN_SCHEMA_VERSION {
        return None;
    }
    serde_json::from_value(artifact.metadata.clone()).ok()
}

#[allow(clippy::too_many_lines)]
fn project_shell_result(
    event: &SessionEvent,
    record: &bcode_session_models::ToolInvocationResultRecord,
    maximum_bytes: usize,
) -> EventProjection {
    let Some(result) = shell_result_metadata(record) else {
        return EventProjection::Excluded(ProjectionExclusion::NoSearchableContent);
    };
    let mut records = Vec::new();
    match result {
        ShellRunResultProjection::Terminal {
            exit_code,
            timed_out,
            cancelled,
            duration_ms,
            output_tail,
            output_truncated,
            output_bytes,
            retained_output_bytes,
        } => {
            let attributes = shell_result_attributes(
                record,
                exit_code,
                timed_out,
                cancelled,
                duration_ms,
                output_truncated,
                output_bytes,
                retained_output_bytes,
            );
            let projection = project_text(
                event,
                "shell-combined-output",
                SearchContentKind::ShellOutput,
                SearchField::Text,
                &output_tail,
                attributes,
                maximum_bytes,
            );
            append_projected_records(
                &mut records,
                with_source_accounting(
                    projection,
                    output_bytes,
                    retained_output_bytes
                        .or_else(|| Some(u64::try_from(output_tail.len()).unwrap_or(u64::MAX))),
                    output_truncated,
                ),
            );
        }
        ShellRunResultProjection::Captured {
            exit_code,
            timed_out,
            cancelled,
            duration_ms,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            stdout_bytes,
            stderr_bytes,
        } => {
            let common = shell_result_attributes(
                record,
                exit_code,
                timed_out,
                cancelled,
                duration_ms,
                stdout_truncated || stderr_truncated,
                sum_optional(stdout_bytes, stderr_bytes),
                None,
            );
            let mut stdout_attributes = common.clone();
            stdout_attributes.insert("stream".to_owned(), "stdout".to_owned());
            let stdout_projection = project_text(
                event,
                "shell-stdout",
                SearchContentKind::ShellOutput,
                SearchField::StandardOutput,
                &stdout,
                stdout_attributes,
                maximum_bytes,
            );
            append_projected_records(
                &mut records,
                with_source_accounting(
                    stdout_projection,
                    stdout_bytes,
                    Some(u64::try_from(stdout.len()).unwrap_or(u64::MAX)),
                    stdout_truncated,
                ),
            );
            let mut stderr_attributes = common;
            stderr_attributes.insert("stream".to_owned(), "stderr".to_owned());
            let stderr_projection = project_text(
                event,
                "shell-stderr",
                SearchContentKind::ShellOutput,
                SearchField::StandardError,
                &stderr,
                stderr_attributes,
                maximum_bytes,
            );
            append_projected_records(
                &mut records,
                with_source_accounting(
                    stderr_projection,
                    stderr_bytes,
                    Some(u64::try_from(stderr.len()).unwrap_or(u64::MAX)),
                    stderr_truncated,
                ),
            );
        }
    }
    if records.is_empty() {
        EventProjection::Excluded(ProjectionExclusion::EmptyAfterNormalization)
    } else {
        EventProjection::Records(records)
    }
}

fn with_source_accounting(
    projection: EventProjection,
    total_source_bytes: Option<u64>,
    retained_source_bytes: Option<u64>,
    upstream_truncated: bool,
) -> EventProjection {
    let EventProjection::Records(mut records) = projection else {
        return projection;
    };
    for record in &mut records {
        let inspected_bytes = record.source_range_end.unwrap_or_default();
        let retained_bytes = retained_source_bytes.unwrap_or(record.source_bytes);
        record.source_bytes = total_source_bytes.unwrap_or(retained_bytes);
        record.source_range_end = Some(inspected_bytes.min(retained_bytes));
        record.truncated = upstream_truncated
            || record.truncated
            || record
                .source_range_end
                .is_some_and(|end| end < record.source_bytes);
        record.attributes.insert(
            "retained_source_bytes".to_owned(),
            retained_bytes.to_string(),
        );
    }
    EventProjection::Records(records)
}

fn append_projected_records(target: &mut Vec<SessionSearchRecord>, projection: EventProjection) {
    if let EventProjection::Records(mut records) = projection {
        target.append(&mut records);
    }
}

#[allow(clippy::too_many_arguments)]
fn shell_result_attributes(
    record: &bcode_session_models::ToolInvocationResultRecord,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    duration_ms: Option<u64>,
    source_truncated: bool,
    output_bytes: Option<u64>,
    retained_output_bytes: Option<u64>,
) -> BTreeMap<String, String> {
    let mut attributes = BTreeMap::from([
        ("invocation_id".to_owned(), record.invocation_id.clone()),
        ("tool_name".to_owned(), SHELL_RUN_TOOL_NAME.to_owned()),
        (
            "tool_status".to_owned(),
            tool_status(record.is_error, cancelled).to_owned(),
        ),
        ("timed_out".to_owned(), timed_out.to_string()),
        ("cancelled".to_owned(), cancelled.to_string()),
        ("source_truncated".to_owned(), source_truncated.to_string()),
    ]);
    if let Some(exit_code) = exit_code {
        attributes.insert("exit_code".to_owned(), exit_code.to_string());
    }
    if let Some(duration_ms) = duration_ms {
        attributes.insert("duration_ms".to_owned(), duration_ms.to_string());
    }
    if let Some(output_bytes) = output_bytes {
        attributes.insert("output_bytes".to_owned(), output_bytes.to_string());
    }
    if let Some(retained_output_bytes) = retained_output_bytes {
        attributes.insert(
            "retained_output_bytes".to_owned(),
            retained_output_bytes.to_string(),
        );
    }
    attributes
}

const fn sum_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => None,
    }
}

fn project_tool_result(
    event: &SessionEvent,
    record: &bcode_session_models::ToolInvocationResultRecord,
    policy: &SearchProjectionPolicy,
) -> EventProjection {
    let (content_kind, field, record_kind) = if record.is_error {
        (
            SearchContentKind::ToolError,
            SearchField::ErrorMessage,
            "tool-error",
        )
    } else {
        (
            SearchContentKind::ToolOutput,
            SearchField::Text,
            "tool-output",
        )
    };
    let mut attributes = BTreeMap::from([
        ("invocation_id".to_owned(), record.invocation_id.clone()),
        (
            "tool_status".to_owned(),
            tool_status(record.is_error, false).to_owned(),
        ),
    ]);
    if let Some(result) = &record.result {
        attributes.insert("result_kind".to_owned(), result_kind(result).to_owned());
    }
    project_text(
        event,
        record_kind,
        content_kind,
        field,
        &record.model_output,
        attributes,
        policy.max_text_bytes_per_record,
    )
}

fn project_reasoning_activity(
    event: &SessionEvent,
    activity: &ReasoningActivity,
    maximum_bytes: usize,
) -> EventProjection {
    let records = activity
        .parts
        .iter()
        .map(|part| {
            project_text(
                event,
                &format!("reasoning-{}-{}", activity.order, part.order),
                SearchContentKind::AssistantReasoning,
                SearchField::Text,
                &part.text,
                BTreeMap::from([
                    ("activity_id".to_owned(), activity.activity_id.clone()),
                    ("activity_order".to_owned(), activity.order.to_string()),
                    ("part_id".to_owned(), part.part_id.clone()),
                    ("part_order".to_owned(), part.order.to_string()),
                ]),
                maximum_bytes,
            )
        })
        .filter_map(|projection| match projection {
            EventProjection::Records(mut records) => records.pop(),
            EventProjection::Excluded(_) => None,
        })
        .collect::<Vec<_>>();

    if records.is_empty() {
        EventProjection::Excluded(ProjectionExclusion::EmptyAfterNormalization)
    } else {
        EventProjection::Records(records)
    }
}

fn project_text(
    event: &SessionEvent,
    record_kind: &str,
    content_kind: SearchContentKind,
    field: SearchField,
    source: &str,
    attributes: BTreeMap<String, String>,
    maximum_bytes: usize,
) -> EventProjection {
    let normalized = normalize_terminal_bytes(source.as_bytes(), maximum_bytes);
    if normalized.text.trim().is_empty() {
        return EventProjection::Excluded(ProjectionExclusion::EmptyAfterNormalization);
    }

    let indexed_bytes = normalized.text.len();
    let record_id = format!("{}:{record_kind}:0", event.sequence);
    let source_bytes = u64::try_from(source.len()).unwrap_or(u64::MAX);
    let source_range_end = u64::try_from(normalized.source_bytes_consumed).unwrap_or(u64::MAX);
    let mut attributes = attributes;
    if let Some(role) = SearchMessageRole::ALL
        .into_iter()
        .find(|role| role.content_kind() == content_kind)
    {
        attributes.insert("role".to_owned(), role.name().to_owned());
    }
    if normalized.invalid_utf8_replaced {
        attributes.insert("invalid_utf8_replaced".to_owned(), "true".to_owned());
    }

    EventProjection::Records(vec![SessionSearchRecord {
        schema_version: CURRENT_SEARCH_RECORD_VERSION,
        record_id: record_id.clone(),
        locator: SessionSearchLocator {
            session_id: event.session_id,
            sequence: event.sequence,
            record_id: Some(record_id),
        },
        timestamp_ms: event.timestamp_ms,
        content_kind,
        field: Some(field),
        text: Some(normalized.text),
        attributes,
        source_bytes,
        normalized_bytes: u64::try_from(normalized.normalized_bytes).unwrap_or(u64::MAX),
        indexed_bytes: u64::try_from(indexed_bytes).unwrap_or(u64::MAX),
        truncated: normalized.source_truncated,
        source_range_start: Some(0),
        source_range_end: Some(source_range_end),
        chunk_ordinal: None,
        chunk_count: None,
        normalization_version: CURRENT_NORMALIZATION_VERSION,
        policy_version: CURRENT_SEARCH_POLICY_VERSION,
    }])
}

fn collapse_adjacent_duplicate_lines(text: &mut String, maximum_bytes: usize) {
    if !text.contains('\n') {
        return;
    }
    let trailing_newline = text.ends_with('\n');
    let mut collapsed = String::with_capacity(text.len().min(maximum_bytes));
    let mut previous: Option<&str> = None;
    for line in text.split('\n') {
        if previous == Some(line) && !line.is_empty() {
            continue;
        }
        if !collapsed.is_empty() {
            collapsed.push('\n');
        }
        collapsed.push_str(line);
        previous = Some(line);
    }
    if trailing_newline && !collapsed.ends_with('\n') && collapsed.len() < maximum_bytes {
        collapsed.push('\n');
    }
    *text = collapsed;
}

fn push_bounded(text: &mut String, character: char, maximum_bytes: usize) {
    if text.len().saturating_add(character.len_utf8()) <= maximum_bytes {
        text.push(character);
    }
}

fn consume_escape_bytes(source: &[u8], index: &mut usize, source_limit: usize) {
    *index += 1;
    if *index >= source_limit {
        return;
    }
    match source[*index] {
        b'[' => {
            *index += 1;
            while *index < source_limit {
                let byte = source[*index];
                *index += 1;
                if (b'@'..=b'~').contains(&byte) {
                    break;
                }
            }
        }
        b']' => {
            *index += 1;
            while *index < source_limit {
                match source[*index] {
                    0x07 => {
                        *index += 1;
                        break;
                    }
                    0x1b if *index + 1 < source_limit && source[*index + 1] == b'\\' => {
                        *index += 2;
                        break;
                    }
                    _ => *index += 1,
                }
            }
        }
        _ => *index += 1,
    }
}

const fn result_kind(result: &ToolInvocationResult) -> &'static str {
    match result {
        ToolInvocationResult::Text { .. } => "text",
        ToolInvocationResult::Json { .. } => "json",
        ToolInvocationResult::Artifact { .. } => "artifact",
    }
}

fn remove_previous_text_character(text: &mut String) {
    if text.ends_with('\n') {
        return;
    }
    text.pop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::{SessionId, TurnAdmissionMetadata};
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct NormalizationFixture {
        schema_version: u16,
        cases: Vec<NormalizationFixtureCase>,
    }

    #[derive(Debug, Deserialize)]
    struct NormalizationFixtureCase {
        name: String,
        input_text: Option<String>,
        input_hex: Option<String>,
        input_repeat_text: Option<String>,
        input_repeat_count: Option<usize>,
        maximum_bytes: usize,
        expected_text: Option<String>,
        expected_text_repeat: Option<String>,
        expected_text_repeat_count: Option<usize>,
        expected_source_bytes_consumed: usize,
        expected_source_truncated: bool,
        expected_invalid_utf8_replaced: bool,
    }

    impl NormalizationFixtureCase {
        fn input(&self) -> Vec<u8> {
            match (
                self.input_text.as_ref(),
                self.input_hex.as_ref(),
                self.input_repeat_text.as_ref(),
            ) {
                (Some(text), None, None) => text.as_bytes().to_vec(),
                (None, Some(hex), None) => decode_hex(hex),
                (None, None, Some(text)) => text
                    .repeat(self.input_repeat_count.expect("repeat fixture count"))
                    .into_bytes(),
                _ => panic!("fixture '{}' has an invalid input specification", self.name),
            }
        }

        fn expected_text(&self) -> String {
            match (
                self.expected_text.as_ref(),
                self.expected_text_repeat.as_ref(),
            ) {
                (Some(text), None) => text.clone(),
                (None, Some(text)) => text.repeat(
                    self.expected_text_repeat_count
                        .expect("expected repeat fixture count"),
                ),
                _ => panic!(
                    "fixture '{}' has an invalid expected text specification",
                    self.name
                ),
            }
        }
    }

    fn decode_hex(hex: &str) -> Vec<u8> {
        assert_eq!(hex.len() % 2, 0, "hex fixture must contain byte pairs");
        hex.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = std::str::from_utf8(pair).expect("fixture hex is ASCII");
                u8::from_str_radix(pair, 16).expect("fixture hex byte")
            })
            .collect()
    }

    #[test]
    fn tool_result_classification_preserves_error_and_policy_semantics() {
        let mut record = bcode_session_models::ToolInvocationResultRecord {
            invocation_id: "classification-call".to_owned(),
            model_output: "finalized output".to_owned(),
            is_error: false,
            presentation: None,
            result: None,
            content: Vec::new(),
        };
        for is_error in [false, true] {
            record.is_error = is_error;
            let expected = if is_error {
                PersistedEventClassification::Searchable
            } else {
                PersistedEventClassification::PolicyControlled
            };
            assert_eq!(classify_tool_result(&record), expected);
            assert_eq!(
                classify_persisted_event(&SessionEventKind::ToolInvocationResultRecorded {
                    record: record.clone(),
                }),
                expected
            );
        }
    }

    #[test]
    fn finalized_milestones_project_stable_header_description_and_policy() {
        let publication = event(
            12,
            SessionEventKind::MilestonePublished {
                milestone: bcode_session_models::SessionMilestone {
                    evaluation_id: "evaluation-1".to_owned(),
                    source: bcode_session_models::SessionMilestoneSource {
                        start_sequence: 2,
                        end_sequence: 9,
                        anchor_sequence: 6,
                    },
                    header: "Durable milestone".to_owned(),
                    description: "Canonical description".to_owned(),
                    provenance: bcode_session_models::SessionMilestoneProvenance {
                        provider_id: "test-provider".to_owned(),
                        model_id: "test-model".to_owned(),
                        input_truncated: false,
                    },
                },
            },
        );
        let SessionEventKind::MilestonePublished { milestone } = &publication.kind else {
            unreachable!("publication fixture");
        };
        let entry = bcode_session_models::SessionMilestoneEntry {
            event_sequence: publication.sequence,
            timestamp_ms: publication.timestamp_ms,
            milestone: milestone.clone(),
        };
        let encoded = serde_json::to_value(&entry).expect("encode canonical metadata");
        let decoded: bcode_session_models::SessionMilestoneEntry =
            serde_json::from_value(encoded).expect("decode canonical metadata");
        assert_eq!(decoded, entry);
        assert_eq!(decoded.milestone.provenance.provider_id, "test-provider");
        assert_eq!(decoded.milestone.provenance.model_id, "test-model");
        assert!(!decoded.milestone.provenance.input_truncated);
        for automatic_title in [None, Some("Unpublished title intent".to_owned())] {
            let requested = event(
                11,
                SessionEventKind::MilestonePublicationRequested {
                    request: bcode_session_models::SessionMilestonePublicationRequest {
                        milestone: milestone.clone(),
                        automatic_title,
                    },
                },
            );
            assert_eq!(
                classify_persisted_event(&requested.kind),
                PersistedEventClassification::MetadataOnly
            );
            assert_eq!(
                project_event(&requested, &SearchProjectionPolicy::default())
                    .expect("publication intent metadata"),
                EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
            );
        }
        let policy = SearchProjectionPolicy::default();
        let EventProjection::Records(records) =
            project_event(&publication, &policy).expect("project publication")
        else {
            panic!("publication must be searchable");
        };
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].field, Some(SearchField::Title));
        assert_eq!(records[1].field, Some(SearchField::Text));
        assert_eq!(records[0].text.as_deref(), Some("Durable milestone"));
        assert_eq!(records[1].text.as_deref(), Some("Canonical description"));
        assert_ne!(records[0].record_id, records[1].record_id);
        for record in &records {
            assert_eq!(record.locator.session_id, publication.session_id);
            assert_eq!(record.locator.sequence, publication.sequence);
            assert_eq!(record.timestamp_ms, publication.timestamp_ms);
            assert_eq!(record.content_kind, SearchContentKind::Milestone);
            assert_eq!(record.attributes["source_anchor_sequence"], "6");
            assert_eq!(record.attributes["evaluation_id"], "evaluation-1");
        }
        assert_eq!(
            project_event(&publication, &policy).expect("canonical backfill"),
            EventProjection::Records(records)
        );
        let disabled = SearchProjectionPolicy {
            milestones: ProjectionContentPolicy::Exclude,
            ..policy
        };
        assert_eq!(
            project_event(&publication, &disabled).expect("disabled metadata"),
            EventProjection::Excluded(ProjectionExclusion::DisabledByPolicy)
        );
        assert_eq!(
            SearchProjectionPolicy::for_content_kinds(&std::collections::BTreeSet::new())
                .milestones,
            ProjectionContentPolicy::Exclude
        );
    }

    #[test]
    fn evaluation_metadata_is_not_searchable_and_title_history_is_preserved() {
        let requested = event(
            10,
            SessionEventKind::MilestoneEvaluationRequested {
                request: bcode_session_models::SessionMilestoneEvaluationRequest {
                    evaluation_id: "evaluation-1".to_owned(),
                    source: bcode_session_models::SessionMilestoneSource {
                        start_sequence: 2,
                        end_sequence: 9,
                        anchor_sequence: 6,
                    },
                    expected_generation: 9,
                    expected_explicit_name: None,
                    max_requests_per_session: Some(20),
                },
            },
        );
        let completed = event(
            11,
            SessionEventKind::MilestoneEvaluationCompleted {
                completion: bcode_session_models::SessionMilestoneEvaluationCompletion {
                    evaluation_id: "evaluation-1".to_owned(),
                },
            },
        );
        let policy = SearchProjectionPolicy::default();
        for metadata in [requested, completed] {
            assert_eq!(
                classify_persisted_event(&metadata.kind),
                PersistedEventClassification::MetadataOnly
            );
            assert_eq!(
                project_event(&metadata, &policy).expect("evaluation metadata"),
                EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
            );
        }
        let mut locators = Vec::new();
        for (sequence, title) in [(12, "First title"), (14, "Later title")] {
            let title_event = event(
                sequence,
                SessionEventKind::AutomaticTitleUpdated {
                    evaluation_id: format!("evaluation-{sequence}"),
                    title: title.to_owned(),
                },
            );
            let EventProjection::Records(records) =
                project_event(&title_event, &policy).expect("project title")
            else {
                panic!("title searchable");
            };
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].field, Some(SearchField::Title));
            assert_eq!(records[0].content_kind, SearchContentKind::SessionTitle);
            assert_eq!(records[0].text.as_deref(), Some(title));
            locators.push(records[0].locator.clone());
        }
        assert_ne!(locators[0], locators[1]);
    }

    #[test]
    fn orchestration_state_events_are_metadata_without_searchable_content() {
        for kind in [
            SessionEventKind::DelegationQueueChanged {
                queue: Box::new(bcode_session_models::delegation_queue::DelegationQueue::new(4)),
                requests: Vec::new(),
            },
            SessionEventKind::OutcomeLedgerChanged {
                ledger: Box::default(),
            },
            SessionEventKind::TurnRoundChanged {
                turn_id: "turn".into(),
                round: bcode_session_models::TurnRoundState::Closed,
            },
        ] {
            let event = event(7, kind);
            assert_eq!(
                classify_persisted_event(&event.kind),
                PersistedEventClassification::MetadataOnly
            );
            for policy in [
                SearchProjectionPolicy::default(),
                SearchProjectionPolicy::for_content_kinds(&std::collections::BTreeSet::new()),
            ] {
                assert_eq!(
                    project_event(&event, &policy).expect("projection"),
                    EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
                );
            }
        }
    }

    fn event(sequence: u64, kind: SessionEventKind) -> SessionEvent {
        SessionEvent {
            schema_version: CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence,
            timestamp_ms: 123,
            session_id: SessionId::new(),
            provenance: None,
            kind,
        }
    }

    fn external_observation_event(
        kind: bcode_harness_models::HarnessObservationKind,
    ) -> SessionEvent {
        let mut event = event(
            81,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        event.kind = SessionEventKind::ExternalObservationRecorded {
            version: 1,
            observation: Box::new(bcode_harness_models::HarnessObservation {
                observation_id: "native-observation".into(),
                session_id: event.session_id.to_string(),
                generation: 7,
                native_correlations: Vec::new(),
                completeness: bcode_harness_models::HarnessCompleteness::Complete,
                kind,
            }),
        };
        event
    }

    #[test]
    fn external_result_is_bounded_searchable_transcript_not_tool_execution() {
        let event =
            external_observation_event(bcode_harness_models::HarnessObservationKind::Result {
                text: "\u{1b}[31mFinal native answer\u{1b}[0m".into(),
            });
        let policy = SearchProjectionPolicy {
            max_text_bytes_per_record: 12,
            ..SearchProjectionPolicy::default()
        };
        assert_eq!(
            classify_persisted_event(&event.kind),
            PersistedEventClassification::Searchable
        );
        let EventProjection::Records(records) = project_event(&event, &policy).unwrap() else {
            panic!("result must be searchable");
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].content_kind, SearchContentKind::AssistantMessage);
        assert!(records[0].text.as_ref().unwrap().len() <= 12);
        assert!(!records[0].text.as_ref().unwrap().contains('\u{1b}'));
        assert!(!records[0].attributes.contains_key("tool_name"));
    }

    #[test]
    fn external_submission_is_user_content_with_canonical_locator() {
        let mut event = event(
            82,
            SessionEventKind::SystemMessage {
                text: String::new(),
            },
        );
        event.kind = SessionEventKind::ExternalSubmissionAccepted {
            version: 1,
            submission: Box::new(bcode_harness_models::HarnessSubmission {
                submission_id: "submitted".into(),
                attempt_id: "attempt".into(),
                session_id: event.session_id.to_string(),
                generation: 7,
                text: "Find the ownership bug".into(),
                placement: bcode_harness_models::HarnessPlacement::NextTurn,
            }),
        };
        let EventProjection::Records(records) =
            project_event(&event, &SearchProjectionPolicy::default()).unwrap()
        else {
            panic!("submission must be searchable");
        };
        assert_eq!(records[0].content_kind, SearchContentKind::UserMessage);
        assert_eq!(records[0].text.as_deref(), Some("Find the ownership bug"));
        assert_eq!(records[0].locator.sequence, 82);
    }

    #[test]
    fn native_incremental_tools_and_vendor_detail_are_never_search_tool_calls() {
        use bcode_harness_models::HarnessObservationKind;
        for kind in [
            HarnessObservationKind::Text {
                segment_id: None,
                text: "incremental".into(),
            },
            HarnessObservationKind::Tool {
                input_json: None,
                native_tool_id: "native-tool".into(),
                name: "shell.run".into(),
                status: "secret command".into(),
            },
            HarnessObservationKind::Subagent {
                native_agent_id: "native-agent".into(),
                status: "native-only".into(),
            },
            HarnessObservationKind::Vendor {
                namespace: "vendor".into(),
                detail: serde_json::json!({"callback": "must-not-index"}),
            },
            HarnessObservationKind::Diagnostic {
                code: "native-error".into(),
                message: "must-not-index".into(),
            },
        ] {
            let event = external_observation_event(kind);
            let projection = project_event(&event, &SearchProjectionPolicy::default()).unwrap();
            assert!(matches!(projection, EventProjection::Excluded(_)));
        }
    }

    #[test]
    fn native_submission_acceptance_is_inert_search_metadata() {
        let event = external_observation_event(HarnessObservationKind::SubmissionAccepted {
            submission_id: "submission-not-searchable".into(),
            attempt_id: "attempt-not-searchable".into(),
            native_turn_id: "native-turn-not-searchable".into(),
        });
        assert_eq!(
            classify_persisted_event(&event.kind),
            PersistedEventClassification::Excluded
        );
        assert_eq!(
            project_event(&event, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        );
    }

    #[test]
    fn external_delivery_evidence_is_metadata_not_replayed_search_content() {
        let event = event(
            83,
            SessionEventKind::ExternalDeliveryObserved {
                version: 1,
                receipt: Box::new(bcode_harness_models::HarnessReceipt {
                    submission_id: "submission".into(),
                    attempt_id: "attempt".into(),
                    session_id: "child".into(),
                    generation: 7,
                    state: bcode_harness_models::HarnessDeliveryState::Uncertain,
                    native_request_id: Some("native-request".into()),
                }),
            },
        );
        assert_eq!(
            classify_persisted_event(&event.kind),
            PersistedEventClassification::MetadataOnly
        );
        assert_eq!(
            project_event(&event, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        );
    }

    #[test]
    fn unknown_external_version_and_wrong_session_fail_closed() {
        let mut event =
            external_observation_event(bcode_harness_models::HarnessObservationKind::Result {
                text: "must-not-index".into(),
            });
        if let SessionEventKind::ExternalObservationRecorded { version, .. } = &mut event.kind {
            *version = 2;
        }
        assert_eq!(
            project_event(&event, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        );
        if let SessionEventKind::ExternalObservationRecorded {
            version,
            observation,
        } = &mut event.kind
        {
            *version = 1;
            observation.session_id = "other-session".into();
        }
        assert_eq!(
            project_event(&event, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        );
    }

    #[test]
    fn normalization_v1_matches_retained_golden_fixtures() {
        let fixture: NormalizationFixture = serde_json::from_str(include_str!(
            "../tests/fixtures/terminal-normalization-v1.json"
        ))
        .expect("normalization fixture must deserialize");
        assert_eq!(fixture.schema_version, CURRENT_NORMALIZATION_VERSION);

        for case in fixture.cases {
            let input = case.input();
            let normalized = normalize_terminal_bytes(&input, case.maximum_bytes);
            assert_eq!(normalized.text, case.expected_text(), "case: {}", case.name);
            assert_eq!(
                normalized.source_bytes_consumed, case.expected_source_bytes_consumed,
                "case: {}",
                case.name
            );
            assert_eq!(
                normalized.source_truncated, case.expected_source_truncated,
                "case: {}",
                case.name
            );
            assert_eq!(
                normalized.invalid_utf8_replaced, case.expected_invalid_utf8_replaced,
                "case: {}",
                case.name
            );
            assert!(
                normalized.text.len() <= case.maximum_bytes,
                "case: {}",
                case.name
            );
        }
    }

    #[test]
    fn normalization_sanitizes_terminal_transcript_without_screen_emulation() {
        let source = "start\rnext\u{1b}[31m red\u{1b}[0m\nlink: \u{1b}]8;;https://secret\u{7}label\u{1b}]8;;\u{7}\nabc\u{8}d\u{0}";
        assert_eq!(
            normalize_terminal_text(source),
            "start\nnext red\nlink: label\nabd"
        );
    }

    #[test]
    fn normalization_collapses_only_adjacent_exact_progress_duplicates() {
        let source = b"working\rworking\rERROR one\rERROR two\rERROR two\rfinished";
        let normalized = normalize_terminal_bytes(source, source.len());
        assert_eq!(normalized.text, "working\nERROR one\nERROR two\nfinished");
    }

    #[test]
    fn byte_normalization_is_bounded_and_replaces_invalid_utf8() {
        let source = [b'a', 0xff, b'b', 0x1b, b'[', b'3', b'1', b'm', b'c'];
        let normalized = normalize_terminal_bytes(&source, 6);
        assert_eq!(normalized.text, "a�b");
        assert_eq!(normalized.source_bytes_consumed, 6);
        assert!(normalized.source_truncated);
        assert!(normalized.invalid_utf8_replaced);
        assert!(normalized.text.len() <= 6);
    }

    #[test]
    fn byte_normalization_is_bounded_for_deterministic_arbitrary_bytes() {
        let mut state = 0x4d59_5df4_d0f3_3173_u64;
        for case_index in 0..2_048_usize {
            let length = case_index % 1_025;
            let mut input = Vec::with_capacity(length);
            for _ in 0..length {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                input.push(state.to_le_bytes()[4]);
            }
            let maximum = case_index % 257;
            let normalized = normalize_terminal_bytes(&input, maximum);
            assert!(normalized.text.len() <= maximum);
            assert!(normalized.source_bytes_consumed <= maximum.min(input.len()));
            assert_eq!(normalized.normalized_bytes, normalized.text.len());
            assert!(std::str::from_utf8(normalized.text.as_bytes()).is_ok());
            assert_eq!(normalized.source_truncated, input.len() > maximum);

            let repeated = normalize_terminal_bytes(&input, maximum);
            assert_eq!(normalized, repeated);
        }
    }

    #[test]
    fn byte_normalization_never_exceeds_bound_for_adversarial_inputs() {
        let inputs = [
            vec![0xff; 1024],
            b"\x1b]8;;unterminated-secret".repeat(100),
            b"progress\rprogress\rprogress".repeat(100),
            "é🙂\u{8}\r\n".repeat(100).into_bytes(),
        ];
        for input in inputs {
            for maximum in 1..64 {
                let normalized = normalize_terminal_bytes(&input, maximum);
                assert!(normalized.text.len() <= maximum);
                assert!(normalized.source_bytes_consumed <= maximum);
                assert!(std::str::from_utf8(normalized.text.as_bytes()).is_ok());
            }
        }
    }

    #[test]
    fn advertised_content_builds_exact_sensitive_projection_policy() {
        let content = std::collections::BTreeSet::from([
            SearchContentKind::AssistantReasoning,
            SearchContentKind::ShellOutput,
            SearchContentKind::Permission,
        ]);
        let policy = SearchProjectionPolicy::for_content_kinds(&content);
        assert_eq!(policy.reasoning, ProjectionContentPolicy::Include);
        assert_eq!(policy.shell_output, ProjectionContentPolicy::Include);
        assert_eq!(policy.permissions, ProjectionContentPolicy::Include);
        assert_eq!(policy.shell_commands, ProjectionContentPolicy::Exclude);
        assert_eq!(policy.tool_arguments, ProjectionContentPolicy::Exclude);
        assert_eq!(policy.tool_output, ProjectionContentPolicy::Exclude);
        assert_eq!(policy.runtime_diagnostics, ProjectionContentPolicy::Exclude);
        assert_eq!(policy.trace_metadata, ProjectionContentPolicy::Exclude);
        assert_eq!(policy.artifact_metadata, ProjectionContentPolicy::Exclude);
        assert_eq!(
            policy.max_text_bytes_per_record,
            DEFAULT_MAX_TEXT_BYTES_PER_RECORD
        );
    }

    #[test]
    fn submission_lifecycle_indexes_accepted_text_once() {
        let id = bcode_session_models::SubmissionId("prompt-1".to_owned());
        let accepted = event(
            1,
            SessionEventKind::SubmissionAccepted {
                submission: bcode_session_models::PromptSubmission {
                    execution_descriptor: None,
                    id: id.clone(),
                    client_id: bcode_session_models::ClientId::new(),
                    text: "pending prompt".to_owned(),
                    admission: TurnAdmissionMetadata::default(),
                    requested_placement: bcode_session_models::SubmissionPlacement::FollowUp,
                    target: bcode_session_models::SubmissionTarget::OwnTurn {
                        turn_id: bcode_session_models::TurnId("turn-1".to_owned()),
                    },
                    redirected_from: None,
                    steering_refusal: None,
                    work: None,
                },
            },
        );
        assert!(
            matches!(project_event(&accepted, &SearchProjectionPolicy::default()).unwrap(), EventProjection::Records(records) if records.len() == 1 && records[0].text.as_deref() == Some("pending prompt"))
        );
        let activated = event(
            3,
            SessionEventKind::SubmissionActivated {
                submission_id: id.clone(),
                turn_id: bcode_session_models::TurnId("turn-1".to_owned()),
                client_id: bcode_session_models::ClientId::new(),
                text: "activated prompt".to_owned(),
                admission: TurnAdmissionMetadata::default(),
            },
        );
        assert!(matches!(
            project_event(&activated, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        ));
        let cancelled = event(
            4,
            SessionEventKind::SubmissionCancelled { submission_id: id },
        );
        assert!(matches!(
            project_event(&cancelled, &SearchProjectionPolicy::default()).unwrap(),
            EventProjection::Excluded(ProjectionExclusion::NoSearchableContent)
        ));
    }

    #[test]
    fn user_message_projection_is_stable_bounded_and_utf8_safe() {
        let event = event(
            7,
            SessionEventKind::UserMessage {
                client_id: bcode_session_models::ClientId::new(),
                text: "abéz".to_owned(),
                admission: TurnAdmissionMetadata::default(),
            },
        );
        let projection = project_event(
            &event,
            &SearchProjectionPolicy {
                max_text_bytes_per_record: 4,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project event");
        let EventProjection::Records(records) = projection else {
            panic!("user message must produce a record");
        };
        let record = &records[0];
        assert_eq!(record.record_id, "7:user-message:0");
        assert_eq!(record.text.as_deref(), Some("abé"));
        assert_eq!(record.normalized_bytes, 4);
        assert_eq!(record.indexed_bytes, 4);
        assert!(record.truncated);
        assert_eq!(
            record.locator.record_id.as_deref(),
            Some("7:user-message:0")
        );
    }

    #[test]
    fn deltas_and_sensitive_categories_are_excluded_by_default() {
        let delta = event(
            1,
            SessionEventKind::AssistantDelta {
                text: "partial".to_owned(),
            },
        );
        assert_eq!(
            project_event(&delta, &SearchProjectionPolicy::default()),
            Ok(EventProjection::Excluded(
                ProjectionExclusion::NonFinalContent
            ))
        );

        let tool = event(
            2,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "call-1".to_owned(),
                producer_plugin_id: None,
                tool_name: "shell".to_owned(),
                arguments_json: "{\"command\":\"secret\"}".to_owned(),
                working_directory: None,
            },
        );
        assert_eq!(
            project_event(&tool, &SearchProjectionPolicy::default()),
            Ok(EventProjection::Excluded(
                ProjectionExclusion::DisabledByPolicy
            ))
        );
    }

    #[test]
    fn finalized_reasoning_projects_ordered_parts_with_distinct_identities() {
        use bcode_session_models::{
            ReasoningActivityStatus, ReasoningContentKind, ReasoningContentRole, ReasoningPart,
        };

        let event = event(
            11,
            SessionEventKind::AssistantReasoningActivity {
                turn_id: "turn-1".to_owned(),
                activity: ReasoningActivity {
                    activity_id: "activity-1".to_owned(),
                    order: 2,
                    status: ReasoningActivityStatus::Completed,
                    parts: vec![
                        ReasoningPart {
                            part_id: "summary".to_owned(),
                            kind: ReasoningContentKind::Summary,
                            role: ReasoningContentRole::Milestone,
                            order: 0,
                            text: "first".to_owned(),
                        },
                        ReasoningPart {
                            part_id: "detail".to_owned(),
                            kind: ReasoningContentKind::Raw,
                            role: ReasoningContentRole::Detail,
                            order: 1,
                            text: "second".to_owned(),
                        },
                    ],
                    opaque: true,
                },
            },
        );
        let projection = project_event(
            &event,
            &SearchProjectionPolicy {
                reasoning: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project reasoning");
        let EventProjection::Records(records) = projection else {
            panic!("reasoning must produce records");
        };
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].record_id, "11:reasoning-2-0:0");
        assert_eq!(records[1].record_id, "11:reasoning-2-1:0");
        assert_eq!(records[0].locator.sequence, records[1].locator.sequence);
        assert!(!records[0].attributes.contains_key("opaque"));
    }

    #[test]
    fn assistant_response_segment_preserves_stable_segment_metadata() {
        let event = event(
            12,
            SessionEventKind::AssistantResponseSegment {
                turn_id: "turn-1".to_owned(),
                segment_id: "segment-1".to_owned(),
                segment_order: 3,
                text: "answer".to_owned(),
            },
        );
        let projection = project_event(&event, &SearchProjectionPolicy::default())
            .expect("project assistant segment");
        let EventProjection::Records(records) = projection else {
            panic!("assistant segment must produce a record");
        };
        assert_eq!(records[0].record_id, "12:assistant-segment-3:0");
        assert_eq!(
            records[0].attributes.get("segment_id").map(String::as_str),
            Some("segment-1")
        );
    }

    #[test]
    fn positioned_output_variants_reuse_existing_search_semantics() {
        let segment = event(
            12,
            SessionEventKind::PositionedAssistantResponseSegment {
                turn_id: "turn-1".to_owned(),
                output_position: bcode_session_models::TurnOutputPosition::new(4),
                segment_id: "segment-1".to_owned(),
                segment_order: 3,
                text: "answer".to_owned(),
            },
        );
        let EventProjection::Records(segment_records) =
            project_event(&segment, &SearchProjectionPolicy::default())
                .expect("project positioned assistant segment")
        else {
            panic!("positioned assistant segment must produce a record");
        };
        assert_eq!(segment_records[0].record_id, "12:assistant-segment-3:0");

        let tool = event(
            13,
            SessionEventKind::PositionedToolCallRequested {
                turn_id: "turn-1".to_owned(),
                output_position: bcode_session_models::TurnOutputPosition::new(5),
                tool_call_id: "call-shell".to_owned(),
                producer_plugin_id: Some("bcode.shell".to_owned()),
                tool_name: SHELL_RUN_TOOL_NAME.to_owned(),
                arguments_json: serde_json::json!({"command": "printf hello"}).to_string(),
                working_directory: Some(std::path::PathBuf::from("/workspace")),
            },
        );
        let EventProjection::Records(tool_records) =
            project_event(&tool, &SearchProjectionPolicy::default())
                .expect("project positioned tool request")
        else {
            panic!("positioned tool request must produce a record");
        };
        assert_eq!(tool_records[0].text.as_deref(), Some("printf hello"));
    }

    #[test]
    fn shell_command_projects_from_typed_arguments_without_generic_argument_policy() {
        let event = event(
            13,
            SessionEventKind::ToolCallRequested {
                tool_call_id: "call-shell".to_owned(),
                producer_plugin_id: Some("bcode.shell".to_owned()),
                tool_name: SHELL_RUN_TOOL_NAME.to_owned(),
                arguments_json: serde_json::json!({"command": "printf hello"}).to_string(),
                working_directory: Some(std::path::PathBuf::from("/workspace")),
            },
        );
        let projection = project_event(&event, &SearchProjectionPolicy::default())
            .expect("project shell command");
        let EventProjection::Records(records) = projection else {
            panic!("shell command must produce a record");
        };
        assert_eq!(records[0].content_kind, SearchContentKind::ShellCommand);
        assert_eq!(records[0].field, Some(SearchField::Command));
        assert_eq!(records[0].text.as_deref(), Some("printf hello"));
        assert_eq!(
            records[0]
                .attributes
                .get("working_directory")
                .map(String::as_str),
            Some("/workspace")
        );
    }

    #[test]
    fn shell_captured_output_projects_stdout_and_stderr_only_when_enabled() {
        let metadata = serde_json::json!({
            "mode": "captured",
            "exit_code": 1,
            "timed_out": false,
            "cancelled": false,
            "duration_ms": 25,
            "stdout": "out",
            "stderr": "error",
            "stdout_truncated": false,
            "stderr_truncated": true,
            "stdout_bytes": 3,
            "stderr_bytes": 99
        });
        let event = event(
            14,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-shell".to_owned(),
                    model_output: "model summary".to_owned(),
                    is_error: true,
                    presentation: None,
                    result: Some(ToolInvocationResult::Artifact {
                        artifact: Box::new(bcode_session_models::ToolArtifact {
                            artifact_id: "shell-result".to_owned(),
                            producer_plugin_id: "bcode.shell".to_owned(),
                            schema: SHELL_RUN_SCHEMA.to_owned(),
                            schema_version: SHELL_RUN_SCHEMA_VERSION,
                            tool_call_id: Some("call-shell".to_owned()),
                            title: None,
                            metadata,
                            refs: Vec::new(),
                        }),
                    }),
                    content: Vec::new(),
                },
            },
        );
        assert_eq!(
            project_event(&event, &SearchProjectionPolicy::default()),
            Ok(EventProjection::Excluded(
                ProjectionExclusion::DisabledByPolicy
            ))
        );
        let projection = project_event(
            &event,
            &SearchProjectionPolicy {
                shell_output: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project shell output");
        let EventProjection::Records(records) = projection else {
            panic!("shell output must produce records");
        };
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].field, Some(SearchField::StandardOutput));
        assert_eq!(records[1].field, Some(SearchField::StandardError));
        assert_eq!(records[0].source_bytes, 3);
        assert_eq!(records[0].source_range_start, Some(0));
        assert_eq!(records[0].source_range_end, Some(3));
        assert!(!records[0].truncated);
        assert_eq!(records[1].source_bytes, 99);
        assert_eq!(records[1].source_range_start, Some(0));
        assert_eq!(records[1].source_range_end, Some(5));
        assert!(records[1].truncated);
        assert_eq!(records[1].normalized_bytes, 5);
        assert_eq!(records[1].indexed_bytes, 5);
        assert_eq!(
            records[0].attributes.get("stream").map(String::as_str),
            Some("stdout")
        );
        assert_eq!(
            records[1].attributes.get("stream").map(String::as_str),
            Some("stderr")
        );
        assert_eq!(records[0].record_id, "14:shell-stdout:0");
        assert_eq!(records[1].record_id, "14:shell-stderr:0");
        assert_eq!(
            records[1]
                .attributes
                .get("retained_source_bytes")
                .map(String::as_str),
            Some("5")
        );
        assert_eq!(
            records[0].attributes.get("exit_code").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            records[0]
                .attributes
                .get("source_truncated")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn sensitive_metadata_categories_are_independently_gated_and_allowlisted() {
        let permission = event(
            20,
            SessionEventKind::PermissionRequested {
                permission_id: "permission-1".to_owned(),
                tool_call_id: "call-1".to_owned(),
                producer_plugin_id: Some("plugin".to_owned()),
                tool_name: "filesystem.write".to_owned(),
                arguments_json: r#"{"secret":"do-not-index"}"#.to_owned(),
                batch: None,
                policy_source: Some("agent-policy".to_owned()),
                policy_reason: Some("requires approval".to_owned()),
                owner: None,
            },
        );
        assert_eq!(
            project_event(&permission, &SearchProjectionPolicy::default()),
            Ok(EventProjection::Excluded(
                ProjectionExclusion::DisabledByPolicy
            ))
        );
        let projection = project_event(
            &permission,
            &SearchProjectionPolicy {
                permissions: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project permission");
        let EventProjection::Records(records) = projection else {
            panic!("permission must produce one record");
        };
        assert_eq!(records[0].content_kind, SearchContentKind::Permission);
        assert!(
            !records[0]
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("secret")
        );

        let runtime = event(
            21,
            SessionEventKind::RuntimeWorkProgress {
                work_id: bcode_session_models::WorkId::new("work-1"),
                message: "indexing session".to_owned(),
                progress_at_ms: Some(123),
                completed_units: Some(2),
                total_units: Some(4),
            },
        );
        let projection = project_event(
            &runtime,
            &SearchProjectionPolicy {
                runtime_diagnostics: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project runtime diagnostic");
        let EventProjection::Records(records) = projection else {
            panic!("runtime diagnostic must produce one record");
        };
        assert_eq!(
            records[0].content_kind,
            SearchContentKind::RuntimeDiagnostic
        );
        assert_eq!(
            records[0]
                .attributes
                .get("completed_units")
                .map(String::as_str),
            Some("2")
        );
    }

    #[test]
    fn reserved_observation_details_never_enter_search_projection() {
        let source = event(
            22,
            SessionEventKind::TraceEvent {
                trace: Box::new(bcode_session_models::SessionTraceEvent {
                    timestamp_ms: 123,
                    turn_id: Some("turn-1".to_owned()),
                    phase: bcode_session_models::SessionTracePhase::ModelProviderEvent,
                    payload: bcode_session_models::SessionTracePayload::ProviderEvent {
                        event_type: bcode_session_models::REQUEST_CONTEXT_OBSERVATION_EVENT_TYPE
                            .to_owned(),
                        detail: Some("private/locator-and-untrusted-diagnostic".to_owned()),
                    },
                }),
            },
        );
        let projected = project_event(
            &source,
            &SearchProjectionPolicy {
                trace_metadata: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        );
        let encoded = format!("{projected:?}");
        assert!(!encoded.contains("private/locator"));
        assert!(!encoded.contains("untrusted-diagnostic"));
    }

    #[test]
    fn trace_and_artifact_projection_excludes_blob_paths_and_opaque_metadata() {
        let trace = event(
            22,
            SessionEventKind::TraceEvent {
                trace: Box::new(bcode_session_models::SessionTraceEvent {
                    timestamp_ms: 123,
                    turn_id: Some("turn-1".to_owned()),
                    phase: bcode_session_models::SessionTracePhase::ModelRequestBuilt,
                    payload: bcode_session_models::SessionTracePayload::ModelRequestBuilt {
                        provider: "provider".to_owned(),
                        model: "model".to_owned(),
                        agent_id: "agent".to_owned(),
                        message_count: 1,
                        tool_count: 1,
                        system_prompt_chars: 10,
                        prompt_cache_mode: "none".to_owned(),
                        conversation_reuse_mode: "none".to_owned(),
                        uses_previous_provider_response: false,
                        metadata: BTreeMap::from([(
                            "secret".to_owned(),
                            "do-not-index".to_owned(),
                        )]),
                        request: Some(bcode_session_models::TraceBlobRef {
                            sha256: "digest".to_owned(),
                            path: "/secret/request.json".to_owned(),
                            content_type: "application/json".to_owned(),
                            byte_len: 100,
                            redaction: bcode_session_models::TraceRedaction::Automatic,
                            completeness: bcode_session_models::TraceBlobCompleteness::Complete,
                        }),
                    },
                }),
            },
        );
        let trace_projection = project_event(
            &trace,
            &SearchProjectionPolicy {
                trace_metadata: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project trace metadata");
        let EventProjection::Records(trace_records) = trace_projection else {
            panic!("trace must produce one record");
        };
        let encoded = serde_json::to_string(&trace_records).expect("encode trace records");
        assert!(!encoded.contains("do-not-index"));
        assert!(!encoded.contains("/secret/request.json"));

        let artifact = event(
            23,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-1".to_owned(),
                    model_output: "visible model output".to_owned(),
                    is_error: false,
                    presentation: None,
                    result: Some(ToolInvocationResult::Artifact {
                        artifact: Box::new(bcode_session_models::ToolArtifact {
                            artifact_id: "artifact-1".to_owned(),
                            producer_plugin_id: "plugin".to_owned(),
                            schema: "example.artifact".to_owned(),
                            schema_version: 1,
                            tool_call_id: Some("call-1".to_owned()),
                            title: Some("Report".to_owned()),
                            metadata: serde_json::json!({"secret": "do-not-index"}),
                            refs: vec![bcode_session_models::ToolArtifactRef {
                                key: "payload".to_owned(),
                                content_type: Some("text/plain".to_owned()),
                                storage_uri: Some("file:///secret/artifact".to_owned()),
                                byte_len: Some(100),
                                metadata: None,
                            }],
                        }),
                    }),
                    content: Vec::new(),
                },
            },
        );
        let artifact_projection = project_event(
            &artifact,
            &SearchProjectionPolicy {
                artifact_metadata: ProjectionContentPolicy::Include,
                ..SearchProjectionPolicy::default()
            },
        )
        .expect("project artifact metadata");
        let EventProjection::Records(artifact_records) = artifact_projection else {
            panic!("artifact must produce one record");
        };
        let encoded = serde_json::to_string(&artifact_records).expect("encode artifact records");
        assert!(!encoded.contains("do-not-index"));
        assert!(!encoded.contains("file:///secret/artifact"));
        assert!(!encoded.contains("visible model output"));
    }

    fn artifact_result(
        sequence: u64,
        schema: &str,
        metadata: serde_json::Value,
        is_error: bool,
    ) -> SessionEvent {
        event(
            sequence,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-1".to_owned(),
                    model_output: "visible model output".to_owned(),
                    is_error,
                    presentation: None,
                    result: Some(ToolInvocationResult::Artifact {
                        artifact: Box::new(bcode_session_models::ToolArtifact {
                            artifact_id: "artifact-1".to_owned(),
                            producer_plugin_id: "plugin".to_owned(),
                            schema: schema.to_owned(),
                            schema_version: 1,
                            tool_call_id: Some("call-1".to_owned()),
                            title: Some("Report".to_owned()),
                            metadata,
                            refs: vec![bcode_session_models::ToolArtifactRef {
                                key: "payload".to_owned(),
                                content_type: Some("text/plain".to_owned()),
                                storage_uri: Some("file:///secret/artifact".to_owned()),
                                byte_len: Some(100),
                                metadata: Some(serde_json::json!({"ref": "do-not-index"})),
                            }],
                        }),
                    }),
                    content: Vec::new(),
                },
            },
        )
    }

    fn projected(event: &SessionEvent, kinds: &[SearchContentKind]) -> Vec<SessionSearchRecord> {
        let policy = SearchProjectionPolicy::for_content_kinds(
            &kinds.iter().copied().collect::<BTreeSet<_>>(),
        );
        match project_event(event, &policy).expect("project artifact result") {
            EventProjection::Records(records) => records,
            EventProjection::Excluded(_) => Vec::new(),
        }
    }

    #[test]
    fn artifact_results_project_their_output_next_to_their_metadata() {
        use SearchContentKind::{ArtifactMetadata, ShellOutput, ToolError, ToolOutput};
        let kinds = |event: &SessionEvent, allowed: &[SearchContentKind]| {
            projected(event, allowed)
                .into_iter()
                .map(|record| record.content_kind)
                .collect::<Vec<_>>()
        };

        let private = serde_json::json!({"secret": "do-not-index"});
        let generic = artifact_result(23, "example.artifact", private.clone(), false);
        assert_eq!(
            kinds(&generic, &[ArtifactMetadata, ToolOutput]),
            [ArtifactMetadata, ToolOutput]
        );
        assert_eq!(kinds(&generic, &[ToolOutput]), [ToolOutput]);
        assert_eq!(kinds(&generic, &[ArtifactMetadata]), [ArtifactMetadata]);
        assert_eq!(kinds(&generic, &[ShellOutput]), []);

        let failed = artifact_result(24, "example.artifact", private, true);
        assert_eq!(
            kinds(&failed, &[ArtifactMetadata]),
            [ArtifactMetadata, ToolError]
        );

        let shell = artifact_result(
            25,
            SHELL_RUN_SCHEMA,
            serde_json::json!({
                "mode": "terminal",
                "exit_code": 0,
                "timed_out": false,
                "cancelled": false,
                "output_tail": "shell text",
                "output_truncated": false,
                "private": "do-not-index"
            }),
            false,
        );
        assert_eq!(kinds(&shell, &[ShellOutput]), [ShellOutput]);
        assert_eq!(
            kinds(&shell, &[ArtifactMetadata, ShellOutput]),
            [ArtifactMetadata, ShellOutput]
        );
        assert_eq!(kinds(&shell, &[ToolOutput]), []);

        for event in [&generic, &failed, &shell] {
            let records = projected(event, &[ArtifactMetadata, ShellOutput, ToolOutput]);
            assert_eq!(
                records
                    .iter()
                    .map(|record| record.record_id.as_str())
                    .collect::<BTreeSet<_>>()
                    .len(),
                records.len()
            );
            let encoded = serde_json::to_string(&records).expect("encode records");
            assert!(!encoded.contains("do-not-index"));
            assert!(!encoded.contains("file:///secret/artifact"));
        }
    }

    #[test]
    fn records_name_the_role_of_messages_and_the_status_of_tool_results() {
        let attribute = |kind, name: &str| {
            let policy =
                SearchProjectionPolicy::for_content_kinds(&BTreeSet::from(SearchContentKind::ALL));
            match project_event(&event(30, kind), &policy).expect("projection") {
                EventProjection::Records(records) => records[0].attributes.get(name).cloned(),
                EventProjection::Excluded(reason) => panic!("excluded: {reason:?}"),
            }
        };
        let text = "text".to_owned();
        for (kind, role) in [
            (
                SessionEventKind::AssistantMessage { text: text.clone() },
                "assistant",
            ),
            (
                SessionEventKind::SystemMessage { text: text.clone() },
                "system",
            ),
            (
                SessionEventKind::AssistantReasoningMessage { text: text.clone() },
                "reasoning",
            ),
        ] {
            assert_eq!(attribute(kind, "role").as_deref(), Some(role));
        }
        for (is_error, status) in [(true, "failed"), (false, "completed")] {
            let record = bcode_session_models::ToolInvocationResultRecord {
                invocation_id: "call-1".to_owned(),
                model_output: text.clone(),
                is_error,
                presentation: None,
                result: None,
                content: Vec::new(),
            };
            let kind = SessionEventKind::ToolInvocationResultRecorded { record };
            assert_eq!(attribute(kind.clone(), "role"), None);
            assert_eq!(attribute(kind, "tool_status").as_deref(), Some(status));
        }
        for (stage, status) in [
            (ToolInvocationLifecycleStage::Failed, "failed"),
            (ToolInvocationLifecycleStage::Cancelled, "cancelled"),
        ] {
            let kind = SessionEventKind::ToolInvocationLifecycle {
                event: bcode_session_models::ToolInvocationLifecycleEvent {
                    invocation_id: "call-1".to_owned(),
                    stage,
                    sequence: 1,
                    message: Some(text.clone()),
                    metadata: serde_json::Value::Null,
                },
            };
            assert_eq!(attribute(kind, "tool_status").as_deref(), Some(status));
        }
    }

    #[test]
    fn content_can_pass_the_facts_of_its_own_records() {
        use bcode_session_models::{SessionTraceEvent, SessionTracePayload, SessionTracePhase};

        let tool_call =
            |tool_name: &str, arguments_json: &str| SessionEventKind::ToolCallRequested {
                tool_call_id: "call-1".to_owned(),
                tool_name: tool_name.to_owned(),
                arguments_json: arguments_json.to_owned(),
                working_directory: None,
                producer_plugin_id: None,
            };
        let trace = |payload| SessionEventKind::TraceEvent {
            trace: Box::new(SessionTraceEvent {
                timestamp_ms: 1,
                turn_id: None,
                phase: SessionTracePhase::ToolInvocationStarted,
                payload,
            }),
        };
        let result = |is_error| SessionEventKind::ToolInvocationResultRecorded {
            record: bcode_session_models::ToolInvocationResultRecord {
                invocation_id: "call-1".to_owned(),
                model_output: "text".to_owned(),
                is_error,
                presentation: None,
                result: None,
                content: Vec::new(),
            },
        };
        let policy =
            SearchProjectionPolicy::for_content_kinds(&BTreeSet::from(SearchContentKind::ALL));
        for (kind, content) in [
            (
                SessionEventKind::AssistantMessage {
                    text: "text".to_owned(),
                },
                SearchContentKind::AssistantMessage,
            ),
            (result(true), SearchContentKind::ToolError),
            (result(false), SearchContentKind::ToolOutput),
            (
                tool_call(SHELL_RUN_TOOL_NAME, r#"{"command":"ls"}"#),
                SearchContentKind::ShellCommand,
            ),
            (
                tool_call("filesystem.read", "{}"),
                SearchContentKind::ToolArguments,
            ),
            (
                trace(SessionTracePayload::ToolInvocationStarted {
                    tool_call_id: "call-1".to_owned(),
                    plugin_id: "plugin".to_owned(),
                    tool_name: "filesystem.read".to_owned(),
                    side_effect: "none".to_owned(),
                    requires_permission: false,
                    arguments: None,
                }),
                SearchContentKind::TraceMetadata,
            ),
            (
                trace(SessionTracePayload::ToolPolicyEvaluated {
                    tool_call_id: "call-1".to_owned(),
                    agent_id: "agent".to_owned(),
                    decision: "allow".to_owned(),
                    reason: None,
                }),
                SearchContentKind::TraceMetadata,
            ),
        ] {
            let EventProjection::Records(records) =
                project_event(&event(30, kind), &policy).expect("projection")
            else {
                panic!("no records of {content:?}");
            };
            let record = &records[0];
            assert_eq!(record.content_kind, content);
            let fact = |name: &str| record.attributes.get(name).cloned().into_iter().collect();
            let filters = SessionSearchFilters {
                roles: SearchMessageRole::ALL
                    .into_iter()
                    .filter(|role| {
                        record
                            .attributes
                            .get("role")
                            .is_some_and(|r| r == role.name())
                    })
                    .collect(),
                tool_names: fact("tool_name"),
                tool_statuses: fact("tool_status"),
                providers: fact("provider"),
                models: fact("model"),
                agents: fact("agent"),
                ..SessionSearchFilters::default()
            };
            assert_ne!(filters, SessionSearchFilters::default());
            assert!(content_can_pass(content, &filters), "{filters:?}");
        }
    }

    #[test]
    fn finalized_tool_errors_are_projected_without_raw_structured_payloads() {
        let event = event(
            9,
            SessionEventKind::ToolInvocationResultRecorded {
                record: bcode_session_models::ToolInvocationResultRecord {
                    invocation_id: "call-1".to_owned(),
                    model_output: "\u{1b}[31mfailed\u{1b}[0m".to_owned(),
                    is_error: true,
                    presentation: None,
                    result: Some(ToolInvocationResult::Json {
                        value: "{\"secret\":true}".to_owned(),
                    }),
                    content: Vec::new(),
                },
            },
        );
        let projection =
            project_event(&event, &SearchProjectionPolicy::default()).expect("project tool error");
        let EventProjection::Records(records) = projection else {
            panic!("tool error must produce a record");
        };
        assert_eq!(records[0].text.as_deref(), Some("failed"));
        assert_eq!(records[0].content_kind, SearchContentKind::ToolError);
        assert_eq!(
            records[0].attributes.get("result_kind").map(String::as_str),
            Some("json")
        );
        assert!(
            !records[0]
                .attributes
                .values()
                .any(|value| value.contains("secret"))
        );
    }
}
