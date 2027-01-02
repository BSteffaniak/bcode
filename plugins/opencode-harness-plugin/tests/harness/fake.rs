//! The adapter against a stand-in for `opencode` that speaks its public HTTP API.
use super::support::*;
use bcode_harness_models::{
    HarnessActivity, HarnessCompleteness, HarnessConnectivity, HarnessContext,
    HarnessDeliveryState, HarnessExecutionEvent, HarnessFailure, HarnessFailureSignal,
    HarnessInteractionKind, HarnessModelSelection, HarnessModelsRequestKind,
    HarnessModelsResponseKind, HarnessNativeVerdictKind as Verdict, HarnessObservationKind as Kind,
    HarnessPermissionMode, HarnessRecoveryRequestKind, HarnessRequestKind, HarnessResponseValue,
    HarnessServiceResponseKind as Reply, HarnessSessionSetting, HarnessSubmission,
    HarnessTerminalDisposition as End, HarnessWorkState, ManagedToolOperation, ManagedToolOutcome,
    ManagedToolQueueRequest, ManagedToolQueueResponse, ManagedToolQueueScope,
};
use bcode_opencode_harness_plugin::server::{Launch, Server, base_config};
use bcode_provider_auth_models::managed::AuthReadiness;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One program per test binary, written before any test starts a process: a file that is still
/// open for writing in a forked child cannot be executed.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let server =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opencode_server.py");
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("opencode-fake-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let program = directory.join("opencode");
        std::fs::write(
            &program,
            format!("#!/bin/sh\nexec python3 {server:?} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    })
}

fn new_bcode() -> Bcode {
    Bcode::new(program())
}

#[test]
fn a_turn_shows_reasoning_text_tools_and_usage() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let prompt = "think let me see\nask read notes.txt\nsay All is well";
    let turn = chat.send("one", prompt);
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    let seen = chat.finish();

    assert_eq!(chat.live, "let me seeAll is well");
    assert_eq!(tool_output(&seen), ("ran notes.txt".to_owned(), false));
    assert!(
        seen.iter()
            .any(|kind| matches!(kind, Kind::Text { text, .. } if text == "All is well"))
    );
    assert!(seen.iter().any(|kind| matches!(
        kind,
        Kind::Usage {
            input_tokens: 7,
            output_tokens: 5,
            cache_read_input_tokens: 5,
            cache_creation_input_tokens: 1,
            total_cost_micros: Some(250_000),
            model: Some(model),
            ..
        } if model == "fake/small"
    )));
    assert!(seen.contains(&Kind::Result {
        text: "All is well".into()
    }));
    assert_eq!(
        ends(&seen),
        [("one".into(), End::Completed, Some("All is well".into()))]
    );
    assert!(seen.contains(&Kind::NativeTurnTerminal {
        native_turn_id: turn,
        disposition: End::Completed,
    }));
    let page = chat.page();
    assert_eq!(page.status.activity, HarnessActivity::Idle);
}

#[test]
fn a_repeated_submission_is_sent_once() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let submission = chat.submission("one", "say hello");
    let first = chat.submit(submission.clone()).unwrap();
    assert_eq!(chat.submit(submission.clone()), Ok(first.clone()));
    chat.finish();
    assert_eq!(chat.submit(submission.clone()), Ok(first));
    assert_eq!(bcode.requests("POST", "/prompt").len(), 1);

    let other = HarnessSubmission {
        text: "say bye".into(),
        ..submission
    };
    assert_eq!(chat.submit(other), Err(HarnessFailure::StaleGeneration));
}

#[test]
fn a_prompt_whose_answer_got_lost_is_looked_up_and_not_sent_again() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    bcode.set("LOSE_PROMPT_ANSWER", "");
    chat.send("one", "say hello");
    assert_eq!(ends(&chat.finish()).len(), 1);
    assert_eq!(bcode.requests("POST", "/prompt").len(), 1);

    // This one never got there, but it cannot be known that it will not.
    bcode.set("DROP_PROMPT", "");
    let submission = chat.submission("two", "say again");
    let receipt = chat.submit(submission.clone()).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::Uncertain);
    assert_eq!(chat.submit(submission), Ok(receipt));
    assert_eq!(bcode.requests("POST", "/prompt").len(), 2);
    let page = chat.page();
    assert_eq!(page.status.connectivity, HarnessConnectivity::Disconnected);
}

#[test]
fn a_refused_prompt_is_rejected_and_the_next_one_works() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    bcode.set("REFUSE_PROMPT", "");
    let receipt = chat.submit(chat.submission("one", "say hello")).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::Rejected);
    chat.send("two", "say hello");
    assert_eq!(ends(&chat.finish())[0].0, "two");
}

