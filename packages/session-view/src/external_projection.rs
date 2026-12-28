//! Native-like projection of managed external harness events.
//!
//! Each canonical external event is projected into ordinary renderer-neutral transcript effects:
//! user and assistant messages, reasoning activities, observed native tool cards, usage, compact
//! notices, and pending native interactions. Native text, reasoning, tool input and tool output
//! are untrusted display content. Nothing here dispatches Bcode tools, grants permission, enters
//! model context, or authorizes a native response; the daemon rechecks every response.
//!
//! The generic literal fallback (`external::canonical_external_text` and
//! `external::external_fallback_blocks`) remains available for renderers that cannot adapt these
//! items.

use bcode_harness_models::{
    HarnessCapabilities, HarnessCapability, HarnessFailure, HarnessInstance, HarnessInteraction,
    HarnessInteractionKind, HarnessObservation, HarnessObservationKind, HarnessPlacement,
    HarnessReconciliation, HarnessSupportLevel,
};
use bcode_session_models::external_backend::{ExternalBackendEnvelope, ExternalBackendRecord};
use bcode_session_models::external_harness::{
    ExternalHarnessOperation, ExternalHarnessOperationRecord as Record, ExternalHarnessRequest,
    ExternalHarnessRequestKind, ExternalHarnessResponseKind as Response,
};
use bcode_session_models::{SessionEvent, SessionEventKind, SessionTokenUsage};
use bcode_session_view_models::external::{
    ExternalInteractionView, ExternalProvenanceView, ManagedModelSource,
};
use std::fmt::Write as _;

use crate::external::{ExternalInteractionAvailability, external_interaction};

/// Label used when no harness display name is known.
pub const EXTERNAL_HARNESS_FALLBACK_LABEL: &str = "External harness";

/// Most pending native interactions retained by one view.
pub const MAX_PENDING_EXTERNAL_INTERACTIONS: usize = 16;

/// Longest prompt excerpt included in a compact interaction notice, in characters.
const NOTICE_PROMPT_CHARS: usize = 160;

/// Derive a generic display name from a harness plugin identifier.
///
/// The last dotted/slashed segment is used, generic `plugin`/`harness` suffix words are removed,
/// and the remaining words are title-cased (`bcode.claude-code` becomes `Claude Code`). No vendor
/// is special-cased; an identifier without usable words yields
/// [`EXTERNAL_HARNESS_FALLBACK_LABEL`].
#[must_use]
pub fn harness_display_label(plugin_id: &str) -> String {
    let segment = plugin_id
        .rsplit(['.', '/', ':'])
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or_default();
    let mut words = segment
        .split(['-', '_', ' '])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    while words.len() > 1
        && words.last().is_some_and(|word| {
            word.eq_ignore_ascii_case("plugin") || word.eq_ignore_ascii_case("harness")
        })
    {
        words.pop();
    }
    let label = words
        .iter()
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect::<String>()
            })
        })
        .collect::<Vec<_>>()
        .join(" ");
    if label.is_empty() || label.chars().any(char::is_control) {
        EXTERNAL_HARNESS_FALLBACK_LABEL.to_owned()
    } else {
        label
    }
}

/// One renderer-neutral transcript or state effect of a canonical external event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalEffect {
    /// The user's own submitted input.
    User {
        /// Stable transcript item identity.
        id: String,
        /// Submitted text.
        text: String,
        /// Whether the input steers an in-flight native turn.
        steering: bool,
        /// Bcode agent announced to the native agent with this input, if any.
        agent: Option<String>,
    },
    /// The native agent summarized earlier turns; context the host added there is gone.
    ContextCompacted,
    /// Untrusted native assistant text rendered as markdown.
    Assistant {
        /// Stable transcript item identity (shared with the live stream when segmented).
        id: String,
        /// Complete segment text.
        text: String,
        /// Whether a live stream with the same identity must be terminalized.
        segmented: bool,
    },
    /// Native result text, shown only when it does not repeat the latest assistant text.
    Result {
        /// Stable transcript item identity.
        id: String,
        /// Result text.
        text: String,
    },
    /// Completed native reasoning.
    Reasoning {
        /// Synthetic turn identity.
        turn_id: String,
        /// Activity and part identity.
        activity_id: String,
        /// Readable text; empty for opaque reasoning.
        text: String,
        /// Whether the producer withheld readable reasoning.
        opaque: bool,
    },
    /// An observed native tool started or changed; never dispatched by Bcode.
    ToolStarted {
        /// Generation-scoped observed tool identity.
        tool_call_id: String,
        /// Native tool name.
        name: String,
        /// Bounded compact JSON input, for display only.
        input_json: Option<String>,
        /// Harness plugin that observed the tool.
        plugin_id: Option<String>,
    },
    /// Output reported for an observed native tool.
    ToolFinished {
        /// Generation-scoped observed tool identity.
        tool_call_id: String,
        /// Bounded untrusted output.
        output: String,
        /// Whether the native tool reported an error.
        is_error: bool,
        /// Whether the producer omitted part of the output.
        truncated: bool,
    },
    /// Display-only native usage.
    Usage(Box<SessionTokenUsage>),
    /// Compact system notice.
    Notice {
        /// Stable transcript item identity.
        id: String,
        /// Friendly literal text.
        text: String,
    },
    /// A native question awaits an answer: its card hosts the question controls in the
    /// transcript until it is answered.
    QuestionAsked {
        /// Transcript identity of the question card.
        id: String,
        /// Identity of the interaction surface the card hosts.
        interaction_id: String,
        /// The question and its options.
        text: String,
    },
    /// The native process connection of `generation` ended (or resumed, when `ended` is false).
    NativeConnection {
        /// Ownership generation the page reported.
        generation: u64,
        /// Whether the connection ended.
        ended: bool,
    },
    /// A native question was answered; its card shows the answer in place of the prompt to
    /// answer.
    QuestionAnswered {
        /// Transcript identity of the question card.
        id: String,
        /// The answer as sent.
        answer: String,
    },
    /// A native interaction now awaits a response.
    InteractionRequested(Box<ExternalInteractionView>),
    /// A native interaction was answered, or withdrawn by the native harness.
    InteractionResolved {
        /// Ownership generation of the interaction.
        generation: u64,
        /// Native request identity.
        request_id: String,
    },
}

