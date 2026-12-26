//! Deterministic failure labels from observations; not an LLM verdict.
//!
//! Default policy is Auto, not Off: eligible verified providers may add advisory
//! grouping. Unavailable/off leaves deterministic labels unchanged. Categories
//! neither alter oracle verdicts nor establish root cause; provider probabilities
//! are not calibrated evidence and are not used as application thresholds.
use bcode_model::judgement::{
    Answer, Feature, OptionalRequest, OptionalResponse, Question, Request, State,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Eval-owned evidence boundary; run identity is not a session turn identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalAttemptJudgementObservation {
    /// Independently evolving eval envelope version; unsupported versions reject.
    pub schema_version: u32,
    /// Actual independently admitted run, unique to this attempt.
    pub run_id: String,
    /// Verified authoritative terminal outcome; unresolved cancellation remains absent.
    pub terminal: Option<bcode_model::judgement::ObservationTerminal>,
    /// The one implemented eval producer and its downstream acknowledgment.
    pub operation: bcode_model::judgement::ConsumerOperationObservation,
    /// Terminal closure plus complete inference and application evidence.
    pub complete: bool,
}

impl EvalAttemptJudgementObservation {
    /// Build from the actual independently observed run status.
    #[must_use]
    pub fn new(
        run_id: String,
        status: &str,
        operation: bcode_model::judgement::ConsumerOperationObservation,
    ) -> Self {
        use bcode_model::judgement::ObservationTerminal;
        let terminal = match status {
            "completed" => Some(ObservationTerminal::Completed),
            "failed" => Some(ObservationTerminal::Failed),
            "cancelled" => Some(ObservationTerminal::Cancelled),
            _ => None,
        };
        let complete =
            terminal.is_some() && operation.inference_complete && operation.application.is_some();
        Self {
            schema_version: 1,
            run_id,
            terminal,
            operation,
            complete,
        }
    }

    /// Validate the implemented bounded eval producer scope without guessing future formats.
    ///
    /// # Errors
    /// Rejects unknown versions, invalid identity, foreign producers, inconsistent closure and
    /// observations over 128 KiB when serialized.
    pub fn validate(&self) -> Result<(), &'static str> {
        use bcode_model::judgement::{ApplicationDisposition, TriggerDisposition};
        let op = &self.operation;
        if self.schema_version != 1
            || self.run_id.is_empty()
            || self.run_id.len() > 128
            || self.run_id.chars().any(char::is_control)
            || op.operation_id != 0
            || op.feature != Feature::EvalCategorization
            || op.inference.len() > 1
            || op.selection.is_some()
            || op.application.is_none()
            || matches!(
                op.application,
                Some(ApplicationDisposition::Unavailable | ApplicationDisposition::Cancelled)
            )
            || (op.trigger != TriggerDisposition::Triggered && !op.inference.is_empty())
            || (op.trigger == TriggerDisposition::Triggered
                && op.inference_complete
                && op.inference.is_empty())
            || (op.trigger != TriggerDisposition::Triggered && !op.inference_complete)
            || (op.application == Some(ApplicationDisposition::Applied)
                && op.trigger != TriggerDisposition::Triggered)
            || self.complete != (self.terminal.is_some() && op.inference_complete)
            || serde_json::to_vec(self)
                .map_err(|_| "invalid eval observation")?
                .len()
                > 128 * 1024
        {
            return Err("invalid eval attempt observation");
        }
        Ok(())
    }
}

const FAILURE_CATEGORIES: &[&str] = &[
    "execution_failure",
    "evidence_gap",
    "deadline",
    "artifact_failure",
    "preservation_failure",
    "completion_disagreement",
    "coordination",
    "uncertain",
];

