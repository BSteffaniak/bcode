use serde_json::json;

use crate::workflow::{RunId, SignalKey, Step, StepKey, StepKind, TaskId, WaitStep, Workflow};
use crate::{
    AbortTarget, CatalogEntry, CatalogSource, Diagnostic, FeedState, Readiness, Severity,
    SignalTarget, TaskTarget, approval_value,
};

fn workflow() -> Workflow {
    Workflow::new(
        "deploy",
        vec![Step::new(
            "approve".into(),
            StepKind::Wait(WaitStep {
                signal: "approval".into(),
                signal_key: None,
                schema: None,
                on_timeout: crate::workflow::TimeoutBehavior::Fail,
            }),
        )],
    )
}

#[test]
fn readiness_follows_the_worst_diagnostic() {
    let mut entry = CatalogEntry::new(workflow(), CatalogSource::new("project"));
    assert_eq!(entry.readiness(), Readiness::Ready);
    entry
        .diagnostics
        .push(Diagnostic::new(Severity::Warning, "unused input").at("steps.approve"));
    assert_eq!(entry.readiness(), Readiness::Warnings);
    entry
        .diagnostics
        .push(Diagnostic::new(Severity::Error, "unknown step kind"));
    assert_eq!(entry.readiness(), Readiness::Invalid);
    assert!(!entry.readiness().can_start());
}

#[test]
fn an_entry_without_a_definition_or_outline_cannot_start() {
    let mut entry = CatalogEntry::new(workflow(), CatalogSource::new("user"));
    entry.definition = None;
    assert_eq!(entry.readiness(), Readiness::Invalid);
}

#[test]
fn targets_and_feed_states_round_trip_through_json() {
    let target = SignalTarget {
        run: RunId::new("r1"),
        task: TaskTarget::Step(StepKey::new("approve")),
        key: SignalKey::new("approval", "approve"),
    };
    let text = serde_json::to_string(&target).unwrap();
    assert_eq!(serde_json::from_str::<SignalTarget>(&text).unwrap(), target);

    let abort = AbortTarget::Task {
        run: RunId::new("r1"),
        task: TaskId(4),
    };
    let value = serde_json::to_value(&abort).unwrap();
    assert_eq!(value, json!({"type": "task", "run": "r1", "task": 4}));

    let state = FeedState::Disconnected {
        reason: "daemon stopped".into(),
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(
        value,
        json!({"state": "disconnected", "reason": "daemon stopped"})
    );
    assert_eq!(state.reason(), Some("daemon stopped"));
}

#[test]
fn approval_values_are_objects() {
    assert_eq!(approval_value(true), json!({"approved": true}));
    assert_eq!(approval_value(false), json!({"approved": false}));
}