/// The complete projection of one canonical external event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalProjection {
    /// Highest ownership generation carried by the event.
    pub generation: Option<u64>,
    /// Harness display label derived from the event's instance, when present.
    pub label: Option<String>,
    /// Native capabilities retained by a configuration record.
    pub capabilities: Option<HarnessCapabilities>,
    /// Native model identity the event establishes for the conversation; the latest evidence
    /// within the event wins.
    pub model: Option<(String, ManagedModelSource)>,
    /// Native requests this event denies, which the next message tells the native agent.
    pub denials: Vec<ProjectedDenial>,
    /// Whether this event sends a message to the native agent (which tells it earlier denials).
    pub submitted: bool,
    /// Ordered effects.
    pub effects: Vec<ExternalEffect>,
}

/// One native request denied by an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedDenial {
    /// The approval's request identity.
    pub request_id: String,
    /// The native tool, when the event names it.
    pub tool: Option<String>,
    /// Why it was denied.
    pub reason: String,
}

/// View state that informs, but never authorizes, a projection.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExternalProjectionContext<'a> {
    /// Last known harness display label.
    pub label: Option<&'a str>,
    /// Last retained native capabilities.
    pub capabilities: Option<&'a HarnessCapabilities>,
    /// Highest ownership generation already observed.
    pub generation: Option<u64>,
    /// Last known model of the conversation.
    pub model: Option<&'a str>,
}

struct Builder<'a> {
    context: ExternalProjectionContext<'a>,
    sequence: u64,
    projection: ExternalProjection,
    /// Approvals in the page being projected that the host answered for the user.
    host_decisions: Vec<bcode_session_models::external_harness::HostApprovalDecision>,
}

impl Builder<'_> {
    fn label(&self) -> &str {
        self.projection
            .label
            .as_deref()
            .or(self.context.label)
            .unwrap_or(EXTERNAL_HARNESS_FALLBACK_LABEL)
    }

    fn observe_instance(&mut self, instance: &HarnessInstance) {
        self.projection.label = Some(harness_display_label(&instance.plugin_id));
    }

    fn observe_generation(&mut self, generation: u64) {
        self.projection.generation = Some(
            self.projection
                .generation
                .map_or(generation, |current| current.max(generation)),
        );
    }

    fn observe_reported_model(&mut self, observation: &HarnessObservation) {
        if let HarnessObservationKind::Usage {
            model: Some(model), ..
        } = &observation.kind
        {
            self.projection.model = Some((model.clone(), ManagedModelSource::Reported));
        }
    }

    fn current_generation(&self) -> Option<u64> {
        match (self.context.generation, self.projection.generation) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (left, right) => left.or(right),
        }
    }

    fn notice(&mut self, text: String) {
        let index = self.projection.effects.len();
        self.projection.effects.push(ExternalEffect::Notice {
            id: format!("external-event:{}:{index}", self.sequence),
            text,
        });
    }

    fn submission(&mut self, submission: &bcode_harness_models::HarnessSubmission) {
        self.observe_generation(submission.generation);
        self.projection.submitted = true;
        if submission.text.trim().is_empty() {
            return;
        }
        let (agent, text) = split_agent_block(split_host_note(&submission.text));
        self.projection.effects.push(ExternalEffect::User {
            id: format!(
                "external-submission:{}:{}",
                submission.generation, submission.submission_id
            ),
            text: text.to_owned(),
            steering: matches!(submission.placement, HarnessPlacement::Steer { .. }),
            agent: agent.map(ToOwned::to_owned),
        });
    }

    fn resolved(&mut self, generation: u64, request_id: &str) {
        self.projection
            .effects
            .push(ExternalEffect::InteractionResolved {
                generation,
                request_id: request_id.to_owned(),
            });
    }
}

/// The composer submission whose canonical user message `event` projects, with native resend
/// suffixes removed so it names the identity the composer staged.
///
/// The event is not validated: a malformed one can name a submission although
/// [`project_external_event`] rejects it and no user message appears.
#[must_use]
pub fn projected_submission_id(event: &SessionEvent) -> Option<&str> {
    let submission = match &event.kind {
        SessionEventKind::ExternalHarnessOperation { operation } => match &operation.record {
            Record::DeliveryClaimed { request } => match &request.kind {
                ExternalHarnessRequestKind::Submit { submission, .. } => submission,
                _ => return None,
            },
            _ => return None,
        },
        SessionEventKind::ExternalSubmissionAccepted { submission, .. } => submission,
        _ => return None,
    };
    Some(original_submission_id(&submission.submission_id))
}

