use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use bcode_model::judgement::{
    Answer, OptionalOperationObservation, OptionalOperationOutcome, OptionalRequest,
    OptionalResponse, OptionalRoute, Response,
};
use bcode_plugin_sdk::settled_turn::{
    ExecutionContinuity, HostRequest, ObserverResponse, OrchestrationReview, ReviewInput,
    ReviewRequest, ReviewResponse, SettledTurn, TurnReviewContext,
};
use bcode_session_models::outcome_ledger::{LedgerItem, OutcomeLedger, OutcomeState};
use bcode_session_models::{ModelTurnOutcome, SessionId, TurnOrigin, TurnPriority};

use super::{
    GateConfig, GateJudge, GateJudgeKind, GateScope, observe, outstanding_candidates, review,
};

const PLUGIN: &str = "bcode.loop";

/// Scripted judgement: answers every request with the same verdict and item probabilities.
struct FakeJudge {
    answer: Option<OptionalResponse>,
    calls: RefCell<Vec<OptionalRequest>>,
}

impl FakeJudge {
    fn verdict(selected: &str, probability: f64, item_probability: f64) -> Self {
        let mut answers = BTreeMap::from([(
            "verdict".to_owned(),
            Answer::Choice {
                selected: selected.to_owned(),
                probabilities: Some(BTreeMap::from([(selected.to_owned(), probability)])),
                confidence: None,
            },
        )]);
        for index in 0..8 {
            answers.insert(
                format!("item_{index}"),
                Answer::YesNo {
                    probability: item_probability,
                },
            );
        }
        Self {
            answer: Some(OptionalResponse {
                response: Some(Response {
                    answers,
                    usage: None,
                }),
                observation: None,
            }),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn unavailable(outcome: OptionalOperationOutcome) -> Self {
        Self {
            answer: Some(OptionalResponse {
                response: None,
                observation: Some(OptionalOperationObservation {
                    outcome,
                    ..OptionalOperationObservation::default()
                }),
            }),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl GateJudge for FakeJudge {
    fn judge(&self, request: &OptionalRequest) -> Option<OptionalResponse> {
        self.calls.borrow_mut().push(request.clone());
        self.answer.clone()
    }
}

/// Answers only on the session-model route; the dedicated route has no credential.
struct SessionModelOnly(FakeJudge);

impl GateJudge for SessionModelOnly {
    fn judge(&self, request: &OptionalRequest) -> Option<OptionalResponse> {
        if request.route == OptionalRoute::SessionModel {
            return self.0.judge(request);
        }
        self.0.calls.borrow_mut().push(request.clone());
        FakeJudge::unavailable(OptionalOperationOutcome::Unavailable).answer
    }
}

fn judges(kinds: &[GateJudgeKind]) -> GateConfig {
    GateConfig {
        judges: kinds.to_vec(),
        ..GateConfig::default()
    }
}

fn facts() -> SettledTurn {
    SettledTurn {
        session_id: SessionId::new(),
        turn_id: "turn".into(),
        trigger_sequence: 10,
        outcome: ModelTurnOutcome::Completed,
        priority: TurnPriority::Interactive,
        has_origin: false,
        correlated: false,
        continuity: ExecutionContinuity::Fresh,
        cancellation_requested: false,
    }
}

fn user(sequence: u64, text: &str, tools: &[&str]) -> ReviewInput {
    ReviewInput {
        sequence,
        text: text.into(),
        origin: None,
        tool_calls: u32::try_from(tools.len()).unwrap(),
        tool_names: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        skills: BTreeSet::new(),
    }
}

fn gate_turn(sequence: u64, iteration: u32, digest: &str, tool_calls: u32) -> ReviewInput {
    ReviewInput {
        sequence,
        text: "Continuation gate ...".into(),
        origin: Some(TurnOrigin {
            producer: PLUGIN.into(),
            correlation_id: Some(format!("continuation-gate:{iteration}:{digest}")),
            display_label: Some("Continuation gate".into()),
        }),
        tool_calls,
        tool_names: BTreeSet::new(),
        skills: BTreeSet::new(),
    }
}

const PARTIAL: &str = "Honest scope assessment: not 100%.\n\nRemaining:\n- Wire the gate into the TUI\n- Add migration tests\n";

fn request(inputs: Vec<ReviewInput>, final_response: &str) -> ReviewRequest {
    ReviewRequest {
        facts: facts(),
        context: TurnReviewContext {
            inputs,
            final_response: Some(final_response.into()),
            has_parent: false,
            pending_input: false,
            truncated: false,
            orchestration: None,
        },
    }
}

fn ledger_item(id: &str, state: OutcomeState, evidence: &[&str]) -> LedgerItem {
    LedgerItem {
        id: id.into(),
        text: format!("Outcome {id}"),
        state,
        reason: (state == OutcomeState::Blocked).then(|| "needs credentials".into()),
        evidence: evidence.iter().map(|entry| (*entry).to_owned()).collect(),
        children: Vec::new(),
        order: 0,
    }
}

/// `turn` with orchestration context: a ledger of `items`, and work in flight.
fn with_ledger(
    mut turn: ReviewRequest,
    items: Vec<LedgerItem>,
    running_children: u32,
    queued_tasks: u32,
) -> ReviewRequest {
    let mut ledger = OutcomeLedger::new();
    ledger.items = items;
    turn.context.orchestration = Some(OrchestrationReview {
        ledger: (!ledger.items.is_empty()).then(|| ledger.summary()),
        queued_tasks,
        queue_paused: false,
        running_children,
    });
    turn
}

fn coordinator_turn() -> ReviewRequest {
    request(
        vec![user(
            10,
            "Finish every lane. DO NOT STOP UNTIL 100% COMPLETE",
            &["harness.delegate", "filesystem.read"],
        )],
        PARTIAL,
    )
}

fn decide(request: &ReviewRequest, judge: &dyn GateJudge) -> ReviewResponse {
    review(&GateConfig::default(), PLUGIN, request, judge)
}

#[test]
fn continue_verdict_requests_an_attributed_follow_up_listing_outstanding_items() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let response = decide(&coordinator_turn(), &judge);
    let follow_up = response.follow_up.expect("continue submits a follow-up");
    assert!(follow_up.text.starts_with("Continuation gate"));
    assert!(follow_up.text.contains("not from the user"));
    assert!(follow_up.text.contains("- Wire the gate into the TUI"));
    assert!(follow_up.text.contains("- Add migration tests"));
    assert!(follow_up.correlation_id.starts_with("continuation-gate:1:"));
    assert_eq!(follow_up.display_label, "Continuation gate");
    assert_eq!(judge.calls(), 1);
    let call = &judge.calls.borrow()[0];
    assert_eq!(
        call.feature,
        bcode_model::judgement::Feature::ProgressMonitoring
    );
    bcode_model::judgement::validate_request(&call.request).unwrap();
}

#[test]
fn complete_needs_user_and_blocked_verdicts_leave_the_turn_ended() {
    for verdict in ["complete", "needs_user", "blocked"] {
        let judge = FakeJudge::verdict(verdict, 0.95, 0.9);
        let response = decide(&coordinator_turn(), &judge);
        assert!(response.follow_up.is_none(), "{verdict} must not continue");
        assert!(response.note.is_none());
        assert!(response.summary.unwrap().contains(verdict));
    }
}

#[test]
fn uncertain_or_unavailable_judgement_never_continues() {
    let low = FakeJudge::verdict("continue", 0.4, 0.9);
    assert!(decide(&coordinator_turn(), &low).follow_up.is_none());
    // Without a confirmed item a generic continuation needs more confidence.
    let unspecific = FakeJudge::verdict("continue", 0.6, 0.1);
    assert!(decide(&coordinator_turn(), &unspecific).follow_up.is_none());
    // With only model judges configured, unavailable judgement never continues.
    let unavailable = FakeJudge::unavailable(OptionalOperationOutcome::Unavailable);
    let response = review(
        &judges(&[GateJudgeKind::Judgement, GateJudgeKind::SessionModel]),
        PLUGIN,
        &coordinator_turn(),
        &unavailable,
    );
    assert!(response.follow_up.is_none());
    let summary = response.summary.unwrap();
    assert!(summary.contains("judgement: no eligible judgement credential"));
    assert!(summary.contains("session_model: no eligible judgement credential"));
    assert_eq!(unavailable.calls(), 2);
    let none = review(&judges(&[]), PLUGIN, &coordinator_turn(), &unavailable);
    assert!(none.follow_up.is_none());
    assert!(none.summary.unwrap().contains("no judges configured"));
}

#[test]
fn judges_are_tried_in_order_and_the_first_answer_decides() {
    let judge = SessionModelOnly(FakeJudge::verdict("continue", 0.9, 0.9));
    let response = decide(&coordinator_turn(), &judge.0);
    assert!(response.follow_up.is_some());
    assert_eq!(judge.0.calls(), 1, "the dedicated judge answered first");

    let judge = SessionModelOnly(FakeJudge::verdict("continue", 0.9, 0.9));
    let response = decide(&coordinator_turn(), &judge);
    let routes: Vec<_> = judge
        .0
        .calls
        .borrow()
        .iter()
        .map(|call| call.route)
        .collect();
    assert_eq!(
        routes,
        [OptionalRoute::Judgement, OptionalRoute::SessionModel]
    );
    assert!(
        response
            .follow_up
            .unwrap()
            .text
            .contains("- Add migration tests")
    );
    let summary = response.summary.unwrap();
    assert!(summary.contains("judgement: no eligible judgement credential"));
    assert!(summary.contains("session_model: continue"));

    // A judge's `complete` is final: the self-audit fallback is not consulted.
    let judge = SessionModelOnly(FakeJudge::verdict("complete", 0.9, 0.1));
    let response = decide(&coordinator_turn(), &judge);
    assert!(response.follow_up.is_none());
    assert!(
        response
            .summary
            .unwrap()
            .contains("session_model: complete")
    );
}

#[test]
fn self_audit_continues_when_no_judge_answers() {
    let unavailable = FakeJudge::unavailable(OptionalOperationOutcome::Unavailable);
    let response = decide(&coordinator_turn(), &unavailable);
    assert_eq!(unavailable.calls(), 2);
    let summary = response.summary.unwrap();
    assert!(summary.contains("self_audit: continue, iteration 1/5"));
    let follow_up = response.follow_up.expect("self-audit submits a follow-up");
    assert!(follow_up.text.starts_with("Continuation gate"));
    assert!(follow_up.text.contains("not from the user"));
    assert!(
        follow_up
            .text
            .contains("> Finish every lane. DO NOT STOP UNTIL 100% COMPLETE")
    );
    assert!(follow_up.text.contains("- Wire the gate into the TUI"));
    assert!(follow_up.text.contains("without calling any tools"));
    assert_eq!(follow_up.correlation_id, "continuation-gate:1:self-audit");

    // Self-audit alone makes no model call.
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let response = review(
        &judges(&[GateJudgeKind::SelfAudit]),
        PLUGIN,
        &coordinator_turn(),
        &judge,
    );
    assert!(response.follow_up.is_some());
    assert_eq!(judge.calls(), 0);
}

#[test]
fn self_audit_explains_why_each_judge_gave_no_answer() {
    let judge = FakeJudge {
        answer: Some(OptionalResponse {
            response: None,
            observation: Some(OptionalOperationObservation {
                outcome: OptionalOperationOutcome::InferenceFailed,
                failure: Some("http_400: The model is not supported with this account.".into()),
                ..OptionalOperationObservation::default()
            }),
        }),
        calls: RefCell::new(Vec::new()),
    };
    let response = decide(&coordinator_turn(), &judge);
    let summary = response.summary.unwrap();
    assert!(
        summary.contains(
            "session_model: judgement failed (http_400: The model is not supported with this \
             account.)"
        ),
        "{summary}"
    );
    let follow_up = response.follow_up.expect("self-audit submits a follow-up");
    assert!(
        follow_up
            .text
            .contains("Automatic review was unavailable: judgement: judgement failed (http_400"),
        "{}",
        follow_up.text
    );
}

#[test]
fn self_audit_chains_end_on_a_turn_without_tool_calls_not_on_repeated_items() {
    let unavailable = FakeJudge::unavailable(OptionalOperationOutcome::Unavailable);
    let confirmed = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, "self-audit", 0),
        ],
        "Everything requested is delivered.",
    );
    let response = decide(&confirmed, &unavailable);
    assert!(response.follow_up.is_none());
    assert!(response.note.unwrap().text.contains("no tool calls"));
    assert_eq!(unavailable.calls(), 0);

    let worked = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, "self-audit", 12),
        ],
        PARTIAL,
    );
    let follow_up = decide(&worked, &unavailable).follow_up.unwrap();
    assert_eq!(follow_up.correlation_id, "continuation-gate:2:self-audit");
}

