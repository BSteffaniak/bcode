//! Plugin-owned serialized question transitions for dynamic and bundled loading.
//!
//! State is returned to the host, not retained in a process-global controller map.

use bcode_plugin_models::interaction_controller::{
    INTERACTION_CONTROLLER_VERSION, InteractionControllerRequest, InteractionControllerRoute,
    InteractionControllerTransition, InteractionOutput, MAX_CONTROLLER_BYTES,
};
#[cfg(feature = "native")]
use bcode_plugin_models::interaction_controller::{
    InteractionControllerDiscovery, controller_contract, durable_contract, wire::DurableCall,
};
#[cfg(feature = "native")]
use bmux_plugin_sdk::author::{self, Call};

use super::{
    QUESTION_EXCHANGE_SCHEMA, QUESTION_INTERACTION_KIND,
    question_interaction::QuestionInteractionController,
};

use bcode_plugin_models::interaction_controller::{
    DurableInteractionBinding, DurableInteractionCapability, DurableInteractionRequest,
    DurableInteractionResponse, DurableInvocationCompletion, ProducerInteractionCheckpoint,
    validate_durable_size,
};
use serde::{Deserialize, Serialize};

/// Exact independently versioned durable question capability.
#[must_use]
pub fn durable_capability() -> DurableInteractionCapability {
    DurableInteractionCapability {
        route: route(),
        checkpoint_schema: "bcode.question.checkpoint".into(),
        checkpoint_version: 1,
        continuation_schema: "bcode.question.complete".into(),
        continuation_version: 1,
    }
}

/// One semantic answer. Indices are stable within the immutable normalized request;
/// labels/values alone cannot distinguish options with duplicate values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionCheckpointAnswerV1 {
    /// Exact selected option identities, sorted and unique.
    pub selected_option_indices: Vec<usize>,
    /// Producer answer value order, checked against the selected immutable options.
    pub selected: Vec<String>,
    /// Acknowledged producer custom text, not a renderer text buffer.
    pub custom: Option<String>,
}

/// Explicit producer durable representation. No focus, layout, controller cache or
/// validation prose is persisted. Restore always focuses the first semantic control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionCheckpointV1 {
    /// Immutable normalized question definitions.
    pub request: super::NormalizedQuestionRequest,
    /// Answers in question order; vector length must match the immutable request.
    pub answers: Vec<QuestionCheckpointAnswerV1>,
    /// None while pending; only a validated terminal producer output is retained.
    pub terminal: Option<InteractionOutput>,
}

fn validate_binding(binding: &DurableInteractionBinding) -> Result<(), ()> {
    binding.validate().map_err(|_| ())?;
    if binding.capability != durable_capability()
        || !matches!(binding.tool_name.as_str(), "question" | "ask")
        || binding.exchange_schema_version != 1
    {
        return Err(());
    }
    Ok(())
}

fn restore_question(
    checkpoint: &QuestionCheckpointV1,
) -> Result<QuestionInteractionController, ()> {
    let request =
        super::parse_question_request(serde_json::to_value(&checkpoint.request).map_err(|_| ())?)
            .map_err(|_| ())?;
    if request != checkpoint.request {
        return Err(());
    }
    if checkpoint.answers.iter().any(|answer| {
        answer
            .selected_option_indices
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
    }) {
        return Err(());
    }
    let mut controller =
        QuestionInteractionController::restore_durable_answers(request, &checkpoint.answers)?;
    if checkpoint.terminal == Some(InteractionOutput::Cancelled) {
        if controller.cancel_invocation() != InteractionOutput::Cancelled {
            return Err(());
        }
    } else if let Some(terminal) = &checkpoint.terminal {
        let input = match terminal {
            InteractionOutput::Submitted { payload } => {
                match serde_json::from_value::<super::QuestionResolutionPayload>(payload.clone())
                    .map_err(|_| ())?
                {
                    super::QuestionResolutionPayload::Answered { .. } => {
                        bcode_tool::InteractionInput::Submit
                    }
                    super::QuestionResolutionPayload::Dismissed => {
                        bcode_tool::InteractionInput::Cancel
                    }
                    super::QuestionResolutionPayload::Unanswered => return Err(()),
                }
            }
            _ => return Err(()),
        };
        if &controller.handle_input(input) != terminal {
            return Err(());
        }
    }
    Ok(controller)
}

