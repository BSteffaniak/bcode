//! Public service microbench adapters. Wire inputs remain producer-owned versioned schemas.
//! No provider answers are injected; prepare/central access/apply is the actual plugin algorithm.
use super::{CaptureStatus, ConsumerCapture, MAX_CAPTURE_BYTES};
use crate::judgement_benchmark::{ConsumerOutput, TerminalOutcome};
use bcode_client::BcodeClient;
use bcode_model::judgement::{Feature, OptionalRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Real producer service algorithms, distinct from normal automatic turn triggers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "service", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServiceConsumer {
    /// Version-one `TriageRequest` at the loop service boundary.
    ToolResultTriage { input: Value },
    /// Version-one `ProgressRequest`: bounded scope/objective/settled observations.
    ProgressMonitoring { input: Value },
    /// Ordered service observations replayed as bounded prefixes, not a static full-window answer.
    ProgressTrajectory {
        input: Value,
        observation_times_ms: Vec<u64>,
    },
    /// Bounded original-evidence selection through producer prepare/central/apply.
    ContextSelection { input: Value },
    /// Producer `SelectionRequest`: purpose recommendations, original eligible candidates.
    Recommendations { input: Value },
    /// `session-categorization/v1` categorize request and one independently preregistered
    /// output dimension.
    SessionCategorization {
        input: Value,
        dimension: CategorizationDimension,
    },
}

/// Classification oracle dimension; do not combine unrelated label vocabularies.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategorizationDimension {
    Task,
    Domain,
}

impl ServiceConsumer {
    /// Feature actually exercised, independent of caller schedule claims.
    #[must_use]
    pub const fn feature(&self) -> Feature {
        match self {
            Self::ToolResultTriage { .. } => Feature::ToolResultTriage,
            Self::ProgressMonitoring { .. } | Self::ProgressTrajectory { .. } => {
                Feature::ProgressMonitoring
            }
            Self::ContextSelection { .. } => Feature::ContextReranking,
            Self::Recommendations { .. } => Feature::Recommendations,
            Self::SessionCategorization { .. } => Feature::SessionCategorization,
        }
    }
}

async fn service(
    client: &BcodeClient,
    interface: &str,
    operation: &str,
    input: &Value,
) -> Result<Value, ()> {
    let payload = serde_json::to_vec(input).map_err(|_| ())?;
    if payload.len() > 16_384 {
        return Err(());
    }
    // Unique public routing fails closed when no producer or multiple producers are registered.
    let response = client
        .call_plugin_service(interface.into(), operation.into(), payload)
        .await
        .map_err(|_| ())?;
    if response.error.is_some() || response.payload.len() > MAX_CAPTURE_BYTES {
        return Err(());
    }
    serde_json::from_slice(&response.payload).map_err(|_| ())
}

/// A corpus input as the request of a producer-owned contract, within the microbench bound.
fn input_request<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, ()> {
    if serde_json::to_vec(input).map_err(|_| ())?.len() > 16_384 {
        return Err(());
    }
    serde_json::from_value(input.clone()).map_err(|_| ())
}

/// Call operation `E` of the producer that uniquely serves its interface; unique public
/// routing fails closed when no producer or multiple producers are registered.
async fn endpoint<E: bmux_plugin_sdk::TypedServiceEndpoint>(
    client: &BcodeClient,
    request: &E::Request,
) -> Result<E::Response, ()> {
    client
        .call_plugin_endpoint::<E>(request)
        .await
        .map_err(|_| ())
}

/// The central optional judgement of a prepared selection, or an absent answer when the
/// producer declined; a prepared request for another feature is refused.
async fn advise(
    client: &BcodeClient,
    prepared: Option<bcode_model::judgement::application_contract::OptionalRequest>,
    feature: Feature,
    capture: &mut ConsumerCapture,
) -> Result<bcode_model::judgement::application_contract::OptionalResponse, ()> {
    let Some(query) = prepared.map(OptionalRequest::from) else {
        capture.telemetry.decisions.skipped();
        return Ok(
            bcode_model::judgement::application_contract::OptionalResponse {
                response: None,
                observation: None,
            },
        );
    };
    if query.feature != feature {
        return Err(());
    }
    Ok(judge(client, &query, capture).await?.into())
}