#[test]
fn follow_ups_quote_the_latest_user_request() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let long = format!(
        "Finish closeout, then the rest of the plan. {}",
        "x".repeat(4000)
    );
    let turn = request(vec![user(10, &long, &["harness.delegate"])], PARTIAL);
    let text = decide(&turn, &judge).follow_up.unwrap().text;
    assert!(text.contains("> Finish closeout, then the rest of the plan."));
    assert!(text.contains("> […]"));
    assert!(text.len() <= bcode_plugin_sdk::settled_turn::MAX_FOLLOW_UP_BYTES);
}

#[test]
fn cancelled_failed_recovered_and_background_turns_request_no_review() {
    let config = GateConfig::default();
    let ObserverResponse::Application { request } = observe(&config, &facts()) else {
        panic!("a completed interactive turn is reviewed");
    };
    let host: HostRequest = bcode_plugin_sdk::settled_turn::read_host_review_request(&request)
        .expect("a settled-turn host request")
        .unwrap();
    assert!(matches!(
        host,
        HostRequest::Review { turn_id, orchestration: true, .. } if turn_id == "turn"
    ));
    for excluded in [
        SettledTurn {
            cancellation_requested: true,
            ..facts()
        },
        SettledTurn {
            outcome: ModelTurnOutcome::Cancelled,
            ..facts()
        },
        SettledTurn {
            outcome: ModelTurnOutcome::Error,
            ..facts()
        },
        SettledTurn {
            continuity: ExecutionContinuity::Recovery,
            ..facts()
        },
        SettledTurn {
            priority: TurnPriority::Background,
            ..facts()
        },
        SettledTurn {
            correlated: true,
            ..facts()
        },
    ] {
        assert!(matches!(
            observe(&config, &excluded),
            ObserverResponse::NoAction
        ));
    }
}