#[test]
fn only_an_explicit_yes_allows_and_only_once() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "ask shell make\nask shell make");
    let first = chat.asked();
    assert_eq!(first.kind, HarnessInteractionKind::Approval);
    assert_eq!(first.tool_name.as_deref(), Some("shell"));
    assert_eq!(
        first.input_preview.as_deref(),
        Some(r#"{"command":"make"}"#)
    );
    // Nothing goes on, and nothing else is taken, while the question is open.
    assert_eq!(
        chat.submit(chat.submission("two", "say hi")),
        Err(HarnessFailure::Conflict)
    );
    acknowledged(&chat.respond("no", &first, HarnessResponseValue::Cancel));
    acknowledged(&chat.respond("no", &first, HarnessResponseValue::Cancel));
    let second = chat.asked();
    assert_ne!(second.request_id, first.request_id);
    assert_eq!(
        failure(&chat.respond("late", &first, approval(true))),
        HarnessFailure::StaleGeneration
    );
    acknowledged(&chat.respond("yes", &second, approval(true)));
    chat.finish();
    assert_eq!(
        bcode.requests("POST", "/reply"),
        [json!({"decision": "reject"}), json!({"decision": "once"})]
    );
}

#[test]
fn an_answer_whose_outcome_is_unknown_is_not_given_again() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "ask shell make");
    let request = chat.asked();
    bcode.set("LOSE_REPLY", "");
    for _ in 0..2 {
        let reply = chat.respond("yes", &request, approval(true));
        assert_eq!(failure(&reply), HarnessFailure::Uncertain);
    }
    assert_eq!(bcode.requests("POST", "/reply").len(), 1);
}

#[test]
fn a_question_is_asked_field_by_field() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let fields = json!([
        {
            "key": "color", "title": "Color", "description": "Which color?", "type": "string",
            "options": [{"value": "r", "label": "Red"}, {"value": "b", "label": "Blue"}],
        },
        {"key": "name", "title": "Name", "description": "Which name?", "type": "string"},
    ]);
    chat.send("one", &format!("form {fields}"));
    let color = chat.asked();
    assert_eq!(color.kind, HarnessInteractionKind::Question);
    assert_eq!(color.choices[1].label, "Blue");
    let choice = HarnessResponseValue::Answer {
        choice_id: Some(color.choices[1].choice_id.clone()),
        text: "Blue".into(),
    };
    acknowledged(&chat.respond("a", &color, choice));
    let name = chat.asked();
    let text = HarnessResponseValue::Answer {
        choice_id: None,
        text: "sky".into(),
    };
    acknowledged(&chat.respond("b", &name, text));
    let seen = chat.finish();
    assert_eq!(tool_output(&seen).0, r#"{"color": "b", "name": "sky"}"#);

    chat.send("two", &format!("form {fields}"));
    let color = chat.asked();
    acknowledged(&chat.respond("c", &color, HarnessResponseValue::Cancel));
    assert!(tool_output(&chat.finish()).1);

    // Numbers cannot be asked as they are meant.
    chat.send("three", r#"form [{"key": "n", "type": "number"}]"#);
    let seen = chat.finish();
    assert!(tool_output(&seen).1);
    assert_eq!(diagnostics(&seen), ["opencode_question_unsupported"]);
}

#[test]
fn a_steered_prompt_joins_the_named_turn() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let turn = chat.send("one", "say first\nawait-steer\nsay last");
    let refused = chat.submit(chat.steer("other", "another-turn")).unwrap();
    assert_eq!(refused.state, HarnessDeliveryState::Rejected);
    let taken = chat.submit(chat.steer("two", &turn)).unwrap();
    assert_eq!(taken.state, HarnessDeliveryState::NativeAccepted);
    assert_eq!(chat.submit(chat.steer("two", &turn)), Ok(taken));
    let seen = chat.finish();
    assert!(seen.iter().any(|kind| matches!(
        kind,
        Kind::SubmissionConsumed { submission_id, .. } if submission_id == "two"
    )));
    let ended: Vec<String> = ends(&seen).into_iter().map(|(id, ..)| id).collect();
    assert_eq!(ended, ["one", "two"]);
    assert_eq!(bcode.requests("POST", "/prompt").len(), 2);

    // The turn is over.
    let late = chat.submit(chat.steer("three", &turn)).unwrap();
    assert_eq!(late.state, HarnessDeliveryState::Rejected);
}

#[test]
fn an_interrupt_ends_the_turn_and_its_open_question() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "write half a sen\nask shell make");
    chat.asked();
    chat.interrupt("stop", Some("one"));
    chat.interrupt("stop", Some("one"));
    let seen = chat.finish();
    assert!(seen.iter().any(is_withdrawn));
    assert!(tool_output(&seen).1);
    assert_eq!(ends(&seen)[0].1, End::Interrupted);
    assert!(!seen.iter().any(|kind| matches!(kind, Kind::Result { .. })));
    assert_eq!(bcode.requests("POST", "/interrupt").len(), 1);

    // The next turn is not the one that was meant.
    chat.send("two", "await-steer");
    chat.interrupt("late", Some("one"));
    assert_eq!(bcode.requests("POST", "/interrupt").len(), 1);
    chat.interrupt("stop-two", None);
    assert_eq!(ends(&chat.finish())[0].1, End::Interrupted);
}

#[test]
fn an_interrupted_turn_leaves_no_prompt_behind() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let turn = chat.send("one", "ask shell make");
    chat.asked();
    chat.submit(chat.steer("two", &turn)).unwrap();
    chat.interrupt("stop", None);
    let seen = chat.finish();
    assert_eq!(diagnostics(&seen), ["opencode_undelivered_withdrawn"]);
    let ended: Vec<End> = ends(&seen).into_iter().map(|(_, end, _)| end).collect();
    assert_eq!(ended, [End::Interrupted, End::Interrupted]);
    chat.send("three", "say next");
    assert_eq!(
        chat.finish()
            .iter()
            .filter(|kind| matches!(kind, Kind::Text { .. }))
            .count(),
        1
    );
}

