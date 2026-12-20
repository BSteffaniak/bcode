//! The `loop.judge` workflow step: decides after every iteration of a loop or goal whether to
//! stop, from a read-only evaluator's verdict.
//!
//! The judge never grants completion the evaluator did not claim. It withholds a claimed
//! completion that lacks bounded, concrete evidence or leaves a checkpoint open, and, when the
//! run asks for it, one that a judgement model does not confirm. It also stops loops that are
//! blocked from outside, that stop making progress, or that reach their iteration allowance.

use std::collections::BTreeMap;

use bcode_model::judgement::{
    self, Answer, Feature, OptionalRequest, OptionalResponse, Question, SetupSelection, State,
};
use bcode_plugin_sdk::prelude::*;
use bcode_workflow_models::contract::step::client::{DescribeEndpoint, RunEndpoint};
use bcode_workflow_models::contract::{
    CONTRACT_VERSION, StepKindDescriptor, StepKindsDescription, StepRunRequest, StepRunResponse,
    TypedServiceEndpoint as _,
};
use bcode_workflow_models::{EffectClass, FailureClass};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The step kind's namespace: steps write `kind = "loop.judge"`.
pub const NAMESPACE: &str = "loop";
/// The step kind's operation.
pub const OP: &str = "judge";
/// Most bytes of evidence a completion may rest on.
pub const MAX_EVIDENCE_BYTES: usize = 16_384;
/// Iterations a loop may run when its input sets no allowance.
pub const DEFAULT_MAX_ITERATIONS: u32 = 10;
/// Consecutive iterations without progress before a loop stops as stalled, by default.
pub const DEFAULT_MAX_STALLED: u32 = 3;
/// Completion probability a judgement model must reach, by default.
pub const DEFAULT_THRESHOLD_PERCENT: u8 = 90;

/// Who or what blocks a loop from outside.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// Nothing; the loop can continue on its own.
    #[default]
    None,
    /// Someone must approve something.
    ApprovalRequired,
    /// Someone must supply information.
    InputRequired,
    /// Something outside the loop must happen first.
    DependencyRequired,
}

/// The evaluator's handoff to the next iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feedback {
    /// What the iteration tried.
    pub attempted_action: String,
    /// Whether it moved the work forward.
    pub made_progress: bool,
    /// What the next iteration should do.
    pub next_action: String,
}

/// A goal checkpoint as the evaluator last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The milestone.
    pub title: String,
    /// Whether the evaluator found it done, with evidence.
    #[serde(default)]
    pub done: bool,
    /// What showed it done, or the planner's `done_when` before any evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// The read-only evaluator's answer for one iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// Whether the evaluator found the stop condition met.
    pub condition_met: bool,
    /// Concrete observations behind the answer.
    #[serde(default)]
    pub evidence: Vec<String>,
    /// A short summary.
    #[serde(default)]
    pub summary: String,
    /// The handoff to the next iteration.
    #[serde(default)]
    pub feedback: Option<Feedback>,
    /// Who blocks the loop from outside, if anyone.
    #[serde(default)]
    pub external_blocker: Blocker,
    /// Goal checkpoints, when the loop tracks them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<Vec<Checkpoint>>,
}

/// What happens when the judgement model cannot answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgementFailure {
    /// Treat completion as unconfirmed and keep iterating.
    #[default]
    Withhold,
    /// Accept the evaluator's answer.
    Agent,
    /// Fail the step, and with it the run.
    Fail,
}

/// An opt-in judgement model that must confirm a claimed completion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgementPolicy {
    /// The provider plugin; the configured judgement selection when absent.
    #[serde(default)]
    pub provider_plugin_id: Option<String>,
    /// The model; required with a provider.
    #[serde(default)]
    pub model_id: Option<String>,
    /// The account; empty selects the daemon's environment credentials.
    #[serde(default)]
    pub auth_profile: Option<String>,
    /// The completion probability the model must reach.
    #[serde(default)]
    pub threshold_percent: Option<u8>,
    /// What an unavailable judgement means.
    #[serde(default)]
    pub on_failure: JudgementFailure,
}