#[test]
fn consecutive_cap_stops_the_chain_with_a_note() {
    let config = GateConfig {
        max_consecutive: 2,
        ..GateConfig::default()
    };
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let chained = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, "aaaa", 3),
            gate_turn(9, 2, "bbbb", 4),
        ],
        PARTIAL,
    );
    let response = review(&config, PLUGIN, &chained, &judge);
    assert!(response.follow_up.is_none());
    assert!(response.note.unwrap().text.contains("max_consecutive = 2"));
    assert_eq!(judge.calls(), 0, "a capped chain makes no judgement call");
}

#[test]
fn no_tool_activity_or_identical_outstanding_items_stop_the_chain() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let idle = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, "aaaa", 0),
        ],
        PARTIAL,
    );
    let response = decide(&idle, &judge);
    assert!(response.follow_up.is_none());
    assert!(response.note.unwrap().text.contains("no tool calls"));

    let first = decide(&coordinator_turn(), &judge).follow_up.unwrap();
    let digest = first.correlation_id.rsplit(':').next().unwrap().to_owned();
    let repeated = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, &digest, 6),
        ],
        PARTIAL,
    );
    let response = decide(&repeated, &judge);
    assert!(response.follow_up.is_none());
    assert!(
        response
            .note
            .unwrap()
            .text
            .contains("same outstanding items")
    );

    let progressed = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, &digest, 6),
        ],
        "Remaining:\n- Add migration tests\n",
    );
    let follow_up = decide(&progressed, &judge).follow_up.unwrap();
    assert!(follow_up.correlation_id.starts_with("continuation-gate:2:"));
}