/// Foreground progress of a managed native turn, as display evidence only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalActivity {
    /// Input was delivered or the native turn is running without more specific evidence.
    Working,
    /// The native model is reasoning.
    Thinking,
    /// The native model is writing its reply.
    Responding,
    /// The native harness is running one of its own tools.
    Tool {
        /// Native tool name.
        name: String,
    },
    /// A native worker reported activity during the foreground turn, not a new owned session.
    Subagent {
        /// Bounded display evidence; never interpret this text as a lifecycle transition.
        detail: String,
    },
    /// Running snapshot without new work evidence.
    RunningSnapshot,
    /// The native harness is waiting for the user to answer a prompt.
    Attention,
    /// The foreground native turn ended or the native process stopped.
    Idle,
}

/// The foreground progress `event` reports for a managed native turn, if any.
///
/// Within an observation page the latest observation wins. The page's own status snapshot ends
/// foreground progress when the native process disconnected or the turn was interrupted, and
/// otherwise only fills in for a page without progress evidence: an idle snapshot can be
/// taken between delivery and the native turn starting, so it never overrides observations.
#[must_use]
pub fn external_activity(event: &SessionEvent) -> Option<ExternalActivity> {
    let SessionEventKind::ExternalHarnessOperation { operation } = &event.kind else {
        return None;
    };
    match &operation.record {
        Record::DeliveryClaimed { request } => {
            matches!(request.kind, ExternalHarnessRequestKind::Submit { .. })
                .then_some(ExternalActivity::Working)
        }
        Record::DeliveryCompleted { request, response } => {
            let failed = matches!(response.kind, Response::Failure(_));
            (failed && matches!(request.kind, ExternalHarnessRequestKind::Submit { .. }))
                .then_some(ExternalActivity::Idle)
        }
        Record::TransportReleased { .. } => Some(ExternalActivity::Idle),
        Record::ObservationPage {
            page,
            host_decisions,
            ..
        } => {
            use bcode_harness_models::{HarnessActivity, HarnessConnectivity};
            let status = &page.status;
            if status.connectivity == HarnessConnectivity::Disconnected
                || status.activity == HarnessActivity::Interrupted
            {
                return Some(ExternalActivity::Idle);
            }
            page.observations
                .iter()
                .rev()
                .find_map(|observation| match &observation.kind {
                    // The host answers it: nothing waits on the user.
                    HarnessObservationKind::Interaction { interaction }
                        if host_decisions
                            .iter()
                            .any(|decision| decision.request_id == interaction.request_id) =>
                    {
                        Some(ExternalActivity::Working)
                    }
                    HarnessObservationKind::Subagent { status: detail, .. }
                        if status.activity == HarnessActivity::Running =>
                    {
                        Some(ExternalActivity::Subagent {
                            detail: detail
                                .chars()
                                .filter(|c| !c.is_control())
                                .take(160)
                                .collect(),
                        })
                    }
                    kind => observation_activity(kind),
                })
                .or_else(|| {
                    (status.activity == HarnessActivity::Running)
                        .then_some(ExternalActivity::RunningSnapshot)
                })
        }
        Record::Configured { .. } | Record::RecoveryPrepared { .. } => None,
    }
}

fn observation_activity(kind: &HarnessObservationKind) -> Option<ExternalActivity> {
    use bcode_harness_models::HarnessActivity;
    match kind {
        HarnessObservationKind::SubmissionAccepted { .. }
        | HarnessObservationKind::SubmissionConsumed { .. }
        | HarnessObservationKind::ToolResult { .. }
        | HarnessObservationKind::InteractionWithdrawn { .. } => Some(ExternalActivity::Working),
        HarnessObservationKind::Reasoning { .. } => Some(ExternalActivity::Thinking),
        HarnessObservationKind::Text { .. } => Some(ExternalActivity::Responding),
        HarnessObservationKind::Tool { name, .. } => {
            Some(ExternalActivity::Tool { name: name.clone() })
        }
        HarnessObservationKind::Interaction { .. } => Some(ExternalActivity::Attention),
        HarnessObservationKind::Result { .. }
        | HarnessObservationKind::SubmissionResultObserved { .. }
        | HarnessObservationKind::NativeTurnTerminal { .. }
        | HarnessObservationKind::Settlement { .. } => Some(ExternalActivity::Idle),
        HarnessObservationKind::Status { status } => match status.activity {
            HarnessActivity::Idle | HarnessActivity::Settled | HarnessActivity::Interrupted => {
                Some(ExternalActivity::Idle)
            }
            HarnessActivity::Running | HarnessActivity::Unknown => None,
        },
        HarnessObservationKind::Execution { .. }
        | HarnessObservationKind::BindingConfirmed { .. }
        | HarnessObservationKind::Usage { .. }
        | HarnessObservationKind::Subagent { .. }
        | HarnessObservationKind::Diagnostic { .. }
        | HarnessObservationKind::Vendor { .. } => None,
    }
}

/// What marks the submission identity of a native resend, before the number of the resend.
const RESEND_SUFFIX: &str = ".retry";

/// A native resend's submission identity without its resend suffixes.
#[must_use]
pub fn original_submission_id(mut id: &str) -> &str {
    while let Some(original) = id
        .trim_end_matches(|digit: char| digit.is_ascii_digit())
        .strip_suffix(RESEND_SUFFIX)
    {
        id = original;
    }
    id
}