#[test]
fn a_failed_turn_names_the_kind_of_failure_and_no_native_text() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "fail provider.auth");
    let seen = chat.finish();
    assert_eq!(diagnostics(&seen), ["native_unauthorized"]);
    assert_eq!(ends(&seen)[0].1, End::Failed);
    assert!(!format!("{seen:?}").contains("sk-secret"));
}

#[test]
fn a_usage_limit_that_resets_is_told_before_the_turn_ends() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "fail provider.go-limit");
    let seen = chat.finish();
    let limit = seen
        .iter()
        .position(|kind| bcode_harness_models::HarnessUsageLimit::from_observation(kind).is_some());
    let end = seen
        .iter()
        .position(|kind| matches!(kind, Kind::NativeTurnTerminal { .. }));
    assert!(limit.is_some() && limit < end, "{seen:?}");
    assert_eq!(ends(&seen)[0].1, End::Failed);

    chat.send("two", "fail provider.budget-limit");
    let seen = chat.finish();
    assert_eq!(
        diagnostics(&seen),
        [bcode_harness_models::HARNESS_USAGE_LIMIT_DIAGNOSTIC]
    );
    assert!(
        !seen
            .iter()
            .any(|kind| bcode_harness_models::HarnessUsageLimit::from_observation(kind).is_some())
    );
}

#[test]
fn a_crash_leaves_the_end_open_and_a_new_process_sends_nothing_twice() {
    let mut bcode = new_bcode();
    let mut chat = bcode.start();
    let submission = chat.submission("one", "write half a sen\ndie");
    chat.submit(submission.clone()).unwrap();
    let mut seen = Vec::new();
    let last = loop {
        let page = chat.page();
        seen.extend(page.observations.into_iter().map(|seen| seen.kind));
        if page.completeness == HarnessCompleteness::Gap {
            break page.status;
        }
    };
    assert_eq!(last.connectivity, HarnessConnectivity::Disconnected);
    assert_eq!(last.activity, HarnessActivity::Unknown);
    assert!(
        seen.iter()
            .any(|kind| matches!(kind, Kind::Text { text, .. } if text == "half a sen"))
    );
    assert_eq!(ends(&seen), []);
    assert!(
        !seen
            .iter()
            .any(|kind| matches!(kind, Kind::NativeTurnTerminal { .. }))
    );
    assert_eq!(
        chat.submit(chat.submission("two", "say hi")),
        Err(HarnessFailure::Unavailable)
    );
    let binding = chat.binding.clone();

    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    assert_eq!(chat.binding.native_session_id, binding.native_session_id);
    let again = HarnessSubmission {
        generation: 2,
        ..submission
    };
    let receipt = chat.submit(again).unwrap();
    assert_eq!(receipt.state, HarnessDeliveryState::Uncertain);
    assert_eq!(bcode.requests("POST", "/prompt").len(), 1);
    chat.send("three", "say hello again");
    assert_eq!(ends(&chat.finish())[0].1, End::Completed);
}

#[test]
fn a_prompt_that_a_crash_left_waiting_is_withdrawn() {
    let mut bcode = new_bcode();
    let chat = bcode.start();
    bcode.set("NEVER_START", "");
    chat.send("one", "say too late");
    let binding = chat.binding.clone();
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    chat.send("two", "say hello");
    let seen = chat.finish();
    assert_eq!(diagnostics(&seen), ["opencode_undelivered_withdrawn"]);
    assert!(!format!("{seen:?}").contains("too late"));
}

#[test]
fn a_session_whose_events_end_is_lost() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "end-events\nhold");
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(ends(&seen), []);
    let page = chat.page();
    assert_eq!(page.status.connectivity, HarnessConnectivity::Disconnected);
}

#[test]
fn a_lost_page_is_given_again() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "say hello");
    let before = chat.after.clone();
    let first = chat.page();
    chat.after = before;
    let again = chat.page();
    assert_eq!(again.observations, first.observations);
    assert_eq!(again.next_after, first.next_after);
}

#[test]
fn subagents_are_shown_and_ask_under_their_own_name() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "subagent ask shell make\nsay done");
    let request = chat.asked();
    assert!(request.prompt.contains("explore: Look"), "{request:?}");
    acknowledged(&chat.respond("yes", &request, approval(true)));
    let seen = chat.finish();
    let done = |kind: &Kind| {
        matches!(
            kind,
            Kind::Execution {
                event: HarnessExecutionEvent::BackgroundWork {
                    state: HarnessWorkState::Completed,
                    origin: Some(_),
                    ..
                }
            }
        )
    };
    assert!(seen.iter().any(done));
    assert_eq!(ends(&seen)[0].2.as_deref(), Some("done"));

    chat.send("two", "subagent ask shell make\nhold");
    chat.asked();
    chat.interrupt("stop", None);
    let seen = chat.finish();
    assert!(seen.iter().any(is_withdrawn));
    assert_eq!(ends(&seen)[0].1, End::Interrupted);

    // One that outlives the turn that called it.
    chat.send("three", "background ask shell make");
    chat.asked();
    chat.interrupt("stop-background", None);
    let seen = chat.until(continuation(HarnessWorkState::Interrupted));
    assert!(seen.iter().any(is_withdrawn));
}