#[test]
fn a_real_user_message_resets_the_chain() {
    let config = GateConfig {
        max_consecutive: 2,
        ..GateConfig::default()
    };
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let reset = request(
        vec![
            user(1, "Finish every lane", &["harness.delegate"]),
            gate_turn(5, 1, "aaaa", 3),
            gate_turn(9, 2, "bbbb", 4),
            user(12, "why did you stop?", &["harness.wait"]),
        ],
        PARTIAL,
    );
    let follow_up = review(&config, PLUGIN, &reset, &judge)
        .follow_up
        .expect("the user's message starts a fresh allowance");
    assert!(follow_up.correlation_id.starts_with("continuation-gate:1:"));
}

#[test]
fn disabled_config_and_waiting_input_are_no_ops() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    for config in [
        GateConfig {
            enabled: false,
            ..GateConfig::default()
        },
        GateConfig {
            scope: GateScope::Off,
            ..GateConfig::default()
        },
    ] {
        assert!(matches!(
            observe(&config, &facts()),
            ObserverResponse::NoAction
        ));
        assert!(
            review(&config, PLUGIN, &coordinator_turn(), &judge)
                .follow_up
                .is_none()
        );
    }
    let mut waiting = coordinator_turn();
    waiting.context.pending_input = true;
    assert!(decide(&waiting, &judge).follow_up.is_none());
    assert_eq!(judge.calls(), 0);
}