/// The submission identity of the resend after `id`. However often an input is sent again, its
/// identity stays short, and [`original_submission_id`] finds the first one.
#[must_use]
pub fn next_resend_submission_id(id: &str) -> String {
    let original = original_submission_id(id);
    let resends = id[original.len()..]
        .rsplit(RESEND_SUFFIX)
        .next()
        .and_then(|number| number.parse::<u64>().ok())
        // Earlier versions repeated the suffix instead of counting.
        .unwrap_or_else(|| id[original.len()..].matches(RESEND_SUFFIX).count() as u64);
    format!("{original}{RESEND_SUFFIX}{}", resends.saturating_add(1))
}

/// Whether `item_id` is the canonical user message of composer submission `submission_id`.
#[must_use]
pub fn is_submission_item(item_id: &str, submission_id: &str) -> bool {
    item_id
        .strip_prefix("external-submission:")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(_, id)| original_submission_id(id) == submission_id)
}

/// Project one canonical external event into native-like effects.
///
/// # Errors
/// Rejects malformed reserved envelopes or invalid canonical operations, bindings, or
/// observations without exposing raw protocol content.
pub fn project_external_event(
    event: &SessionEvent,
    context: ExternalProjectionContext<'_>,
) -> Result<ExternalProjection, String> {
    let mut builder = Builder {
        context,
        sequence: event.sequence,
        projection: ExternalProjection::default(),
        host_decisions: Vec::new(),
    };
    if let SessionEventKind::ExternalHarnessOperation { operation } = &event.kind {
        project_operation(&mut builder, operation)?;
        return Ok(builder.projection);
    }
    let Some(envelope) = ExternalBackendEnvelope::from_event(event)? else {
        return Ok(builder.projection);
    };
    builder.observe_generation(envelope.record.generation());
    match &envelope.record {
        ExternalBackendRecord::Binding { instance, binding } => {
            instance.validate().map_err(|error| error.to_string())?;
            binding.validate().map_err(|error| error.to_string())?;
            builder.observe_instance(instance);
            let text = format!("{} session connected", builder.label());
            builder.notice(text);
        }
        ExternalBackendRecord::Observation { observation } => {
            project_observation(&mut builder, observation, None)?;
        }
        ExternalBackendRecord::Submission { submission } => builder.submission(submission),
        ExternalBackendRecord::Receipt { .. } => {}
        ExternalBackendRecord::Response { response, .. } => {
            builder.resolved(response.generation, &response.request_id);
        }
    }
    Ok(builder.projection)
}

fn project_operation(
    builder: &mut Builder<'_>,
    operation: &ExternalHarnessOperation,
) -> Result<(), String> {
    operation.validate()?;
    builder.observe_generation(operation.owner.generation);
    match &operation.record {
        Record::Configured {
            instance,
            capabilities,
            ..
        } => {
            builder.observe_instance(instance);
            builder.projection.capabilities = Some((**capabilities).clone());
        }
        // Process lifecycle is plumbing: a released process resumes transparently when the
        // conversation is reopened, so neither event belongs in the transcript. A release
        // still ends that generation's native connection, which is what makes a client
        // resume it.
        Record::TransportReleased { .. } => {
            builder
                .projection
                .effects
                .push(ExternalEffect::NativeConnection {
                    generation: operation.owner.generation,
                    ended: true,
                });
        }
        Record::RecoveryPrepared { .. } => {}
        Record::DeliveryClaimed { request } => {
            builder.observe_instance(&request.instance);
            match &request.kind {
                ExternalHarnessRequestKind::Submit { submission, .. } => {
                    builder.submission(submission);
                }
                ExternalHarnessRequestKind::Respond { response, .. } => {
                    project_response(builder, response);
                }
                _ => {}
            }
        }
        Record::DeliveryCompleted { request, response } => {
            builder.observe_instance(&request.instance);
            project_completion(builder, request, &response.kind);
        }
        Record::ObservationPage {
            instance,
            page,
            host_decisions,
            ..
        } => {
            builder.observe_instance(instance);
            builder.host_decisions.clone_from(host_decisions);
            for observation in &page.observations {
                project_observation(builder, observation, Some(instance))?;
            }
            builder
                .projection
                .effects
                .push(ExternalEffect::NativeConnection {
                    generation: operation.owner.generation,
                    ended: page.status.connectivity
                        == bcode_harness_models::HarnessConnectivity::Disconnected,
                });
        }
    }
    Ok(())
}

/// A claimed answer to a native interaction: the question card's answer, who answered an
/// approval on the user's behalf, or the user's own denial to tell the native agent.
fn project_response(builder: &mut Builder<'_>, response: &bcode_harness_models::HarnessResponse) {
    match &response.value {
        bcode_harness_models::HarnessResponseValue::Answer { text, .. } => {
            builder
                .projection
                .effects
                .push(ExternalEffect::QuestionAnswered {
                    id: question_card_id(response.generation, &response.request_id),
                    answer: text.clone(),
                });
        }
        // Answered by the conversation's agent policy rather than the user.
        bcode_harness_models::HarnessResponseValue::Approval { approved, .. }
            if response
                .response_id
                .starts_with(AGENT_POLICY_RESPONSE_PREFIX) =>
        {
            builder.notice(
                if *approved {
                    "Allowed by the agent's permission rules"
                } else {
                    "Denied by the agent's permission rules"
                }
                .to_owned(),
            );
        }
        // Answered because the session is in permission bypass.
        bcode_harness_models::HarnessResponseValue::Approval { approved: true, .. }
            if response
                .response_id
                .starts_with(PERMISSION_BYPASS_RESPONSE_PREFIX) =>
        {
            builder.notice("Allowed by permission bypass".to_owned());
        }
        // The user denied it (a host decision's denial is told where it was made).
        bcode_harness_models::HarnessResponseValue::Approval {
            approved: false,
            reason,
        } if !response
            .response_id
            .starts_with(HOST_DECISION_RESPONSE_PREFIX) =>
        {
            builder.projection.denials.push(ProjectedDenial {
                request_id: response.request_id.clone(),
                tool: None,
                reason: reason
                    .clone()
                    .unwrap_or_else(|| USER_DENIAL_REASON.to_owned()),
            });
        }
        _ => {}
    }
}

