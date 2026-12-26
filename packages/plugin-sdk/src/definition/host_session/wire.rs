//! Crossing [`HostSessionRequest`](Q) and [`HostSessionResponse`](R) as
//! `product-host-session/v1` operations.
//!
//! A request crosses as the operation it is, carrying that operation's checked request
//! frame; its answer is that operation's response frame. Product payloads cross as base64.
//!
//! Byte budgets bound these frames: the exact bytes the retained transport carries. Every
//! field a frame encodes is bounded by request validation (identifiers, page sizes and the
//! payload cap) or by the producer's own reservation, so a frame is encoded and then
//! measured, never admitted on an estimate.

use super::contract::{self, client};
use crate::definition::host_session_models::{
    HostSessionRequest as Q, HostSessionResponse as R, JobReservation, MAX_SESSION_ENVELOPE_BYTES,
    SessionBudget, SessionCode, SessionJobRecord, SessionOperationRecord, SessionOutcome,
    SessionServiceKind,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bmux_plugin_sdk::{OperationId, TypedServiceEndpoint};
use serde::Serialize;
use serde::de::DeserializeOwned;

impl From<SessionBudget> for contract::SessionBudget {
    fn from(budget: SessionBudget) -> Self {
        Self {
            max_jobs: budget.max_jobs,
            max_operations: budget.max_operations,
            max_request_bytes: budget.max_request_bytes,
            max_response_bytes: budget.max_response_bytes,
            retained_bytes: budget.retained_bytes,
        }
    }
}

impl From<contract::SessionBudget> for SessionBudget {
    fn from(budget: contract::SessionBudget) -> Self {
        Self {
            max_jobs: budget.max_jobs,
            max_operations: budget.max_operations,
            max_request_bytes: budget.max_request_bytes,
            max_response_bytes: budget.max_response_bytes,
            retained_bytes: budget.retained_bytes,
        }
    }
}

impl From<JobReservation> for contract::JobReservation {
    fn from(reservation: JobReservation) -> Self {
        Self {
            operations: reservation.operations,
            request_bytes: reservation.request_bytes,
            response_bytes: reservation.response_bytes,
        }
    }
}

impl From<contract::JobReservation> for JobReservation {
    fn from(reservation: contract::JobReservation) -> Self {
        Self {
            operations: reservation.operations,
            request_bytes: reservation.request_bytes,
            response_bytes: reservation.response_bytes,
        }
    }
}

macro_rules! codes {
    ($($name:ident),* $(,)?) => {
        impl From<SessionCode> for contract::SessionCode {
            fn from(code: SessionCode) -> Self {
                match code {
                    $(SessionCode::$name => Self::$name,)*
                }
            }
        }
        impl From<contract::SessionCode> for SessionCode {
            fn from(code: contract::SessionCode) -> Self {
                match code {
                    $(contract::SessionCode::$name => Self::$name,)*
                }
            }
        }
    };
}

codes!(
    UnsupportedContract,
    InvalidRequest,
    InvalidBudget,
    CapacityExceeded,
    ConflictingRequest,
    Unavailable,
    PermissionDenied,
    AdmissionsClosed,
    UnknownJob,
    UnknownOperation,
    StaleReceipt,
    NotJoined,
    UnacknowledgedOutcomes,
    RequestLimitExceeded,
    ResponseLimitExceeded,
    CancelledBeforeEffects,
    ProducerFailed,
    InvalidResponse,
);

const fn duration(timeout: std::time::Duration) -> contract::Duration {
    contract::Duration {
        secs: timeout.as_secs(),
        nanos: timeout.subsec_nanos(),
    }
}

fn from_duration(timeout: &contract::Duration) -> Option<std::time::Duration> {
    (timeout.nanos < 1_000_000_000).then(|| std::time::Duration::new(timeout.secs, timeout.nanos))
}

fn outcome(outcome: &SessionOutcome) -> contract::SessionOutcome {
    match outcome {
        SessionOutcome::Completed { payload } => {
            contract::SessionOutcome::Completed(BASE64.encode(payload))
        }
        SessionOutcome::RejectedBeforeEffects { code } => {
            contract::SessionOutcome::RejectedBeforeEffects((*code).into())
        }
        SessionOutcome::EffectsUnresolved {
            code,
            observed_bytes,
        } => contract::SessionOutcome::EffectsUnresolved {
            code: (*code).into(),
            observed_bytes: *observed_bytes,
        },
    }
}

fn from_outcome(outcome: contract::SessionOutcome) -> Option<SessionOutcome> {
    Some(match outcome {
        contract::SessionOutcome::Completed(payload) => SessionOutcome::Completed {
            payload: BASE64.decode(payload).ok()?,
        },
        contract::SessionOutcome::RejectedBeforeEffects(code) => {
            SessionOutcome::RejectedBeforeEffects { code: code.into() }
        }
        contract::SessionOutcome::EffectsUnresolved {
            code,
            observed_bytes,
        } => SessionOutcome::EffectsUnresolved {
            code: code.into(),
            observed_bytes,
        },
    })
}

fn job_record(record: &SessionJobRecord) -> contract::JobRecord {
    contract::JobRecord {
        job: record.job.into(),
        request_id: record.request_id.into(),
        reservation: record.reservation.into(),
        admissions_closed: record.admissions_closed,
        joined: record.joined,
        released: record.released,
    }
}

fn from_job_record(record: contract::JobRecord) -> SessionJobRecord {
    SessionJobRecord {
        job: record.job.into_inner(),
        request_id: record.request_id.into_inner(),
        reservation: record.reservation.into(),
        admissions_closed: record.admissions_closed,
        joined: record.joined,
        released: record.released,
    }
}

fn operation_record(record: &SessionOperationRecord) -> contract::OperationRecord {
    contract::OperationRecord {
        job: record.job.into(),
        operation: record.operation.into(),
        request_id: record.request_id.into(),
        acknowledged: record.acknowledged,
    }
}

const fn from_operation_record(record: &contract::OperationRecord) -> SessionOperationRecord {
    SessionOperationRecord {
        job: record.job.into_inner(),
        operation: record.operation.into_inner(),
        request_id: record.request_id.into_inner(),
        acknowledged: record.acknowledged,
    }
}

fn frame<E: TypedServiceEndpoint>(request: &E::Request) -> Result<Vec<u8>, SessionCode> {
    crate::endpoint_request_payload::<E>(request).map_err(|_| SessionCode::InvalidRequest)
}

fn decoded<E: TypedServiceEndpoint>(payload: &[u8]) -> Option<E::Request>
where
    E::Request: DeserializeOwned,
{
    crate::decode_endpoint_request_payload::<E>(payload).ok()
}

fn respond<E: TypedServiceEndpoint>(response: &E::Response) -> Result<Vec<u8>, SessionCode>
where
    E::Response: Serialize,
{
    bmux_plugin_sdk::encode_service_message(response)
        .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
        .map_err(|_| SessionCode::InvalidResponse)
}

fn answer<E: TypedServiceEndpoint>(payload: &[u8]) -> Result<E::Response, SessionCode> {
    crate::decode_endpoint_response_payload::<E>(payload).map_err(|_| SessionCode::InvalidResponse)
}

/// Whether `operation` names one of the contract's operations.
#[must_use]
pub fn is_operation(operation: &str) -> bool {
    [
        contract::OP_NEGOTIATE,
        contract::OP_BEGIN_JOB,
        contract::OP_START,
        contract::OP_OBSERVE,
        contract::OP_CLOSE_JOB,
        contract::OP_JOIN_JOB,
        contract::OP_ACKNOWLEDGE,
        contract::OP_RELEASE_JOB,
        contract::OP_CLOSE_SESSION,
        contract::OP_JOIN_SESSION,
        contract::OP_RELEASE_SESSION,
        contract::OP_LIST_JOBS,
        contract::OP_LIST_OPERATIONS,
    ]
    .iter()
    .any(|known| known.as_str() == operation)
}

/// The negotiation call: its operation and request frame.
///
/// # Errors
/// Returns `InvalidRequest` when the frame cannot be encoded.
pub fn negotiation_call() -> Result<(OperationId, Vec<u8>), SessionCode> {
    Ok((
        contract::OP_NEGOTIATE,
        frame::<client::NegotiateEndpoint>(&())?,
    ))
}

/// Read a negotiation call's request frame; `None` when it is not one.
#[must_use]
pub fn decode_negotiation_call(frame: &[u8]) -> Option<()> {
    decoded::<client::NegotiateEndpoint>(frame)
}

/// The negotiation answer's frame.
///
/// # Errors
/// Returns `InvalidResponse` when the frame cannot be encoded.
pub fn negotiation_frame(budget: SessionBudget) -> Result<Vec<u8>, SessionCode> {
    respond::<client::NegotiateEndpoint>(&budget.into())
}

/// Read a negotiation answer's frame.
///
/// # Errors
/// Returns `InvalidResponse` when `frame` is not one.
pub fn decode_negotiation(frame: &[u8]) -> Result<SessionBudget, SessionCode> {
    answer::<client::NegotiateEndpoint>(frame).map(Into::into)
}

/// `request`'s operation and checked request frame.
///
/// # Errors
/// Returns `InvalidRequest` when the frame cannot be encoded.
// One arm per contract operation: the table reads better whole than split.
#[allow(clippy::too_many_lines)]
pub fn request_call(request: &Q) -> Result<(OperationId, Vec<u8>), SessionCode> {
    Ok(match request {
        Q::BeginJob {
            request_id,
            reservation,
        } => (
            contract::OP_BEGIN_JOB,
            frame::<client::BeginJobEndpoint>(&client::BeginJobRequest {
                request: contract::BeginJobRequest {
                    request_id: (*request_id).into(),
                    reservation: (*reservation).into(),
                },
            })?,
        ),
        Q::Start {
            job,
            request_id,
            capability,
            kind,
            interface,
            operation,
            payload,
            timeout,
        } => (
            contract::OP_START,
            frame::<client::StartEndpoint>(&client::StartRequest {
                request: contract::StartRequest {
                    job: (*job).into(),
                    request_id: (*request_id).into(),
                    capability: capability.clone(),
                    kind: match kind {
                        SessionServiceKind::Query => contract::ServiceKind::Query,
                        SessionServiceKind::Command => contract::ServiceKind::Command,
                        SessionServiceKind::Event => contract::ServiceKind::Event,
                    },
                    interface: interface.clone(),
                    operation: operation.clone(),
                    payload: BASE64.encode(payload),
                    timeout: timeout.map(duration),
                },
            })?,
        ),
        Q::Observe { job, operation } => (
            contract::OP_OBSERVE,
            frame::<client::ObserveEndpoint>(&client::ObserveRequest {
                request: contract::OperationRef {
                    job: (*job).into(),
                    operation: (*operation).into(),
                },
            })?,
        ),
        Q::CloseJob { job } => (
            contract::OP_CLOSE_JOB,
            frame::<client::CloseJobEndpoint>(&client::CloseJobRequest { job: (*job).into() })?,
        ),
        Q::JoinJob { job } => (
            contract::OP_JOIN_JOB,
            frame::<client::JoinJobEndpoint>(&client::JoinJobRequest { job: (*job).into() })?,
        ),
        Q::Acknowledge {
            job,
            operation,
            receipt,
        } => (
            contract::OP_ACKNOWLEDGE,
            frame::<client::AcknowledgeEndpoint>(&client::AcknowledgeRequest {
                request: contract::AcknowledgeRequest {
                    job: (*job).into(),
                    operation: (*operation).into(),
                    receipt: (*receipt).into(),
                },
            })?,
        ),
        Q::ReleaseJob { job } => (
            contract::OP_RELEASE_JOB,
            frame::<client::ReleaseJobEndpoint>(&client::ReleaseJobRequest { job: (*job).into() })?,
        ),
        Q::CloseSession => (
            contract::OP_CLOSE_SESSION,
            frame::<client::CloseSessionEndpoint>(&())?,
        ),
        Q::JoinSession => (
            contract::OP_JOIN_SESSION,
            frame::<client::JoinSessionEndpoint>(&())?,
        ),
        Q::ReleaseSession => (
            contract::OP_RELEASE_SESSION,
            frame::<client::ReleaseSessionEndpoint>(&())?,
        ),
        Q::ListJobs { after, limit } => (
            contract::OP_LIST_JOBS,
            frame::<client::ListJobsEndpoint>(&client::ListJobsRequest {
                request: contract::ListJobsRequest {
                    after: after.map(Into::into),
                    limit: *limit,
                },
            })?,
        ),
        Q::ListOperations { job, after, limit } => (
            contract::OP_LIST_OPERATIONS,
            frame::<client::ListOperationsEndpoint>(&client::ListOperationsRequest {
                request: contract::ListOperationsRequest {
                    job: (*job).into(),
                    after: after.map(Into::into),
                    limit: *limit,
                },
            })?,
        ),
    })
}

/// Read a request of `operation` carrying `frame`; `None` for negotiation, foreign
/// operations and frames that are not the operation's.
#[must_use]
pub fn decode_request(operation: &str, frame: &[u8]) -> Option<Q> {
    let is = |endpoint: OperationId| operation == endpoint.as_str();
    if is(contract::OP_BEGIN_JOB) {
        let call = decoded::<client::BeginJobEndpoint>(frame)?.request;
        Some(Q::BeginJob {
            request_id: call.request_id.into_inner(),
            reservation: call.reservation.into(),
        })
    } else if is(contract::OP_START) {
        let call = decoded::<client::StartEndpoint>(frame)?.request;
        Some(Q::Start {
            job: call.job.into_inner(),
            request_id: call.request_id.into_inner(),
            capability: call.capability,
            kind: match call.kind {
                contract::ServiceKind::Query => SessionServiceKind::Query,
                contract::ServiceKind::Command => SessionServiceKind::Command,
                contract::ServiceKind::Event => SessionServiceKind::Event,
            },
            interface: call.interface,
            operation: call.operation,
            payload: BASE64.decode(call.payload).ok()?,
            timeout: match &call.timeout {
                Some(timeout) => Some(from_duration(timeout)?),
                None => None,
            },
        })
    } else if is(contract::OP_OBSERVE) {
        let call = decoded::<client::ObserveEndpoint>(frame)?.request;
        Some(Q::Observe {
            job: call.job.into_inner(),
            operation: call.operation.into_inner(),
        })
    } else if is(contract::OP_CLOSE_JOB) {
        let call = decoded::<client::CloseJobEndpoint>(frame)?;
        Some(Q::CloseJob {
            job: call.job.into_inner(),
        })
    } else if is(contract::OP_JOIN_JOB) {
        let call = decoded::<client::JoinJobEndpoint>(frame)?;
        Some(Q::JoinJob {
            job: call.job.into_inner(),
        })
    } else if is(contract::OP_ACKNOWLEDGE) {
        let call = decoded::<client::AcknowledgeEndpoint>(frame)?.request;
        Some(Q::Acknowledge {
            job: call.job.into_inner(),
            operation: call.operation.into_inner(),
            receipt: call.receipt.into_inner(),
        })
    } else if is(contract::OP_RELEASE_JOB) {
        let call = decoded::<client::ReleaseJobEndpoint>(frame)?;
        Some(Q::ReleaseJob {
            job: call.job.into_inner(),
        })
    } else if is(contract::OP_CLOSE_SESSION) {
        decoded::<client::CloseSessionEndpoint>(frame).map(|()| Q::CloseSession)
    } else if is(contract::OP_JOIN_SESSION) {
        decoded::<client::JoinSessionEndpoint>(frame).map(|()| Q::JoinSession)
    } else if is(contract::OP_RELEASE_SESSION) {
        decoded::<client::ReleaseSessionEndpoint>(frame).map(|()| Q::ReleaseSession)
    } else if is(contract::OP_LIST_JOBS) {
        let call = decoded::<client::ListJobsEndpoint>(frame)?.request;
        Some(Q::ListJobs {
            after: call.after.map(switchy_uuid::Uuid::into_inner),
            limit: call.limit,
        })
    } else if is(contract::OP_LIST_OPERATIONS) {
        let call = decoded::<client::ListOperationsEndpoint>(frame)?.request;
        Some(Q::ListOperations {
            job: call.job.into_inner(),
            after: call.after.map(switchy_uuid::Uuid::into_inner),
            limit: call.limit,
        })
    } else {
        None
    }
}

type Wire<T> = Result<T, contract::SessionCode>;

/// The response frame answering `request` with `response`.
///
/// # Errors
/// Returns `InvalidResponse` when `response` does not answer `request`'s operation or
/// cannot be encoded.
pub fn response_frame(request: &Q, response: &R) -> Result<Vec<u8>, SessionCode> {
    fn or<T>(response: &R, value: impl FnOnce() -> Option<T>) -> Result<Wire<T>, SessionCode> {
        if let R::Rejected { code } = response {
            return Ok(Err((*code).into()));
        }
        value().map(Ok).ok_or(SessionCode::InvalidResponse)
    }
    let unit = |matches: bool| or(response, || matches.then_some(()));
    let joined = || {
        or(response, || match response {
            R::Pending => Some(false),
            R::Joined => Some(true),
            _ => None,
        })
    };
    match request {
        Q::BeginJob { .. } => {
            respond::<client::BeginJobEndpoint>(&or(response, || match response {
                R::JobBegun { job } => Some((*job).into()),
                _ => None,
            })?)
        }
        Q::Start { .. } => respond::<client::StartEndpoint>(&or(response, || match response {
            R::Started { operation } => Some((*operation).into()),
            _ => None,
        })?),
        Q::Observe { .. } => {
            respond::<client::ObserveEndpoint>(&or(response, || match response {
                R::Pending => Some(contract::Observation::Pending),
                R::Terminal {
                    receipt,
                    outcome: value,
                } => Some(contract::Observation::Terminal {
                    receipt: (*receipt).into(),
                    outcome: outcome(value),
                }),
                _ => None,
            })?)
        }
        Q::CloseJob { .. } => {
            respond::<client::CloseJobEndpoint>(&unit(matches!(response, R::AdmissionsClosed))?)
        }
        Q::JoinJob { .. } => respond::<client::JoinJobEndpoint>(&joined()?),
        Q::Acknowledge { .. } => {
            respond::<client::AcknowledgeEndpoint>(&unit(matches!(response, R::Acknowledged))?)
        }
        Q::ReleaseJob { .. } => {
            respond::<client::ReleaseJobEndpoint>(&unit(matches!(response, R::Released))?)
        }
        Q::CloseSession => {
            respond::<client::CloseSessionEndpoint>(&unit(matches!(response, R::AdmissionsClosed))?)
        }
        Q::JoinSession => respond::<client::JoinSessionEndpoint>(&joined()?),
        Q::ReleaseSession => {
            respond::<client::ReleaseSessionEndpoint>(&unit(matches!(response, R::Released))?)
        }
        Q::ListJobs { .. } => {
            respond::<client::ListJobsEndpoint>(&or(response, || match response {
                R::Jobs { jobs, next } => Some(contract::JobPage {
                    jobs: jobs.iter().map(job_record).collect(),
                    next: next.map(Into::into),
                }),
                _ => None,
            })?)
        }
        Q::ListOperations { .. } => {
            respond::<client::ListOperationsEndpoint>(&or(response, || match response {
                R::Operations { operations, next } => Some(contract::OperationPage {
                    operations: operations.iter().map(operation_record).collect(),
                    next: next.map(Into::into),
                }),
                _ => None,
            })?)
        }
    }
}

/// Read the response frame answering `request`.
///
/// # Errors
/// Returns `InvalidResponse` when `frame` is not the answer of `request`'s operation.
pub fn decode_response(request: &Q, frame: &[u8]) -> Result<R, SessionCode> {
    fn read<T>(answer: Wire<T>, map: impl FnOnce(T) -> Option<R>) -> Result<R, SessionCode> {
        match answer {
            Ok(value) => map(value).ok_or(SessionCode::InvalidResponse),
            Err(code) => Ok(R::Rejected { code: code.into() }),
        }
    }
    let joined = |joined: bool| Some(if joined { R::Joined } else { R::Pending });
    match request {
        Q::BeginJob { .. } => read(answer::<client::BeginJobEndpoint>(frame)?, |job| {
            Some(R::JobBegun {
                job: job.into_inner(),
            })
        }),
        Q::Start { .. } => read(answer::<client::StartEndpoint>(frame)?, |operation| {
            Some(R::Started {
                operation: operation.into_inner(),
            })
        }),
        Q::Observe { .. } => read(answer::<client::ObserveEndpoint>(frame)?, |observation| {
            Some(match observation {
                contract::Observation::Pending => R::Pending,
                contract::Observation::Terminal { receipt, outcome } => R::Terminal {
                    receipt: receipt.into_inner(),
                    outcome: from_outcome(outcome)?,
                },
            })
        }),
        Q::CloseJob { .. } => read(answer::<client::CloseJobEndpoint>(frame)?, |()| {
            Some(R::AdmissionsClosed)
        }),
        Q::JoinJob { .. } => read(answer::<client::JoinJobEndpoint>(frame)?, joined),
        Q::Acknowledge { .. } => read(answer::<client::AcknowledgeEndpoint>(frame)?, |()| {
            Some(R::Acknowledged)
        }),
        Q::ReleaseJob { .. } => read(answer::<client::ReleaseJobEndpoint>(frame)?, |()| {
            Some(R::Released)
        }),
        Q::CloseSession => read(answer::<client::CloseSessionEndpoint>(frame)?, |()| {
            Some(R::AdmissionsClosed)
        }),
        Q::JoinSession => read(answer::<client::JoinSessionEndpoint>(frame)?, joined),
        Q::ReleaseSession => read(answer::<client::ReleaseSessionEndpoint>(frame)?, |()| {
            Some(R::Released)
        }),
        Q::ListJobs { .. } => read(answer::<client::ListJobsEndpoint>(frame)?, |page| {
            Some(R::Jobs {
                jobs: page.jobs.into_iter().map(from_job_record).collect(),
                next: page.next.map(switchy_uuid::Uuid::into_inner),
            })
        }),
        Q::ListOperations { .. } => {
            read(answer::<client::ListOperationsEndpoint>(frame)?, |page| {
                Some(R::Operations {
                    operations: page.operations.iter().map(from_operation_record).collect(),
                    next: page.next.map(switchy_uuid::Uuid::into_inner),
                })
            })
        }
    }
}

/// Check that `request`'s frame fits `limit` bytes (and the envelope cap).
///
/// # Errors
/// Returns `RequestLimitExceeded` when it does not fit, or `InvalidRequest` when it cannot
/// be encoded.
pub fn bounded_request(request: &Q, limit: usize) -> Result<Vec<u8>, SessionCode> {
    let (_, frame) = request_call(request)?;
    if frame.len() > limit.min(MAX_SESSION_ENVELOPE_BYTES) {
        return Err(SessionCode::RequestLimitExceeded);
    }
    Ok(frame)
}

/// Check that the frame answering `request` with `response` fits the envelope cap.
///
/// # Errors
/// Returns `ResponseLimitExceeded` when it does not fit, or `InvalidResponse` when the
/// response does not answer the request.
pub fn bounded_response(request: &Q, response: &R) -> Result<(), SessionCode> {
    if response_frame(request, response)?.len() > MAX_SESSION_ENVELOPE_BYTES {
        return Err(SessionCode::ResponseLimitExceeded);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn unknown_operations_and_foreign_frames_fail_closed() {
        let (_, frame) = request_call(&Q::CloseSession).unwrap();
        assert!(decode_request("future", &frame).is_none());
        assert!(!is_operation("request"));
        // The operation travels beside the frame (and is part of the retained request
        // facts); a frame alone carries only the checked interface identity and arguments.
        assert_eq!(
            decode_request(contract::OP_CLOSE_SESSION.as_str(), &frame),
            Some(Q::CloseSession)
        );
        assert!(decode_request(contract::OP_CLOSE_SESSION.as_str(), b"{}").is_none());
    }

    #[test]
    fn close_and_join_are_distinct_operations() {
        let (close, _) = request_call(&Q::CloseSession).unwrap();
        let (join, _) = request_call(&Q::JoinSession).unwrap();
        assert_ne!(close, join);
        let request = Q::Acknowledge {
            job: Uuid::from_u128(1),
            operation: Uuid::from_u128(2),
            receipt: Uuid::from_u128(3),
        };
        let (operation, frame) = request_call(&request).unwrap();
        assert_eq!(decode_request(operation.as_str(), &frame), Some(request));
    }

    #[test]
    fn outcomes_roundtrip_preserving_effect_uncertainty() {
        let observe = Q::Observe {
            job: Uuid::from_u128(1),
            operation: Uuid::from_u128(2),
        };
        for outcome in [
            SessionOutcome::Completed {
                payload: vec![0, 255, 7],
            },
            SessionOutcome::RejectedBeforeEffects {
                code: SessionCode::CancelledBeforeEffects,
            },
            SessionOutcome::EffectsUnresolved {
                code: SessionCode::ResponseLimitExceeded,
                observed_bytes: Some(u64::MAX),
            },
        ] {
            let reply = R::Terminal {
                receipt: Uuid::from_u128(3),
                outcome,
            };
            let frame = response_frame(&observe, &reply).unwrap();
            assert_eq!(decode_response(&observe, &frame), Ok(reply));
        }
        let rejected = R::Rejected {
            code: SessionCode::ResponseLimitExceeded,
        };
        let frame = response_frame(&observe, &rejected).unwrap();
        assert_eq!(decode_response(&observe, &frame), Ok(rejected));
        // A response of another family never crosses as this operation's answer.
        assert_eq!(
            response_frame(&observe, &R::Joined),
            Err(SessionCode::InvalidResponse)
        );
    }

    #[test]
    fn deadlines_and_pages_cross_exactly() {
        for timeout in [None, Some(std::time::Duration::new(3, 999_999_999))] {
            let start = Q::Start {
                job: Uuid::from_u128(1),
                request_id: Uuid::from_u128(2),
                capability: "bcode.product".into(),
                kind: SessionServiceKind::Command,
                interface: "example/v1".into(),
                operation: "run".into(),
                payload: vec![1, 2, 3],
                timeout,
            };
            let (operation, frame) = request_call(&start).unwrap();
            assert_eq!(decode_request(operation.as_str(), &frame), Some(start));
        }
        let list = Q::ListOperations {
            job: Uuid::from_u128(1),
            after: Some(Uuid::from_u128(4)),
            limit: 2,
        };
        let page = R::Operations {
            operations: vec![SessionOperationRecord {
                job: Uuid::from_u128(1),
                operation: Uuid::from_u128(5),
                request_id: Uuid::from_u128(6),
                acknowledged: true,
            }],
            next: Some(Uuid::from_u128(5)),
        };
        let frame = response_frame(&list, &page).unwrap();
        assert_eq!(decode_response(&list, &frame), Ok(page));
    }
}