#[test]
fn a_prompt_waits_for_the_turn_that_opencode_started_itself() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "say first\nlater ask shell make");
    let mut seen = chat.until(continuation(HarnessWorkState::Running));
    if !seen
        .iter()
        .any(|kind| matches!(kind, Kind::Interaction { .. }))
    {
        seen.extend(chat.until(|kind| matches!(kind, Kind::Interaction { .. })));
    }
    let request = seen
        .into_iter()
        .find_map(|kind| match kind {
            Kind::Interaction { interaction } => Some(interaction),
            _ => None,
        })
        .unwrap();
    let turn = chat.send("two", "say second");
    acknowledged(&chat.respond("yes", &request, approval(true)));
    let seen = chat.finish();
    assert!(seen.iter().any(continuation(HarnessWorkState::Completed)));
    assert_eq!(
        ends(&seen),
        [("two".into(), End::Completed, Some("second".into()))]
    );
    assert!(seen.contains(&Kind::NativeTurnTerminal {
        native_turn_id: turn,
        disposition: End::Completed,
    }));
}

#[test]
fn model_and_permission_mode_change_for_the_next_call() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let model = |id: &str| HarnessSessionSetting::Model {
        model_id: id.into(),
    };
    acknowledged(&chat.configure("m1", model("fake/big")));
    acknowledged(&chat.configure("m1", model("fake/big")));
    assert_eq!(bcode.requests("POST", "/model").len(), 1);
    let unknown = chat.configure("m2", model("fake/none"));
    assert_eq!(failure(&unknown), HarnessFailure::Policy);
    chat.send("one", "say hi");
    assert!(
        chat.finish().iter().any(
            |kind| matches!(kind, Kind::Usage { model: Some(model), .. } if model == "fake/big")
        )
    );

    let mode = |mode| HarnessSessionSetting::PermissionMode { mode };
    let asks = |seen: &[Kind]| {
        seen.iter()
            .any(|kind| matches!(kind, Kind::Interaction { .. }))
    };
    let decisions = || {
        let replies = bcode.requests("POST", "/reply");
        let decisions = replies.iter().map(|reply| reply["decision"].to_string());
        decisions.collect::<Vec<_>>().join(" ")
    };
    // Every subagent follows the mode, whenever it was started.
    acknowledged(&chat.configure("p1", mode(HarnessPermissionMode::AcceptEdits)));
    chat.send("edits", "ask edit a.txt\nsubagent ask edit b.txt");
    assert!(!asks(&chat.finish()));
    assert_eq!(decisions(), r#""once" "once""#);
    // The rules of this subagent want a question for these files.
    chat.send("lock", "subagent ask edit a.lock\nsubagent ask edit b.txt");
    let request = chat.asked();
    assert_eq!(request.tool_name.as_deref(), Some("edit"));
    acknowledged(&chat.configure("p2", mode(HarnessPermissionMode::Plan)));
    let agents = bcode.requests("POST", "/agent");
    assert_eq!(agents.last(), Some(&json!({"agent": "plan"})));
    // What is asked, and what the subagent asks afterwards, is not allowed any more.
    let seen = chat.finish();
    assert!(seen.iter().any(is_withdrawn));
    assert!(!asks(&seen));
    assert_eq!(decisions(), r#""once" "once" "reject" "reject""#);

    acknowledged(&chat.configure("p3", mode(HarnessPermissionMode::Default)));
    let agents = bcode.requests("POST", "/agent");
    assert_eq!(agents.last(), Some(&json!({"agent": "build"})));
    chat.send("default", "ask edit a.txt");
    chat.asked();
}

#[test]
fn nothing_is_left_running_when_the_server_ends() {
    // OpenCode's own service would go on with it.
    for script in ["hold", "subagent hold", "background hold\nhold"] {
        let bcode = new_bcode();
        let mut chat = bcode.start();
        chat.send("one", &format!("write started\n{script}"));
        if script == "hold" {
            while !chat.live.contains("started") {
                chat.page();
            }
        } else {
            chat.until(|kind| matches!(kind, Kind::Subagent { .. }));
        }
        assert!(bcode.has_claim());
        chat.close();
        assert!(!bcode.has_claim(), "{script}");
        wait_until("the server ends", || !bcode.server_runs());
    }
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "subagent hold");
    chat.until(|kind| matches!(kind, Kind::Subagent { .. }));
    bcode.harness.release();
    assert!(!bcode.has_claim());
    assert!(!bcode.server_runs());
}