fn project_completion(
    builder: &mut Builder<'_>,
    request: &ExternalHarnessRequest,
    response: &Response,
) {
    let label = builder.label().to_owned();
    match response {
        Response::Failure(failure) => {
            builder.notice(failure_text(
                &label,
                &request.kind,
                *failure,
                builder.context.model,
            ));
            return;
        }
        Response::Prepared(prepared)
        | Response::Reconciled(HarnessReconciliation::KnownPrepared { prepared, .. }) => {
            builder.observe_generation(prepared.generation);
        }
        Response::Reconciled(HarnessReconciliation::Uncertain) => builder.notice(format!(
            "{label} could not confirm whether the last request arrived. It was not resent."
        )),
        Response::Reconciled(HarnessReconciliation::NotApplied) => builder.notice(format!(
            "{label} confirmed the last request was not applied. It was not resent."
        )),
        Response::Reconciled(HarnessReconciliation::Known { binding, .. }) => {
            builder.observe_generation(binding.generation);
        }
        Response::Opened(binding) => builder.observe_generation(binding.generation),
        Response::Selected { evidence, .. } => {
            builder.projection.model = Some(evidence.effective_model_id.as_ref().map_or_else(
                || {
                    (
                        evidence.requested_model_id.clone(),
                        ManagedModelSource::OpenedRequested,
                    )
                },
                |effective| (effective.clone(), ManagedModelSource::OpenedEffective),
            ));
        }
        Response::Acknowledged { .. } => {
            if let ExternalHarnessRequestKind::Configure(configure) = &request.kind
                && let bcode_harness_models::HarnessSessionSetting::Model { model_id } =
                    &configure.setting
            {
                builder.projection.model = Some((model_id.clone(), ManagedModelSource::Switched));
            }
        }
        Response::Receipt(receipt)
            if receipt.state == bcode_harness_models::HarnessDeliveryState::Rejected =>
        {
            builder.notice(format!("{label} refused your message."));
        }
        Response::Receipt(_) => {}
    }
    if let ExternalHarnessRequestKind::Respond { response, .. } = &request.kind {
        builder.resolved(response.generation, &response.request_id);
    }
}

fn failure_text(
    label: &str,
    request: &ExternalHarnessRequestKind,
    failure: HarnessFailure,
    model: Option<&str>,
) -> String {
    let switch = match request {
        ExternalHarnessRequestKind::Configure(configure) => match &configure.setting {
            bcode_harness_models::HarnessSessionSetting::Model { model_id } => Some(model_id),
            bcode_harness_models::HarnessSessionSetting::PermissionMode { .. } => None,
        },
        _ => None,
    };
    let action = match request {
        ExternalHarnessRequestKind::Open(_) | ExternalHarnessRequestKind::OpenSelected(_) => {
            "start the session"
        }
        ExternalHarnessRequestKind::Submit { .. } => "deliver your message",
        ExternalHarnessRequestKind::Respond { .. } => "deliver your response",
        ExternalHarnessRequestKind::Interrupt(_) => "interrupt the current turn",
        ExternalHarnessRequestKind::Configure(_) => "apply the setting",
        ExternalHarnessRequestKind::Close(_) => "close the session",
        ExternalHarnessRequestKind::Reconcile(_) => "check the last request",
    };
    let reason = match failure {
        HarnessFailure::Unsupported => "this is not supported",
        HarnessFailure::InvalidRequest => "the request was rejected as invalid",
        HarnessFailure::Unavailable => "it is unavailable right now",
        HarnessFailure::StaleGeneration => "the session was restarted; refresh and try again",
        HarnessFailure::Conflict => "another request is already in progress",
        HarnessFailure::Authentication => "sign-in is required",
        HarnessFailure::Policy => "policy does not allow it",
        HarnessFailure::Uncertain => "the outcome is unknown, so nothing was resent",
    };
    let Some(wanted) = switch else {
        return format!("{label} could not {action}: {reason}.");
    };
    // Say which model answers from now on; after an unknown outcome nobody can.
    let reason = match failure {
        HarnessFailure::InvalidRequest => "it does not take this model",
        _ => reason,
    };
    let stays = match model {
        _ if failure == HarnessFailure::Uncertain => String::new(),
        Some(model) => format!(" It still uses {model}."),
        None => " The model stays the same.".to_owned(),
    };
    format!("{label} could not switch to {wanted}: {reason}.{stays}")
}

