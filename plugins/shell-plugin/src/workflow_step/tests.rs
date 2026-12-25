//! `shell.exec` through its step contract: run, resume, abort and lost handles.

use std::path::Path;
use std::time::{Duration, Instant};

use bcode_workflow_models::FailureClass;
use bcode_workflow_models::contract::{HANDLE_UNKNOWN_CODE, StepAbortRequest, StepRunRequest};
use serde_json::{Value, json};

use super::{Captured, Jobs, StepRunResponse, capture, resolve};

fn request(key: &str, config: Value, input: Value, directory: Option<&Path>) -> StepRunRequest {
    StepRunRequest {
        kind: "shell.exec".into(),
        version: 1,
        run_id: "run".into(),
        task_id: key.into(),
        step_key: Some("build".into()),
        idempotency_key: key.into(),
        input,
        config,
        resume: None,
        working_directory: directory.map(|directory| directory.to_string_lossy().into_owned()),
    }
}

/// Run `request` as the engine does: resume with the handle until the step settles.
fn settle(jobs: &Jobs, mut request: StepRunRequest) -> (StepRunResponse, usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut pendings = 0;
    loop {
        match jobs.run(&request) {
            StepRunResponse::Pending { handle, .. } => {
                pendings += 1;
                request.resume = Some(handle);
            }
            settled => return (settled, pendings),
        }
        assert!(Instant::now() < deadline, "the command never settled");
    }
}

fn abort(key: &str) -> StepAbortRequest {
    StepAbortRequest {
        kind: "shell.exec".into(),
        version: 1,
        run_id: "run".into(),
        task_id: key.into(),
        step_key: None,
        idempotency_key: key.into(),
        handle: Some(json!({ "job": key })),
        reason: Some("stop".into()),
    }
}

#[test]
fn captures_stdout_stderr_and_exit_status_in_the_run_directory() {
    let directory = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(directory.path().join("sub")).expect("sub");
    let jobs = Jobs::default();
    let (response, _) = settle(
        &jobs,
        request(
            "capture",
            json!({ "command": "pwd; printf err >&2; cat", "cwd": "sub" }),
            json!({ "stdin": "in" }),
            Some(directory.path()),
        ),
    );
    let StepRunResponse::Completed { output } = response else {
        panic!("completes: {response:?}");
    };
    let directory = std::fs::canonicalize(directory.path().join("sub")).expect("canonical");
    let stdout = output["stdout"].as_str().expect("stdout");
    let printed = std::fs::canonicalize(stdout.lines().next().expect("pwd")).expect("canonical");
    assert_eq!(printed, directory);
    assert!(stdout.ends_with("in"), "{stdout}");
    assert_eq!(output["stderr"], "err");
    assert_eq!(output["exit_code"], 0);
    assert_eq!(output["success"], true);
}

#[test]
fn failing_exits_fail_with_their_output_and_retryable_codes_are_transient() {
    let directory = tempfile::tempdir().expect("tempdir");
    let jobs = Jobs::default();
    let (response, _) = settle(
        &jobs,
        request(
            "fails",
            json!({ "command": "echo nope; exit 3" }),
            Value::Null,
            Some(directory.path()),
        ),
    );
    let StepRunResponse::Failed {
        class,
        code,
        detail,
        ..
    } = response
    else {
        panic!("fails: {response:?}");
    };
    assert_eq!(
        (class, code.as_str()),
        (FailureClass::Terminal, "exit_status")
    );
    let detail = detail.expect("detail");
    assert_eq!(detail["exit_code"], 3);
    assert_eq!(detail["stdout"], "nope\n");

    let (response, _) = settle(
        &jobs,
        request(
            "flaky",
            json!({ "command": "exit 75", "transient_codes": [75] }),
            Value::Null,
            Some(directory.path()),
        ),
    );
    assert!(matches!(
        response,
        StepRunResponse::Failed {
            class: FailureClass::Transient,
            ..
        }
    ));
}

#[test]
fn a_long_command_answers_pending_and_is_found_again_by_its_key() {
    let directory = tempfile::tempdir().expect("tempdir");
    let jobs = Jobs::default();
    // Until told to finish; or its directory is gone, for a test that failed.
    let command = "echo started >> starts; \
                   while [ -e starts ] && [ ! -e finish ]; do sleep 0.05; done; printf done";
    let long = request(
        "long",
        json!({ "command": command }),
        Value::Null,
        Some(directory.path()),
    );
    // A repeated first call, as after a timed-out call, attaches to the running command.
    assert!(matches!(jobs.run(&long), StepRunResponse::Pending { .. }));
    assert!(matches!(jobs.run(&long), StepRunResponse::Pending { .. }));
    std::fs::write(directory.path().join("finish"), "").expect("finish");
    let (response, _) = settle(&jobs, long);
    let StepRunResponse::Completed { output } = response else {
        panic!("completes: {response:?}");
    };
    assert_eq!(output["stdout"], "done");
    let starts = std::fs::read_to_string(directory.path().join("starts")).expect("starts");
    assert_eq!(starts, "started\n", "one command ran, not three in turn");
}