pub(super) async fn judge(
    client: &BcodeClient,
    query: &OptionalRequest,
    capture: &mut ConsumerCapture,
) -> Result<bcode_model::judgement::OptionalResponse, ()> {
    let stage = capture.telemetry.decisions.begin(query);
    let response = client.optional_judge(query).await.map_err(|_| ())?;
    capture.telemetry.decisions.finish(stage, query, &response);
    capture.telemetry.retain_optional_response(&response);
    Ok(response)
}

pub(super) async fn execute(
    client: &BcodeClient,
    input: ServiceConsumer,
    capture: &mut ConsumerCapture,
) -> Result<(), ()> {
    capture.scope = super::CaptureScope::ServiceMicrobenchmark;
    let output = match input {
        ServiceConsumer::ToolResultTriage { input } => {
            capture.operation = "bcode.loop.tool-result-triage/v1:triage".into();
            let response =
                service(client, "bcode.loop.tool-result-triage/v1", "triage", &input).await?;
            capture.telemetry.retain_service_response(&response)?;
            let advisory = response.get("advisory").ok_or(())?;
            let label = if advisory.is_null() {
                None
            } else {
                Some(advisory["category"].as_str().ok_or(())?.to_owned())
            };
            ConsumerOutput::Classification { label }
        }
        ServiceConsumer::ProgressMonitoring { input } => {
            capture.operation = "bcode.loop.progress-monitoring/v1:observe".into();
            let response = service(
                client,
                "bcode.loop.progress-monitoring/v1",
                "observe",
                &input,
            )
            .await?;
            capture.telemetry.retain_service_response(&response)?;
            if response["version"] != 1 {
                return Err(());
            }
            let advice = response.get("advice").ok_or(())?;
            let label = if advice.is_null() {
                None
            } else {
                Some(
                    match advice["kind"].as_str().ok_or(())? {
                        "repeated_failure" => "stall",
                        "drift" => "drift",
                        _ => return Err(()),
                    }
                    .to_owned(),
                )
            };
            // A microbench invocation has no normal-turn detection timeline. Delay stays unknown.
            ConsumerOutput::Progress {
                label,
                detected_ms: None,
            }
        }
        ServiceConsumer::ProgressTrajectory {
            input,
            observation_times_ms,
        } => {
            capture.operation =
                "bcode.loop.progress-monitoring/v1:observe_prefix_trajectory".into();
            let observations = input["observations"].as_array().ok_or(())?;
            if observations.len() != observation_times_ms.len()
                || observations.len() > 8
                || observation_times_ms
                    .windows(2)
                    .any(|pair| pair[0] >= pair[1])
            {
                return Err(());
            }
            let mut label = None;
            let mut detected_ms = None;
            // Replay supplied timeline prefixes serially. Detection is in corpus timeline units,
            // not wall time or a normal automatic trigger. No future observations reach the service.
            for (index, time) in observation_times_ms.iter().enumerate() {
                let mut prefix = input.clone();
                prefix["observations"] = Value::Array(observations[..=index].to_vec());
                let response = service(
                    client,
                    "bcode.loop.progress-monitoring/v1",
                    "observe",
                    &prefix,
                )
                .await?;
                capture.telemetry.retain_service_response(&response)?;
                if response["version"] != 1 {
                    return Err(());
                }
                let advice = response.get("advice").ok_or(())?;
                if !advice.is_null() && label.is_none() {
                    label = Some(
                        match advice["kind"].as_str().ok_or(())? {
                            "repeated_failure" => "stall",
                            "drift" => "drift",
                            _ => return Err(()),
                        }
                        .to_owned(),
                    );
                    detected_ms = Some(*time);
                }
            }
            ConsumerOutput::Progress { label, detected_ms }
        }
        ServiceConsumer::ContextSelection { input } => {
            use bcode_plugin_sdk::advisory_selection::context_contract::{self, client};
            capture.operation = format!(
                "{}:prepare+optional_judge+apply",
                context_contract::INTERFACE_ID_STR
            );
            let selection: context_contract::SelectionRequest = input_request(&input)?;
            let prepared = endpoint::<client::PrepareEndpoint>(
                client,
                &client::PrepareRequest {
                    request: selection.clone(),
                },
            )
            .await?;
            let judgement = advise(
                client,
                prepared.judgement,
                Feature::ContextReranking,
                capture,
            )
            .await?;
            let response = endpoint::<client::ApplyEndpoint>(
                client,
                &client::ApplyRequest {
                    request: context_contract::ApplyRequest {
                        selection,
                        judgement,
                    },
                },
            )
            .await?;
            capture.telemetry.decisions.applied(Some(response.applied));
            ConsumerOutput::Ranking {
                order: response.ordered_ids,
                admitted: response.included_ids,
            }
        }
        ServiceConsumer::Recommendations { input } => {
            use bcode_plugin_sdk::advisory_selection::skills_contract::{self, Purpose, client};
            capture.operation = format!(
                "{}:prepare+optional_judge+apply",
                skills_contract::INTERFACE_ID_STR
            );
            let selection: skills_contract::SelectionRequest = input_request(&input)?;
            if selection.purpose != Purpose::Recommendations {
                return Err(());
            }
            let prepared = endpoint::<client::PrepareEndpoint>(
                client,
                &client::PrepareRequest {
                    request: selection.clone(),
                },
            )
            .await?;
            let judgement = advise(
                client,
                prepared.judgement,
                Feature::Recommendations,
                capture,
            )
            .await?;
            let response = endpoint::<client::ApplyEndpoint>(
                client,
                &client::ApplyRequest {
                    request: skills_contract::ApplyRequest {
                        selection: selection.clone(),
                        judgement,
                    },
                },
            )
            .await?;
            capture.telemetry.decisions.applied(Some(response.applied));
            let order = response.ordered_ids;
            let actual: std::collections::BTreeSet<&str> =
                order.iter().map(String::as_str).collect();
            let expected: std::collections::BTreeSet<&str> = selection
                .candidates
                .iter()
                .map(|candidate| candidate.id.as_str())
                .collect();
            if order.len() != selection.candidates.len()
                || actual != expected
                || actual.len() != order.len()
                || selection
                    .candidates
                    .iter()
                    .zip(&order)
                    .any(|(candidate, id)| candidate.protected && candidate.id != *id)
            {
                return Err(());
            }
            ConsumerOutput::Ranking {
                admitted: order.clone(),
                order,
            }
        }
        ServiceConsumer::SessionCategorization { input, dimension } => {
            use bcode_plugin_sdk::categorization::contract::{self, client};
            capture.operation = format!("{}:categorize", contract::INTERFACE_ID_STR);
            let request: contract::CategorizeRequest = input_request(&input)?;
            let source_sequence = request.source_sequence;
            let response = endpoint::<client::CategorizeEndpoint>(
                client,
                &client::CategorizeRequest { request },
            )
            .await?;
            capture
                .telemetry
                .retain_service_outcome(response.observation, None)?;
            let label = match response.categorization {
                None => None,
                Some(labels) if labels.source_sequence != source_sequence => return Err(()),
                Some(labels) => Some(match dimension {
                    CategorizationDimension::Task => labels.task,
                    CategorizationDimension::Domain => labels.domain,
                }),
            };
            ConsumerOutput::Classification { label }
        }
    };
    capture.status = match &output {
        ConsumerOutput::Classification { label: None }
        | ConsumerOutput::Progress { label: None, .. } => CaptureStatus::FallbackReasonUnknown,
        _ => CaptureStatus::Captured,
    };
    capture.consumer_executed = true;
    capture.outcome = TerminalOutcome::Succeeded;
    capture.output = Some(output);
    Ok(())
}