fn project_observation(
    builder: &mut Builder<'_>,
    observation: &HarnessObservation,
    instance: Option<&HarnessInstance>,
) -> Result<(), String> {
    observation.validate().map_err(|error| error.to_string())?;
    let generation = observation.generation;
    builder.observe_generation(generation);
    builder.observe_reported_model(observation);
    let observation_id = &observation.observation_id;
    if push_content_effect(&mut builder.projection.effects, observation, instance) {
        return Ok(());
    }
    let effect = match &observation.kind {
        HarnessObservationKind::Result { text } => {
            if text.trim().is_empty() {
                return Ok(());
            }
            ExternalEffect::Result {
                id: format!("external-observation:{generation}:{observation_id}"),
                text: text.clone(),
            }
        }
        HarnessObservationKind::Interaction { interaction } => {
            match project_interaction(builder, interaction, instance)? {
                Some(effect) => effect,
                None => return Ok(()),
            }
        }
        // A withdrawn prompt can no longer be answered; it ends without a notice, like a
        // native permission prompt cancelled with its turn.
        HarnessObservationKind::InteractionWithdrawn { request_id } => {
            ExternalEffect::InteractionResolved {
                generation,
                request_id: request_id.clone(),
            }
        }
        HarnessObservationKind::Diagnostic { code, message } => {
            let text = format!("{}: {message} ({code})", builder.label());
            builder.notice(text);
            return Ok(());
        }
        HarnessObservationKind::Subagent {
            native_agent_id,
            status,
        } => {
            // The adapter reports what the task is and how it ended; its id is only a fallback.
            let label = builder.label();
            let text = if status.starts_with("started ") {
                format!("{label} {status}")
            } else if status.contains(':') {
                format!("{label}'s {status}")
            } else {
                format!("{label} background task {native_agent_id}: {status}")
            };
            builder.notice(text);
            return Ok(());
        }
        HarnessObservationKind::Text { .. }
        | HarnessObservationKind::Reasoning { .. }
        | HarnessObservationKind::Tool { .. }
        | HarnessObservationKind::ToolResult { .. }
        | HarnessObservationKind::Usage { .. }
        | HarnessObservationKind::Execution { .. }
        | HarnessObservationKind::SubmissionAccepted { .. }
        | HarnessObservationKind::SubmissionConsumed { .. }
        | HarnessObservationKind::SubmissionResultObserved { .. }
        | HarnessObservationKind::BindingConfirmed { .. }
        | HarnessObservationKind::Status { .. }
        | HarnessObservationKind::Settlement { .. }
        | HarnessObservationKind::NativeTurnTerminal { .. }
        | HarnessObservationKind::Vendor { .. } => {
            if let HarnessObservationKind::Vendor { namespace, detail } = &observation.kind
                && namespace == bcode_harness_models::NATIVE_CONTEXT_NAMESPACE
                && detail.get("code").and_then(serde_json::Value::as_str) == Some("compacted")
            {
                builder.notice(format!(
                    "{} summarized earlier turns to free up context",
                    builder.label()
                ));
                builder
                    .projection
                    .effects
                    .push(ExternalEffect::ContextCompacted);
            }
            if bcode_harness_models::HarnessUsageLimit::from_observation(&observation.kind)
                .is_some()
            {
                builder.notice(format!("{} reached its usage limit", builder.label()));
            }
            return Ok(());
        }
    };
    builder.projection.effects.push(effect);
    Ok(())
}

/// Project message, reasoning, tool and usage observations, which need no builder state.
///
/// Returns whether the observation was one of those kinds (even when it projects to nothing).
fn push_content_effect(
    effects: &mut Vec<ExternalEffect>,
    observation: &HarnessObservation,
    instance: Option<&HarnessInstance>,
) -> bool {
    let generation = observation.generation;
    let observation_id = &observation.observation_id;
    let effect = match &observation.kind {
        HarnessObservationKind::Text { text, segment_id } => {
            if text.trim().is_empty() {
                return true;
            }
            ExternalEffect::Assistant {
                id: segment_id.as_deref().map_or_else(
                    || format!("external-observation:{generation}:{observation_id}"),
                    |segment| {
                        bcode_harness_models::harness_stream_identity(generation, segment)
                            .assistant_item_id()
                    },
                ),
                text: text.clone(),
                segmented: segment_id.is_some(),
            }
        }
        HarnessObservationKind::Reasoning {
            segment_id,
            text,
            opaque,
        } => {
            let segment = segment_id.as_deref().unwrap_or(observation_id);
            let identity = bcode_harness_models::harness_stream_identity(generation, segment);
            ExternalEffect::Reasoning {
                activity_id: identity.reasoning_activity_id().to_owned(),
                turn_id: identity.turn_id,
                text: if *opaque { String::new() } else { text.clone() },
                opaque: *opaque,
            }
        }
        HarnessObservationKind::Tool {
            native_tool_id,
            name,
            input_json,
            ..
        } => ExternalEffect::ToolStarted {
            tool_call_id: external_tool_call_id(generation, native_tool_id),
            name: name.clone(),
            input_json: input_json.clone(),
            plugin_id: instance.map(|instance| instance.plugin_id.clone()),
        },
        HarnessObservationKind::ToolResult {
            native_tool_id,
            output,
            is_error,
            truncated,
        } => ExternalEffect::ToolFinished {
            tool_call_id: external_tool_call_id(generation, native_tool_id),
            output: output.clone(),
            is_error: *is_error,
            truncated: *truncated,
        },
        HarnessObservationKind::Usage { .. } => {
            let Some(usage) = bcode_session_models::native_harness_usage(observation) else {
                return true;
            };
            ExternalEffect::Usage(Box::new(usage))
        }
        _ => return false,
    };
    effects.push(effect);
    true
}

/// Generation-scoped identity of an observed native tool; never a Bcode tool invocation id.
#[must_use]
pub fn external_tool_call_id(generation: u64, native_tool_id: &str) -> String {
    format!("external:{generation}:{native_tool_id}")
}