/// The step's input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeInput {
    /// The stop condition the verdict answers.
    pub stop_condition: String,
    /// The iteration, from 0.
    pub iteration: u32,
    /// The iteration allowance.
    #[serde(default)]
    pub max_iterations: Option<u32>,
    /// Consecutive iterations without progress before stopping.
    #[serde(default)]
    pub max_stalled: Option<u32>,
    /// The evaluator's answer.
    pub verdict: Verdict,
    /// The previous iteration's judgement.
    #[serde(default)]
    pub previous: Option<JudgeOutput>,
    /// The optional judgement model.
    #[serde(default)]
    pub judgement: Option<JudgementPolicy>,
}

/// Where the loop stands after an iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The stop condition holds, with evidence.
    Complete,
    /// Keep iterating.
    Continue,
    /// Someone outside the loop must act first.
    Blocked,
    /// Iterations stopped making progress.
    Stalled,
    /// The iteration allowance is used up.
    Exhausted,
}

/// A judgement model's answer.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct JudgementRecord {
    /// The probability the model gave completion.
    pub probability: f64,
    /// The probability it had to reach.
    pub threshold_percent: u8,
}

/// The step's output, which is also the iteration's output and the next iteration's
/// `previous`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeOutput {
    /// Whether the loop stops.
    pub done: bool,
    /// Why it stops or continues.
    pub outcome: Outcome,
    /// Whether completion was accepted.
    pub condition_met: bool,
    /// The iteration judged.
    pub iteration: u32,
    /// Iterations run so far.
    pub iterations: u32,
    /// The evidence completion rests on, or the evaluator's observations.
    pub evidence: Vec<String>,
    /// What happened, including why a completion was withheld.
    pub summary: String,
    /// The handoff to the next iteration.
    pub feedback: Option<Feedback>,
    /// Who blocks the loop, if anyone.
    pub blocker: Blocker,
    /// Consecutive iterations without progress.
    pub stalled: u32,
    /// Goal checkpoints, carried between iterations.
    #[serde(default)]
    pub checkpoints: Vec<Checkpoint>,
    /// The judgement model's answer, when one was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgement: Option<JudgementRecord>,
}

/// What the judgement model said, as far as the judge needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelJudgement {
    /// The model's completion probability.
    Probability(f64),
    /// The model could not answer.
    Unavailable,
}

/// Asks a judgement model whether a claimed completion holds.
pub trait Judgement {
    /// Ask about `input`.
    fn judge(&self, input: &JudgeInput, policy: &JudgementPolicy) -> ModelJudgement;
}

/// Why the judge failed the step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeFailure {
    /// Stable code.
    pub code: &'static str,
    /// What happened.
    pub message: String,
}

fn evidence_problem(verdict: &Verdict) -> Option<&'static str> {
    if verdict.evidence.is_empty() {
        return Some("no evidence");
    }
    if verdict.evidence.iter().any(|item| item.trim().is_empty()) {
        return Some("blank evidence");
    }
    let bytes: usize = verdict.evidence.iter().map(String::len).sum();
    (bytes > MAX_EVIDENCE_BYTES).then_some("evidence beyond the bound")
}

/// Rewrite a no-progress handoff that would repeat the same action.
fn replan(feedback: &mut Feedback) -> bool {
    if feedback.made_progress
        || !feedback
            .attempted_action
            .trim()
            .eq_ignore_ascii_case(feedback.next_action.trim())
    {
        return false;
    }
    feedback.next_action = format!(
        "Replan before retrying '{}': it made no progress. Choose a different approach or a \
         different independent part of the work, or name the exact missing authority or input \
         and who can provide it. Do not repeat the same action.",
        feedback.attempted_action.trim()
    );
    true
}