#[test]
fn what_a_crash_left_running_is_ended_on_resume() {
    let mut bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "subagent die");
    chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert!(bcode.has_claim());
    let binding = chat.binding.clone();
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    assert!(!bcode.has_claim());
    // The subagent and the conversation itself.
    assert_eq!(bcode.requests("POST", "/synthetic").len(), 2);
    bcode.set("JOBS", r#"[{"kind": "subagent"}, {"kind": "shell"}]"#);
    chat.send("two", "say hello\nsubagent die");
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(diagnostics(&seen), [""; 0]);

    // This time OpenCode's own service was faster.
    let mut sessions = bcode.json("sessions.json");
    let own = &mut sessions[&binding.native_session_id];
    let notice = json!({
        "id": "msg_notice", "type": "synthetic", "metadata": {"notice": "restart"},
        "time": {"created": own["time"]["busy"]},
    });
    own["messages"].as_array_mut().unwrap().push(notice);
    bcode.set("sessions.json", &sessions.to_string());
    let mut binding = binding;
    binding.generation = 2;
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    chat.send("three", "say hello");
    assert_eq!(diagnostics(&chat.finish()), ["opencode_taken_over"]);
    assert_eq!(bcode.requests("POST", "/synthetic").len(), 2);

    // OpenCode keeps its list of background subagents.
    binding.generation = 3;
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    chat.send("four", "say hello");
    let seen = chat.finish();
    assert!(diagnostics(&seen).contains(&"opencode_subagent_unfinished"));

    // The user's own OpenCode does not see Bcode's own database.
    let own = bcode.data("bcode/opencode");
    std::fs::create_dir_all(&own).unwrap();
    for file in ["sessions.json", "JOBS"] {
        std::fs::copy(bcode.data(file), own.join(file)).unwrap();
    }
    binding.generation = 4;
    bcode.switch_on("own_database");
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    chat.send("five", "say hello");
    assert_eq!(diagnostics(&chat.finish()), [""; 0]);
}

#[test]
fn a_turn_is_not_woken_where_the_user_allows_a_model() {
    let mut bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "die");
    chat.until(|kind| matches!(kind, Kind::Status { .. }));
    let binding = chat.binding.clone();
    bcode.set("ENABLED_PROVIDERS", "");
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    chat.send("two", "say hello");
    assert_eq!(diagnostics(&chat.finish()), ["opencode_not_released"]);
    assert!(bcode.requests("POST", "/synthetic").is_empty());
}

#[test]
fn a_turn_that_opencode_finished_by_itself_is_told_once() {
    let mut bcode = new_bcode();
    let mut chat = bcode.start();
    chat.send("one", "subagent say hello");
    chat.finish();
    let mut binding = chat.binding.clone();
    let sessions = bcode.json("sessions.json");
    let child = sessions.as_object().unwrap().keys();
    let child = child.clone().find(|id| **id != binding.native_session_id);
    for session in [binding.native_session_id.clone(), child.unwrap().clone()] {
        bcode.restart();
        // The service goes on with it, and finishes.
        let mut sessions = bcode.json("sessions.json");
        let own = &mut sessions[&session];
        let at = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64
            + 60_000 * binding.generation;
        let notice = json!({
            "id": "msg_notice", "type": "synthetic", "metadata": {"notice": "restart"},
            "time": {"created": at},
        });
        own["messages"].as_array_mut().unwrap().push(notice);
        own["time"] = json!({"busy": at + 1, "idle": at + 2});
        bcode.set("sessions.json", &sessions.to_string());

        for expected in [&["opencode_finished_elsewhere"][..], &[]] {
            let mut chat = bcode.open(bcode.resume_request(&binding));
            binding = chat.binding.clone();
            // Later than the notice, as a real prompt is.
            let mut seen = Vec::new();
            chat.send(&format!("next-{}", binding.generation), "say hello");
            seen.extend(chat.finish());
            assert_eq!(diagnostics(&seen), expected);
            let mut sessions = bcode.json("sessions.json");
            let root = &mut sessions[&binding.native_session_id]["messages"];
            let last = root.as_array_mut().unwrap().last_mut().unwrap();
            last["time"]["created"] = json!(at + 3);
            bcode.restart();
            bcode.set("sessions.json", &sessions.to_string());
        }
    }
}

#[test]
fn a_conversation_of_the_other_database_says_which_setting_it_needs() {
    let mut bcode = new_bcode();
    let binding = bcode.start().binding.clone();
    bcode.switch_on("own_database");
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&binding));
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(diagnostics(&seen), ["opencode_conversation_missing"]);
    assert!(format!("{seen:?}").contains("remove `own_database = true`"));
    let refused = chat.submit(chat.submission("one", "say hello"));
    assert_eq!(refused, Err(HarnessFailure::Unavailable));
}

#[test]
fn the_session_names_what_lifts_bcodes_questions() {
    let bcode = new_bcode();
    let policy = |action: &str, resource: &str, effect: &str| json!({"action": action, "resource": resource, "effect": effect});
    let policies = json!([
        policy("experimental.tool.auto", "shell:git *", "allow"),
        policy("experimental.tool.auto", "edit:*", "deny"),
        policy("provider.use", "*", "allow"),
    ]);
    bcode.set("POLICIES", &policies.to_string());
    let mut chat = bcode.start();
    chat.send("one", "say hello");
    let seen = chat.finish();
    assert_eq!(diagnostics(&seen), ["opencode_questions_lifted"]);
    let told = format!("{seen:?}");
    assert!(
        told.contains("experimental.tool.auto shell:git *"),
        "{told}"
    );
    assert!(!told.contains("edit:*") && !told.contains("provider.use"));
}