fn excerpt(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut chars = line.trim().chars();
    let mut excerpt = chars.by_ref().take(NOTICE_PROMPT_CHARS).collect::<String>();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    excerpt
}

pub use bcode_session_models::external_harness::{
    AGENT_BLOCK_CLOSE, AGENT_BLOCK_OPEN, HOST_NOTE_CLOSE, HOST_NOTE_OPEN, split_agent_block,
    split_host_note, with_host_note,
};

/// Reason given to a native agent when the user denies its request.
pub const USER_DENIAL_REASON: &str = "the user denied this request";

/// Format a concise `[BCODE BRIDGED TOOLS]` note mapping canonical Bcode tool names to the
/// exact tool names exposed to an external harness (with optional `bridge_tool_prefix`).
///
/// Returns `None` when `bridged_canonical_tools` is empty or yields no tool name mapping.
#[must_use]
pub fn format_bridged_tools_note(
    bridged_canonical_tools: &[String],
    bridge_tool_prefix: Option<&str>,
) -> Option<String> {
    if bridged_canonical_tools.is_empty() {
        return None;
    }
    let name_map = bcode_harness_models::ManagedToolNameMap::from_canonical_names(
        bridged_canonical_tools.iter().map(String::as_str),
    );
    if name_map.is_empty() {
        return None;
    }
    let prefix = bridge_tool_prefix.unwrap_or("");
    let mut note = String::from(
        "[BCODE BRIDGED TOOLS]\n\nThe following Bcode tools are bridged into this session \
         and execute through Bcode under Bcode's active agent policy and permissions. \
         When Bcode instructions refer to a canonical tool name, call its exposed tool name:",
    );
    for (canonical, wire) in name_map.entries() {
        let _ = write!(note, "\n- `{canonical}` -> `{prefix}{wire}`");
    }
    Some(note)
}

/// Compose agent instructions for a native harness, appending a `[BCODE BRIDGED TOOLS]`
/// section only when bridged Bcode tools are active.
#[must_use]
pub fn compose_native_agent_instructions(
    base_instructions: Option<&str>,
    bridged_canonical_tools: &[String],
    bridge_tool_prefix: Option<&str>,
) -> Option<String> {
    let base = base_instructions.map(str::trim).filter(|s| !s.is_empty());
    let bridged = format_bridged_tools_note(bridged_canonical_tools, bridge_tool_prefix);
    match (base, bridged) {
        (Some(base), Some(bridged)) => Some(format!("{base}\n\n{bridged}")),
        (Some(base), None) => Some(base.to_owned()),
        (None, Some(bridged)) => Some(bridged),
        (None, None) => None,
    }
}

/// A message announcing `agent` and its `instructions` before `text`.
#[must_use]
pub fn with_agent_block(agent: &str, instructions: Option<&str>, text: &str) -> String {
    let name: String = agent
        .chars()
        .filter(|character| *character != '"')
        .collect();
    let mut block = format!(
        "{AGENT_BLOCK_OPEN}{name}\">\nThe Bcode agent for this conversation is now {name}. \
These instructions replace any earlier Bcode agent instructions."
    );
    if let Some(instructions) = instructions.filter(|value| !value.trim().is_empty()) {
        block.push_str("\n\n");
        block.push_str(instructions.trim());
    }
    format!("{block}\n{AGENT_BLOCK_CLOSE}\n\n{text}")
}

/// Response identities of native approvals the conversation's agent policy answered.
pub const AGENT_POLICY_RESPONSE_PREFIX: &str = "agent-policy-";

/// Response identities of native approvals answered because the session is in permission
/// bypass.
pub const PERMISSION_BYPASS_RESPONSE_PREFIX: &str = "permission-bypass-";

/// Response identities delivering a host decision committed with the approval's page. The
/// decision itself is shown where the approval was raised, so its delivery shows nothing.
pub const HOST_DECISION_RESPONSE_PREFIX: &str = "host-decision-";

/// Identity of the interaction surface that answers native request `request_id`.
#[must_use]
pub fn native_interaction_surface_id(generation: u64, request_id: &str) -> String {
    format!("{NATIVE_INTERACTION_PREFIX}:{generation}:{request_id}")
}

/// Interaction kind of a native question's card.
pub const NATIVE_QUESTION_KIND: &str = "native_question";

/// Prefix of [`native_interaction_surface_id`] identities.
pub const NATIVE_INTERACTION_PREFIX: &str = "native-harness";

/// Transcript identity of a native question's card.
#[must_use]
pub fn question_card_id(generation: u64, request_id: &str) -> String {
    format!("external-question:{generation}:{request_id}")
}

/// A question card's question and options, without its prompt to answer.
#[must_use]
pub fn question_without_hint(card: &str) -> &str {
    card.rsplit_once('\n')
        .filter(|(_, last)| last.contains("answer"))
        .map_or(card, |(rest, _)| rest)
}

/// How a question card reports its answer.
#[must_use]
pub fn answered_question_status(answer: &str) -> String {
    format!("You answered: {}", excerpt(answer))
}

