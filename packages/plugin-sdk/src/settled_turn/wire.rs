//! Conversions between the settled-turn domain types and the generated
//! `settled-turn-observer/v1` and `settled-turn-host/v1` records, and the frames each side
//! sends.
//!
//! The observer contract crosses as checked frames. The host contract is served on the
//! observer's application request, so its request crosses as the JSON of its generated request
//! frame.

use std::collections::BTreeSet;

use bcode_session_models::outcome_ledger::{
    LedgerCounts, LedgerSummary, LedgerSummaryItem, OutcomeState,
};
use bcode_session_models::{ModelTurnOutcome, SessionId, TurnOrigin, TurnPriority};

use super::{
    ExecutionContinuity, FollowUp, HostRequest, ObserverResponse, OrchestrationReview, ReviewInput,
    ReviewNote, ReviewRequest, ReviewResponse, SettledTurn, TurnReviewContext, contract,
    host_contract,
};
use crate::{ServiceRequest, ServiceResponse};

fn collect<T, U: From<T>>(values: impl IntoIterator<Item = T>) -> Vec<U> {
    values.into_iter().map(U::from).collect()
}

macro_rules! enum_conversions {
    ($domain:ty, $wire:ty { $($variant:ident),+ $(,)? }) => {
        impl From<$domain> for $wire {
            fn from(value: $domain) -> Self {
                match value {
                    $(<$domain>::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$wire> for $domain {
            fn from(value: $wire) -> Self {
                match value {
                    $(<$wire>::$variant => Self::$variant,)+
                }
            }
        }
    };
}

enum_conversions!(
    ModelTurnOutcome,
    contract::ModelTurnOutcome {
        Completed,
        Cancelled,
        Error,
        IdleTimeout,
        ToolRoundLimitReached,
        ProviderUnavailable,
    }
);
enum_conversions!(
    TurnPriority,
    contract::TurnPriority {
        Interactive,
        Background
    }
);
enum_conversions!(
    ExecutionContinuity,
    contract::ExecutionContinuity { Fresh, Recovery }
);
enum_conversions!(
    OutcomeState,
    contract::OutcomeState {
        NotStarted,
        InProgress,
        Delivered,
        Blocked,
    }
);

impl From<SettledTurn> for contract::SettledTurn {
    fn from(facts: SettledTurn) -> Self {
        Self {
            session_id: facts.session_id.into(),
            turn_id: facts.turn_id,
            trigger_sequence: facts.trigger_sequence,
            outcome: facts.outcome.into(),
            priority: facts.priority.into(),
            has_origin: facts.has_origin,
            correlated: facts.correlated,
            continuity: facts.continuity.into(),
            cancellation_requested: facts.cancellation_requested,
        }
    }
}

impl From<contract::SettledTurn> for SettledTurn {
    fn from(facts: contract::SettledTurn) -> Self {
        Self {
            session_id: SessionId::from(facts.session_id),
            turn_id: facts.turn_id,
            trigger_sequence: facts.trigger_sequence,
            outcome: facts.outcome.into(),
            priority: facts.priority.into(),
            has_origin: facts.has_origin,
            correlated: facts.correlated,
            continuity: facts.continuity.into(),
            cancellation_requested: facts.cancellation_requested,
        }
    }
}

impl From<bcode_tool::ToolInvocationServiceRequest> for contract::ApplicationRequest {
    fn from(request: bcode_tool::ToolInvocationServiceRequest) -> Self {
        Self {
            invocation_id: request.invocation_id,
            request_id: request.request_id,
            route_id: request.route_id,
            interface_id: request.interface_id,
            operation: request.operation,
            payload: request.payload,
        }
    }
}

impl From<contract::ApplicationRequest> for bcode_tool::ToolInvocationServiceRequest {
    fn from(request: contract::ApplicationRequest) -> Self {
        Self {
            invocation_id: request.invocation_id,
            request_id: request.request_id,
            route_id: request.route_id,
            interface_id: request.interface_id,
            operation: request.operation,
            payload: request.payload,
        }
    }
}

impl From<ObserverResponse> for contract::ObserverResponse {
    fn from(response: ObserverResponse) -> Self {
        match response {
            ObserverResponse::NoAction => Self::NoAction,
            ObserverResponse::Application { request } => Self::Application {
                request: request.into(),
            },
        }
    }
}

impl From<contract::ObserverResponse> for ObserverResponse {
    fn from(response: contract::ObserverResponse) -> Self {
        match response {
            contract::ObserverResponse::NoAction => Self::NoAction,
            contract::ObserverResponse::Application { request } => Self::Application {
                request: request.into(),
            },
        }
    }
}

impl From<TurnOrigin> for contract::TurnOrigin {
    fn from(origin: TurnOrigin) -> Self {
        Self {
            producer: origin.producer,
            correlation_id: origin.correlation_id,
            display_label: origin.display_label,
        }
    }
}

impl From<contract::TurnOrigin> for TurnOrigin {
    fn from(origin: contract::TurnOrigin) -> Self {
        Self {
            producer: origin.producer,
            correlation_id: origin.correlation_id,
            display_label: origin.display_label,
        }
    }
}

impl From<LedgerCounts> for contract::LedgerCounts {
    fn from(counts: LedgerCounts) -> Self {
        Self {
            not_started: counts.not_started,
            in_progress: counts.in_progress,
            delivered: counts.delivered,
            blocked: counts.blocked,
        }
    }
}

impl From<contract::LedgerCounts> for LedgerCounts {
    fn from(counts: contract::LedgerCounts) -> Self {
        Self {
            not_started: counts.not_started,
            in_progress: counts.in_progress,
            delivered: counts.delivered,
            blocked: counts.blocked,
        }
    }
}

impl From<LedgerSummaryItem> for contract::LedgerSummaryItem {
    fn from(item: LedgerSummaryItem) -> Self {
        Self {
            id: item.id,
            text: item.text,
            state: item.state.into(),
            reason: item.reason,
        }
    }
}

impl From<contract::LedgerSummaryItem> for LedgerSummaryItem {
    fn from(item: contract::LedgerSummaryItem) -> Self {
        Self {
            id: item.id,
            text: item.text,
            state: item.state.into(),
            reason: item.reason,
        }
    }
}

impl From<LedgerSummary> for contract::LedgerSummary {
    fn from(summary: LedgerSummary) -> Self {
        Self {
            counts: summary.counts.into(),
            actionable: collect(summary.actionable),
            blocked: collect(summary.blocked),
            delivered_without_evidence: summary.delivered_without_evidence,
            truncated: summary.truncated,
        }
    }
}

impl From<contract::LedgerSummary> for LedgerSummary {
    fn from(summary: contract::LedgerSummary) -> Self {
        Self {
            counts: summary.counts.into(),
            actionable: collect(summary.actionable),
            blocked: collect(summary.blocked),
            delivered_without_evidence: summary.delivered_without_evidence,
            truncated: summary.truncated,
        }
    }
}

impl From<OrchestrationReview> for contract::OrchestrationReview {
    fn from(review: OrchestrationReview) -> Self {
        Self {
            ledger: review.ledger.map(Into::into),
            queued_tasks: review.queued_tasks,
            queue_paused: review.queue_paused,
            running_children: review.running_children,
        }
    }
}

impl From<contract::OrchestrationReview> for OrchestrationReview {
    fn from(review: contract::OrchestrationReview) -> Self {
        Self {
            ledger: review.ledger.map(Into::into),
            queued_tasks: review.queued_tasks,
            queue_paused: review.queue_paused,
            running_children: review.running_children,
        }
    }
}

impl From<ReviewInput> for contract::ReviewInput {
    fn from(input: ReviewInput) -> Self {
        Self {
            sequence: input.sequence,
            text: input.text,
            origin: input.origin.map(Into::into),
            tool_calls: input.tool_calls,
            tool_names: collect(input.tool_names),
            skills: collect(input.skills),
        }
    }
}

impl From<contract::ReviewInput> for ReviewInput {
    fn from(input: contract::ReviewInput) -> Self {
        Self {
            sequence: input.sequence,
            text: input.text,
            origin: input.origin.map(Into::into),
            tool_calls: input.tool_calls,
            tool_names: input.tool_names.into_iter().collect::<BTreeSet<_>>(),
            skills: input.skills.into_iter().collect::<BTreeSet<_>>(),
        }
    }
}

impl From<TurnReviewContext> for contract::TurnReviewContext {
    fn from(context: TurnReviewContext) -> Self {
        Self {
            inputs: collect(context.inputs),
            final_response: context.final_response,
            has_parent: context.has_parent,
            pending_input: context.pending_input,
            truncated: context.truncated,
            orchestration: context.orchestration.map(Into::into),
        }
    }
}

impl From<contract::TurnReviewContext> for TurnReviewContext {
    fn from(context: contract::TurnReviewContext) -> Self {
        Self {
            inputs: collect(context.inputs),
            final_response: context.final_response,
            has_parent: context.has_parent,
            pending_input: context.pending_input,
            truncated: context.truncated,
            orchestration: context.orchestration.map(Into::into),
        }
    }
}

impl From<ReviewRequest> for contract::ReviewRequest {
    fn from(request: ReviewRequest) -> Self {
        Self {
            facts: request.facts.into(),
            context: request.context.into(),
        }
    }
}

impl From<contract::ReviewRequest> for ReviewRequest {
    fn from(request: contract::ReviewRequest) -> Self {
        Self {
            facts: request.facts.into(),
            context: request.context.into(),
        }
    }
}

impl From<FollowUp> for contract::FollowUp {
    fn from(follow_up: FollowUp) -> Self {
        Self {
            text: follow_up.text,
            correlation_id: follow_up.correlation_id,
            display_label: follow_up.display_label,
        }
    }
}

impl From<contract::FollowUp> for FollowUp {
    fn from(follow_up: contract::FollowUp) -> Self {
        Self {
            text: follow_up.text,
            correlation_id: follow_up.correlation_id,
            display_label: follow_up.display_label,
        }
    }
}

impl From<ReviewNote> for contract::ReviewNote {
    fn from(note: ReviewNote) -> Self {
        Self {
            note_id: note.note_id,
            text: note.text,
        }
    }
}

impl From<contract::ReviewNote> for ReviewNote {
    fn from(note: contract::ReviewNote) -> Self {
        Self {
            note_id: note.note_id,
            text: note.text,
        }
    }
}

impl From<ReviewResponse> for contract::ReviewResponse {
    fn from(response: ReviewResponse) -> Self {
        Self {
            summary: response.summary,
            note: response.note.map(Into::into),
            follow_up: response.follow_up.map(Into::into),
        }
    }
}

impl From<contract::ReviewResponse> for ReviewResponse {
    fn from(response: contract::ReviewResponse) -> Self {
        Self {
            summary: response.summary,
            note: response.note.map(Into::into),
            follow_up: response.follow_up.map(Into::into),
        }
    }
}

impl From<HostRequest> for host_contract::HostReviewRequest {
    fn from(request: HostRequest) -> Self {
        let HostRequest::Review {
            session_id,
            turn_id,
            orchestration,
        } = request;
        Self {
            session_id: session_id.into(),
            turn_id,
            orchestration,
        }
    }
}

impl From<host_contract::HostReviewRequest> for HostRequest {
    fn from(request: host_contract::HostReviewRequest) -> Self {
        Self::Review {
            session_id: SessionId::from(request.session_id),
            turn_id: request.turn_id,
            orchestration: request.orchestration,
        }
    }
}

/// The application request an observer answers `observe` with to ask the host for
/// `request`: `settled-turn-host/v1` `review` carrying the JSON of its generated request
/// frame.
#[must_use]
pub fn host_review_request(
    invocation_id: String,
    request_id: String,
    request: HostRequest,
) -> bcode_tool::ToolInvocationServiceRequest {
    // A frame of an identifier, a string and a boolean always encodes.
    let payload = serde_json::to_value(host_contract::client::ReviewRequest {
        request: request.into(),
    })
    .unwrap_or(serde_json::Value::Null);
    bcode_tool::ToolInvocationServiceRequest {
        invocation_id,
        request_id,
        route_id: None,
        interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
        operation: host_contract::OP_REVIEW.as_str().to_owned(),
        payload,
    }
}

/// The host request an application request carries, when it asks `settled-turn-host/v1`;
/// `Some(Err(_))` when it names that interface but is not a well-formed `review`.
#[must_use]
pub fn read_host_review_request(
    request: &bcode_tool::ToolInvocationServiceRequest,
) -> Option<Result<HostRequest, &'static str>> {
    (request.interface_id == host_contract::INTERFACE_ID_STR).then(|| {
        if request.operation != host_contract::OP_REVIEW.as_str() {
            return Err("unsupported settled-turn host operation");
        }
        serde_json::from_value::<host_contract::client::ReviewRequest>(request.payload.clone())
            .map(|frame| frame.request.into())
            .map_err(|_| "invalid settled review request")
    })
}

/// The checked request frame of a `review` call.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn review_payload(request: &ReviewRequest) -> Result<Vec<u8>, String> {
    crate::endpoint_request_payload::<contract::client::ReviewEndpoint>(
        &contract::client::ReviewRequest {
            request: request.clone().into(),
        },
    )
    .map_err(|error| error.to_string())
}

/// Decode the checked response frame of a `review` call.
///
/// # Errors
///
/// Returns an error when `payload` is not a `review` response frame.
pub fn decode_review_response(payload: &[u8]) -> Result<ReviewResponse, String> {
    crate::decode_endpoint_response_payload::<contract::client::ReviewEndpoint>(payload)
        .map(Into::into)
        .map_err(|error| error.to_string())
}

/// One call an observer serves.
#[derive(Debug, Clone)]
pub enum ObserverCall {
    /// `observe` of these facts.
    Observe(SettledTurn),
    /// `review` with this request.
    Review(ReviewRequest),
}

impl ObserverCall {
    /// Decode one `settled-turn-observer/v1` call.
    ///
    /// # Errors
    ///
    /// Returns the error response to answer with when `request` is not a well-formed call of
    /// the observer contract.
    pub fn decode(request: &ServiceRequest) -> Result<Self, ServiceResponse> {
        if request.operation == contract::OP_REVIEW.as_str() {
            crate::decode_endpoint_request::<contract::client::ReviewEndpoint>(request)
                .map(|call| Self::Review(call.request.into()))
        } else {
            crate::decode_endpoint_request::<contract::client::ObserveEndpoint>(request)
                .map(|call| Self::Observe(call.facts.into()))
        }
    }
}

/// Answer `observe` with `response`'s checked response frame.
#[must_use]
pub fn observe_response(response: ObserverResponse) -> ServiceResponse {
    crate::endpoint_response::<contract::client::ObserveEndpoint>(&response.into())
}

/// Answer `review` with `response`'s checked response frame.
#[must_use]
pub fn review_response(response: ReviewResponse) -> ServiceResponse {
    crate::endpoint_response::<contract::client::ReviewEndpoint>(&response.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_requests_cross_as_their_request_frame_json() {
        let session_id = SessionId::new();
        let asked = HostRequest::Review {
            session_id,
            turn_id: "turn".into(),
            orchestration: true,
        };
        let request = host_review_request("gate".into(), "r1".into(), asked.clone());
        assert_eq!(request.operation, "review");
        assert_eq!(
            request.payload,
            serde_json::json!({"request": {
                "session_id": session_id.to_string(),
                "turn_id": "turn",
                "orchestration": true,
            }})
        );
        assert_eq!(read_host_review_request(&request), Some(Ok(asked)));

        let mut other = request.clone();
        other.interface_id = "other/v1".into();
        assert_eq!(read_host_review_request(&other), None);
        let mut smuggled = request;
        smuggled.payload["request"]["invocation_id"] = serde_json::json!("spoof");
        assert!(matches!(read_host_review_request(&smuggled), Some(Err(_))));
    }
}