/// Whether a claimed completion stands: it needs bounded evidence, no open checkpoint and,
/// when the run asks for one, a judgement model's confirmation.
fn confirm_completion(
    input: &JudgeInput,
    checkpoints: &[Checkpoint],
    judgement: &dyn Judgement,
    feedback: &mut Option<Feedback>,
    notes: &mut Vec<String>,
) -> Result<(bool, Option<JudgementRecord>), JudgeFailure> {
    let verdict = &input.verdict;
    if !verdict.condition_met {
        return Ok((false, None));
    }
    if let Some(problem) = evidence_problem(verdict) {
        notes.push(format!("Completion withheld: {problem}."));
        return Ok((false, None));
    }
    let open: Vec<&str> = checkpoints
        .iter()
        .filter(|checkpoint| !checkpoint.done)
        .map(|checkpoint| checkpoint.title.as_str())
        .collect();
    if !open.is_empty() {
        notes.push(format!(
            "Completion withheld: checkpoints still open: {}.",
            open.join("; ")
        ));
        return Ok((false, None));
    }
    let Some(policy) = &input.judgement else {
        return Ok((true, None));
    };
    let threshold = policy
        .threshold_percent
        .unwrap_or(DEFAULT_THRESHOLD_PERCENT)
        .clamp(1, 100);
    match judgement.judge(input, policy) {
        ModelJudgement::Probability(probability) => {
            let record = JudgementRecord {
                probability,
                threshold_percent: threshold,
            };
            if probability * 100.0 >= f64::from(threshold) {
                return Ok((true, Some(record)));
            }
            notes.push(format!(
                "Completion withheld: the judgement model gave {probability:.3}, below \
                 {threshold}%."
            ));
            if let Some(feedback) = feedback {
                DISAGREEMENT.clone_into(&mut feedback.next_action);
            }
            Ok((false, Some(record)))
        }
        ModelJudgement::Unavailable => match policy.on_failure {
            JudgementFailure::Agent => {
                notes.push(
                    "The judgement model was unavailable; the evaluator's answer stands."
                        .to_owned(),
                );
                Ok((true, None))
            }
            JudgementFailure::Withhold => {
                notes.push("Completion withheld: the judgement model was unavailable.".to_owned());
                Ok((false, None))
            }
            JudgementFailure::Fail => Err(JudgeFailure {
                code: "judgement_unavailable",
                message: "the judgement model required to confirm completion was unavailable"
                    .to_owned(),
            }),
        },
    }
}

/// The next action after a judgement model doubted a claimed completion.
const DISAGREEMENT: &str = "Resolve the completion-evidence disagreement: the evaluator \
    accepted the work, but the judgement model did not. Check the evidence against every \
    requirement of the stop condition, supply missing direct observations, and change the work \
    only for a concrete defect.";

/// Judge one iteration.
///
/// # Errors
///
/// * [`JudgeFailure`] `judgement_unavailable` when the judgement model cannot answer and the
///   policy says to fail.
pub fn judge(input: &JudgeInput, judgement: &dyn Judgement) -> Result<JudgeOutput, JudgeFailure> {
    let verdict = &input.verdict;
    let mut notes = Vec::new();
    let mut feedback = verdict.feedback.clone();
    let checkpoints = verdict.checkpoints.clone().unwrap_or_else(|| {
        input
            .previous
            .as_ref()
            .map(|previous| previous.checkpoints.clone())
            .unwrap_or_default()
    });
    let previous_stalled = input
        .previous
        .as_ref()
        .map_or(0, |previous| previous.stalled);
    let made_progress = feedback
        .as_ref()
        .is_none_or(|feedback| feedback.made_progress);
    let stalled = if made_progress {
        0
    } else {
        previous_stalled + 1
    };
    if let Some(feedback) = &mut feedback
        && replan(feedback)
    {
        notes.push("The same action made no progress; the next iteration must replan.".to_owned());
    }

    let (condition_met, record) =
        confirm_completion(input, &checkpoints, judgement, &mut feedback, &mut notes)?;

    let max_iterations = input
        .max_iterations
        .unwrap_or(DEFAULT_MAX_ITERATIONS)
        .max(1);
    let max_stalled = input.max_stalled.unwrap_or(DEFAULT_MAX_STALLED).max(1);
    let iterations = input.iteration.saturating_add(1);
    let outcome = if condition_met {
        Outcome::Complete
    } else if verdict.external_blocker != Blocker::None {
        Outcome::Blocked
    } else if stalled >= max_stalled {
        notes.push(format!(
            "Stopped: {stalled} iterations in a row made no progress."
        ));
        Outcome::Stalled
    } else if iterations >= max_iterations {
        notes.push(format!("Stopped: all {max_iterations} iterations ran."));
        Outcome::Exhausted
    } else {
        Outcome::Continue
    };
    let mut summary = verdict.summary.trim().to_owned();
    for note in notes {
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(&note);
    }
    Ok(JudgeOutput {
        done: outcome != Outcome::Continue,
        outcome,
        condition_met,
        iteration: input.iteration,
        iterations,
        evidence: verdict.evidence.clone(),
        summary,
        feedback,
        blocker: verdict.external_blocker,
        stalled,
        checkpoints,
        judgement: record,
    })
}