/// A native interaction: a settled line when the host decided it before it was committed (never
/// a prompt), otherwise its notice or question card and the pending request it raises.
fn project_interaction(
    builder: &mut Builder<'_>,
    interaction: &HarnessInteraction,
    instance: Option<&HarnessInstance>,
) -> Result<Option<ExternalEffect>, String> {
    if project_host_decided(builder, interaction) {
        return Ok(None);
    }
    let generation = interaction.generation;
    let text = interaction_notice(builder.label(), interaction);
    if interaction.kind == HarnessInteractionKind::Question {
        // One card per question, updated in place once it is answered.
        builder
            .projection
            .effects
            .push(ExternalEffect::QuestionAsked {
                id: question_card_id(generation, &interaction.request_id),
                interaction_id: native_interaction_surface_id(generation, &interaction.request_id),
                text,
            });
    } else {
        builder.notice(text);
    }
    Ok(Some(ExternalEffect::InteractionRequested(Box::new(
        pending_interaction(builder, interaction, instance)?,
    ))))
}

/// Project an approval the host decided as one settled line (queuing a denial for the native
/// agent's next message). Returns whether the host decided it.
fn project_host_decided(builder: &mut Builder<'_>, interaction: &HarnessInteraction) -> bool {
    let Some(decision) = builder
        .host_decisions
        .iter()
        .find(|decision| decision.request_id == interaction.request_id)
        .cloned()
    else {
        return false;
    };
    if !decision.approved {
        builder.projection.denials.push(ProjectedDenial {
            request_id: interaction.request_id.clone(),
            tool: interaction.tool_name.clone(),
            reason: decision
                .reason
                .clone()
                .unwrap_or_else(|| "the agent's permission rules do not allow it".into()),
        });
    }
    let text = host_decision_notice(builder.label(), interaction, &decision);
    builder.notice(text);
    true
}

/// One settled line for an approval the host answered for the user, with the reason a denial
/// gave the native agent.
fn host_decision_notice(
    label: &str,
    interaction: &HarnessInteraction,
    decision: &bcode_session_models::external_harness::HostApprovalDecision,
) -> String {
    use bcode_session_models::external_harness::HostApprovalAuthority;
    let request = interaction
        .tool_name
        .as_deref()
        .map_or_else(|| "its request".to_owned(), |tool| format!("run {tool}"));
    if decision.approved {
        let by = match decision.decided_by {
            HostApprovalAuthority::AgentPolicy => "the agent's permission rules",
            HostApprovalAuthority::PermissionBypass => "permission bypass",
        };
        format!("{label} may {request}: allowed by {by}")
    } else {
        let reason = decision
            .reason
            .as_deref()
            .unwrap_or("the agent's permission rules do not allow it");
        format!("{label} may not {request}: {}", reason.trim())
    }
}

fn interaction_notice(label: &str, interaction: &HarnessInteraction) -> String {
    let prompt = excerpt(&interaction.prompt);
    match interaction.kind {
        HarnessInteractionKind::Approval => interaction.tool_name.as_deref().map_or_else(
            || {
                if prompt.is_empty() {
                    format!("{label} is asking for approval")
                } else {
                    format!("{label} is asking for approval: {prompt}")
                }
            },
            |tool| format!("{label} is asking for approval to run {tool}"),
        ),
        HarnessInteractionKind::Question => {
            // The whole question: it is what the user answers.
            let mut notice = format!("{label} asks: {}", interaction.prompt.trim());
            for (index, choice) in interaction.choices.iter().enumerate() {
                let _ = write!(notice, "\n  {}. {}", index + 1, excerpt(&choice.label));
                if let Some(description) = &choice.description {
                    let _ = write!(notice, " — {}", description.trim());
                }
            }
            notice.push_str(if interaction.choices.is_empty() {
                "\nType your answer and send it."
            } else {
                "\nPick an option, or type your own answer and send it."
            });
            notice
        }
        HarnessInteractionKind::Assistance => format!("{label} needs assistance: {prompt}"),
    }
}

fn unknown_capabilities() -> HarnessCapabilities {
    let capability = HarnessCapability {
        support: HarnessSupportLevel::Constrained,
        constraints: vec![
            "native capability not retained in this view; the daemon rechecks every response"
                .to_owned(),
        ],
    };
    HarnessCapabilities {
        resume: capability.clone(),
        steering: capability.clone(),
        approval: capability.clone(),
        questions: capability.clone(),
        assistance: capability.clone(),
        interrupt: capability.clone(),
        authoritative_settlement: capability.clone(),
        background_continuation: capability.clone(),
        authentication: capability,
        model_switch: HarnessCapability::unsupported(),
        permission_mode: HarnessCapability::unsupported(),
    }
}

fn pending_interaction(
    builder: &Builder<'_>,
    interaction: &HarnessInteraction,
    instance: Option<&HarnessInstance>,
) -> Result<ExternalInteractionView, String> {
    let provenance = ExternalProvenanceView {
        session_id: interaction.session_id.clone(),
        instance_id: instance.map_or_else(
            || "unreported".to_owned(),
            |value| value.instance_id.clone(),
        ),
        plugin_id: instance
            .map_or_else(|| "unreported".to_owned(), |value| value.plugin_id.clone()),
        native_session_id: "unreported".to_owned(),
        generation: interaction.generation,
    };
    let fallback = unknown_capabilities();
    let capabilities = builder
        .projection
        .capabilities
        .as_ref()
        .or(builder.context.capabilities)
        .unwrap_or(&fallback);
    let availability = if builder
        .current_generation()
        .is_some_and(|current| interaction.generation < current)
    {
        ExternalInteractionAvailability::Stale
    } else {
        ExternalInteractionAvailability::Admitted
    };
    external_interaction(interaction, &provenance, capabilities, availability)
        .map_err(|error| error.to_string())
}