#[test]
fn non_coordinator_sessions_children_and_foreign_producers_are_skipped() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let single_agent = request(
        vec![user(10, "Fix the parser", &["filesystem.edit"])],
        PARTIAL,
    );
    assert!(decide(&single_agent, &judge).follow_up.is_none());

    let mut child = single_agent.clone();
    child.context.has_parent = true;
    let all = GateConfig {
        scope: GateScope::All,
        ..GateConfig::default()
    };
    assert!(review(&all, PLUGIN, &child, &judge).follow_up.is_none());
    assert_eq!(judge.calls(), 0);
    // Scope "all" reviews ordinary top-level sessions.
    assert!(
        review(&all, PLUGIN, &single_agent, &judge)
            .follow_up
            .is_some()
    );

    let mut coordinating_child = coordinator_turn();
    coordinating_child.context.has_parent = true;
    assert!(decide(&coordinating_child, &judge).follow_up.is_some());

    let mut skill = single_agent;
    skill.context.inputs[0].skills = BTreeSet::from(["orchestrate-lanes".to_owned()]);
    assert!(decide(&skill, &judge).follow_up.is_some());

    let mut foreign = coordinator_turn();
    foreign.context.inputs[0].origin = Some(TurnOrigin {
        producer: "bcode.workflow".into(),
        correlation_id: None,
        display_label: None,
    });
    let calls = judge.calls();
    assert!(decide(&foreign, &judge).follow_up.is_none());
    assert_eq!(judge.calls(), calls);
}

#[test]
fn configuration_defaults_and_validation() {
    let defaults = GateConfig::from_plugin_config(&serde_json::Value::Null).unwrap();
    assert_eq!(defaults, GateConfig::default());
    assert!(defaults.enabled);
    assert_eq!(defaults.scope, GateScope::Coordinators);
    assert_eq!(defaults.max_consecutive, 5);
    let custom = GateConfig::from_plugin_config(&serde_json::json!({
        "continuation": {"enabled": true, "scope": "all", "max_consecutive": 2}
    }))
    .unwrap();
    assert_eq!(custom.scope, GateScope::All);
    assert_eq!(custom.max_consecutive, 2);
    assert_eq!(custom.coordinator_tools, defaults.coordinator_tools);
    assert_eq!(
        defaults.judges,
        [
            GateJudgeKind::Judgement,
            GateJudgeKind::SessionModel,
            GateJudgeKind::SelfAudit
        ]
    );
    let only_session = GateConfig::from_plugin_config(&serde_json::json!({
        "continuation": {"judges": ["session_model"]}
    }))
    .unwrap();
    assert_eq!(only_session.judges, [GateJudgeKind::SessionModel]);
    assert!(
        GateConfig::from_plugin_config(
            &serde_json::json!({"continuation": {"judges": ["oracle"]}})
        )
        .is_err()
    );
    assert!(
        GateConfig::from_plugin_config(&serde_json::json!({"continuation": {"scope": "most"}}))
            .is_err()
    );
    assert!(
        GateConfig::from_plugin_config(&serde_json::json!({"continuation": {"typo": 1}})).is_err()
    );
}

