//! What a native agent asks waits beside what Bcode's own tools ask, and is answered there.
use super::*;
use crate::interaction_application::InteractionApplicationHandle;
use bcode_session_models::{SessionActivityState, ToolExchangeResolution};
use std::sync::{LazyLock, Mutex as StdMutex};

/// Sessions whose native agent asks [`asked`] on its first page, with the answers it got.
static ANSWERS: LazyLock<StdMutex<BTreeMap<String, Vec<HarnessResponse>>>> =
    LazyLock::new(StdMutex::default);

/// Serve an observation or an answer for a session of these tests; `None` for any other.
pub(super) fn serve(request: &HarnessRequest) -> Option<HarnessServiceResponseKind> {
    let mut answers = ANSWERS.lock().unwrap();
    match &request.kind {
        HarnessRequestKind::Observe { request } => {
            let session = request.target.session_id();
            answers.contains_key(session).then(|| {
                let observations = if request.after.is_some() {
                    Vec::new()
                } else {
                    asked(session, request.target.generation())
                };
                HarnessServiceResponseKind::Observations {
                    response: HarnessObservationPage {
                        // The adapter gives a long input whole beside its shortened preview.
                        approval_inputs: observations
                            .iter()
                            .filter(|item| item.observation_id == "erase")
                            .map(|_| HarnessApprovalInput {
                                request_id: "erase".into(),
                                input_json: r#"{"command": "rm -r out"}"#.into(),
                            })
                            .collect(),
                        observations,
                        next_after: Some("asked".into()),
                        ..native_observation::approval_page(session, request.target.generation())
                    },
                }
            })
        }
        HarnessRequestKind::Respond { response, .. } => {
            answers
                .get_mut(&response.session_id)?
                .push(response.clone());
            None
        }
        _ => None,
    }
}

fn asked(session: &str, generation: u64) -> Vec<HarnessObservation> {
    let ask = |request_id: &str, kind, prompt: &str, command: Option<&str>| {
        let mut observation = native_observation::approval_page(session, generation)
            .observations
            .remove(0);
        observation.observation_id = request_id.into();
        observation.kind = HarnessObservationKind::Interaction {
            interaction: HarnessInteraction {
                request_id: request_id.into(),
                session_id: session.into(),
                generation,
                kind,
                prompt: prompt.into(),
                scope: String::new(),
                choices: if kind == HarnessInteractionKind::Question {
                    vec![HarnessChoice {
                        choice_id: "a".into(),
                        label: "The first".into(),
                        description: None,
                    }]
                } else {
                    Vec::new()
                },
                tool_name: command.map(|_| "Bash".into()),
                input_preview: command.map(Into::into),
            },
        };
        observation
    };
    vec![
        ask(
            "run",
            HarnessInteractionKind::Approval,
            "Run it?",
            Some("{\n  \"command\": \"make deploy\"\n}"),
        ),
        ask(
            "erase",
            HarnessInteractionKind::Approval,
            "Erase it?",
            Some("{\n  \"command\": \"rm"),
        ),
        ask(
            "which",
            HarnessInteractionKind::Question,
            "Which one?",
            None,
        ),
    ]
}

/// A native session whose agent asked, and a client that sits in another directory.
async fn asking() -> (tempfile::TempDir, Arc<ServerState>, SessionId, ClientId) {
    let (root, state, caller, call) = configured_fixture(true).await;
    let session = SessionId::from(call.session_id.unwrap());
    let (owner, _target) = native_observation::open_native(&state, &call).await;
    ANSWERS
        .lock()
        .unwrap()
        .insert(session.to_string(), Vec::new());
    let backend = state.managed_sessions.get().unwrap().clone();
    let recorded = backend
        .poll_observations(
            &caller,
            &bcode_plugin_sdk::managed_session::ManagedSessionPollRequest {
                session_id: session.into(),
                instance_id: call.harness.instance.instance_id.clone(),
                generation: owner.generation,
                limit: 16,
            },
            0,
        )
        .await
        .unwrap();
    assert_eq!(recorded, 3);
    let client = ClientId::new();
    let elsewhere = root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    state
        .set_client_runtime_context(
            client,
            Some(ClientRuntimeContext {
                working_directory: Some(elsewhere),
                ..Default::default()
            }),
        )
        .await;
    (root, state, session, client)
}

fn answers(session: SessionId) -> Vec<(String, HarnessResponseValue)> {
    ANSWERS.lock().unwrap()[&session.to_string()]
        .iter()
        .map(|response| (response.request_id.clone(), response.value.clone()))
        .collect()
}

async fn activity(
    state: &ServerState,
    session: SessionId,
) -> (Vec<SessionActivityState>, u32, u32) {
    let activity = crate::session_operations::activities_by_id(
        state,
        &[(session, None)],
        false,
        &mut Vec::new(),
    )
    .await
    .remove(0);
    let evidence = activity.evidence.unwrap();
    (
        activity.states,
        evidence.permission_waits,
        evidence.input_waits,
    )
}