#[test]
fn nothing_runs_without_the_plugin_that_makes_every_command_ask() {
    let mut bcode = new_bcode();
    let mut chat = bcode.start();
    let binding = chat.binding.clone();
    chat.send("one", "say hello");
    chat.finish();
    let sent = bcode.requests("POST", "/prompt").len();
    assert!(sent > 0);

    // It stops in a session that is open.
    bcode.set("NO_PLUGINS", "");
    let second = chat.submission("two", "say hello");
    let refused = chat.submit(second.clone());
    assert_eq!(refused, Err(HarnessFailure::Unavailable));
    std::fs::remove_file(bcode.data("NO_PLUGINS")).unwrap();
    assert!(chat.submit(second).is_ok(), "nothing was sent before");
    assert_eq!(diagnostics(&chat.finish()), ["opencode_shell_unasked"]);
    let sent = bcode.requests("POST", "/prompt").len();

    bcode.set("NO_PLUGINS", "");
    bcode.restart();
    let resumed = bcode.resume_request(&binding);
    for open in [bcode.open_request(1), resumed] {
        let mut chat = bcode.open(open);
        let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
        assert_eq!(diagnostics(&seen), ["opencode_shell_unasked"]);
        assert!(format!("{seen:?}").contains("plugin.use"));
        wait_until("the server ends", || !bcode.server_runs());
        let refused = chat.submit(chat.submission("three", "say hello"));
        assert_eq!(refused, Err(HarnessFailure::Unavailable));
        bcode.restart();
    }
    assert_eq!(bcode.requests("POST", "/prompt").len(), sent);
}

#[test]
fn an_accepted_edit_still_has_to_pass_bcodes_rules() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    chat.rules = vec![("secret", Verdict::Deny), ("odd", Verdict::Ask)];
    let accept = HarnessSessionSetting::PermissionMode {
        mode: HarnessPermissionMode::AcceptEdits,
    };
    acknowledged(&chat.configure("accept", accept.clone()));
    chat.send("one", "ask edit secret/key");
    assert_eq!(tool_output(&chat.finish()), ("rule".to_owned(), true));
    chat.send("two", "ask edit odd");
    let request = chat.asked();
    acknowledged(&chat.respond("no", &request, approval(false)));
    chat.finish();
    chat.send("three", "ask edit a.txt");
    assert!(!tool_output(&chat.finish()).1);

    // The mode changes before the rules have answered: the user decides.
    chat.send("four", "ask edit b.txt");
    while chat.page().native_calls.is_empty() {}
    let default = HarnessSessionSetting::PermissionMode {
        mode: HarnessPermissionMode::Default,
    };
    acknowledged(&chat.configure("default", default));
    let request = chat.asked();
    acknowledged(&chat.respond("yes", &request, approval(true)));
    assert!(!tool_output(&chat.finish()).1);
}

#[test]
fn a_steered_prompt_that_came_too_late_gets_its_own_turn_and_end() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    let turn = chat.send("one", "say first\nend-before-steer");
    chat.submit(chat.steer("two", &turn)).unwrap();
    let mut seen = chat.finish();
    let second = |kind: &Kind| matches!(kind, Kind::NativeTurnTerminal { native_turn_id, .. } if *native_turn_id != turn);
    if !seen.iter().any(second) {
        assert_eq!(ends(&seen).len(), 1, "the second one has no end yet");
        seen.extend(chat.until(second));
    }
    assert_eq!(
        ends(&seen),
        [
            ("one".into(), End::Completed, Some("first".into())),
            ("two".into(), End::Completed, Some("steered".into())),
        ]
    );
}

#[test]
fn everything_that_is_asked_of_a_new_server_shares_one_deadline() {
    let bcode = new_bcode();
    let data = bcode.data("");
    for (setting, value) in [
        ("HANG", "/api/info"),
        ("HANG", "/api/agent"),
        ("SILENT", ""),
    ] {
        bcode.set(setting, value);
        let limit = Duration::from_secs(3);
        let start = Instant::now();
        let launch = Launch {
            executable: program().into(),
            data_directory: data.components().collect(),
            working_directory: bcode.directory.path().into(),
            timeout: Duration::from_secs(60),
            deadline: Some(start + limit),
            own_database: false,
            project_config: false,
            state_root: Some(bcode.directory.path().join("state")),
        };
        let result = Server::start(&launch, &base_config(&launch, &[]))
            .and_then(|server| server.agents(bcode.directory.path().to_str().unwrap()));
        assert!(result.is_err());
        assert!(
            start.elapsed() < limit * 2,
            "{value}: {:?}",
            start.elapsed()
        );
    }
}

#[test]
fn a_project_configuration_and_a_database_are_chosen_in_the_settings() {
    let mut bcode = new_bcode();
    std::fs::write(bcode.directory.path().join("AGENTS.md"), "Be kind").unwrap();
    let environment = |bcode: &mut Bcode| {
        bcode.start().close();
        bcode.restart();
        let environment = bcode.json("environment.json");
        environment["OPENCODE_CONFIG_PROJECT_DISABLE"].clone()
    };
    assert_eq!(environment(&mut bcode), "1");
    let config = bcode.json("environment.json")["OPENCODE_CONFIG_CONTENT"].clone();
    assert!(config.as_str().unwrap().contains("AGENTS.md"));

    bcode.switch_on("project_config");
    assert_eq!(environment(&mut bcode), Value::Null);
    // Away from the user's data, with the accounts in it.
    bcode.switch_on("own_database");
    assert!(!bcode.data("bcode").exists());
    bcode.start();
    assert!(bcode.data("bcode/opencode/environment.json").exists());
}