#[test]
fn outstanding_candidates_come_from_unfinished_work_lists() {
    let text = "Done:\n- Built the parser\n\nNext steps:\n1. Add tests\n2) Ship docs\n\n- [ ] Migrate config\n- Cleanup is still needed for logs\n- Shipped release notes\n";
    assert_eq!(
        outstanding_candidates(text),
        vec![
            "Add tests",
            "Ship docs",
            "Migrate config",
            "Cleanup is still needed for logs",
        ]
    );
    assert_eq!(
        outstanding_candidates("All work is complete and verified."),
        Vec::<String>::new()
    );
}

#[test]
fn a_judge_reporting_only_confidence_is_held_to_the_threshold() {
    let mut low = FakeJudge::verdict("continue", 0.9, 0.9);
    let mut confident = FakeJudge::verdict("continue", 0.9, 0.9);
    for (judge, value) in [(&mut low, 0.3), (&mut confident, 0.8)] {
        let answers = &mut judge
            .answer
            .as_mut()
            .unwrap()
            .response
            .as_mut()
            .unwrap()
            .answers;
        answers.insert(
            "verdict".to_owned(),
            Answer::Choice {
                selected: "continue".to_owned(),
                probabilities: None,
                confidence: Some(value),
            },
        );
    }
    assert!(decide(&coordinator_turn(), &low).follow_up.is_none());
    assert!(decide(&coordinator_turn(), &confident).follow_up.is_some());
}

#[test]
fn notification_turns_are_reviewed_but_other_producers_are_not() {
    let judge = FakeJudge::verdict("continue", 0.9, 0.9);
    let started_by = |producer: &str| {
        let mut notified = user(
            11,
            "Delegated child update (automatic message from Bcode)",
            &["harness.result"],
        );
        notified.origin = Some(TurnOrigin {
            producer: producer.into(),
            correlation_id: Some("child:a:turn:settled".into()),
            display_label: Some("Delegated child update".into()),
        });
        request(
            vec![
                user(10, "Finish every lane", &["harness.delegate"]),
                notified,
            ],
            PARTIAL,
        )
    };
    let reviewed = decide(&started_by("bcode.harness"), &judge);
    let follow_up = reviewed.follow_up.expect("a notification turn is reviewed");
    assert!(follow_up.correlation_id.starts_with("continuation-gate:1:"));
    assert!(follow_up.text.contains("Finish every lane"));
    // A background command's exit continues the objective as well.
    assert!(
        decide(&started_by("bcode.shell"), &judge)
            .follow_up
            .is_some()
    );
    let skipped = decide(&started_by("some.workflow"), &judge);
    assert!(skipped.follow_up.is_none());
    assert!(skipped.summary.unwrap().contains("another producer"));
}

#[test]
fn actionable_ledger_items_with_nothing_running_continue_without_a_judge() {
    let judge = FakeJudge::verdict("complete", 0.99, 0.0);
    let turn = with_ledger(
        coordinator_turn(),
        vec![
            ledger_item("login", OutcomeState::InProgress, &[]),
            ledger_item("docs", OutcomeState::NotStarted, &[]),
            ledger_item("deploy", OutcomeState::Blocked, &[]),
            ledger_item("tests", OutcomeState::Delivered, &["cargo test passed"]),
        ],
        0,
        0,
    );
    let response = decide(&turn, &judge);
    assert_eq!(judge.calls(), 0, "the ledger decides without a judge");
    let summary = response.summary.unwrap();
    assert!(summary.contains("ledger: continue"), "{summary}");
    assert!(summary.contains("login, docs"), "{summary}");
    let follow_up = response
        .follow_up
        .expect("actionable items continue the turn");
    assert!(follow_up.text.starts_with("Continuation gate"));
    assert!(
        follow_up
            .text
            .contains("- login (in_progress): Outcome login")
    );
    assert!(
        follow_up
            .text
            .contains("- docs (not_started): Outcome docs")
    );
    assert!(
        follow_up
            .text
            .contains("deploy (blocked): Outcome deploy (blocked: needs credentials)")
    );
    assert!(follow_up.text.contains("harness.ledger"));
    assert!(!follow_up.text.contains("- tests"));
    assert!(
        follow_up
            .correlation_id
            .starts_with("continuation-gate:1:ledger-")
    );
}

