//! Conversions between the optional-judgement domain types and `judgement-application/v1`'s
//! generated wire types, and the bridge payloads that carry them.
//!
//! The host and its callers keep the domain types: the feature and evaluator selection are
//! stored in configuration, and operation observations (with their decision projections) are
//! retained in turn observations and eval capture artifacts. The contract carries the
//! generated types, and each side converts at the boundary. The host serves the contract over
//! the tool-invocation bridge, so a request crosses as the JSON of the generated client's
//! request frame and a response as the JSON of the generated response. Reading a wire value
//! back is fallible: a decision projection outside its version or bounds, or a count beyond
//! the platform's `usize`, is refused with a [`WireError`].

use crate::judgement_bpdl::judgement_application as wire;

use super::{
    DECISION_PROJECTION_VERSION, DecisionAnswer, DecisionProjection, DecisionQuestion, Feature,
    MAX_DECISION_PROBABILITIES, MAX_DECISION_QUESTIONS, OptionalOperationObservation,
    OptionalOperationOutcome, OptionalRequest, OptionalResponse, OptionalRoute, SetupSelection,
};

/// A wire value the domain cannot represent, or a payload that is not the contract's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// The payload is not the operation's request or response, or could not be encoded.
    Payload(String),
    /// A decision projection of an unsupported version or outside its bounds.
    DecisionProjection(&'static str),
    /// A count the platform's `usize` cannot hold.
    Count,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Payload(error) => write!(f, "invalid optional judgement payload: {error}"),
            Self::DecisionProjection(error) => write!(f, "invalid decision projection: {error}"),
            Self::Count => f.write_str("count exceeds the platform's range"),
        }
    }
}

impl std::error::Error for WireError {}

/// Whether a bridge call names `judgement-application/v1`'s `optional-judge`, on its own route.
#[must_use]
pub fn is_optional_judge(route_id: Option<&str>, interface_id: &str, operation: &str) -> bool {
    route_id == Some(wire::INTERFACE_ID_STR)
        && interface_id == wire::INTERFACE_ID_STR
        && operation == wire::OP_OPTIONAL_JUDGE.as_str()
}

/// The bridge payload of an `optional-judge` call: the generated request frame's JSON.
///
/// # Errors
///
/// Returns a [`WireError::Payload`] when the request cannot be encoded.
pub fn optional_judge_payload(request: OptionalRequest) -> Result<serde_json::Value, WireError> {
    serde_json::to_value(wire::client::OptionalJudgeRequest {
        request: request.into(),
    })
    .map_err(|error| WireError::Payload(error.to_string()))
}

/// Read an `optional-judge` call's bridge payload.
///
/// # Errors
///
/// Returns a [`WireError::Payload`] when the payload is not the request frame.
pub fn read_optional_judge_payload(
    payload: serde_json::Value,
) -> Result<OptionalRequest, WireError> {
    let wire::client::OptionalJudgeRequest { request } =
        serde_json::from_value(payload).map_err(|error| WireError::Payload(error.to_string()))?;
    Ok(request.into())
}

/// The bridge payload of an `optional-judge` answer: the generated response's JSON.
///
/// # Errors
///
/// Returns a [`WireError::Payload`] when the response cannot be encoded.
pub fn optional_response_payload(
    response: OptionalResponse,
) -> Result<serde_json::Value, WireError> {
    serde_json::to_value(wire::OptionalResponse::from(response))
        .map_err(|error| WireError::Payload(error.to_string()))
}

/// Read an `optional-judge` answer's bridge payload.
///
/// # Errors
///
/// Returns a [`WireError`] when the payload is not the response, or its observation is
/// outside the domain's bounds.
pub fn read_optional_response_payload(
    payload: serde_json::Value,
) -> Result<OptionalResponse, WireError> {
    let response: wire::OptionalResponse =
        serde_json::from_value(payload).map_err(|error| WireError::Payload(error.to_string()))?;
    response.try_into()
}

fn count(value: u64) -> Result<usize, WireError> {
    usize::try_from(value).map_err(|_| WireError::Count)
}

const fn wide(value: usize) -> u64 {
    // `usize` is at most 64 bits on every supported platform.
    value as u64
}