/// Map one raw consumer response onto checkpoint answers. Selections name an option by
/// value or label, exactly as the native tool accepts them; anything the immutable request
/// cannot represent is rejected rather than guessed.
fn response_answers(
    request: &super::NormalizedQuestionRequest,
    questions: Vec<super::QuestionAnswerPayload>,
) -> Result<Vec<QuestionCheckpointAnswerV1>, ()> {
    let mut answers = request
        .questions
        .iter()
        .map(|_| None)
        .collect::<Vec<Option<QuestionCheckpointAnswerV1>>>();
    for answer in questions {
        let question = request.questions.get(answer.question_index).ok_or(())?;
        let slot = answers.get_mut(answer.question_index).ok_or(())?;
        if slot.is_some() {
            return Err(());
        }
        let mut selected_option_indices = Vec::with_capacity(answer.selected.len());
        let mut selected = Vec::with_capacity(answer.selected.len());
        for choice in &answer.selected {
            let index = question
                .options
                .iter()
                .position(|option| {
                    option.value.as_ref().is_some_and(|value| value == choice)
                        || option.label == *choice
                })
                .ok_or(())?;
            if selected_option_indices.contains(&index) {
                return Err(());
            }
            let option = &question.options[index];
            selected_option_indices.push(index);
            selected.push(option.value.clone().unwrap_or_else(|| option.label.clone()));
        }
        selected_option_indices.sort_unstable();
        *slot = Some(QuestionCheckpointAnswerV1 {
            selected_option_indices,
            selected,
            custom: answer.custom,
        });
    }
    Ok(answers
        .into_iter()
        .map(|answer| {
            answer.unwrap_or(QuestionCheckpointAnswerV1 {
                selected_option_indices: Vec::new(),
                selected: Vec::new(),
                custom: None,
            })
        })
        .collect())
}

/// Derive the terminal transition a raw response implies, validated by the same
/// controller that semantic input drives. A response the form would not submit fails.
fn respond_question(
    checkpoint: &QuestionCheckpointV1,
    payload: serde_json::Value,
) -> Result<InteractionControllerTransition, ()> {
    if checkpoint.terminal.is_some() {
        return Err(());
    }
    let pending = restore_question(checkpoint)?;
    let (mut controller, input) = match serde_json::from_value::<super::QuestionResolutionPayload>(
        payload,
    )
    .map_err(|_| ())?
    {
        super::QuestionResolutionPayload::Answered { questions } => (
            QuestionInteractionController::restore_durable_answers(
                checkpoint.request.clone(),
                &response_answers(&checkpoint.request, questions)?,
            )?,
            bcode_tool::InteractionInput::Submit,
        ),
        super::QuestionResolutionPayload::Dismissed => {
            (pending, bcode_tool::InteractionInput::Cancel)
        }
        super::QuestionResolutionPayload::Unanswered => return Err(()),
    };
    let output = controller.handle_input(input);
    if !matches!(output, InteractionOutput::Submitted { .. }) {
        return Err(());
    }
    question_transition(controller, output)
}

fn question_transition(
    controller: QuestionInteractionController,
    output: InteractionOutput,
) -> Result<InteractionControllerTransition, ()> {
    Ok(InteractionControllerTransition {
        version: INTERACTION_CONTROLLER_VERSION,
        interaction_kind: QUESTION_INTERACTION_KIND.into(),
        snapshot: serde_json::to_value(controller.snapshot()).map_err(|_| ())?,
        state: serde_json::to_value(controller).map_err(|_| ())?,
        output,
    })
}

/// Execute the separate opt-in durable protocol. This is pure producer logic:
/// export is not a commit, restore grants no authority, complete never invokes a tool.
///
/// # Errors
/// Rejects unsupported versions/routes, invalid identities/checkpoints, nonterminal
/// completion, inconsistent outcomes and oversized serialized messages. Also rejects
/// responses the form would not submit, and responding to or cancelling a terminal checkpoint.
pub fn durable_transition(
    request: DurableInteractionRequest,
) -> Result<DurableInteractionResponse, QuestionControllerError> {
    durable_transition_inner(request).map_err(|()| QuestionControllerError)
}

/// The tool response a terminal checkpoint completes with: the same one the original
/// invocation produces for that exchange resolution.
fn terminal_response(
    invocation_id: &str,
    payload: QuestionCheckpointV1,
) -> Result<bcode_tool::ToolInvocationResponse, ()> {
    restore_question(&payload)?;
    if payload.terminal == Some(InteractionOutput::Cancelled) {
        return Ok(exchange_cancelled_response());
    }
    let outcome = terminal_outcome(payload)?;
    durable_question_response(invocation_id, &outcome)
}

/// What the original invocation reports for a cancelled exchange: an error result, not
/// a question outcome, since nobody answered or dismissed the question.
pub(super) const EXCHANGE_CANCELLED: &str = "question exchange cancelled";