#[test]
fn ledger_sessions_are_coordinators_even_without_coordinator_tools() {
    let judge = FakeJudge::verdict("complete", 0.99, 0.0);
    let turn = with_ledger(
        request(
            vec![user(10, "Ship the feature", &["filesystem.read"])],
            "Done for now.",
        ),
        vec![ledger_item("feature", OutcomeState::NotStarted, &[])],
        0,
        0,
    );
    assert!(decide(&turn, &judge).follow_up.is_some());
}

#[test]
fn a_delegated_childs_own_ledger_does_not_make_it_a_coordinator() {
    let judge = FakeJudge::verdict("continue", 0.99, 0.99);
    let worker = |running, queued| {
        let mut turn = with_ledger(
            request(
                vec![user(10, "Implement the parser lane", &["filesystem.read"])],
                "Parser lane done.",
            ),
            vec![ledger_item("parser", OutcomeState::InProgress, &[])],
            running,
            queued,
        );
        turn.context.has_parent = true;
        turn
    };
    // A worker with only a ledger is out of scope: neither continued nor judged.
    let response = decide(&worker(0, 0), &judge);
    assert!(response.follow_up.is_none());
    assert_eq!(judge.calls(), 0);
    assert!(
        response
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("out of scope"),
        "{response:?}"
    );
    // A child with delegated work of its own coordinates, so its ledger counts.
    for (running, queued) in [(1, 0), (0, 1)] {
        let response = decide(&worker(running, queued), &judge);
        assert!(
            !response
                .summary
                .as_deref()
                .unwrap_or_default()
                .contains("out of scope"),
            "{response:?}"
        );
    }
}

#[test]
fn running_children_or_queued_tasks_make_the_ledger_inconclusive() {
    for (running, queued) in [(1, 0), (0, 2)] {
        let judge = FakeJudge::verdict("complete", 0.95, 0.0);
        let turn = with_ledger(
            coordinator_turn(),
            vec![ledger_item("login", OutcomeState::InProgress, &[])],
            running,
            queued,
        );
        let response = decide(&turn, &judge);
        assert_eq!(judge.calls(), 1, "work in flight defers to the judge");
        assert!(response.follow_up.is_none());
    }
    // A paused queue's tasks do not start, so they are not in flight.
    let judge = FakeJudge::verdict("complete", 0.95, 0.0);
    let mut turn = with_ledger(
        coordinator_turn(),
        vec![ledger_item("login", OutcomeState::InProgress, &[])],
        0,
        3,
    );
    turn.context.orchestration.as_mut().unwrap().queue_paused = true;
    assert!(decide(&turn, &judge).follow_up.is_some());
    assert_eq!(judge.calls(), 0);
}

#[test]
fn empty_or_absent_ledgers_defer_to_the_judge() {
    for turn in [
        coordinator_turn(),
        with_ledger(coordinator_turn(), Vec::new(), 0, 0),
    ] {
        let judge = FakeJudge::verdict("continue", 0.9, 0.9);
        let response = decide(&turn, &judge);
        assert_eq!(judge.calls(), 1);
        assert!(
            !response
                .follow_up
                .unwrap()
                .correlation_id
                .contains("ledger-")
        );
    }
}