impl From<Feature> for wire::Feature {
    fn from(value: Feature) -> Self {
        match value {
            Feature::ToolResultTriage => Self::ToolResultTriage,
            Feature::ContextReranking => Self::ContextReranking,
            Feature::ProgressMonitoring => Self::ProgressMonitoring,
            Feature::Recommendations => Self::Recommendations,
            Feature::SessionCategorization => Self::SessionCategorization,
            Feature::EvalCategorization => Self::EvalCategorization,
        }
    }
}

impl From<wire::Feature> for Feature {
    fn from(value: wire::Feature) -> Self {
        match value {
            wire::Feature::ToolResultTriage => Self::ToolResultTriage,
            wire::Feature::ContextReranking => Self::ContextReranking,
            wire::Feature::ProgressMonitoring => Self::ProgressMonitoring,
            wire::Feature::Recommendations => Self::Recommendations,
            wire::Feature::SessionCategorization => Self::SessionCategorization,
            wire::Feature::EvalCategorization => Self::EvalCategorization,
        }
    }
}

impl From<SetupSelection> for wire::SetupSelection {
    fn from(value: SetupSelection) -> Self {
        Self {
            provider_plugin_id: value.provider_plugin_id,
            model_id: value.model_id,
            auth_profile: value.auth_profile,
        }
    }
}

impl From<wire::SetupSelection> for SetupSelection {
    fn from(value: wire::SetupSelection) -> Self {
        Self {
            provider_plugin_id: value.provider_plugin_id,
            model_id: value.model_id,
            auth_profile: value.auth_profile,
        }
    }
}

impl From<OptionalRoute> for wire::OptionalRoute {
    fn from(value: OptionalRoute) -> Self {
        match value {
            OptionalRoute::Judgement => Self::Judgement,
            OptionalRoute::SessionModel => Self::SessionModel,
        }
    }
}

impl From<wire::OptionalRoute> for OptionalRoute {
    fn from(value: wire::OptionalRoute) -> Self {
        match value {
            wire::OptionalRoute::Judgement => Self::Judgement,
            wire::OptionalRoute::SessionModel => Self::SessionModel,
        }
    }
}

impl From<OptionalRequest> for wire::OptionalRequest {
    fn from(value: OptionalRequest) -> Self {
        Self {
            feature: value.feature.into(),
            selection: value.selection.map(Into::into),
            route: value.route.into(),
            request: value.request,
        }
    }
}

impl From<wire::OptionalRequest> for OptionalRequest {
    fn from(value: wire::OptionalRequest) -> Self {
        Self {
            feature: value.feature.into(),
            selection: value.selection.map(Into::into),
            route: value.route.into(),
            request: value.request,
        }
    }
}

impl From<OptionalOperationOutcome> for wire::OptionalOperationOutcome {
    fn from(value: OptionalOperationOutcome) -> Self {
        match value {
            OptionalOperationOutcome::Disabled => Self::Disabled,
            OptionalOperationOutcome::Busy => Self::Busy,
            OptionalOperationOutcome::Backoff => Self::Backoff,
            OptionalOperationOutcome::Unavailable => Self::Unavailable,
            OptionalOperationOutcome::VerificationFailed => Self::VerificationFailed,
            OptionalOperationOutcome::InferenceFailed => Self::InferenceFailed,
            OptionalOperationOutcome::TimedOut => Self::TimedOut,
            OptionalOperationOutcome::Advice => Self::Advice,
        }
    }
}

impl From<wire::OptionalOperationOutcome> for OptionalOperationOutcome {
    fn from(value: wire::OptionalOperationOutcome) -> Self {
        match value {
            wire::OptionalOperationOutcome::Disabled => Self::Disabled,
            wire::OptionalOperationOutcome::Busy => Self::Busy,
            wire::OptionalOperationOutcome::Backoff => Self::Backoff,
            wire::OptionalOperationOutcome::Unavailable => Self::Unavailable,
            wire::OptionalOperationOutcome::VerificationFailed => Self::VerificationFailed,
            wire::OptionalOperationOutcome::InferenceFailed => Self::InferenceFailed,
            wire::OptionalOperationOutcome::TimedOut => Self::TimedOut,
            wire::OptionalOperationOutcome::Advice => Self::Advice,
        }
    }
}

impl From<DecisionQuestion> for wire::DecisionQuestion {
    fn from(value: DecisionQuestion) -> Self {
        Self {
            ordinal: wide(value.ordinal),
            kind: value.kind,
            alternatives: wide(value.alternatives),
        }
    }
}

impl TryFrom<wire::DecisionQuestion> for DecisionQuestion {
    type Error = WireError;