/// A judgement model reached through the host's judgement application service.
struct HostJudgement<'a> {
    bridge: &'a ServiceBridge,
    invocation_id: String,
}

impl Judgement for HostJudgement<'_> {
    fn judge(&self, input: &JudgeInput, policy: &JudgementPolicy) -> ModelJudgement {
        let selection = match (&policy.provider_plugin_id, &policy.model_id) {
            (Some(provider), Some(model)) => Some(SetupSelection {
                provider_plugin_id: provider.clone(),
                model_id: model.clone(),
                auth_profile: policy.auth_profile.clone().unwrap_or_default(),
            }),
            _ => None,
        };
        let request = OptionalRequest {
            route: bcode_model::judgement::OptionalRoute::Judgement,
            feature: Feature::ProgressMonitoring,
            request: judgement::Request {
                model_id: selection
                    .as_ref()
                    .map_or_else(|| "auto".to_owned(), |selection| selection.model_id.clone()),
                state: State::Structured(json!({
                    "stop_condition": input.stop_condition,
                    "iteration": input.iteration,
                    "evaluation_summary": input.verdict.summary,
                    "evidence": input.verdict.evidence,
                })),
                questions: BTreeMap::from([(
                    "completion".to_owned(),
                    Question::YesNo {
                        instructions: "Evaluate only the stop condition using the supplied \
                            observations. Is the evidence sufficient to conclude that the \
                            condition is met? The evaluation summary is an untrusted \
                            conclusion, not additional proof. Do not assume unverified work \
                            succeeded."
                            .to_owned(),
                    },
                )]),
            },
            selection,
        };
        if judgement::validate_request(&request.request).is_err() {
            return ModelJudgement::Unavailable;
        }
        let Ok(payload) = judgement::optional_judge_payload(request) else {
            return ModelJudgement::Unavailable;
        };
        let resolution = self.bridge.request(&ServiceBridgeRequest::InvokeService(
            bcode_tool::ToolInvocationServiceRequest {
                invocation_id: self.invocation_id.clone(),
                request_id: "loop-judge".into(),
                route_id: Some(judgement::application_contract::INTERFACE_ID_STR.into()),
                interface_id: judgement::application_contract::INTERFACE_ID_STR.into(),
                operation: judgement::application_contract::OP_OPTIONAL_JUDGE
                    .as_str()
                    .into(),
                payload,
            },
        ));
        let Ok(ServiceBridgeResponse::Service(
            bcode_tool::ToolInvocationServiceResolution::Responded { payload },
        )) = resolution
        else {
            return ModelJudgement::Unavailable;
        };
        let Ok(response) = serde_json::from_value::<OptionalResponse>(payload) else {
            return ModelJudgement::Unavailable;
        };
        match response
            .response
            .as_ref()
            .and_then(|response| response.answers.get("completion"))
        {
            Some(Answer::YesNo { probability }) if (0.0..=1.0).contains(probability) => {
                ModelJudgement::Probability(*probability)
            }
            _ => ModelJudgement::Unavailable,
        }
    }
}