#[tokio::test]
async fn native_approvals_are_listed_and_decided_like_bcodes_own() {
    let (_root, state, session, client) = asking().await;
    let application = InteractionApplicationHandle::new(&state, client);
    let mut listed = application.pending_permissions(session).await.unwrap();
    listed.sort_by(|left, right| left.arguments_json.cmp(&right.arguments_json));
    let shown: Vec<_> = listed
        .iter()
        .map(|permission| {
            (
                permission.tool_name.as_str(),
                permission.arguments_json.as_str(),
                permission.policy_reason.as_deref(),
                permission.can_remember_policy,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                "Bash",
                r#"{"command":"make deploy"}"#,
                Some("Run it?"),
                false
            ),
            (
                "Bash",
                r#"{"command":"rm -r out"}"#,
                Some("Erase it?"),
                false
            ),
        ]
    );
    let (states, permissions, inputs) = activity(&state, session).await;
    assert!(states.contains(&SessionActivityState::PermissionWait));
    assert_eq!((permissions, inputs), (2, 1));

    let [run, erase] = [0, 1].map(|index: usize| listed[index].permission_id.clone());
    // A native agent has no Bcode rule to remember, so nothing is decided.
    assert!(
        application
            .resolve_permission(session, &run, true, true)
            .await
            .is_err()
    );
    assert_eq!(answers(session), Vec::new());
    assert_eq!(
        application
            .resolve_permission(session, &run, true, false)
            .await,
        Ok(true)
    );
    assert_eq!(
        application
            .resolve_permission(session, &erase, false, false)
            .await,
        Ok(true)
    );
    let decision = |approved| HarnessResponseValue::Approval {
        approved,
        reason: None,
    };
    assert_eq!(
        answers(session),
        [
            ("run".to_owned(), decision(true)),
            ("erase".to_owned(), decision(false))
        ]
    );
    assert_eq!(
        application.pending_permissions(session).await,
        Ok(Vec::new())
    );
    assert_eq!(
        application
            .resolve_permission(session, &run, true, false)
            .await,
        Ok(false)
    );
    let (states, permissions, _) = activity(&state, session).await;
    assert!(!states.contains(&SessionActivityState::PermissionWait));
    assert_eq!(permissions, 0);
}

#[tokio::test]
async fn native_questions_are_listed_and_answered_like_bcodes_own() {
    let (_root, state, session, client) = asking().await;
    let application = InteractionApplicationHandle::new(&state, client);
    let mut listed = application.pending_exchanges(session).await.unwrap();
    assert_eq!(listed.len(), 1);
    let question = listed.remove(0).request;
    assert_eq!(question.payload["question"], "Which one?");
    assert_eq!(question.payload["choices"][0]["id"], "a");

    let respond = async |payload: serde_json::Value| {
        application
            .resolve_exchange(
                &question.exchange_id,
                ToolExchangeResolution::Responded { payload },
            )
            .await
    };
    assert!(respond(serde_json::json!({ "choice": "b" })).await.is_err());
    assert!(respond(serde_json::json!({})).await.is_err());
    assert_eq!(answers(session), Vec::new());
    assert_eq!(
        respond(serde_json::json!({ "choice": "a" })).await,
        Ok(true)
    );
    assert_eq!(
        answers(session),
        [(
            "which".to_owned(),
            HarnessResponseValue::Answer {
                choice_id: Some("a".into()),
                text: "The first".into(),
            }
        )]
    );
    assert_eq!(application.pending_exchanges(session).await, Ok(Vec::new()));
    let (states, _, inputs) = activity(&state, session).await;
    assert!(!states.contains(&SessionActivityState::InputWait));
    assert_eq!(inputs, 0);
}

/// Deciding from the inbox needs no session directory, but gives no other control of the session.
#[tokio::test]
async fn a_decision_admits_nothing_but_the_answer() {
    let (_root, state, session, client) = asking().await;
    let snapshot = state
        .sessions
        .session_external_harness_state(session)
        .await
        .unwrap()
        .unwrap();
    let backend = state.managed_sessions.get().unwrap().clone();
    let close = |session_id| ManagedSessionCall {
        session_id: Some(session.into()),
        parent_session_id: None,
        assistance_destination_session_id: None,
        harness: HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: format!("close-{session_id}"),
            instance: snapshot.instance.clone(),
            kind: HarnessRequestKind::Close {
                request: HarnessControlRequest {
                    mutation_id: format!("close-{session_id}"),
                    target: snapshot.target.clone().unwrap(),
                    expected_submission_id: None,
                },
            },
        },
    };
    for session_id in [session, SessionId::new()] {
        assert!(matches!(
            backend
                .execute(
                    &ManagedCaller::Decision { client, session_id },
                    close(session_id)
                )
                .await,
            Err(crate::harness::ManagedHarnessError::Unsupported)
        ));
    }
}