    fn try_from(value: wire::DecisionQuestion) -> Result<Self, WireError> {
        Ok(Self {
            ordinal: count(value.ordinal)?,
            kind: value.kind,
            alternatives: count(value.alternatives)?,
        })
    }
}

impl From<DecisionAnswer> for wire::DecisionAnswer {
    fn from(value: DecisionAnswer) -> Self {
        Self {
            question: wide(value.question),
            kind: value.kind,
            value: value.value,
            selected_option: value.selected_option.map(wide),
            probabilities: value.probabilities,
            omitted_probabilities: wide(value.omitted_probabilities),
            confidence: value.confidence,
        }
    }
}

impl TryFrom<wire::DecisionAnswer> for DecisionAnswer {
    type Error = WireError;

    fn try_from(value: wire::DecisionAnswer) -> Result<Self, WireError> {
        if value.probabilities.as_ref().is_some_and(|values| {
            values.len() > MAX_DECISION_PROBABILITIES
                || values
                    .iter()
                    .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        }) {
            return Err(WireError::DecisionProjection(
                "invalid decision probabilities",
            ));
        }
        Ok(Self {
            question: count(value.question)?,
            kind: value.kind,
            value: value.value,
            selected_option: value.selected_option.map(count).transpose()?,
            probabilities: value.probabilities,
            omitted_probabilities: count(value.omitted_probabilities)?,
            confidence: value.confidence,
        })
    }
}

impl From<DecisionProjection> for wire::DecisionProjection {
    fn from(value: DecisionProjection) -> Self {
        Self {
            schema_version: value.schema_version,
            question_count: wide(value.question_count),
            questions: value.questions.into_iter().map(Into::into).collect(),
            omitted_questions: wide(value.omitted_questions),
            answers: value
                .answers
                .map(|answers| answers.into_iter().map(Into::into).collect()),
            omitted_answers: value.omitted_answers.map(wide),
            producer_omitted_evidence: value.producer_omitted_evidence,
            applied: value.applied,
        }
    }
}

impl TryFrom<wire::DecisionProjection> for DecisionProjection {
    type Error = WireError;

    fn try_from(value: wire::DecisionProjection) -> Result<Self, WireError> {
        if value.schema_version != DECISION_PROJECTION_VERSION {
            return Err(WireError::DecisionProjection(
                "unsupported decision projection version",
            ));
        }
        if value.questions.len() > MAX_DECISION_QUESTIONS {
            return Err(WireError::DecisionProjection(
                "decision question bound exceeded",
            ));
        }
        if value
            .answers
            .as_ref()
            .is_some_and(|answers| answers.len() > MAX_DECISION_QUESTIONS)
        {
            return Err(WireError::DecisionProjection(
                "decision answer bound exceeded",
            ));
        }
        Ok(Self {
            schema_version: value.schema_version,
            question_count: count(value.question_count)?,
            questions: value
                .questions
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            omitted_questions: count(value.omitted_questions)?,
            answers: value
                .answers
                .map(|answers| {
                    answers
                        .into_iter()
                        .map(TryInto::try_into)
                        .collect::<Result<_, _>>()
                })
                .transpose()?,
            omitted_answers: value.omitted_answers.map(count).transpose()?,
            producer_omitted_evidence: value.producer_omitted_evidence,
            applied: value.applied,
        })
    }
}

impl From<OptionalOperationObservation> for wire::OptionalOperationObservation {
    fn from(value: OptionalOperationObservation) -> Self {
        Self {
            outcome: value.outcome.into(),
            discovery_invocations: value.discovery_invocations,
            model_listing_invocations: value.model_listing_invocations,
            verification_invocations: value.verification_invocations,
            inference_invocations: value.inference_invocations,
            elapsed_ms: value.elapsed_ms,
            verification_cache_hit: value.verification_cache_hit,
            effective_provider: value.effective_provider,
            effective_model: value.effective_model,
            inference_usage: value.inference_usage,
            verification_usage: value.verification_usage,
            verification_cost_usd: value.verification_cost_usd,
            transport_attempts: value.transport_attempts,
            decision: value.decision.map(Into::into),
            failure: value.failure,
        }
    }
}

impl TryFrom<wire::OptionalOperationObservation> for OptionalOperationObservation {
    type Error = WireError;