#[test]
fn a_ledger_delivered_with_evidence_ends_the_turn_without_a_judge() {
    let judge = FakeJudge::verdict("continue", 0.99, 0.99);
    let turn = with_ledger(
        coordinator_turn(),
        vec![
            ledger_item("login", OutcomeState::Delivered, &["login e2e passed"]),
            ledger_item("docs", OutcomeState::Delivered, &["docs/login.md written"]),
        ],
        0,
        0,
    );
    let response = decide(&turn, &judge);
    assert_eq!(judge.calls(), 0);
    assert!(response.follow_up.is_none());
    assert!(
        response
            .summary
            .unwrap()
            .contains("delivered with evidence")
    );
    // Delivered without evidence, or blocked items, are inconclusive: the judge decides.
    for items in [
        vec![ledger_item("login", OutcomeState::Delivered, &[])],
        vec![
            ledger_item("login", OutcomeState::Delivered, &["passed"]),
            ledger_item("deploy", OutcomeState::Blocked, &[]),
        ],
    ] {
        let judge = FakeJudge::verdict("complete", 0.95, 0.0);
        let response = decide(&with_ledger(coordinator_turn(), items, 0, 0), &judge);
        assert_eq!(judge.calls(), 1);
        assert!(response.follow_up.is_none());
    }
}

#[test]
fn ledger_continuations_respect_the_chain_limits() {
    let judge = FakeJudge::verdict("complete", 0.99, 0.0);
    let items = || vec![ledger_item("login", OutcomeState::InProgress, &[])];
    let first = decide(&with_ledger(coordinator_turn(), items(), 0, 0), &judge)
        .follow_up
        .unwrap();
    let digest = first
        .correlation_id
        .splitn(3, ':')
        .nth(2)
        .unwrap()
        .to_owned();
    let objective = user(10, "Finish every lane", &["harness.delegate"]);
    // The iteration cap stops the chain.
    let config = GateConfig {
        max_consecutive: 2,
        ..GateConfig::default()
    };
    let capped = with_ledger(
        request(
            vec![
                objective.clone(),
                gate_turn(11, 1, "ledger-a", 3),
                gate_turn(12, 2, "ledger-b", 3),
            ],
            "Still working.",
        ),
        items(),
        0,
        0,
    );
    let response = review(&config, PLUGIN, &capped, &judge);
    assert!(response.follow_up.is_none());
    assert!(response.note.unwrap().text.contains("max_consecutive = 2"));
    // A continuation without tool calls stops it.
    let idle = with_ledger(
        request(
            vec![objective.clone(), gate_turn(11, 1, &digest, 0)],
            "Nothing to do.",
        ),
        items(),
        0,
        0,
    );
    assert!(decide(&idle, &judge).follow_up.is_none());
    // The same actionable items after a continuation stop it; progress does not.
    let repeated = with_ledger(
        request(
            vec![objective.clone(), gate_turn(11, 1, &digest, 4)],
            "Working.",
        ),
        items(),
        0,
        0,
    );
    let response = decide(&repeated, &judge);
    assert!(response.follow_up.is_none());
    assert!(response.note.unwrap().text.contains("login"));
    let progressed = with_ledger(
        request(vec![objective, gate_turn(11, 1, &digest, 4)], "Working."),
        vec![
            ledger_item("login", OutcomeState::Delivered, &["ok"]),
            ledger_item("docs", OutcomeState::NotStarted, &[]),
        ],
        0,
        0,
    );
    let follow_up = decide(&progressed, &judge).follow_up.unwrap();
    assert!(
        follow_up
            .correlation_id
            .starts_with("continuation-gate:2:ledger-")
    );
    assert_eq!(judge.calls(), 0);
}

#[test]
fn review_contexts_without_orchestration_still_decode() {
    // A host that does not gather orchestration context omits the field.
    let mut value = serde_json::to_value(
        bcode_plugin_sdk::settled_turn::contract::ReviewRequest::from(coordinator_turn()),
    )
    .unwrap();
    value["context"]
        .as_object_mut()
        .unwrap()
        .remove("orchestration");
    let decoded = ReviewRequest::from(
        serde_json::from_value::<bcode_plugin_sdk::settled_turn::contract::ReviewRequest>(value)
            .unwrap(),
    );
    assert!(decoded.context.orchestration.is_none());
}