#[test]
fn a_missing_old_or_changed_program_is_refused_before_anything_starts() {
    let mut bcode = new_bcode();
    let open = |bcode: &Bcode| {
        failure(&bcode.call(HarnessRequestKind::Open {
            request: bcode.open_request(1),
        }))
    };
    for (version, expected) in [
        ("2.6.6", HarnessFailure::Unsupported),
        ("1.19.0", HarnessFailure::Unsupported),
        ("3.0.0", HarnessFailure::Unsupported),
        ("unknown", HarnessFailure::InvalidRequest),
    ] {
        bcode.set("VERSION", version);
        assert_eq!(failure(&bcode.call(HarnessRequestKind::Inspect)), expected);
        assert_eq!(open(&bcode), expected, "{version}");
        assert!(!bcode.data("server.pid").exists());
    }
    bcode.set("VERSION", "2.7.1");
    let Reply::Inspection { response } = bcode.call(HarnessRequestKind::Inspect) else {
        panic!("not inspected");
    };
    assert_eq!(response.native_version, "2.7.1");

    // Another server than the one that was started never gets a session.
    bcode.set("SERVER_VERSION", "2.7.2");
    assert_eq!(open(&bcode), HarnessFailure::InvalidRequest);
    assert!(bcode.requests("POST", "/api/session").is_empty());

    bcode.instance.executable = "/nonexistent/opencode".into();
    assert_eq!(open(&bcode), HarnessFailure::Unavailable);
}

#[test]
fn the_server_is_private_and_ends_with_the_conversation() {
    let bcode = new_bcode();
    let mut request = bcode.open_request(1);
    request.bridged_tools = vec![question_tool()];
    let chat = bcode.open(request.clone());
    let environment = bcode.json("environment.json");
    assert!(environment["OPENCODE_PASSWORD"].as_str().unwrap().len() >= 32);
    // What OpenCode hands on to its commands must not open Bcode's tools.
    let config = environment["OPENCODE_CONFIG_CONTENT"].as_str().unwrap();
    assert!(!config.contains("Bearer"), "{config}");
    assert!(environment.get("CARGO_MANIFEST_DIR").is_none());

    // The same request again is the same conversation.
    assert_eq!(bcode.open(request).binding, chat.binding);
    assert_eq!(bcode.requests("POST", "/api/session").len(), 1);

    assert!(bcode.server_runs());
    let release = HarnessRecoveryRequestKind::ReleaseTransport {
        request: chat.control("close", None),
    };
    assert!(
        bcode
            .recovery("release_transport", release.clone())
            .is_err()
    );
    chat.close();
    chat.close();
    bcode.recovery("release_transport", release).unwrap();
    assert!(!bcode.server_runs());

    let resume = HarnessRecoveryRequestKind::PrepareResume {
        request: bcode.resume_request(&chat.binding),
    };
    bcode.recovery("prepare_resume", resume).unwrap();
}

#[test]
fn a_release_ends_every_server() {
    let bcode = new_bcode();
    let _chat = bcode.start();
    assert!(bcode.server_runs());
    bcode.harness.release();
    assert!(!bcode.server_runs());
}

#[test]
fn instructions_are_set_again_on_resume() {
    let mut bcode = new_bcode();
    let mut request = bcode.open_request(1);
    request.context = Some(HarnessContext {
        text: "Be kind".into(),
    });
    let binding = bcode.open(request).binding;
    let saved = |bcode: &Bcode| bcode.json("sessions.json")[&binding.native_session_id].clone();
    assert_eq!(saved(&bcode)["instructions"], json!({"bcode": "Be kind"}));

    bcode.restart();
    bcode.open(bcode.resume_request(&binding));
    assert_eq!(saved(&bcode)["instructions"], json!({}));
    assert_eq!(bcode.requests("POST", "/api/session").len(), 1);

    // A conversation that OpenCode does not have is not made anew.
    let mut unknown = binding.clone();
    unknown.generation = 2;
    unknown.native_session_id = "ses_unknown".into();
    bcode.restart();
    let mut chat = bcode.open(bcode.resume_request(&unknown));
    let seen = chat.until(|kind| matches!(kind, Kind::Status { .. }));
    assert_eq!(diagnostics(&seen), ["opencode_conversation_missing"]);
    assert!(bcode.json("sessions.json").get("ses_unknown").is_none());
    wait_until("the server of a failed start ends", || !bcode.server_runs());
}