    fn try_from(value: wire::OptionalOperationObservation) -> Result<Self, WireError> {
        Ok(Self {
            outcome: value.outcome.into(),
            discovery_invocations: value.discovery_invocations,
            model_listing_invocations: value.model_listing_invocations,
            verification_invocations: value.verification_invocations,
            inference_invocations: value.inference_invocations,
            elapsed_ms: value.elapsed_ms,
            verification_cache_hit: value.verification_cache_hit,
            effective_provider: value.effective_provider,
            effective_model: value.effective_model,
            inference_usage: value.inference_usage,
            verification_usage: value.verification_usage,
            verification_cost_usd: value.verification_cost_usd,
            transport_attempts: value.transport_attempts,
            decision: value.decision.map(TryInto::try_into).transpose()?,
            failure: value.failure,
        })
    }
}

impl From<OptionalResponse> for wire::OptionalResponse {
    fn from(value: OptionalResponse) -> Self {
        Self {
            response: value.response,
            observation: value.observation.map(Into::into),
        }
    }
}

impl TryFrom<wire::OptionalResponse> for OptionalResponse {
    type Error = WireError;

    fn try_from(value: wire::OptionalResponse) -> Result<Self, WireError> {
        Ok(Self {
            response: value.response,
            observation: value.observation.map(TryInto::try_into).transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judgement::{QuestionKind, Request, State, Usage};
    use std::collections::BTreeMap;

    fn observation() -> OptionalOperationObservation {
        OptionalOperationObservation {
            outcome: OptionalOperationOutcome::Advice,
            inference_invocations: 1,
            effective_provider: Some("bcode.fake-provider".into()),
            inference_usage: Some(Usage {
                input_tokens: 3,
                output_tokens: 1,
            }),
            decision: Some(DecisionProjection {
                schema_version: DECISION_PROJECTION_VERSION,
                question_count: 1,
                questions: vec![DecisionQuestion {
                    ordinal: 0,
                    kind: QuestionKind::YesNo,
                    alternatives: 0,
                }],
                omitted_questions: 0,
                answers: Some(vec![DecisionAnswer {
                    question: 0,
                    kind: QuestionKind::YesNo,
                    value: Some(0.25),
                    selected_option: None,
                    probabilities: None,
                    omitted_probabilities: 0,
                    confidence: None,
                }]),
                omitted_answers: Some(0),
                producer_omitted_evidence: None,
                applied: None,
            }),
            ..OptionalOperationObservation::default()
        }
    }

    #[test]
    fn requests_and_responses_cross_the_bridge_unchanged() {
        let request = OptionalRequest {
            feature: Feature::ToolResultTriage,
            selection: Some(SetupSelection {
                provider_plugin_id: "bcode.jev".into(),
                model_id: "jev-1".into(),
                auth_profile: String::new(),
            }),
            route: OptionalRoute::SessionModel,
            request: Request {
                model_id: "auto".into(),
                state: State::Text("bounded".into()),
                questions: BTreeMap::new(),
            },
        };
        let payload = optional_judge_payload(request.clone()).unwrap();
        assert_eq!(payload["request"]["feature"], "tool_result_triage");
        assert_eq!(read_optional_judge_payload(payload).unwrap(), request);

        let response = OptionalResponse {
            response: None,
            observation: Some(observation()),
        };
        let payload = optional_response_payload(response.clone()).unwrap();
        assert_eq!(read_optional_response_payload(payload).unwrap(), response);
    }

    /// Turn observations and eval captures store the domain observation's JSON; it reads
    /// through the contract and back.
    #[test]
    fn stored_observation_reads_through_the_contract() {
        let stored = serde_json::to_value(OptionalResponse {
            response: None,
            observation: Some(observation()),
        })
        .unwrap();
        let read = read_optional_response_payload(stored).unwrap();
        assert_eq!(read.observation, Some(observation()));
    }

    #[test]
    fn decision_projections_outside_their_bounds_are_refused() {
        let mut response = OptionalResponse {
            response: None,
            observation: Some(observation()),
        };
        let mut payload = optional_response_payload(response.clone()).unwrap();
        payload["observation"]["decision"]["schema_version"] = 2.into();
        assert!(read_optional_response_payload(payload).is_err());
        if let Some(DecisionProjection { answers, .. }) = response
            .observation
            .as_mut()
            .and_then(|observation| observation.decision.as_mut())
        {
            answers.as_mut().unwrap()[0].probabilities = Some(vec![1.5]);
        }
        let payload = optional_response_payload(response).unwrap();
        assert!(read_optional_response_payload(payload).is_err());
    }
}