#[test]
fn an_abort_kills_the_command_and_its_children_and_refuses_to_start_it_again() {
    let directory = tempfile::tempdir().expect("tempdir");
    let marker = directory.path().join("survived");
    let jobs = Jobs::default();
    let command = format!("(sleep 2; touch {}) & sleep 30", marker.display());
    let running = request(
        "aborted",
        json!({ "command": command }),
        Value::Null,
        Some(directory.path()),
    );
    let started = Instant::now();
    assert!(matches!(
        jobs.run(&running),
        StepRunResponse::Pending { .. }
    ));
    jobs.abort(&abort("aborted"));
    assert!(!jobs.is_running("aborted"));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(matches!(
        jobs.run(&running),
        StepRunResponse::Failed { code, .. } if code == "aborted"
    ));
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(
        !marker.exists(),
        "the command's own children were killed too"
    );
}

#[test]
fn an_unknown_handle_is_reported_as_lost() {
    let jobs = Jobs::default();
    let mut lost = request(
        "restarted",
        json!({ "command": "true" }),
        Value::Null,
        Some(Path::new("/")),
    );
    lost.resume = Some(json!({ "job": "restarted" }));
    assert!(matches!(
        jobs.run(&lost),
        StepRunResponse::Failed { code, class: FailureClass::Ambiguous, .. }
            if code == HANDLE_UNKNOWN_CODE
    ));
}

#[test]
fn the_service_describes_runs_and_rejects_unknown_operations() {
    use bcode_plugin_sdk::{decode_endpoint_response, endpoint_request};
    use bcode_workflow_models::contract::step::client::{
        DescribeEndpoint, RunEndpoint, RunRequest,
    };
    let jobs = Jobs::default();
    let described = decode_endpoint_response::<DescribeEndpoint>(
        &jobs.respond(&endpoint_request::<DescribeEndpoint>(&()).expect("describe")),
    )
    .expect("described");
    assert_eq!(described.kinds[0].namespace, "shell");
    assert_eq!(
        described.kinds[0].effect,
        bcode_workflow_models::EffectClass::Unsafe
    );
    let run = endpoint_request::<RunEndpoint>(&RunRequest {
        request: request(
            "service",
            json!({ "command": "printf hi" }),
            Value::Null,
            Some(Path::new("/")),
        ),
    })
    .expect("encode");
    let answer = decode_endpoint_response::<RunEndpoint>(&jobs.respond(&run)).expect("run");
    let StepRunResponse::Completed { output } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(output["stdout"], "hi");
    let mut unknown = run;
    "explode".clone_into(&mut unknown.operation);
    assert_eq!(
        jobs.respond(&unknown).error.expect("unknown").code,
        "unsupported_operation"
    );
}

#[test]
fn resolution_needs_a_command_and_a_directory() {
    let base = Path::new("/work");
    let code = |response: StepRunResponse| match response {
        StepRunResponse::Failed { code, .. } => code,
        other => panic!("fails: {other:?}"),
    };
    let error = resolve(&json!({}), &Value::Null, Some(base)).unwrap_err();
    assert_eq!(code(error), "invalid_config");
    let error = resolve(&json!({ "command": "ls" }), &Value::Null, None).unwrap_err();
    assert_eq!(code(error), "working_directory_required");

    let command = resolve(
        &json!({ "command": "ls", "cwd": "sub", "env": { "A": "1", "B": "1" } }),
        &json!({ "env": { "B": "2" }, "stdin": "hi" }),
        Some(base),
    )
    .expect("resolves");
    assert_eq!(command.cwd, Path::new("/work/sub"));
    assert_eq!(command.env["A"], "1");
    assert_eq!(command.env["B"], "2");
    assert_eq!(command.stdin.as_deref(), Some("hi"));

    let command = resolve(
        &Value::Null,
        &json!({ "command": "ls", "cwd": "/elsewhere" }),
        Some(base),
    )
    .expect("resolves");
    assert_eq!(command.line, "ls");
    assert_eq!(command.cwd, Path::new("/elsewhere"));
}

#[test]
fn output_is_bounded() {
    let captured = std::sync::Mutex::new(Captured::default());
    capture(&b"abcdefgh"[..], 3, &captured);
    let captured = captured.into_inner().expect("captured");
    assert_eq!(captured.bytes, b"abc");
    assert!(captured.truncated);
}