#[test]
fn models_and_sign_in_are_what_opencode_has() {
    let bcode = new_bcode();
    let HarnessModelsResponseKind::Models { models, .. } =
        bcode.models(HarnessModelsRequestKind::DiscoverModels { also: None })
    else {
        panic!("no models");
    };
    let ids: Vec<_> = models.iter().map(|model| model.model_id.as_str()).collect();
    assert_eq!(ids, ["fake/small", "fake/big"]);

    let select = |model: &str, generation: u64| HarnessModelsRequestKind::OpenSelected {
        open: Box::new(bcode.open_request(generation)),
        selection: HarnessModelSelection {
            model_id: model.into(),
        },
    };
    let refused = bcode.models(select("fake/none", 1));
    assert!(matches!(
        refused,
        HarnessModelsResponseKind::Failure {
            response: HarnessFailure::Policy
        }
    ));
    assert!(bcode.requests("POST", "/api/session").is_empty());
    let HarnessModelsResponseKind::Selected { evidence, .. } =
        bcode.models(select("fake/big#high", 2))
    else {
        panic!("not selected");
    };
    assert_eq!(
        evidence.effective_model_id.as_deref(),
        Some("fake/big#high")
    );

    let status = |bcode: &Bcode| match bcode.call(HarnessRequestKind::AuthStatus { verify: false })
    {
        Reply::AuthStatus { response, .. } => response.readiness,
        other => panic!("no status: {other:?}"),
    };
    assert_eq!(status(&bcode), AuthReadiness::Ready);
    let signed_out = new_bcode();
    signed_out.set("NO_MODELS", "");
    assert_eq!(status(&signed_out), AuthReadiness::LoginRequired);
}

#[test]
fn every_call_of_bcodes_tools_gets_an_answer() {
    let bcode = new_bcode();
    let mut request = bcode.open_request(1);
    request.bridged_tools = vec![question_tool()];
    let mut chat = bcode.open(request);
    let tools = bcode.json("tools.json");
    assert_eq!(tools["result"]["tools"][0]["name"], "question");

    // Nobody serves the tools.
    chat.send("one", "mcp question {}");
    assert!(tool_output(&chat.finish()).1);

    let scope = ManagedToolQueueScope {
        session_id: "conversation".into(),
        generation: 1,
        bridge_id: "bridge".into(),
    };
    let bound = bcode.harness.tool_queue(ManagedToolQueueRequest::Bind {
        scope: scope.clone(),
    });
    assert_eq!(bound, ManagedToolQueueResponse::Bound);
    chat.send("two", "mcp question {}");
    next_tool_request(&bcode, &scope, prepared);
    next_tool_request(&bcode, &scope, |_| {
        Some(ManagedToolOutcome::Recorded {
            result: json!({"model_output": "blue", "is_error": false}),
        })
    });
    assert_eq!(tool_output(&chat.finish()), ("blue".to_owned(), false));

    // The turn ends while the user is asked: the question goes away.
    chat.send("three", "mcp question {}");
    next_tool_request(&bcode, &scope, prepared);
    let asked = next_tool_request(&bcode, &scope, |_| None);
    let ManagedToolOperation::Invoke { invocation_id, .. } = asked else {
        panic!("not invoked: {asked:?}");
    };
    chat.interrupt("stop", None);
    let cancelled = next_tool_request(&bcode, &scope, |_| {
        Some(ManagedToolOutcome::CancelRequested)
    });
    assert_eq!(cancelled, ManagedToolOperation::Cancel { invocation_id });
    assert!(tool_output(&chat.finish()).1);
}

#[test]
fn plan_mode_denial_emits_structured_refusal_signal() {
    let bcode = new_bcode();
    let mut chat = bcode.start();
    // An ordinary asked permission carries its native tool call ID in `native_correlations`
    // so host policy denials correlate to that exact invocation without suppressing later ones.
    chat.send("ask-one", "ask edit a.txt");
    let mut approval_correlations = None;
    let mut asked_tool_id = None;
    let mut asked_request = None;
    while asked_request.is_none() {
        for obs in chat.page().observations {
            match &obs.kind {
                Kind::Tool {
                    native_tool_id,
                    name,
                    ..
                } if name == "edit" => asked_tool_id = Some(native_tool_id.clone()),
                Kind::Interaction { interaction }
                    if interaction.kind == HarnessInteractionKind::Approval =>
                {
                    approval_correlations = Some(obs.native_correlations.clone());
                    asked_request = Some(interaction.clone());
                }
                _ => {}
            }
        }
    }
    let asked_tool_id = asked_tool_id.expect("asked edit tool observation");
    assert_eq!(approval_correlations, Some(vec![asked_tool_id]));
    let asked_request = asked_request.expect("approval interaction");
    acknowledged(&chat.respond("reject-one", &asked_request, approval(false)));
    let _ = chat.finish();

    acknowledged(&chat.configure(
        "plan",
        HarnessSessionSetting::PermissionMode {
            mode: HarnessPermissionMode::Plan,
        },
    ));
    chat.send("one", "ask edit a.txt");
    let seen = chat.finish();

    let tool_id = seen.iter().find_map(|kind| match kind {
        Kind::Tool {
            native_tool_id,
            name,
            ..
        } if name == "edit" => Some(native_tool_id.clone()),
        _ => None,
    });
    let tool_id = tool_id.expect("edit tool observation");
    assert!(
        seen.iter().any(|kind| {
            HarnessFailureSignal::from_observation(kind)
                == Some(HarnessFailureSignal::ToolPermissionRefused {
                    native_tool_id: tool_id.clone(),
                })
        }),
        "Plan-mode denial must emit ToolPermissionRefused for {tool_id}; got {seen:?}"
    );
}
