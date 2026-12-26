//! `shell.exec` through its step contract: run, resume, abort and lost handles.

use std::collections::BTreeMap;
use std::ffi::OsStr;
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

/// Run one phase without private variables.
fn run(jobs: &Jobs, request: &StepRunRequest) -> StepRunResponse {
    jobs.run(request, |_, _| Ok(Vec::new()))
}

/// Run `request` as the engine does: resume with the handle until the step settles.
fn settle(jobs: &Jobs, mut request: StepRunRequest) -> (StepRunResponse, usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut pendings = 0;
    loop {
        match run(jobs, &request) {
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
    assert!(matches!(run(&jobs, &long), StepRunResponse::Pending { .. }));
    assert!(matches!(run(&jobs, &long), StepRunResponse::Pending { .. }));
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
        run(&jobs, &running),
        StepRunResponse::Pending { .. }
    ));
    jobs.abort(&abort("aborted"));
    assert!(!jobs.is_running("aborted"));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(matches!(
        run(&jobs, &running),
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
        run(&jobs, &lost),
        StepRunResponse::Failed { code, class: FailureClass::Ambiguous, .. }
            if code == HANDLE_UNKNOWN_CODE
    ));
}

#[test]
fn a_command_does_not_inherit_private_variables_but_sees_those_the_step_names() {
    let mut process = super::shell("true");
    // Stands in for what the process inherited: tests share the real environment.
    process
        .env("PRIVATE", "inherited")
        .env("NAMED", "inherited")
        .env("PUBLIC", "inherited");
    super::set_environment(
        &mut process,
        &BTreeMap::from([("NAMED".to_owned(), "step".to_owned())]),
        &["PRIVATE".to_owned(), "NAMED".to_owned()],
    );
    let environment: BTreeMap<_, _> = process.get_envs().collect();
    assert_eq!(environment[OsStr::new("PRIVATE")], None);
    assert_eq!(environment[OsStr::new("NAMED")], Some(OsStr::new("step")));
    assert_eq!(
        environment[OsStr::new("PUBLIC")],
        Some(OsStr::new("inherited"))
    );
}

#[cfg(unix)]
#[test]
fn private_variables_are_looked_up_for_the_directory_of_the_command() {
    let directory = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(directory.path().join("sub")).expect("sub");
    // The test runner sets this variable, so the process really inherits it.
    assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
    let start = |key: &str, env: Value| {
        Jobs::default().run(
            &request(
                key,
                json!({
                    "command": "printf %s \"${CARGO_MANIFEST_DIR-unset}\"",
                    "cwd": "sub",
                    "env": env,
                    "inherit_env": ["GH_TOKEN"],
                }),
                Value::Null,
                Some(directory.path()),
            ),
            |cwd, inherited| {
                assert_eq!(inherited, ["GH_TOKEN"]);
                assert_eq!(cwd, directory.path().join("sub"));
                Ok(vec!["CARGO_MANIFEST_DIR".to_owned()])
            },
        )
    };
    for (key, env, expected) in [
        ("private", json!({}), "unset"),
        ("named", json!({ "CARGO_MANIFEST_DIR": "step" }), "step"),
    ] {
        let StepRunResponse::Completed { output } = start(key, env) else {
            panic!("{key} completes");
        };
        assert_eq!(output["stdout"], expected);
    }
}

#[test]
fn a_step_whose_private_variables_are_unknown_fails_without_starting() {
    let directory = tempfile::tempdir().expect("tempdir");
    let jobs = Jobs::default();
    let answer = jobs.run(
        &request(
            "unreadable",
            json!({ "command": "echo ran > marker" }),
            Value::Null,
            Some(directory.path()),
        ),
        |_, _| Err("no".to_owned()),
    );
    assert!(matches!(
        &answer,
        StepRunResponse::Failed { code, class: FailureClass::Terminal, .. }
            if code == "shell_configuration"
    ));
    assert!(!jobs.is_running("unreadable"));
    assert!(!directory.path().join("marker").exists());
}

#[test]
fn the_service_describes_and_runs() {
    let described = super::describe();
    assert_eq!(described.kinds[0].namespace, "shell");
    assert_eq!(
        described.kinds[0].effect,
        bcode_workflow_models::EffectClass::Unsafe
    );
    let answer = run(
        &Jobs::default(),
        &request(
            "service",
            json!({ "command": "printf hi" }),
            Value::Null,
            Some(Path::new("/")),
        ),
    );
    let StepRunResponse::Completed { output } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(output["stdout"], "hi");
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