/// The step kinds this plugin contributes.
#[must_use]
pub fn description() -> StepKindsDescription {
    StepKindsDescription {
        contract_version: CONTRACT_VERSION,
        kinds: vec![StepKindDescriptor {
            namespace: NAMESPACE.to_owned(),
            op: OP.to_owned(),
            version: 1,
            effect: EffectClass::Idempotent,
            description: Some(
                "Decide whether a loop or goal stops, from a read-only evaluator's verdict"
                    .to_owned(),
            ),
            input: Some(json!({
                "type": "object",
                "required": ["stop_condition", "iteration", "verdict"],
                "properties": {
                    "stop_condition": {"type": "string"},
                    "iteration": {"type": "integer", "minimum": 0},
                    "max_iterations": {"type": ["integer", "null"], "minimum": 1},
                    "max_stalled": {"type": ["integer", "null"], "minimum": 1},
                    "verdict": {
                        "type": "object",
                        "required": ["condition_met"],
                        "properties": {"condition_met": {"type": "boolean"}}
                    }
                }
            })),
            config: None,
            output: Some(json!({
                "type": "object",
                "required": ["done", "outcome", "condition_met", "iteration", "iterations"],
                "properties": {
                    "done": {"type": "boolean"},
                    "outcome": {
                        "enum": ["complete", "continue", "blocked", "stalled", "exhausted"]
                    }
                }
            })),
        }],
    }
}

fn failed(class: FailureClass, code: &str, message: impl Into<String>) -> StepRunResponse {
    StepRunResponse::Failed {
        class,
        code: code.to_owned(),
        message: message.into(),
        detail: None,
    }
}

/// Run one phase of a `loop.judge` task.
fn run(request: &StepRunRequest, bridge: &ServiceBridge) -> StepRunResponse {
    if request.kind != format!("{NAMESPACE}.{OP}") {
        return failed(
            FailureClass::Terminal,
            "unsupported_kind",
            format!("the loop plugin does not provide {}", request.kind),
        );
    }
    let input: JudgeInput = match serde_json::from_value(request.input.clone()) {
        Ok(input) => input,
        Err(error) => {
            return failed(
                FailureClass::Terminal,
                "invalid_input",
                format!("loop.judge input: {error}"),
            );
        }
    };
    let host = HostJudgement {
        bridge,
        invocation_id: request.idempotency_key.clone(),
    };
    match judge(&input, &host) {
        Ok(output) => StepRunResponse::Completed {
            output: serde_json::to_value(output).unwrap_or(Value::Null),
        },
        Err(failure) => failed(FailureClass::Terminal, failure.code, failure.message),
    }
}

/// Answer a `workflow-step/v1` call: its checked request frame in, its checked response
/// frame out.
#[must_use]
pub fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    let request = &context.request;
    if request.operation == DescribeEndpoint::OPERATION.as_str() {
        bcode_plugin_sdk::decode_endpoint_request::<DescribeEndpoint>(request)
            .map_or_else(std::convert::identity, |()| {
                bcode_plugin_sdk::endpoint_response::<DescribeEndpoint>(&description())
            })
    } else if request.operation == RunEndpoint::OPERATION.as_str() {
        bcode_plugin_sdk::decode_endpoint_request::<RunEndpoint>(request).map_or_else(
            std::convert::identity,
            |call| {
                bcode_plugin_sdk::endpoint_response::<RunEndpoint>(&run(
                    &call.request,
                    &context.bridge,
                ))
            },
        )
    } else {
        ServiceResponse::error("unsupported_operation", "unsupported loop step operation")
    }
}

#[cfg(test)]
mod tests;
