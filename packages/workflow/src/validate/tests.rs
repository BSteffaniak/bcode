use bcode_workflow_models::{
    Block, Body, CallStep, Exhaustion, Expr, JoinPolicy, LoopStep, MapStep, PluginStep,
    RetryPolicy, Schema, Severity, SleepStep, Step, StepKind, TimeoutBehavior, WaitStep, Workflow,
};
use serde_json::{Value, json};

use super::*;
use crate::expr::CelEvaluator;

fn plugin(key: &str) -> Step {
    Step::new(
        key.into(),
        StepKind::Plugin(PluginStep {
            plugin: "shell".into(),
            op: "exec".into(),
            version: 1,
            config: Value::Null,
        }),
    )
}

fn errors(workflow: &Workflow) -> Vec<(String, Option<String>)> {
    validate_workflow(workflow, &CelEvaluator::default())
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .map(|diagnostic| (diagnostic.code, diagnostic.step))
        .collect()
}

fn codes(workflow: &Workflow) -> Vec<String> {
    validate_workflow(workflow, &CelEvaluator::default())
        .into_iter()
        .map(|diagnostic| diagnostic.code)
        .collect()
}

#[test]
fn accepts_a_valid_definition() {
    let workflow = Workflow::new(
        "review",
        vec![
            plugin("plan").with_input("input.path"),
            Step::new(
                "workers".into(),
                StepKind::Map(MapStep {
                    over: Expr::new("steps.plan.output.files"),
                    body: Body::Block(Block {
                        steps: vec![
                            plugin("inspect").with_input("{'file': item, 'n': index}"),
                            plugin("summarize")
                                .with_needs(["inspect"])
                                .with_input("steps.inspect.output"),
                        ],
                        output_from: Some(Expr::new("steps.summarize.output")),
                    }),
                    join: JoinPolicy::AllSettled,
                    concurrency: Some(2),
                }),
            )
            .with_needs(["plan"]),
            plugin("report")
                .with_needs(["workers"])
                .with_when("size(steps.workers.output) > 0 && steps.plan.output.ok"),
        ],
    )
    .with_output_from("steps.report.output");
    assert_eq!(codes(&workflow), Vec::<String>::new());
}

#[test]
fn reports_structure_problems_with_step_paths() {
    let workflow = Workflow::new(
        "bad",
        vec![
            plugin("a").with_needs(["b"]),
            plugin("b").with_needs(["a"]),
            plugin("c").with_needs(["missing"]),
            Step::new(
                "fan".into(),
                StepKind::Map(MapStep {
                    over: Expr::new("input.items"),
                    body: Body::Block(Block {
                        steps: vec![plugin("x"), plugin("x")],
                        output_from: None,
                    }),
                    join: JoinPolicy::AllSettled,
                    concurrency: Some(0),
                }),
            ),
        ],
    );
    let found = errors(&workflow);
    for expected in [
        ("needs_cycle", Some("a")),
        ("unknown_need", Some("c")),
        ("duplicate_step", Some("fan/x")),
        ("invalid_concurrency", Some("fan")),
    ] {
        assert!(
            found.contains(&(expected.0.to_owned(), expected.1.map(String::from))),
            "{expected:?} not in {found:?}"
        );
    }
}

#[test]
fn checks_expression_scope() {
    let workflow = Workflow::new(
        "scope",
        vec![
            plugin("a"),
            plugin("b").with_input("steps.a.output"),
            plugin("c")
                .with_needs(["a"])
                .with_input("steps.nope.output"),
            plugin("d").with_input("item + iteration"),
            plugin("e").with_input("1 +"),
            Step::new(
                "loop".into(),
                StepKind::Loop(LoopStep {
                    body: Body::Step(Box::new(
                        plugin("body").with_input("previous + steps.a.output"),
                    )),
                    until: Some(Expr::new("output.done && iteration > 2")),
                    max: Some(5),
                    on_exhausted: Exhaustion::Fail,
                }),
            ),
        ],
    );
    let found = errors(&workflow);
    for expected in [
        ("step_not_needed", "b"),
        ("unknown_step_reference", "c"),
        ("unknown_variable", "d"),
        ("invalid_expression", "e"),
        ("steps_unavailable", "loop/body"),
    ] {
        assert!(
            found.contains(&(expected.0.to_owned(), Some(expected.1.to_owned()))),
            "{expected:?} not in {found:?}"
        );
    }
    assert_eq!(
        found
            .iter()
            .filter(|(code, _)| code == "unknown_variable")
            .count(),
        2,
        "item and iteration are both out of scope: {found:?}"
    );
}