fn exchange_cancelled_response() -> bcode_tool::ToolInvocationResponse {
    bcode_tool::ToolInvocationResponse {
        output: EXCHANGE_CANCELLED.to_owned(),
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// The question outcome a submitted terminal checkpoint completes with.
fn terminal_outcome(payload: QuestionCheckpointV1) -> Result<super::QuestionToolOutcome, ()> {
    let InteractionOutput::Submitted { payload: result } = payload.terminal.ok_or(())? else {
        return Err(());
    };
    match serde_json::from_value::<super::QuestionResolutionPayload>(result).map_err(|_| ())? {
        super::QuestionResolutionPayload::Answered { questions } => {
            super::answered_outcome(&payload.request, questions).map_err(|_| ())
        }
        super::QuestionResolutionPayload::Dismissed => {
            Ok(super::dismissed_outcome(&payload.request))
        }
        super::QuestionResolutionPayload::Unanswered => Err(()),
    }
}

/// End a pending form because its original invocation was cancelled.
fn cancel_question(
    checkpoint: ProducerInteractionCheckpoint,
) -> Result<InteractionControllerTransition, ()> {
    let checkpoint: QuestionCheckpointV1 =
        serde_json::from_value(checkpoint.payload).map_err(|_| ())?;
    if checkpoint.terminal.is_some() {
        return Err(());
    }
    let mut controller = restore_question(&checkpoint)?;
    let output = controller.cancel_invocation();
    question_transition(controller, output)
}

fn durable_transition_inner(
    request: DurableInteractionRequest,
) -> Result<DurableInteractionResponse, ()> {
    request.validate().map_err(|_| ())?;
    let response = match request {
        DurableInteractionRequest::Discover { .. } => {
            DurableInteractionResponse::Capabilities(vec![durable_capability()])
        }
        DurableInteractionRequest::Export {
            binding,
            revision,
            transition,
            ..
        } => {
            validate_binding(&binding)?;
            if transition.version != INTERACTION_CONTROLLER_VERSION
                || transition.interaction_kind != QUESTION_INTERACTION_KIND
            {
                return Err(());
            }
            let controller: QuestionInteractionController =
                serde_json::from_value(transition.state).map_err(|_| ())?;
            controller.validate_ephemeral_state()?;
            if serde_json::to_value(controller.snapshot()).map_err(|_| ())? != transition.snapshot {
                return Err(());
            }
            let (request, answers) = controller.durable_answers();
            let terminal = match transition.output {
                InteractionOutput::None | InteractionOutput::Redraw => None,
                terminal => Some(terminal),
            };
            let payload = QuestionCheckpointV1 {
                request,
                answers,
                terminal,
            };
            let restored = restore_question(&payload)?;
            if restored.snapshot().closed != controller.snapshot().closed {
                return Err(());
            }
            DurableInteractionResponse::Exported(ProducerInteractionCheckpoint {
                binding,
                revision,
                payload: serde_json::to_value(payload).map_err(|_| ())?,
            })
        }
        DurableInteractionRequest::Restore {
            binding,
            checkpoint,
            ..
        } => {
            validate_binding(&binding)?;
            let payload: QuestionCheckpointV1 =
                serde_json::from_value(checkpoint.payload).map_err(|_| ())?;
            let controller = restore_question(&payload)?;
            DurableInteractionResponse::Restored(question_transition(
                controller,
                payload.terminal.unwrap_or(InteractionOutput::None),
            )?)
        }
        DurableInteractionRequest::Complete {
            binding,
            checkpoint,
            completion_id,
            ..
        } => {
            validate_binding(&binding)?;
            let payload: QuestionCheckpointV1 =
                serde_json::from_value(checkpoint.payload).map_err(|_| ())?;
            DurableInteractionResponse::Completed(DurableInvocationCompletion {
                response: serde_json::to_value(terminal_response(&binding.invocation_id, payload)?)
                    .map_err(|_| ())?,
                binding,
                completion_id,
            })
        }
        DurableInteractionRequest::Respond {
            binding,
            checkpoint,
            payload,
            ..
        } => {
            validate_binding(&binding)?;
            let checkpoint: QuestionCheckpointV1 =
                serde_json::from_value(checkpoint.payload).map_err(|_| ())?;
            DurableInteractionResponse::Restored(respond_question(&checkpoint, payload)?)
        }
        DurableInteractionRequest::Cancel {
            binding,
            checkpoint,
            ..
        } => {
            validate_binding(&binding)?;
            DurableInteractionResponse::Restored(cancel_question(checkpoint)?)
        }
    };
    validate_durable_size(&response).map_err(|_| ())?;
    Ok(response)
}

/// Canonical question outcome formatting for pure durable completion. This uses the
/// same domain formatter and artifact contract as normal native tool completion.
pub(super) fn durable_question_response(
    invocation_id: &str,
    outcome: &super::QuestionToolOutcome,
) -> Result<bcode_tool::ToolInvocationResponse, ()> {
    let metadata = serde_json::to_value(outcome).map_err(|_| ())?;
    let full_output = serde_json::to_string(outcome).map_err(|_| ())?;
    Ok(bcode_tool::ToolInvocationResponse {
        output: super::format_question_outcome_output(outcome),
        is_error: false,
        content: Vec::new(),
        full_output: Some(full_output),
        result: Some(bcode_tool::ToolInvocationResult::Artifact {
            artifact: bcode_tool::ToolArtifact {
                artifact_id: format!("question-outcome-{invocation_id}"),
                producer_plugin_id: "bcode.question".into(),
                schema: "bcode.question.outcome".into(),
                schema_version: 1,
                tool_call_id: Some(invocation_id.into()),
                title: Some("Question outcome".into()),
                metadata,
                refs: Vec::new(),
            },
        }),
    })
}

/// Refuse a request whose encoding is over the host's controller bound.
#[cfg(feature = "native")]
fn bounded<T: Serialize>(request: T) -> author::Result<T> {
    let within =
        serde_json::to_vec(&request).is_ok_and(|bytes| bytes.len() <= MAX_CONTROLLER_BYTES);
    if within {
        Ok(request)
    } else {
        Err(author::Error::service(
            "controller_limit_exceeded",
            "question controller request exceeds size limit",
        ))
    }
}

/// Run one durable operation through its owning validation.
#[cfg(feature = "native")]
fn durable(call: DurableCall) -> author::Result<DurableInteractionResponse> {
    DurableInteractionRequest::try_from(call)
        .map_err(|_| invalid())
        .and_then(|request| durable_transition(request).map_err(|_| invalid()))
}

/// The transition a restoring operation answers with.
#[cfg(feature = "native")]
fn restored(call: DurableCall) -> author::Result<controller_contract::Transition> {
    match durable(call)? {
        DurableInteractionResponse::Restored(transition) => {
            transition.try_into().map_err(|_| invalid())
        }
        _ => Err(invalid()),
    }
}

/// Producer checkpoints of pending questions, for the host's durable interactions.
#[cfg(feature = "native")]
impl durable_contract::v1::InteractionDurable for crate::QuestionPlugin {
    fn discover(
        &self,
        _cx: &Call,
        request: durable_contract::DurableDiscoverRequest,
    ) -> impl Future<Output = author::Result<durable_contract::DurableCapabilities>> + Send {
        std::future::ready(bounded(request).and_then(|request| {
            match durable(DurableCall::Discover(request))? {
                DurableInteractionResponse::Capabilities(capabilities) => {
                    Ok(durable_contract::DurableCapabilities {
                        capabilities: capabilities.into_iter().map(Into::into).collect(),
                    })
                }
                _ => Err(invalid()),
            }
        }))
    }

    fn export(
        &self,
        _cx: &Call,
        request: durable_contract::ExportRequest,
    ) -> impl Future<Output = author::Result<durable_contract::ProducerCheckpoint>> + Send {
        std::future::ready(bounded(request).and_then(|request| {
            match durable(DurableCall::Export(request))? {
                DurableInteractionResponse::Exported(checkpoint) => Ok(checkpoint.into()),
                _ => Err(invalid()),
            }
        }))
    }

    fn restore(
        &self,
        _cx: &Call,
        request: durable_contract::RestoreRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Transition>> + Send {
        std::future::ready(
            bounded(request).and_then(|request| restored(DurableCall::Restore(request))),
        )
    }

    fn complete(
        &self,
        _cx: &Call,
        request: durable_contract::CompleteRequest,
    ) -> impl Future<Output = author::Result<durable_contract::InvocationCompletion>> + Send {
        std::future::ready(bounded(request).and_then(|request| {
            match durable(DurableCall::Complete(request))? {
                DurableInteractionResponse::Completed(completion) => Ok(completion.into()),
                _ => Err(invalid()),
            }
        }))
    }

    fn respond(
        &self,
        _cx: &Call,
        request: durable_contract::RespondRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Transition>> + Send {
        std::future::ready(
            bounded(request).and_then(|request| restored(DurableCall::Respond(request))),
        )
    }

    fn cancel(
        &self,
        _cx: &Call,
        request: durable_contract::CancelRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Transition>> + Send {
        std::future::ready(
            bounded(request).and_then(|request| restored(DurableCall::Cancel(request))),
        )
    }
}

/// Return the exact producer route supported by this controller.
#[must_use]
pub fn route() -> InteractionControllerRoute {
    InteractionControllerRoute {
        producer_id: "bcode.question".to_owned(),
        exchange_schema: QUESTION_EXCHANGE_SCHEMA.to_owned(),
        min_schema_version: 1,
        max_schema_version: 1,
        interaction_kind: QUESTION_INTERACTION_KIND.to_owned(),
    }
}

/// The question transitions, for hosts that keep the controller state themselves.
#[cfg(feature = "native")]
impl controller_contract::v1::InteractionController for crate::QuestionPlugin {
    fn discover(
        &self,
        _cx: &Call,
        request: controller_contract::DiscoveryRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Discovery>> + Send {
        std::future::ready(if request.version == INTERACTION_CONTROLLER_VERSION {
            Ok(InteractionControllerDiscovery {
                version: INTERACTION_CONTROLLER_VERSION,
                routes: vec![route()],
            }
            .into())
        } else {
            Err(invalid())
        })
    }

    fn open(
        &self,
        _cx: &Call,
        request: controller_contract::OpenRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Transition>> + Send {
        std::future::ready(bounded(request).and_then(|request| answer(request.into())))
    }

    fn input(
        &self,
        _cx: &Call,
        request: controller_contract::InputRequest,
    ) -> impl Future<Output = author::Result<controller_contract::Transition>> + Send {
        std::future::ready(bounded(request).and_then(|request| {
            answer(InteractionControllerRequest::try_from(request).map_err(|_| invalid())?)
        }))
    }
}

#[cfg(feature = "native")]
fn answer(
    request: InteractionControllerRequest,
) -> author::Result<controller_contract::Transition> {
    transition(request)
        .map_err(|_| invalid())
        .and_then(|transition| transition.try_into().map_err(|_| invalid()))
}

#[cfg(feature = "native")]
fn invalid() -> author::Error {
    author::Error::service(
        "invalid_controller_contract",
        "invalid or unsupported question controller contract",
    )
}

/// Open or advance a bounded serialized producer controller.
///
/// # Errors
/// Rejects unsupported routes/versions, invalid opening payloads, malformed state, and
/// oversized transitions.
pub fn transition(
    request: InteractionControllerRequest,
) -> Result<InteractionControllerTransition, QuestionControllerError> {
    transition_inner(request).map_err(|()| QuestionControllerError)
}

/// Invalid, unsupported, or oversized question controller contract. Payloads are never included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuestionControllerError;
impl std::fmt::Display for QuestionControllerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid or unsupported question controller contract")
    }
}
impl std::error::Error for QuestionControllerError {}

fn transition_inner(
    request: InteractionControllerRequest,
) -> Result<InteractionControllerTransition, ()> {
    let (controller, output) = match request {
        InteractionControllerRequest::Open {
            version,
            route: requested_route,
            schema_version,
            payload,
        } => {
            if version != INTERACTION_CONTROLLER_VERSION
                || requested_route != route()
                || schema_version != 1
            {
                return Err(());
            }
            let request = super::parse_question_request(payload).map_err(|_| ())?;
            (
                QuestionInteractionController::new(request),
                InteractionOutput::None,
            )
        }
        InteractionControllerRequest::Input {
            version,
            route: requested_route,
            state,
            input,
        } => {
            if version != INTERACTION_CONTROLLER_VERSION || requested_route != route() {
                return Err(());
            }
            let mut controller: QuestionInteractionController =
                serde_json::from_value(state).map_err(|_| ())?;
            controller.validate_ephemeral_state()?;
            let output = controller.handle_input(input);
            (controller, output)
        }
    };
    let snapshot = serde_json::to_value(controller.snapshot()).map_err(|_| ())?;
    let state = serde_json::to_value(controller).map_err(|_| ())?;
    let response = InteractionControllerTransition {
        version: INTERACTION_CONTROLLER_VERSION,
        interaction_kind: QUESTION_INTERACTION_KIND.to_owned(),
        state,
        snapshot,
        output,
    };
    // The host enforces the same bound before admission. A plugin never returns an oversized state.
    if serde_json::to_vec(&response).map_err(|_| ())?.len() > MAX_CONTROLLER_BYTES {
        return Err(());
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_models::interaction_controller::{InteractionControlId, InteractionInput};
    use serde_json::{Value, json};

    fn open() -> InteractionControllerTransition {
        transition(InteractionControllerRequest::Open {
            version: 1,
            route: route(),
            schema_version: 1,
            payload: json!({"questions": [{"question":"Choose", "required":true, "custom":false,
                "options":[{"label":"Yes","value":"yes"}]}]}),
        })
        .unwrap()
    }
    fn apply(state: Value, input: InteractionInput) -> InteractionControllerTransition {
        transition(InteractionControllerRequest::Input {
            version: 1,
            route: route(),
            state,
            input,
        })
        .unwrap()
    }
    fn durable_binding() -> DurableInteractionBinding {
        DurableInteractionBinding {
            session_id: "session".into(),
            turn_id: "turn".into(),
            invocation_id: "call-question".into(),
            request_sequence: 1,
            exchange_id: "call-question-question".into(),
            tool_name: "question".into(),
            request_digest: "a".repeat(64),
            exchange_schema_version: 1,
            capability: durable_capability(),
        }
    }
    fn export(transition: InteractionControllerTransition) -> ProducerInteractionCheckpoint {
        let DurableInteractionResponse::Exported(checkpoint) =
            durable_transition(DurableInteractionRequest::Export {
                version: 1,
                binding: durable_binding(),
                revision: 4,
                transition,
            })
            .unwrap()
        else {
            panic!("export");
        };
        checkpoint
    }
    fn restore(checkpoint: ProducerInteractionCheckpoint) -> InteractionControllerTransition {
        let DurableInteractionResponse::Restored(transition) =
            durable_transition(DurableInteractionRequest::Restore {
                version: 1,
                binding: durable_binding(),
                checkpoint,
            })
            .unwrap()
        else {
            panic!("restore");
        };
        transition
    }

    fn respond(
        checkpoint: ProducerInteractionCheckpoint,
        payload: Value,
    ) -> Result<InteractionControllerTransition, QuestionControllerError> {
        durable_transition(DurableInteractionRequest::Respond {
            version: 1,
            binding: durable_binding(),
            checkpoint,
            payload,
        })
        .map(|response| {
            let DurableInteractionResponse::Restored(transition) = response else {
                panic!("respond");
            };
            transition
        })
    }

    #[test]
    fn raw_response_becomes_the_same_terminal_checkpoint_semantic_input_would() {
        let pending = export(open());
        // Options may be named by label; the canonical answer uses the option value.
        let responded = respond(
            pending.clone(),
            json!({"status":"answered","questions":[{"question_index":0,"selected":["Yes"]}]}),
        )
        .unwrap();
        let submitted = apply(
            apply(
                open().state,
                InteractionInput::Activate {
                    control_id: InteractionControlId::new("question-0.option-0"),
                },
            )
            .state,
            InteractionInput::Submit,
        );
        assert_eq!(responded.output, submitted.output);
        let InteractionOutput::Submitted { payload } = &responded.output else {
            panic!("terminal response");
        };
        assert_eq!(payload["questions"][0]["selected"], json!(["yes"]));
        // The host exports and restores it like any other terminal transition.
        let terminal = export(responded.clone());
        assert_eq!(restore(terminal.clone()).output, responded.output);
        // A terminal checkpoint cannot be answered again.
        assert!(
            respond(
                terminal,
                json!({"status":"answered","questions":[{"question_index":0,"selected":["yes"]}]}),
            )
            .is_err()
        );

        let dismissed = respond(pending.clone(), json!({"status":"dismissed"})).unwrap();
        assert_eq!(
            dismissed.output,
            InteractionOutput::Submitted {
                payload: json!({"status": "dismissed"})
            }
        );
        for refused in [
            // Unknown option, duplicate question, missing required answer, unknown
            // question, malformed payload, and an "unanswered" non-answer.
            json!({"status":"answered","questions":[{"question_index":0,"selected":["Maybe"]}]}),
            json!({"status":"answered","questions":[
                {"question_index":0,"selected":["yes"]},{"question_index":0,"selected":["yes"]}]}),
            json!({"status":"answered","questions":[]}),
            json!({"status":"answered","questions":[{"question_index":1,"selected":["yes"]}]}),
            json!({"questions":[]}),
            json!({"status":"unanswered"}),
        ] {
            assert!(
                respond(pending.clone(), refused.clone()).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn invocation_cancellation_is_not_a_dismissal() {
        let pending = export(open());
        let DurableInteractionResponse::Restored(cancelled) =
            durable_transition(DurableInteractionRequest::Cancel {
                version: 1,
                binding: durable_binding(),
                checkpoint: pending,
            })
            .unwrap()
        else {
            panic!("cancel");
        };
        assert_eq!(cancelled.output, InteractionOutput::Cancelled);
        let terminal = export(cancelled);
        assert_eq!(
            restore(terminal.clone()).output,
            InteractionOutput::Cancelled
        );
        // Completion reports what the original invocation reports for a cancelled
        // exchange: an error, never a dismissed question outcome.
        let DurableInteractionResponse::Completed(completion) =
            durable_transition(DurableInteractionRequest::Complete {
                version: 1,
                binding: durable_binding(),
                checkpoint: terminal.clone(),
                completion_id: "host:cancel-live:v1".into(),
            })
            .unwrap()
        else {
            panic!("complete");
        };
        let response: bcode_tool::ToolInvocationResponse =
            serde_json::from_value(completion.response).unwrap();
        assert!(response.is_error);
        assert_eq!(response.output, EXCHANGE_CANCELLED);
        assert!(response.result.is_none());
        // A terminal checkpoint cannot be cancelled again.
        assert!(
            durable_transition(DurableInteractionRequest::Cancel {
                version: 1,
                binding: durable_binding(),
                checkpoint: terminal,
            })
            .is_err()
        );
        // A person's dismissal is still an answer, distinct from cancellation.
        assert_eq!(
            apply(open().state, InteractionInput::Cancel).output,
            InteractionOutput::Submitted {
                payload: json!({"status": "dismissed"})
            }
        );
    }

    #[test]
    fn durable_selection_roundtrip_uses_semantics_and_deterministic_focus() {
        let selected = apply(
            open().state,
            InteractionInput::Activate {
                control_id: InteractionControlId::new("question-0.option-0"),
            },
        );
        let before: super::super::question_interaction::QuestionSnapshot =
            serde_json::from_value(selected.snapshot.clone()).unwrap();
        let checkpoint = export(selected);
        let payload: QuestionCheckpointV1 =
            serde_json::from_value(checkpoint.payload.clone()).unwrap();
        assert_eq!(payload.answers[0].selected_option_indices, vec![0]);
        assert_eq!(payload.answers[0].selected, vec!["yes"]);
        assert!(payload.terminal.is_none());
        let restored = restore(checkpoint.clone());
        let snapshot: super::super::question_interaction::QuestionSnapshot =
            serde_json::from_value(restored.snapshot.clone()).unwrap();
        assert_eq!(snapshot.answers, before.answers);
        assert_eq!(
            snapshot.selected_option_indices,
            before.selected_option_indices
        );
        assert_eq!(
            snapshot.focus,
            super::super::question_interaction::QuestionFocusTarget::Option {
                question_index: 0,
                option_index: 0
            }
        );
        assert_eq!(export(restored).payload, checkpoint.payload);
        let submitted = apply(restore(checkpoint).state, InteractionInput::Submit);
        let checkpoint = export(submitted);
        let request = DurableInteractionRequest::Complete {
            version: 1,
            binding: durable_binding(),
            checkpoint,
            completion_id: "resolved-operation".into(),
        };
        let completion = durable_transition(request.clone()).unwrap();
        assert_eq!(completion, durable_transition(request).unwrap());
        let DurableInteractionResponse::Completed(completion) = completion else {
            panic!("complete");
        };
        let response: bcode_tool::ToolInvocationResponse =
            serde_json::from_value(completion.response).unwrap();
        assert!(!response.is_error);
        let outcome: super::super::QuestionToolOutcome =
            serde_json::from_str(response.full_output.as_ref().unwrap()).unwrap();
        assert_eq!(
            response.output,
            super::super::format_question_outcome_output(&outcome)
        );
        let Some(bcode_tool::ToolInvocationResult::Artifact { artifact }) = response.result else {
            panic!("artifact");
        };
        assert_eq!(artifact.tool_call_id.as_deref(), Some("call-question"));
        assert_eq!(artifact.artifact_id, "question-outcome-call-question");
        assert_eq!(artifact.metadata, serde_json::to_value(outcome).unwrap());
    }

    #[test]
    fn durable_custom_text_and_cancel_roundtrip() {
        let opened = transition(InteractionControllerRequest::Open {
            version: 1,
            route: route(),
            schema_version: 1,
            payload: json!({"questions":[{"question":"Custom", "custom":true, "options":[]}]}),
        })
        .unwrap();
        let edited = apply(
            opened.state,
            InteractionInput::Change {
                control_id: InteractionControlId::new("question-0.custom"),
                value: bcode_tool::InteractionValue::String("acknowledged answer".into()),
            },
        );
        let checkpoint = export(edited);
        let restored = restore(checkpoint);
        let snapshot: super::super::question_interaction::QuestionSnapshot =
            serde_json::from_value(restored.snapshot).unwrap();
        assert_eq!(
            snapshot.answers[0].custom.as_deref(),
            Some("acknowledged answer")
        );
        let cancelled = apply(restored.state, InteractionInput::Cancel);
        let checkpoint = export(cancelled);
        assert_eq!(
            restore(checkpoint.clone()).output,
            InteractionOutput::Submitted {
                payload: json!({"status":"dismissed"}),
            }
        );
        let DurableInteractionResponse::Completed(completion) =
            durable_transition(DurableInteractionRequest::Complete {
                version: 1,
                binding: durable_binding(),
                checkpoint,
                completion_id: "cancel-operation".into(),
            })
            .unwrap()
        else {
            panic!("cancel completion");
        };
        let response: bcode_tool::ToolInvocationResponse =
            serde_json::from_value(completion.response).unwrap();
        assert!(!response.is_error);
        assert!(response.full_output.unwrap().contains("dismissed"));
    }

    #[test]
    fn durable_rejects_unknown_versions_malformed_answers_and_nonterminal_completion() {
        assert!(durable_transition(DurableInteractionRequest::Discover { version: 2 }).is_err());
        let checkpoint = export(open());
        let completion = DurableInteractionRequest::Complete {
            version: 1,
            binding: durable_binding(),
            checkpoint: checkpoint.clone(),
            completion_id: "done".into(),
        };
        assert!(durable_transition(completion).is_err());
        for mutation in [
            json!([]),
            json!([{"selected_option_indices":[99],"selected":["yes"],"custom":null}]),
            json!([{"selected_option_indices":[0,0],"selected":["yes"],"custom":null}]),
            json!([{"selected_option_indices":[0],"selected":["forged"],"custom":null}]),
        ] {
            let mut invalid = checkpoint.clone();
            invalid.payload["answers"] = mutation;
            assert!(
                durable_transition(DurableInteractionRequest::Restore {
                    version: 1,
                    binding: durable_binding(),
                    checkpoint: invalid
                })
                .is_err()
            );
        }
        let mut invalid = checkpoint.clone();
        invalid.payload["terminal"] = serde_json::to_value(InteractionOutput::Submitted {
            payload: json!({"status":"answered","questions":[]}),
        })
        .unwrap();
        assert!(
            durable_transition(DurableInteractionRequest::Restore {
                version: 1,
                binding: durable_binding(),
                checkpoint: invalid
            })
            .is_err()
        );
        let mut binding = durable_binding();
        binding.capability.checkpoint_version = 2;
        let mut future = checkpoint.clone();
        future.binding = binding.clone();
        assert!(
            durable_transition(DurableInteractionRequest::Restore {
                version: 1,
                binding,
                checkpoint: future
            })
            .is_err()
        );
        let mut other = durable_binding();
        other.invocation_id = "different".into();
        assert!(
            durable_transition(DurableInteractionRequest::Restore {
                version: 1,
                binding: other,
                checkpoint
            })
            .is_err()
        );
    }

    #[test]
    fn durable_discovery_and_response_serialization_are_explicit() {
        let response =
            durable_transition(DurableInteractionRequest::Discover { version: 1 }).unwrap();
        assert_eq!(
            response,
            DurableInteractionResponse::Capabilities(vec![durable_capability()])
        );
        assert_eq!(
            serde_json::from_value::<DurableInteractionResponse>(
                serde_json::to_value(&response).unwrap()
            )
            .unwrap(),
            response
        );
        let checkpoint = export(open());
        let mut json = serde_json::to_value(&checkpoint.payload).unwrap();
        json["unknown"] = true.into();
        assert!(serde_json::from_value::<QuestionCheckpointV1>(json).is_err());
    }

    #[test]
    fn canonical_request_and_ephemeral_state_roundtrip_before_input() {
        let opened = open();
        let controller: QuestionInteractionController =
            serde_json::from_value(opened.state.clone()).unwrap();
        assert!(controller.validate_ephemeral_state().is_ok());
        assert_eq!(serde_json::to_value(&controller).unwrap(), opened.state);
        assert_eq!(
            serde_json::to_value(controller.snapshot()).unwrap(),
            opened.snapshot
        );
    }
    #[test]
    fn serialized_controller_retains_plugin_validation_and_submit_semantics() {
        let opened = open();
        let invalid = apply(opened.state, InteractionInput::Submit);
        assert!(!matches!(
            invalid.output,
            InteractionOutput::Submitted { .. }
        ));
        let selected = apply(
            invalid.state,
            InteractionInput::Activate {
                control_id: InteractionControlId::new("question-0.option-0"),
            },
        );
        let submitted = apply(selected.state, InteractionInput::Submit);
        assert!(matches!(
            submitted.output,
            InteractionOutput::Submitted { .. }
        ));
    }
    #[test]
    fn future_and_spoofed_routes_fail_without_interpreting_payload() {
        assert!(
            transition(InteractionControllerRequest::Open {
                version: 2,
                route: route(),
                schema_version: 1,
                payload: Value::Null
            })
            .is_err()
        );
        let mut spoofed = route();
        spoofed.producer_id = "other".into();
        assert!(
            transition(InteractionControllerRequest::Open {
                version: 1,
                route: spoofed,
                schema_version: 1,
                payload: Value::Null
            })
            .is_err()
        );
    }
    #[test]
    fn semantic_cancel_is_plugin_owned_and_corrupt_state_is_rejected() {
        let cancelled = apply(open().state, InteractionInput::Cancel);
        assert!(matches!(
            cancelled.output,
            InteractionOutput::Submitted { .. } | InteractionOutput::Cancelled
        ));
        assert!(
            transition(InteractionControllerRequest::Input {
                version: 1,
                route: route(),
                state: json!({}),
                input: InteractionInput::Submit
            })
            .is_err()
        );
    }
}
