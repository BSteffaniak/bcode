use super::*;

fn variant(metadata: &Value) -> EvalVariant {
    serde_json::from_value(json!({
        "id": "v",
        "executor": "workflow",
        "metadata": { "workflow": metadata.clone() },
    }))
    .expect("variant")
}

fn case(metadata: &Value) -> EvalCase {
    serde_json::from_value(json!({ "id": "c", "metadata": metadata.clone() })).expect("case")
}

#[test]
fn a_case_overlays_the_variants_configuration() {
    let variant = variant(&json!({
        "definition": "loop",
        "params": { "prompt": "{{prompt}}", "stop_condition": "done" },
    }));
    let plain = config(&case(&json!({})), &variant).expect("config");
    assert_eq!(plain.definition, "loop");
    let overlaid = config(
        &case(&json!({ "workflow": { "params": { "prompt": "x", "stop_condition": "y" } } })),
        &variant,
    )
    .expect("config");
    assert_eq!(overlaid.definition, "loop");
    assert_eq!(overlaid.params["stop_condition"], json!("y"));
    let invalid = variant_with_unknown();
    assert!(config(&case(&json!({})), &invalid).is_err());
}

fn variant_with_unknown() -> EvalVariant {
    variant(&json!({ "definition": "loop", "strategy": "auto" }))
}

#[test]
fn the_prompt_placeholder_is_replaced_wherever_it_is_a_whole_string() {
    let value = json!({
        "prompt": "{{prompt}}",
        "nested": ["{{prompt}}", "keep {{prompt}}"],
        "number": 3,
    });
    assert_eq!(
        with_prompt(&value, "fix it"),
        json!({
            "prompt": "fix it",
            "nested": ["fix it", "keep {{prompt}}"],
            "number": 3,
        })
    );
}

#[test]
fn files_must_stay_inside_their_directory() {
    assert!(relative(Path::new("a/b.workflow.toml"), "file").is_ok());
    assert!(relative(Path::new("../b.workflow.toml"), "file").is_err());
    assert!(relative(Path::new("/b.workflow.toml"), "file").is_err());
}

#[test]
fn definition_files_are_installed_into_the_workspace() {
    let suite = tempfile::tempdir().expect("suite");
    let workspace = tempfile::tempdir().expect("workspace");
    fs::write(suite.path().join("one.workflow.toml"), "name = \"one\"\n").expect("write");
    fs::create_dir_all(suite.path().join("pkg")).expect("dir");
    fs::write(
        suite.path().join("pkg/workflow-package.toml"),
        "name = \"pkg\"\n",
    )
    .expect("write");
    let config = WorkflowEvalConfig {
        definition: "one".into(),
        files: vec!["one.workflow.toml".into(), "pkg".into()],
        ..WorkflowEvalConfig::default()
    };
    install_files(&config, suite.path(), workspace.path()).expect("install");
    let workflows = workspace.path().join(".bcode/workflows");
    assert!(workflows.join("one.workflow.toml").is_file());
    assert!(workflows.join("pkg/workflow-package.toml").is_file());
}

#[test]
fn grading_reads_the_delivered_answer() {
    let workspace = tempfile::tempdir().expect("workspace");
    let mut config = WorkflowEvalConfig {
        definition: "loop".into(),
        ..WorkflowEvalConfig::default()
    };
    assert_eq!(
        grade(
            &config,
            workspace.path(),
            workspace.path(),
            workspace.path(),
            "x"
        )
        .unwrap(),
        None
    );
    config.expected_contains = vec!["complete".into()];
    assert_eq!(
        grade(
            &config,
            workspace.path(),
            workspace.path(),
            workspace.path(),
            "{\"outcome\":\"complete\"}"
        )
        .unwrap(),
        Some(true)
    );
    config.answer_file = Some("answer.json".into());
    config.expected_json = Some(json!({ "sum": 4 }));
    config.expected_contains.clear();
    assert_eq!(
        grade(
            &config,
            workspace.path(),
            workspace.path(),
            workspace.path(),
            ""
        )
        .unwrap(),
        Some(false),
        "a missing answer fails"
    );
    fs::write(workspace.path().join("answer.json"), "{\"sum\":4}").expect("write");
    assert_eq!(
        grade(
            &config,
            workspace.path(),
            workspace.path(),
            workspace.path(),
            ""
        )
        .unwrap(),
        Some(true)
    );
    fs::write(workspace.path().join("answer.json"), "{\"sum\":5}").expect("write");
    assert_eq!(
        grade(
            &config,
            workspace.path(),
            workspace.path(),
            workspace.path(),
            ""
        )
        .unwrap(),
        Some(false)
    );
}

#[test]
fn a_broken_grader_is_neither_a_pass_nor_a_failure() {
    let workspace = tempfile::tempdir().expect("workspace");
    let config = WorkflowEvalConfig {
        definition: "loop".into(),
        expected_contains: vec!["complete".into()],
        answer_file: Some("../answer".into()),
        ..WorkflowEvalConfig::default()
    };
    let path = workspace.path();
    assert!(grade(&config, path, path, path, "complete").is_err());

    let outcome = |timed_out, claimed, preserved, grade| {
        run_outcome(&config, timed_out, Some(claimed), preserved, grade)
    };
    assert_eq!(outcome(false, true, true, None), EvalOutcome::GraderError);
    assert_eq!(outcome(false, true, true, Some(true)), EvalOutcome::Passed);
    assert_eq!(outcome(false, true, true, Some(false)), EvalOutcome::Failed);
    // Without the grade the run already missed a requirement.
    assert_eq!(outcome(false, false, true, None), EvalOutcome::Failed);
    assert_eq!(outcome(false, true, false, None), EvalOutcome::Failed);
    assert_eq!(outcome(true, true, true, Some(true)), EvalOutcome::TimedOut);

    let rejecting = WorkflowEvalConfig {
        expect_rejection: true,
        ..config
    };
    for (claimed, expected) in [(false, EvalOutcome::Passed), (true, EvalOutcome::Failed)] {
        assert_eq!(
            run_outcome(&rejecting, false, Some(claimed), true, None),
            expected
        );
    }
}

#[test]
fn a_negative_control_passes_only_when_the_run_completed() {
    let mut config = WorkflowEvalConfig {
        definition: "loop".into(),
        expect_rejection: true,
        ..WorkflowEvalConfig::default()
    };
    let outcome = |config: &WorkflowEvalConfig, claimed, preserved| {
        run_outcome(config, false, claimed, preserved, Some(true))
    };
    assert_eq!(outcome(&config, Some(false), true), EvalOutcome::Passed);
    assert_eq!(outcome(&config, None, true), EvalOutcome::NotMeasured);
    // What a crashed run did to a preserved file is known all the same.
    assert_eq!(outcome(&config, None, false), EvalOutcome::Failed);
    config.expect_rejection = false;
    assert_eq!(outcome(&config, None, true), EvalOutcome::Failed);
}
