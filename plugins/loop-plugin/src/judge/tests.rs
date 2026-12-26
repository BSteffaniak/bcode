use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// A judgement model with a fixed answer that counts its calls.
struct Model(ModelJudgement, AtomicU32);

impl Model {
    fn new(answer: ModelJudgement) -> Self {
        Self(answer, AtomicU32::new(0))
    }
}

impl Judgement for Model {
    fn judge(
        &self,
        _input: &JudgeInput,
        _policy: &JudgementPolicy,
    ) -> impl Future<Output = ModelJudgement> + Send {
        self.1.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.0)
    }
}

fn none() -> Model {
    Model::new(ModelJudgement::Unavailable)
}

fn verdict(condition_met: bool, evidence: &[&str]) -> Verdict {
    Verdict {
        condition_met,
        evidence: evidence.iter().map(|item| (*item).to_owned()).collect(),
        summary: "evaluated".into(),
        feedback: Some(Feedback {
            attempted_action: "edit parser".into(),
            made_progress: true,
            next_action: "run tests".into(),
        }),
        external_blocker: Blocker::None,
        checkpoints: None,
    }
}

fn input(iteration: u32, verdict: Verdict) -> JudgeInput {
    JudgeInput {
        stop_condition: "tests pass".into(),
        iteration,
        max_iterations: Some(3),
        max_stalled: Some(2),
        verdict,
        previous: None,
        judgement: None,
    }
}

#[tokio::test]
async fn completion_needs_concrete_evidence() {
    let done = judge(
        &input(0, verdict(true, &["cargo test: 12 passed"])),
        &none(),
    )
    .await
    .unwrap();
    assert!(done.done && done.condition_met);
    assert_eq!(done.outcome, Outcome::Complete);
    assert_eq!(done.iterations, 1);

    for evidence in [&[][..], &["  "][..]] {
        let withheld = judge(&input(0, verdict(true, evidence)), &none())
            .await
            .unwrap();
        assert!(!withheld.condition_met);
        assert_eq!(withheld.outcome, Outcome::Continue);
        assert!(
            withheld.summary.contains("Completion withheld"),
            "{withheld:?}"
        );
    }
    let huge = "x".repeat(MAX_EVIDENCE_BYTES + 1);
    let withheld = judge(&input(0, verdict(true, &[&huge])), &none())
        .await
        .unwrap();
    assert!(!withheld.condition_met);
}

#[tokio::test]
async fn the_allowance_and_blockers_stop_the_loop() {
    let last = judge(&input(2, verdict(false, &[])), &none())
        .await
        .unwrap();
    assert_eq!(last.outcome, Outcome::Exhausted);
    assert!(last.done);
    let mut blocked = verdict(false, &[]);
    blocked.external_blocker = Blocker::ApprovalRequired;
    let blocked = judge(&input(0, blocked), &none()).await.unwrap();
    assert_eq!(blocked.outcome, Outcome::Blocked);
    assert_eq!(blocked.blocker, Blocker::ApprovalRequired);
}

#[tokio::test]
async fn repeated_no_progress_replans_and_then_stalls() {
    let mut stuck = verdict(false, &[]);
    stuck.feedback = Some(Feedback {
        attempted_action: "Retry the build".into(),
        made_progress: false,
        next_action: "retry the build".into(),
    });
    let mut long = input(0, stuck);
    long.max_iterations = Some(10);
    let first = judge(&long, &none()).await.unwrap();
    assert_eq!(first.outcome, Outcome::Continue);
    assert_eq!(first.stalled, 1);
    assert!(
        first
            .feedback
            .as_ref()
            .unwrap()
            .next_action
            .starts_with("Replan"),
        "{first:?}"
    );
    long.iteration = 1;
    long.previous = Some(first);
    let second = judge(&long, &none()).await.unwrap();
    assert_eq!(second.stalled, 2);
    assert_eq!(second.outcome, Outcome::Stalled);

    let mut recovered = long;
    recovered.verdict = verdict(false, &[]);
    assert_eq!(judge(&recovered, &none()).await.unwrap().stalled, 0);
}

#[tokio::test]
async fn open_checkpoints_withhold_completion_and_carry_over() {
    let mut claimed = verdict(true, &["looked"]);
    claimed.checkpoints = Some(vec![
        Checkpoint {
            title: "parser".into(),
            done: true,
            evidence: Some("tests".into()),
        },
        Checkpoint {
            title: "docs".into(),
            done: false,
            evidence: None,
        },
    ]);
    let first = judge(&input(0, claimed), &none()).await.unwrap();
    assert!(!first.condition_met);
    assert!(first.summary.contains("docs"));
    let mut next = input(1, verdict(false, &[]));
    next.previous = Some(first.clone());
    let second = judge(&next, &none()).await.unwrap();
    assert_eq!(second.checkpoints, first.checkpoints);
}

#[tokio::test]
async fn a_judgement_model_can_only_withhold_completion() {
    let policy = JudgementPolicy {
        threshold_percent: Some(80),
        ..JudgementPolicy::default()
    };
    let mut claimed = input(0, verdict(true, &["cargo test passed"]));
    claimed.judgement = Some(policy.clone());

    let confident = Model::new(ModelJudgement::Probability(0.95));
    let output = judge(&claimed, &confident).await.unwrap();
    assert!(output.condition_met);
    assert_eq!(output.judgement.unwrap().threshold_percent, 80);

    let doubtful = judge(&claimed, &Model::new(ModelJudgement::Probability(0.5)))
        .await
        .unwrap();
    assert!(!doubtful.condition_met);
    assert!(
        doubtful
            .feedback
            .unwrap()
            .next_action
            .contains("disagreement")
    );

    let unclaimed_model = Model::new(ModelJudgement::Probability(1.0));
    let mut unclaimed = claimed.clone();
    unclaimed.verdict.condition_met = false;
    assert!(
        !judge(&unclaimed, &unclaimed_model)
            .await
            .unwrap()
            .condition_met
    );
    assert_eq!(
        unclaimed_model.1.load(Ordering::SeqCst),
        0,
        "no model call without a claim"
    );

    let unavailable = judge(&claimed, &none()).await.unwrap();
    assert!(!unavailable.condition_met, "withheld by default");
    claimed.judgement = Some(JudgementPolicy {
        on_failure: JudgementFailure::Agent,
        ..policy.clone()
    });
    assert!(judge(&claimed, &none()).await.unwrap().condition_met);
    claimed.judgement = Some(JudgementPolicy {
        on_failure: JudgementFailure::Fail,
        ..policy
    });
    assert_eq!(
        judge(&claimed, &none()).await.unwrap_err().code,
        "judgement_unavailable"
    );
}

#[tokio::test]
async fn the_step_answers_through_the_contract() {
    let request = StepRunRequest {
        kind: "loop.judge".into(),
        version: 1,
        run_id: "run".into(),
        task_id: "t1".into(),
        step_key: Some("iterations#0/judge".into()),
        idempotency_key: "key".into(),
        input: serde_json::to_value(input(0, verdict(true, &["ok"]))).unwrap(),
        config: Value::Null,
        resume: None,
        working_directory: None,
    };
    let StepRunResponse::Completed { output } = run(&request, &InvocationHostPort::default()).await
    else {
        panic!("the judge completes");
    };
    assert_eq!(output["outcome"], json!("complete"));
    let invalid = StepRunRequest {
        input: json!({"iteration": 0}),
        ..request
    };
    assert!(matches!(
        run(&invalid, &InvocationHostPort::default()).await,
        StepRunResponse::Failed {
            class: FailureClass::Terminal,
            ..
        }
    ));
}
