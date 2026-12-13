use std::sync::Arc;

use bcode_workflow::models::{FailureClass, Format, RunStatus, Submission, TaskOutcome, Workflow};
use bcode_workflow::{Engine, EngineConfig, MemoryStorage, TaskRegistry, representation};
use serde_json::{Value, json};

use super::*;

fn definition(toml: &str) -> Workflow {
    representation::parse(toml, Format::Toml)
        .unwrap_or_else(|diagnostics| panic!("{diagnostics:?}"))
        .workflow
}

fn engine() -> Engine {
    let mut registry = TaskRegistry::with_builtins();
    registry.register(exec_kind());
    Engine::builder(
        Arc::new(MemoryStorage::new()),
        EngineConfig::new("shell-test"),
    )
    .registry(registry)
    .build()
}

/// Run `workflow` in `directory` to its end; the run status and the `run` step's outcome.
async fn run(workflow: Workflow, directory: &Path) -> (RunStatus, TaskOutcome) {
    let engine = engine();
    let submitted = engine
        .submit(Submission::new(workflow, Value::Null).with_working_directory(directory))
        .await
        .expect("submit");
    for _ in 0..200 {
        engine.run_until_idle().await.expect("run");
        let inspection = engine.inspect(&submitted.run.id).await.expect("inspect");
        if inspection.run.status.is_terminal() {
            let task = inspection
                .tasks
                .iter()
                .find(|task| {
                    task.step_key
                        .as_ref()
                        .is_some_and(|key| key.as_str() == "run")
                })
                .expect("the run step's task");
            let outcome = task.terminal_outcome().cloned().expect("an outcome");
            return (inspection.run.status, outcome);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the run did not end");
}

const ECHO: &str = r#"
name = "echo"

[[steps]]
key = "run"
kind = "shell.exec"
config = { command = "printf out; printf err >&2; pwd >&2" }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn captures_stdout_stderr_and_exit_status_in_the_run_directory() {
    let directory = tempfile::tempdir().expect("tempdir");
    let (status, outcome) = run(definition(ECHO), directory.path()).await;
    assert_eq!(status, RunStatus::Completed);
    let TaskOutcome::Completed { result } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(result["exit_code"], json!(0));
    assert_eq!(result["success"], json!(true));
    assert_eq!(result["stdout"], json!("out"));
    let stderr = result["stderr"].as_str().expect("stderr");
    assert!(stderr.starts_with("err"), "{stderr}");
    let canonical = std::fs::canonicalize(directory.path()).expect("canonical");
    assert!(
        stderr.contains(canonical.to_str().expect("utf-8")),
        "{stderr} names {}",
        canonical.display()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_exit_fails_terminally_with_the_output_as_detail() {
    let directory = tempfile::tempdir().expect("tempdir");
    let workflow = definition(
        r#"
name = "fails"

[[steps]]
key = "run"
kind = "shell.exec"
config = { command = "echo nope; exit 3" }
"#,
    );
    let (status, outcome) = run(workflow, directory.path()).await;
    assert_eq!(status, RunStatus::Failed);
    let TaskOutcome::Failed { error } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(error.code, "exit_status");
    assert_eq!(error.class, FailureClass::Terminal);
    let detail = error.detail.expect("detail");
    assert_eq!(detail["exit_code"], json!(3));
    assert_eq!(detail["stdout"], json!("nope\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn transient_codes_are_retried() {
    let directory = tempfile::tempdir().expect("tempdir");
    let marker = directory.path().join("attempted");
    let workflow = definition(&format!(
        r#"
name = "flaky"

[[steps]]
key = "run"
kind = "shell.exec"
effect = "idempotent"
retry = {{ max_attempts = 2, initial_backoff_ms = 1 }}
config = {{ command = "if [ -e {marker} ]; then echo ok; else touch {marker}; exit 75; fi", transient_codes = [75] }}
"#,
        marker = marker.display()
    ));
    let (status, outcome) = run(workflow, directory.path()).await;
    assert_eq!(status, RunStatus::Completed, "{outcome:?}");
}

#[test]
fn resolution_needs_a_command_and_a_directory() {
    let base = Path::new("/work");
    let error = resolve(&json!({ "config": {} }), Some(base)).unwrap_err();
    assert_eq!(error.code, "invalid_config");
    let error = resolve(&json!({ "config": { "command": "ls" } }), None).unwrap_err();
    assert_eq!(error.code, "working_directory_required");

    let command = resolve(
        &json!({
            "config": { "command": "ls", "cwd": "sub", "env": { "A": "1", "B": "1" } },
            "input": { "env": { "B": "2" }, "stdin": "hi" },
        }),
        Some(base),
    )
    .expect("resolves");
    assert_eq!(command.cwd, Path::new("/work/sub"));
    assert_eq!(command.env["A"], "1");
    assert_eq!(command.env["B"], "2");
    assert_eq!(command.stdin.as_deref(), Some("hi"));

    let command = resolve(
        &json!({ "input": { "command": "ls", "cwd": "/elsewhere" } }),
        Some(base),
    )
    .expect("resolves");
    assert_eq!(command.line, "ls");
    assert_eq!(command.cwd, Path::new("/elsewhere"));
}

#[test]
fn output_is_bounded() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let captured = runtime.block_on(capture(&b"abcdefgh"[..], 3));
    assert_eq!(captured.bytes, b"abc");
    assert!(captured.truncated);
}