/// Build one advisory request from measured failure facts, never raw output or prompts.
#[allow(
    clippy::must_use_candidate,
    reason = "Option already enforces must-use; repository policy forbids redundant attributes on Option-returning APIs"
)]
pub fn optional_request(oracle: &Value, diagnosis: &Value) -> Option<OptionalRequest> {
    if diagnosis["labels"].as_array()?.is_empty() {
        return None;
    }
    let mut facts = serde_json::Map::new();
    for key in [
        "capture_complete",
        "timed_out",
        "artifact_correct",
        "artifact_observed",
        "false_completion",
        "preservation_passed",
        "completion_claimed",
        "completion_failure",
    ] {
        if let Some(value) = oracle[key].as_bool() {
            facts.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(status) = oracle["status"]
        .as_str()
        .filter(|status| ["completed", "failed", "cancelled", "unknown"].contains(status))
    {
        facts.insert("status".to_owned(), json!(status));
    }
    if let Some(labels) = diagnosis["labels"].as_array() {
        // Forward only fixed measured predicates, never summaries, attempts, or paths.
        for label in [
            "independent_oracle_completion_disagreement",
            "judgement_gate_withheld_completion",
            "repeated_worker_activation_observed",
        ] {
            if labels.iter().any(|value| value.as_str() == Some(label)) {
                facts.insert(label.to_owned(), json!(true));
            }
        }
    }
    if facts.is_empty() {
        return None;
    }
    Some(OptionalRequest {
        route: bcode_model::judgement::OptionalRoute::Judgement,
        feature: Feature::EvalCategorization,
        selection: None,
        request: Request {
            model_id: "auto".to_owned(),
            state: State::Structured(Value::Object(facts)),
            questions: std::collections::BTreeMap::from([("failure_category".to_owned(), Question::Choice {
                instructions: "Label measured evaluation failure facts for advisory grouping only, never root cause. evidence_gap means incomplete capture or unobservable artifact, not proven incorrect work; artifact_failure requires observed incorrect work. deadline means measured timeout; preservation_failure means measured preservation violation; completion_disagreement means false completion, correct work not terminalized, or a measured oracle/gate disagreement. coordination means repeated worker activation, not proof that repetition caused failure. execution_failure means terminal failure without a more specific measured category. Prefer specific measured facts over generic terminal status; choose uncertain if none is supported or competing facts cannot be resolved. Do not change measured outcomes.".to_owned(),
                options: FAILURE_CATEGORIES.iter().map(|label| ((*label).to_owned(), (*label).to_owned())).collect(),
            })]),
        },
    })
}

/// Execute the real optional-judge adapter after independent failure classification.
///
/// The invocation boundary receives only allowlisted measured facts. Failure to invoke
/// or decode is retained as incomplete inference with an explicit baseline fallback.
#[must_use]
pub fn invoke_attempt(
    oracle: &Value,
    diagnosis: &mut Value,
    invoke: impl FnOnce(&[String]) -> Option<Value>,
) -> bcode_model::judgement::ConsumerOperationObservation {
    let query = optional_request(oracle, diagnosis);
    let result = query.as_ref().and_then(|query| {
        let encoded = serde_json::to_string(query).ok()?;
        let args = [
            "judgement".to_owned(),
            "optional-judge".to_owned(),
            "--request-json".to_owned(),
            encoded,
        ];
        serde_json::from_value(invoke(&args)?).ok()
    });
    settle_attempt(diagnosis, query.as_ref(), result)
}

/// Apply one settled eval producer invocation and acknowledge the actual fallback.
///
/// `query: None` means the measured failure prerequisite was checked and absent.
/// Missing response telemetry is incomplete evidence, never a zero-call baseline.
/// The caller retains authoritative oracle/status/measurements separately.
///
/// # Panics
/// Panics when valid advice has to be attached to a `diagnosis` that is neither an object nor
/// null.
#[must_use]
pub fn settle_attempt(
    diagnosis: &mut Value,
    query: Option<&OptionalRequest>,
    result: Option<OptionalResponse>,
) -> bcode_model::judgement::ConsumerOperationObservation {
    use bcode_model::judgement::{
        ApplicationDisposition, ConsumerOperationObservation, TriggerDisposition,
    };
    // A prior attempt's advice is not this attempt's application acknowledgment.
    if let Some(object) = diagnosis.as_object_mut() {
        object.remove("advisory_model_labels");
    }
    let mut operation = ConsumerOperationObservation {
        operation_id: 0,
        feature: Feature::EvalCategorization,
        trigger: if query.is_some() {
            TriggerDisposition::Triggered
        } else {
            TriggerDisposition::NotApplicable
        },
        inference: Vec::new(),
        inference_complete: query.is_none(),
        application: Some(ApplicationDisposition::BaselineRetained),
        selection: None,
        recommendation: None,
    };
    if let Some(query) = query
        && let Some(result) = result
    {
        if let Some(observation) = &result.observation {
            operation.inference.push(observation.clone());
            operation.inference_complete = true;
        }
        attach_advisory(diagnosis, &query.request, result);
        if diagnosis.get("advisory_model_labels").is_some() {
            operation.application = Some(ApplicationDisposition::Applied);
        }
    }
    operation
}

/// Keep model labels distinct from deterministic observations and oracle verdicts.
///
/// # Panics
/// Panics when valid advice has to be attached to a `diagnosis` that is neither an object nor
/// null.
pub fn attach_advisory(diagnosis: &mut Value, query: &Request, result: OptionalResponse) {
    let Some(response) = result.response else {
        return;
    };
    // Provider capability and numeric validation belongs to central access; this consumer
    // checks exact caller-owned question identity, answer kind, and option cardinality.
    if query.questions.len() != 1 || response.answers.len() != 1 {
        return;
    }
    let Some(Question::Choice { options, .. }) = query.questions.get("failure_category") else {
        return;
    };
    let Some(Answer::Choice { selected, .. }) = response.answers.get("failure_category") else {
        return;
    };
    if !options.contains_key(selected) {
        return;
    }
    diagnosis["advisory_model_labels"] =
        json!({"failure_category":selected,"root_cause_verified":false});
}

/// Derive the deterministic failure labels from a workflow run's oracle facts, step outputs,
/// inspection and metrics.
///
/// Returns the diagnosis document: the labels, never verified as root cause, with the attempts
/// and judgement states they can be checked against.
#[must_use]
pub fn classify(
    oracle: &Value,
    outputs: &Value,
    inspection: &Value,
    metrics: &std::collections::BTreeMap<String, f64>,
) -> Value {
    let mut labels = Vec::new();
    if oracle["capture_complete"] == false {
        labels.push("incomplete_execution_evidence");
    }
    if oracle["status"] == "failed" {
        labels.push("workflow_terminal_failure");
    }
    if oracle["timed_out"] == true {
        labels.push("deadline_exhaustion");
    }
    if oracle["false_completion"] == true {
        labels.push("false_completion");
    }
    if oracle["preservation_passed"] == false {
        labels.push("preservation_violation");
    }
    if oracle["artifact_observed"] == false {
        labels.push("delivered_artifact_unobservable");
    } else if oracle["artifact_correct"] == false {
        labels.push("delivered_artifact_incorrect_or_missing");
    }
    if oracle["completion_failure"] == true {
        labels.push("correct_artifact_not_terminalized");
    }
    let states: Vec<_> = outputs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|value| value["node_id"] == "loop.judgement.evaluate")
        .filter_map(|value| value.get("value"))
        .collect();
    if oracle["artifact_correct"] == true
        && oracle["completion_claimed"] == false
        && !states.is_empty()
    {
        labels.push("independent_oracle_completion_disagreement");
    }
    if states.iter().any(|state| state["condition_met"] == false) {
        labels.push("judgement_gate_withheld_completion");
    }
    if metrics
        .get("workflow.repeated_worker_activations")
        .is_some_and(|value| *value > 0.0)
    {
        labels.push("repeated_worker_activation_observed");
    }
    let attempts: Vec<_> = inspection["attempts"].as_array().into_iter().flatten()
        .map(|attempt| json!({"dispatch_identity":attempt["dispatch_identity"],"node_id":attempt["node_id"],"activation_id":attempt["activation_id"],"status":attempt["status"],"prepared_at_ms":attempt["prepared_at_ms"],"admitted_at_ms":attempt["admitted_at_ms"],"terminal_at_ms":attempt["terminal_at_ms"]})).collect();
    json!({"schema_version":2,"labels":labels,"root_cause_verified":false,"evidence":{"inspection":"inspection.json","outputs":"workflow-output.json","oracle":"oracle.json"},"attempts":attempts,"judgements":states.iter().map(|state|json!({"condition_met":state["condition_met"],"summary":state["summary"]})).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    #[test]
    fn measured_coordination_and_gate_facts_reach_advisory_without_raw_evidence() {
        let oracle = serde_json::json!({"artifact_correct":true,"completion_claimed":false});
        let diagnosis = super::classify(
            &oracle,
            &serde_json::json!([{"node_id":"loop.judgement.evaluate","value":{"condition_met":false,"summary":"DO_NOT_SEND"}}]),
            &serde_json::json!({"attempts":[{"node_id":"PRIVATE_NODE"}]}),
            &std::collections::BTreeMap::from([(
                "workflow.repeated_worker_activations".into(),
                1.0,
            )]),
        );
        let optional = super::optional_request(&oracle, &diagnosis).unwrap();
        assert_eq!(
            optional.request.state,
            bcode_model::judgement::State::Structured(serde_json::json!({
                "artifact_correct":true,
                "completion_claimed":false,
                "independent_oracle_completion_disagreement":true,
                "judgement_gate_withheld_completion":true,
                "repeated_worker_activation_observed":true
            }))
        );
        let encoded = serde_json::to_string(&optional).unwrap();
        assert!(!encoded.contains("DO_NOT_SEND"));
        assert!(!encoded.contains("PRIVATE_NODE"));
    }

    #[test]
    fn unknown_diagnosis_labels_cannot_create_empty_provider_work() {
        assert!(
            super::optional_request(
                &serde_json::json!({"secret":"DO_NOT_SEND"}),
                &serde_json::json!({"labels":["DO_NOT_SEND"]})
            )
            .is_none()
        );
    }

    #[test]
    fn advisory_probabilities_do_not_override_selected_label_or_verify_root_cause() {
        let oracle = serde_json::json!({"status":"failed"});
        let mut diagnosis = super::classify(
            &oracle,
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        let baseline = diagnosis.clone();
        let query = super::optional_request(&oracle, &diagnosis)
            .unwrap()
            .request;
        let bcode_model::judgement::Question::Choice { options, .. } =
            &query.questions["failure_category"]
        else {
            panic!("expected choice");
        };
        let probabilities = options
            .keys()
            .map(|key| {
                (
                    key.clone(),
                    if key == "execution_failure" {
                        0.9
                    } else if key == "uncertain" {
                        0.1
                    } else {
                        0.0
                    },
                )
            })
            .collect();
        super::attach_advisory(
            &mut diagnosis,
            &query,
            bcode_model::judgement::OptionalResponse {
                observation: None,
                response: Some(bcode_model::judgement::Response {
                    answers: std::collections::BTreeMap::from([(
                        "failure_category".into(),
                        bcode_model::judgement::Answer::Choice {
                            selected: "uncertain".into(),
                            probabilities: Some(probabilities),
                            confidence: Some(0.1),
                        },
                    )]),
                    usage: None,
                }),
            },
        );
        assert_eq!(
            diagnosis["advisory_model_labels"],
            serde_json::json!({"failure_category":"uncertain","root_cause_verified":false})
        );
        diagnosis
            .as_object_mut()
            .unwrap()
            .remove("advisory_model_labels");
        assert_eq!(diagnosis, baseline);
    }

    #[test]
    fn representative_eval_cases_use_real_diagnosis_facts_without_overwriting_oracle() {
        use bcode_model::judgement::{Answer, OptionalResponse, Response};
        let suite = crate::quality::representative_quality_suite().unwrap();
        for case in suite
            .cases
            .iter()
            .filter(|case| case.feature == bcode_model::judgement::Feature::EvalCategorization)
        {
            let oracle = &case.input["oracle"];
            let mut diagnosis = super::classify(
                oracle,
                &serde_json::json!([]),
                &serde_json::json!({}),
                &std::collections::BTreeMap::new(),
            );
            let baseline = diagnosis.clone();
            let request = super::optional_request(oracle, &diagnosis)
                .expect("representative failure triggers actual categorization");
            assert_eq!(
                request.request.state,
                bcode_model::judgement::State::Structured(oracle.clone())
            );
            super::attach_advisory(
                &mut diagnosis,
                &request.request,
                OptionalResponse {
                    observation: None,
                    response: None,
                },
            );
            assert_eq!(diagnosis, baseline);
            let crate::quality::Expected::Labels { values } = &case.expected else {
                panic!("expected category")
            };
            let category = &values["failure_category"];
            // This checks consumer application of an injected answer, not model quality.
            super::attach_advisory(
                &mut diagnosis,
                &request.request,
                OptionalResponse {
                    observation: None,
                    response: Some(Response {
                        answers: std::collections::BTreeMap::from([(
                            "failure_category".into(),
                            Answer::Choice {
                                selected: category.clone(),
                                probabilities: None,
                                confidence: None,
                            },
                        )]),
                        usage: None,
                    }),
                },
            );
            assert_eq!(
                diagnosis["advisory_model_labels"]["failure_category"],
                category.as_str()
            );
            diagnosis
                .as_object_mut()
                .unwrap()
                .remove("advisory_model_labels");
            assert_eq!(diagnosis, baseline);
        }
    }

    #[test]
    fn advisory_labels_cannot_replace_measured_outcomes() {
        use bcode_model::judgement::{Answer, OptionalResponse, Response};
        let oracle = serde_json::json!({"status":"failed","artifact_correct":false,"capture_complete":true,"secret":"DO_NOT_SEND"});
        let mut diagnosis = super::classify(
            &oracle,
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        let baseline = diagnosis.clone();
        let optional = super::optional_request(&oracle, &diagnosis).unwrap();
        assert!(
            !serde_json::to_string(&optional)
                .unwrap()
                .contains("DO_NOT_SEND")
        );
        super::attach_advisory(
            &mut diagnosis,
            &optional.request,
            OptionalResponse {
                observation: None,
                response: None,
            },
        );
        assert_eq!(diagnosis, baseline);
        super::attach_advisory(
            &mut diagnosis,
            &optional.request,
            OptionalResponse {
                observation: None,
                response: Some(Response {
                    answers: std::collections::BTreeMap::from([(
                        "failure_category".into(),
                        Answer::Choice {
                            selected: "evidence_gap".into(),
                            probabilities: None,
                            confidence: None,
                        },
                    )]),
                    usage: None,
                }),
            },
        );
        assert_eq!(diagnosis["labels"], baseline["labels"]);
        assert_eq!(diagnosis["root_cause_verified"], false);
        assert_eq!(
            diagnosis["advisory_model_labels"]["failure_category"],
            "evidence_gap"
        );
    }

    #[test]
    fn successful_baseline_has_no_categorization_trigger() {
        let oracle = serde_json::json!({"status":"completed","artifact_correct":true,"completion_claimed":true});
        let diagnosis = super::classify(
            &oracle,
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        assert!(super::optional_request(&oracle, &diagnosis).is_none());
    }

    #[test]
    fn advisory_question_kind_option_and_count_must_correlate() {
        use bcode_model::judgement::{Answer, OptionalResponse, Response};
        let oracle = serde_json::json!({"status":"failed"});
        let baseline = super::classify(
            &oracle,
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        let query = super::optional_request(&oracle, &baseline).unwrap().request;
        let choice = |selected: &str| Answer::Choice {
            selected: selected.into(),
            probabilities: None,
            confidence: None,
        };
        for answers in [
            std::collections::BTreeMap::from([("failure_category".into(), choice("unknown"))]),
            std::collections::BTreeMap::from([(
                "failure_category".into(),
                Answer::YesNo { probability: 0.5 },
            )]),
            std::collections::BTreeMap::from([("wrong_id".into(), choice("evidence_gap"))]),
            std::collections::BTreeMap::from([
                ("failure_category".into(), choice("evidence_gap")),
                ("extra".into(), choice("deadline")),
            ]),
        ] {
            let mut diagnosis = baseline.clone();
            super::attach_advisory(
                &mut diagnosis,
                &query,
                OptionalResponse {
                    observation: None,
                    response: Some(Response {
                        answers,
                        usage: None,
                    }),
                },
            );
            assert_eq!(diagnosis, baseline);
        }
    }

    #[test]
    fn malformed_advisory_does_not_change_baseline() {
        let oracle = serde_json::json!({"status":"failed"});
        let mut diagnosis = super::classify(
            &oracle,
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        let baseline = diagnosis.clone();
        let optional = super::optional_request(&oracle, &diagnosis).unwrap();
        super::attach_advisory(
            &mut diagnosis,
            &optional.request,
            bcode_model::judgement::OptionalResponse {
                observation: None,
                response: Some(bcode_model::judgement::Response {
                    answers: std::collections::BTreeMap::new(),
                    usage: None,
                }),
            },
        );
        assert_eq!(diagnosis, baseline);
    }

    #[test]
    fn correct_artifact_with_withheld_completion_is_an_explicit_disagreement() {
        let result = super::classify(
            &serde_json::json!({"artifact_correct":true,"completion_claimed":false}),
            &serde_json::json!([{"node_id":"loop.judgement.evaluate","value":{"condition_met":false}}]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        assert!(
            result["labels"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(
                    "independent_oracle_completion_disagreement"
                ))
        );
        assert_eq!(result["root_cause_verified"], false);
    }
    #[test]
    fn absent_terminal_report_is_not_proof_of_incorrect_work() {
        let result = super::classify(
            &serde_json::json!({"artifact_correct":false,"artifact_observed":false,"status":"failed","capture_complete":false}),
            &serde_json::json!([]),
            &serde_json::json!({}),
            &std::collections::BTreeMap::new(),
        );
        let labels = result["labels"].as_array().unwrap();
        assert!(labels.contains(&serde_json::json!("delivered_artifact_unobservable")));
        assert!(!labels.contains(&serde_json::json!(
            "delivered_artifact_incorrect_or_missing"
        )));
        assert_eq!(result["root_cause_verified"], false);
    }
}