#[test]
fn checks_kinds_and_schemas() {
    let mut workflow = Workflow::new(
        "kinds",
        vec![
            Step::new(
                "gate".into(),
                StepKind::Wait(WaitStep {
                    signal: "approval".into(),
                    signal_key: None,
                    schema: None,
                    prompt: None,
                    on_timeout: TimeoutBehavior::Fail,
                }),
            ),
            Step::new("nap".into(), StepKind::Sleep(SleepStep::default())),
            Step::new(
                "sub".into(),
                StepKind::Call(CallStep {
                    workflow: "child".into(),
                    hash: Some("abc".into()),
                    params: None,
                }),
            ),
            plugin("typed")
                .with_retry(RetryPolicy {
                    max_attempts: 0,
                    initial_backoff_ms: 0,
                    max_backoff_ms: None,
                    multiplier_percent: 200,
                })
                .with_timeout_ms(0),
            Step::new(
                "core".into(),
                StepKind::Plugin(PluginStep {
                    plugin: "bcode".into(),
                    op: "block".into(),
                    version: 1,
                    config: Value::Null,
                }),
            ),
        ],
    );
    workflow.steps[3].output = Some(Schema(json!({"type": 12})));
    workflow.input = Some(Schema(json!({"type": "object", "required": "x"})));
    let found: Vec<String> = errors(&workflow)
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    for expected in [
        "missing_signal_schema",
        "invalid_sleep",
        "invalid_hash",
        "invalid_retry",
        "invalid_timeout",
        "invalid_schema",
        "reserved_plugin",
    ] {
        assert!(
            found.iter().any(|code| code == expected),
            "{expected} not in {found:?}"
        );
    }
    assert_eq!(
        found
            .iter()
            .filter(|code| *code == "invalid_schema")
            .count(),
        2
    );
}

#[test]
fn checks_run_values_against_schemas() {
    let mut workflow = Workflow::new("typed", vec![plugin("a")]);
    workflow.input = Some(Schema(json!({
        "type": "object",
        "required": ["path"],
        "properties": {"path": {"type": "string"}}
    })));
    assert_eq!(
        check_run_values(&workflow, &json!({"path": "src"}), &Value::Null),
        Vec::<bcode_workflow_models::Diagnostic>::new()
    );
    let diagnostics = check_run_values(&workflow, &json!({"path": 3}), &Value::Null);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "invalid_input");
    assert!(diagnostics[0].message.contains("/path"));
}

#[test]
fn agent_tool_deny_lists_are_refused_not_ignored() {
    let agent = |deny: Vec<String>| {
        Step::new(
            "review".into(),
            StepKind::Agent(bcode_workflow_models::AgentStep {
                prompt: "Review.".into(),
                profile: None,
                model: None,
                tools: Some(bcode_workflow_models::ToolPolicy {
                    allow: vec!["read".into()],
                    deny,
                }),
                context: bcode_workflow_models::AgentContext::Fresh,
                response: bcode_workflow_models::AgentResponse::Text,
            }),
        )
    };
    assert_eq!(errors(&Workflow::new("allow", vec![agent(Vec::new())])), []);
    assert_eq!(
        errors(&Workflow::new(
            "deny",
            vec![agent(vec!["shell.run".into()])]
        )),
        [(
            "agent_tools_deny_unsupported".to_owned(),
            Some("review".to_owned())
        )]
    );
}

#[test]
fn a_permission_profile_is_refused_not_ignored() {
    let mut workflow = Workflow::new("review", vec![plugin("a")]);
    assert_eq!(codes(&workflow), [""; 0]);
    workflow.policy.permissions = Some("review".into());
    assert_eq!(codes(&workflow), ["permission_profile_unsupported"]);
}

#[test]
fn a_wait_prompt_is_a_checked_expression() {
    let wait = |key: &str, prompt: &str| {
        Step::new(
            key.into(),
            StepKind::Wait(WaitStep {
                signal: "clarification".into(),
                signal_key: None,
                schema: Some(Schema(json!({"type": "object"}))),
                prompt: Some(Expr::new(prompt)),
                on_timeout: TimeoutBehavior::Fail,
            }),
        )
    };
    let workflow = Workflow::new(
        "ask",
        vec![
            plugin("plan"),
            wait("asks", "steps.plan.output.question").with_needs(["plan"]),
            wait("races", "steps.plan.output.question"),
            wait("broken", "'Which one?' +"),
        ],
    );
    let found = errors(&workflow);
    assert!(
        !found
            .iter()
            .any(|(_, step)| step.as_deref() == Some("asks")),
        "{found:?}"
    );
    for expected in [
        ("step_not_needed", "races"),
        ("invalid_expression", "broken"),
    ] {
        assert!(
            found.contains(&(expected.0.to_owned(), Some(expected.1.to_owned()))),
            "{expected:?} not in {found:?}"
        );
    }
}
