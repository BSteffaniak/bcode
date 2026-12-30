//! What a native agent asks waits beside what Bcode's own tools ask, and is answered there.
use super::*;
use crate::interaction_application::InteractionApplicationHandle;
use bcode_plugin_sdk::managed_session::ManagedSessionPollRequest;
use bcode_session_models::{SessionActivityState, ToolExchangeResolution, TurnPermissionMode};
use std::sync::{LazyLock, Mutex as StdMutex};

/// What becomes of an answer that is sent to a native agent.
#[derive(Clone, Copy, Default)]
enum Reply {
    #[default]
    Taken,
    /// The adapter says that it could not deliver it.
    Refused,
    /// The adapter's reply makes no sense, so nobody knows.
    Garbled,
    /// The adapter takes its time, until the test sets another reply.
    Held,
}

#[derive(Default)]
struct Agent {
    reply: Reply,
    answers: Vec<HarnessResponse>,
}

/// Sessions whose native agent works on its first page and asks [`asked`] on its second.
static AGENTS: LazyLock<StdMutex<BTreeMap<String, Agent>>> = LazyLock::new(StdMutex::default);

/// Serve an observation or an answer for a session of these tests; `None` for any other.
pub(super) fn serve(request: &HarnessRequest) -> Option<HarnessServiceResponseKind> {
    match &request.kind {
        HarnessRequestKind::Observe { request } => {
            let session = request.target.session_id();
            let generation = request.target.generation();
            let known = AGENTS.lock().unwrap().contains_key(session);
            known.then(|| {
                let observations = match request.after.as_deref() {
                    None => vec![works(session, generation)],
                    Some("works") => asked(session, generation),
                    Some(_) => Vec::new(),
                };
                let next = if request.after.is_none() {
                    "works"
                } else {
                    "asked"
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
                        next_after: Some(next.into()),
                        ..native_observation::approval_page(session, generation)
                    },
                }
            })
        }
        HarnessRequestKind::Respond { response, .. } => {
            AGENTS
                .lock()
                .unwrap()
                .get_mut(&response.session_id)
                .map(|agent| agent.answers.push(response.clone()))?;
            let reply = || AGENTS.lock().unwrap()[&response.session_id].reply;
            while matches!(reply(), Reply::Held) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            match reply() {
                Reply::Taken | Reply::Held => None,
                Reply::Refused => Some(HarnessServiceResponseKind::Failure {
                    response: HarnessFailure::Unavailable,
                }),
                Reply::Garbled => Some(HarnessServiceResponseKind::Acknowledged {
                    mutation_id: "another".into(),
                }),
            }
        }
        _ => None,
    }
}

fn works(session: &str, generation: u64) -> HarnessObservation {
    let page = native_observation::approval_page(session, generation);
    HarnessObservation {
        observation_id: "works".into(),
        kind: HarnessObservationKind::Status {
            status: page.status,
        },
        ..page.observations.into_iter().next().unwrap()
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

/// A native session whose agent works, and a client that sits in another directory.
struct Native {
    root: tempfile::TempDir,
    state: Arc<ServerState>,
    session: SessionId,
    client: ClientId,
    owner: ManagedCaller,
    query: ManagedSessionPollRequest,
}

impl Native {
    async fn working(reply: Reply) -> Self {
        Self::of(configured_fixture(true).await, reply).await
    }

    async fn of((root, state, owner, call): Fixture, reply: Reply) -> Self {
        let session = SessionId::from(call.session_id.unwrap());
        let (durable, _target) = native_observation::open_native(&state, &call).await;
        let agent = Agent {
            reply,
            ..Agent::default()
        };
        AGENTS.lock().unwrap().insert(session.to_string(), agent);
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
        let query = ManagedSessionPollRequest {
            session_id: session.into(),
            instance_id: call.harness.instance.instance_id.clone(),
            generation: durable.generation,
            limit: 16,
        };
        let native = Self {
            root,
            state,
            session,
            client,
            owner,
            query,
        };
        assert_eq!(native.observe().await, 1);
        native
    }

    /// [`Self::working`], after the agent asked.
    async fn asking(reply: Reply) -> Self {
        let native = Self::working(reply).await;
        assert_eq!(native.observe().await, 3);
        native
    }

    fn backend(&self) -> Arc<dyn crate::harness_dispatch::ManagedSessionBackend> {
        Arc::clone(self.state.managed_sessions.get().unwrap())
    }

    async fn observe(&self) -> usize {
        self.backend()
            .poll_observations(&self.owner, &self.query, 0)
            .await
            .unwrap()
    }

    /// A call of `kind` on the session, as `bcode harness` sends it.
    async fn call(
        &self,
        request_id: &str,
        kind: impl FnOnce(HarnessSessionTarget) -> HarnessRequestKind,
    ) -> ManagedSessionCall {
        let snapshot = self
            .state
            .sessions
            .session_external_harness_state(self.session)
            .await
            .unwrap()
            .unwrap();
        ManagedSessionCall {
            session_id: Some(self.session.into()),
            parent_session_id: None,
            assistance_destination_session_id: None,
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: request_id.into(),
                instance: snapshot.instance,
                kind: kind(snapshot.target.unwrap()),
            },
        }
    }

    /// The answer `value` to the harness's own request `request_id`.
    async fn respond_call(
        &self,
        response_id: &str,
        request_id: &str,
        value: HarnessResponseValue,
    ) -> ManagedSessionCall {
        self.call(response_id, |target| HarnessRequestKind::Respond {
            response: HarnessResponse {
                response_id: response_id.into(),
                request_id: request_id.into(),
                session_id: target.session_id().into(),
                generation: target.generation(),
                value,
            },
            target,
        })
        .await
    }

    fn application(&self) -> InteractionApplicationHandle<'_> {
        InteractionApplicationHandle::new(&self.state, self.client)
    }

    /// The waiting approvals, as the harness's own ids with the ids to answer them by.
    async fn waiting(&self) -> BTreeMap<String, String> {
        crate::interaction_operations::list_permissions(&self.state)
            .await
            .into_iter()
            .map(|permission| {
                let native = permission.native_request.unwrap();
                (native.request_id, permission.permission_id)
            })
            .collect()
    }

    /// Serve the daemon's socket until the test ends.
    fn serve(&self) -> bcode_ipc::IpcEndpoint {
        let path = self.root.path().join("socket");
        std::fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(path.join("server.sock"));
        let listener = crate::LocalIpcListener::bind(&endpoint).unwrap();
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = crate::handle_client(stream, state).await;
                });
            }
        });
        endpoint
    }

    /// How many permissions and interactions the daemon lists to a client of this name.
    async fn listed_to(&self, endpoint: &bcode_ipc::IpcEndpoint, client_name: &str) -> Vec<usize> {
        use bcode_ipc::{Request, Response, ResponsePayload};
        let mut stream = bcode_ipc::LocalIpcStream::connect(endpoint).await.unwrap();
        let requests = [
            Request::Hello {
                client_name: client_name.into(),
                runtime_context: None,
                daemon_namespace: bcode_ipc::daemon_namespace(),
                artifact_id: Some(bcode_ipc::ArtifactId::current()),
                build_fingerprint: bcode_ipc::BUILD_FINGERPRINT.into(),
                state_location_id: self.state.daemon_status.state_location_id.clone(),
            },
            Request::ListPermissions,
            Request::ListPendingToolExchanges,
        ];
        let mut listed = Vec::new();
        for (id, request) in (1..).zip(&requests) {
            let envelope = bcode_ipc::request_envelope(id, request).unwrap();
            bcode_ipc::send_envelope(&mut stream, &envelope)
                .await
                .unwrap();
            let reply = bcode_ipc::recv_envelope(&mut stream).await.unwrap();
            match bcode_ipc::decode_response(&reply.payload).unwrap() {
                Response::Ok(ResponsePayload::Hello { .. }) => {}
                Response::Ok(ResponsePayload::PermissionList { permissions }) => {
                    listed.push(permissions.len());
                }
                Response::Ok(ResponsePayload::PendingToolExchangeList { exchanges }) => {
                    listed.push(exchanges.len());
                }
                other => panic!("{client_name}: {other:?}"),
            }
        }
        listed
    }
}

/// [`Native::asking`] of an agent that takes its answers.
async fn asking() -> (tempfile::TempDir, Arc<ServerState>, SessionId, ClientId) {
    let native = Native::asking(Reply::Taken).await;
    (native.root, native.state, native.session, native.client)
}

fn answers(session: SessionId) -> Vec<(String, HarnessResponseValue)> {
    AGENTS.lock().unwrap()[&session.to_string()]
        .answers
        .iter()
        .map(|response| (response.request_id.clone(), response.value.clone()))
        .collect()
}

/// What the session's activity says about answers that went missing.
async fn lost_answers(state: &ServerState, session: SessionId) -> Vec<String> {
    let mut issues = Vec::new();
    crate::session_operations::activities_by_id(state, &[(session, None)], false, &mut issues)
        .await;
    issues.retain(|issue| issue.contains("cannot be answered again"));
    issues
}

async fn until(mut condition: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !condition().await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition within bound");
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
/// Neither does what the host decides, which is only ever about an approval.
#[tokio::test]
async fn a_decision_admits_nothing_but_the_answer() {
    use crate::harness::ManagedHarnessError::{Unauthorized, Unsupported};
    let native = Native::asking(Reply::Taken).await;
    let (backend, client) = (native.backend(), native.client);
    let close = native
        .call("close", |target| HarnessRequestKind::Close {
            request: HarnessControlRequest {
                mutation_id: "close".into(),
                target,
                expected_submission_id: None,
            },
        })
        .await;
    let approved = HarnessResponseValue::Approval {
        approved: true,
        reason: None,
    };
    let approve = native.respond_call("approve", "run", approved).await;
    let cancel = native
        .respond_call("cancel", "which", HarnessResponseValue::Cancel)
        .await;
    let refused = async |caller: ManagedCaller, call: &ManagedSessionCall| {
        let call = serde_json::from_value(serde_json::to_value(call).unwrap()).unwrap();
        backend.execute(&caller, call).await.unwrap_err()
    };
    let session_id = native.session;
    let another = SessionId::new();
    for (own, foreign) in [
        (
            ManagedCaller::Decision { client, session_id },
            ManagedCaller::Decision {
                client,
                session_id: another,
            },
        ),
        (
            ManagedCaller::HostDecision { session_id },
            ManagedCaller::HostDecision {
                session_id: another,
            },
        ),
    ] {
        assert_eq!(refused(own, &close).await, Unsupported);
        assert_eq!(refused(foreign.clone(), &close).await, Unsupported);
        assert_eq!(refused(foreign, &approve).await, Unauthorized);
    }
    // The host decides approvals; what the agent asks the user is the user's.
    let host = ManagedCaller::HostDecision { session_id };
    assert_eq!(refused(host, &cancel).await, Unsupported);
    drop(native);
    assert_eq!(answers(session_id), Vec::new());
}

/// While an answer is on its way, nobody knows yet what becomes of it. A second one that comes by
/// the harness's own ids is refused and does not call the first one lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_answer_does_not_call_a_running_one_lost() {
    for by_listed_id in [true, false] {
        let native = Native::asking(Reply::Held).await;
        let session = native.session;
        let respond = async |native: &Native, response_id: &str, approved| {
            let value = HarnessResponseValue::Approval {
                approved,
                reason: None,
            };
            let call = native.respond_call(response_id, "run", value).await;
            let request = bcode_ipc::ManagedSessionRequest::call(
                bcode_plugin_sdk::managed_session::CallOperation::Respond,
                &call,
            )
            .unwrap();
            let caller = ManagedCaller::Client(native.client);
            crate::harness_dispatch::dispatch(&native.state, caller, request)
                .await
                .is_ok()
        };
        let run = native.waiting().await.remove("run").unwrap();
        let first = async {
            if by_listed_id {
                let application = native.application();
                application
                    .resolve_permission(session, &run, true, false)
                    .await
                    == Ok(true)
            } else {
                respond(&native, "first", true).await
            }
        };
        let second = async {
            until(async || answers(session).len() == 1).await;
            assert!(!respond(&native, "second", false).await);
            let lost = lost_answers(&native.state, session).await;
            let waiting: Vec<_> = native.waiting().await.into_keys().collect();
            AGENTS
                .lock()
                .unwrap()
                .get_mut(&session.to_string())
                .unwrap()
                .reply = Reply::Taken;
            (lost, waiting)
        };
        let (first, (lost, waiting)) = tokio::join!(first, second);
        let lost_after = lost_answers(&native.state, session).await;
        drop(native);
        assert!(first);
        assert_eq!((lost, lost_after), (Vec::new(), Vec::new()));
        assert_eq!(waiting, ["erase"]);
        assert_eq!(answers(session).len(), 1);
    }
}

/// The last client leaves while the agent works, and then the agent asks for what the host
/// decides itself. Nobody is shown the request, so the agent must get the answer.
#[tokio::test]
async fn what_the_host_decides_reaches_the_agent_when_no_client_is_left() {
    let native = Native::working(Reply::Taken).await;
    crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass).await;
    let watches = crate::harness::ObservationWatches::default();
    let gone = ClientId::new();
    watches.start(Arc::downgrade(&native.state), gone, native.query.clone());
    until(async || answers(native.session).len() == 2).await;
    let approved = HarnessResponseValue::Approval {
        approved: true,
        reason: None,
    };
    let mut given = answers(native.session);
    given.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        given,
        [("erase".into(), approved.clone()), ("run".into(), approved)]
    );
    // What only the user can answer still waits.
    watches.shutdown();
    let (states, permissions, inputs) = activity(&native.state, native.session).await;
    drop(native);
    assert!(states.contains(&SessionActivityState::InputWait));
    assert_eq!((permissions, inputs), (0, 1));
}

/// A decision of the host that was never sent is the user's to make.
#[tokio::test]
async fn the_user_answers_what_the_host_decided_but_never_sent() {
    let native = Native::working(Reply::Taken).await;
    crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass).await;
    assert_eq!(native.observe().await, 3);
    assert_eq!(native.waiting().await, BTreeMap::new());
    let stopping = &native.state.shutdown_requested;
    stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        native.backend().apply_agent_policy(native.session).await,
        Ok(false)
    );
    stopping.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(answers(native.session), Vec::new());
    let waiting = native.waiting().await;
    assert_eq!(waiting.len(), 2);
    assert_eq!(
        native
            .application()
            .resolve_permission(native.session, &waiting["run"], false, false)
            .await,
        Ok(true)
    );
    assert_eq!(answers(native.session).len(), 1);
    // The host tries again, and leaves the answer of the user alone.
    let backend = native.backend();
    until(async || {
        let _ = backend.apply_agent_policy(native.session).await;
        backend.answer_due(native.session).is_none()
    })
    .await;
    let mut given = answers(native.session);
    given.sort_by(|left, right| left.0.cmp(&right.0));
    drop(native);
    let answer = |request_id: &str, yes| {
        let matches = |given: &(String, HarnessResponseValue)| {
            given.0 == request_id
                && matches!(given.1, HarnessResponseValue::Approval { approved, .. } if approved == yes)
        };
        given.iter().filter(|given| matches(given)).count()
    };
    assert_eq!(given.len(), 2);
    assert_eq!((answer("erase", true), answer("run", false)), (1, 1));
}

/// What bypass approved is not sent any more once the session left bypass: not by a retry, and not
/// by an attempt that already waits behind another one.
#[tokio::test]
async fn an_approval_by_bypass_is_the_users_after_the_session_left_it() {
    use bcode_session_models::TurnPermissionMode::{Bypass, Enforce};
    let native = Native::working(Reply::Taken).await;
    crate::permission_mode::set(&native.state, native.session, Bypass).await;
    assert_eq!(native.observe().await, 3);
    let backend = native.backend();
    let stopping = &native.state.shutdown_requested;
    stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(backend.apply_agent_policy(native.session).await, Ok(false));
    stopping.store(false, std::sync::atomic::Ordering::SeqCst);
    crate::permission_mode::set(&native.state, native.session, Enforce).await;
    assert_eq!(backend.apply_agent_policy(native.session).await, Ok(false));
    assert_eq!(backend.answer_due(native.session), None);
    assert_eq!(answers(native.session), Vec::new());
    let waiting = native.waiting().await;
    assert_eq!(waiting.len(), 2);
    let denied = native
        .application()
        .resolve_permission(native.session, &waiting["run"], false, false)
        .await;
    assert_eq!(denied, Ok(true));
    assert_eq!(backend.apply_agent_policy(native.session).await, Ok(false));
    let given = answers(native.session);
    drop(native);
    assert!(
        matches!(&given[..], [(id, HarnessResponseValue::Approval { approved: false, .. })] if id == "run")
    );

    let native = Native::working(Reply::Held).await;
    crate::permission_mode::set(&native.state, native.session, Bypass).await;
    assert_eq!(native.observe().await, 3);
    let backend = native.backend();
    let (applied, ()) = tokio::join!(backend.apply_agent_policy(native.session), async {
        until(async || answers(native.session).len() == 1).await;
        crate::permission_mode::set(&native.state, native.session, Enforce).await;
        AGENTS
            .lock()
            .unwrap()
            .get_mut(&native.session.to_string())
            .unwrap()
            .reply = Reply::Taken;
    });
    assert_eq!(applied, Ok(true));
    let given = answers(native.session);
    let waiting = native.waiting().await;
    drop(native);
    assert_eq!((given.len(), waiting.len()), (1, 1));
    assert!(!waiting.contains_key(&given[0].0));
}

/// Give a second delivery the time to happen, then expect one answer to each approval.
async fn assert_answered_once(native: &Native) {
    until(async || answers(native.session).len() >= 2).await;
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let mut given: Vec<_> = answers(native.session)
        .into_iter()
        .map(|answer| answer.0)
        .collect();
    given.sort_unstable();
    assert_eq!(given, ["erase", "run"]);
}

/// The first delivery fails after the page is recorded. The decision is kept and delivered once
/// when another client attaches.
#[tokio::test]
async fn a_decision_of_the_host_that_was_not_delivered_is_tried_again_and_given_once() {
    let native = Native::working(Reply::Taken).await;
    crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass).await;
    assert_eq!(native.observe().await, 3);
    let backend = native.backend();
    let stopping = &native.state.shutdown_requested;
    stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(backend.apply_agent_policy(native.session).await, Ok(false));
    stopping.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(answers(native.session), Vec::new());
    assert!(backend.answer_due(native.session).is_some());
    let watches = crate::harness::ObservationWatches::default();
    watches.start(
        Arc::downgrade(&native.state),
        ClientId::new(),
        native.query.clone(),
    );
    assert_answered_once(&native).await;
    watches.shutdown();
    let waiting = native.waiting().await;
    let due = backend.answer_due(native.session);
    drop(native);
    assert_eq!((waiting, due), (BTreeMap::new(), None));
}

/// Whoever observes a page may go away while it is recorded. What it decided is not forgotten, and
/// the same page decided otherwise is refused and changes nothing.
#[tokio::test]
async fn a_recorded_decision_outlives_its_observer_and_is_not_replaced() {
    use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
    let native = Native::working(Reply::Taken).await;
    let owner = native
        .state
        .sessions
        .session_external_harness_state(native.session)
        .await
        .unwrap()
        .unwrap()
        .owner;
    let session = native.session.to_string();
    let page = HarnessObservationPage {
        observations: asked(&session, owner.generation),
        next_after: Some("asked".into()),
        ..native_observation::approval_page(&session, owner.generation)
    };
    let approvals = Arc::new(crate::harness::native_approvals::NativeApprovals::new());
    let commit = |approved| {
        crate::harness::canonical::commit_page(
            &native.state,
            &approvals,
            owner.clone(),
            Some("works"),
            page.clone(),
            vec![HostApprovalDecision {
                request_id: "run".into(),
                approved,
                decided_by: HostApprovalAuthority::PermissionBypass,
                reason: None,
            }],
            0,
        )
    };
    // It is polled once and dropped.
    let mut left = Box::pin(commit(true));
    let ready = std::future::poll_fn(|context| {
        std::task::Poll::Ready(left.as_mut().poll(context).is_ready())
    })
    .await;
    assert!(!ready);
    drop(left);
    until(async || approvals.due(native.session).is_some()).await;
    assert!(commit(false).await.is_err());
    let kept = approvals.claim(native.session).pop().unwrap();
    assert!(kept.decision.approved);
    kept.settled();
    drop(native);
}

/// Neither do several clients that act at once give an answer twice, nor a retry after an answer
/// whose result nobody knows.
#[tokio::test]
async fn a_decision_of_the_host_is_never_sent_twice() {
    for reply in [Reply::Taken, Reply::Garbled] {
        let native = Native::working(reply).await;
        crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass)
            .await;
        assert_eq!(native.observe().await, 3);
        let backend = native.backend();
        let act = || backend.apply_agent_policy(native.session);
        let (first, second, third) = tokio::join!(act(), act(), act());
        assert!(first.is_ok() && second.is_ok() && third.is_ok());
        assert_eq!(act().await, Ok(false));
        assert_eq!(backend.answer_due(native.session), None);
        assert_answered_once(&native).await;
        drop(native);
    }
}

/// Clients in another directory are attached too. The session is observed for the one that may, or
/// by the daemon when there is none.
#[tokio::test]
async fn clients_that_are_refused_do_not_end_the_observation() {
    for with_owner in [true, false] {
        clients_elsewhere(with_owner).await;
    }
}

async fn clients_elsewhere(with_owner: bool) {
    let native = Native::working(Reply::Taken).await;
    crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass).await;
    let elsewhere = native.state.client_runtime_context(native.client).await;
    let ManagedCaller::Client(owner) = native.owner else {
        panic!("client")
    };
    let mut attached = vec![native.client];
    if with_owner {
        // Clients are asked in the order of their ids: refused ones come before the owner.
        attached.push(owner);
        attached.extend((0..3).map(|id| ClientId(uuid::Uuid::from_u128(id))));
    }
    for client in attached {
        if client != owner {
            native
                .state
                .set_client_runtime_context(client, elsewhere.clone())
                .await;
        }
        native
            .state
            .attached_client_sessions
            .lock()
            .await
            .insert(client, native.session);
    }
    let watches = crate::harness::ObservationWatches::default();
    watches.start(
        Arc::downgrade(&native.state),
        native.client,
        native.query.clone(),
    );
    assert_answered_once(&native).await;
    watches.shutdown();
    drop(native);
}

/// A request takes one answer. When that is recorded but did not reach the agent for certain,
/// the request is not offered again, and the session says what happened.
#[tokio::test]
async fn a_request_whose_answer_was_lost_is_reported_and_not_offered_again() {
    for reply in [Reply::Refused, Reply::Garbled] {
        let native = Native::asking(reply).await;
        let session = native.session;
        let run = native.waiting().await.remove("run").unwrap();
        let answer = async || {
            native
                .application()
                .resolve_permission(session, &run, true, false)
                .await
        };
        assert!(answer().await.is_err());
        let left: Vec<_> = native.waiting().await.into_keys().collect();
        assert_eq!(left, ["erase"]);
        assert_eq!(answer().await, Ok(false));
        assert_eq!(answers(session).len(), 1);
        let (_, permissions, _) = activity(&native.state, session).await;
        assert_eq!(permissions, 1);
        let lost = lost_answers(&native.state, session).await;
        drop(native);
        assert!(lost.len() == 1 && lost[0].contains("Bash"), "{lost:?}");
    }
}

/// The same holds for an answer that the host gave.
#[tokio::test]
async fn a_lost_decision_of_the_host_is_reported_and_not_left_to_the_user() {
    for reply in [Reply::Refused, Reply::Garbled] {
        let native = Native::working(reply).await;
        crate::permission_mode::set(&native.state, native.session, TurnPermissionMode::Bypass)
            .await;
        assert_eq!(native.observe().await, 3);
        assert_eq!(
            native.backend().apply_agent_policy(native.session).await,
            Ok(false)
        );
        assert_eq!(answers(native.session).len(), 2);
        assert_eq!(native.waiting().await, BTreeMap::new());
        assert_eq!(lost_answers(&native.state, native.session).await.len(), 2);
    }
}

#[tokio::test]
async fn of_two_clients_that_answer_at_once_one_does() {
    let native = Native::asking(Reply::Taken).await;
    let run = native.waiting().await.remove("run").unwrap();
    let answer = async |approved| {
        native
            .application()
            .resolve_permission(native.session, &run, approved, false)
            .await
    };
    let (first, second) = tokio::join!(answer(true), answer(false));
    let mut resolved = [first.unwrap(), second.unwrap()];
    resolved.sort_unstable();
    assert_eq!(resolved, [false, true]);
    assert_eq!(answers(native.session).len(), 1);
    assert_eq!(
        lost_answers(&native.state, native.session).await,
        Vec::<String>::new()
    );
}

/// A client that only answers has no runtime context to give.
#[tokio::test]
async fn a_connected_client_without_a_runtime_context_answers_and_a_stranger_does_not() {
    let native = Native::asking(Reply::Taken).await;
    let waiting = native.waiting().await;
    let answer = async |client, id: &str| {
        crate::native_requests::resolve_permission(&native.state, client, id, true).await
    };
    let client = ClientId::new();
    assert_eq!(
        answer(client, &waiting["run"]).await,
        Some(Err(crate::harness::ManagedHarnessError::Unauthorized))
    );
    native.state.register_client(client).await;
    assert_eq!(answer(client, &waiting["run"]).await, Some(Ok(())));
    assert_eq!(answers(native.session).len(), 1);
}

/// An older client would show a native request twice, because its view of the session has it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_clients_that_know_native_requests_are_listed_them() {
    let native = Native::asking(Reply::Taken).await;
    let endpoint = native.serve();
    let older = "older;cap=message_accepted;pid=1";
    assert_eq!(native.listed_to(&endpoint, older).await, [0, 0]);
    let newer = "newer;cap=message_accepted;cap=native_requests;pid=1";
    assert_eq!(native.listed_to(&endpoint, newer).await, [2, 1]);
}

/// Views that have no controls of their own for native requests (Atlas, code review, the session
/// bridge) get them as pending permissions and interactions, also when they come later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_session_offers_what_its_native_agent_asks_until_it_is_answered() {
    use bcode_session_view::follow::{
        SessionViewFollow, SessionViewFollowUpdate, follow_session_view,
    };
    let native = Native::working(Reply::Taken).await;
    let client = bcode_client::BcodeClient::new(native.serve())
        .with_runtime_context(Some(ClientRuntimeContext::default()));
    let follow = SessionViewFollow {
        session_id: native.session,
        projection: bcode_session_models::ProjectionWindowRequest {
            projection: bcode_session_models::SessionProjectionKind::Transcript,
            anchor: bcode_session_models::ProjectionWindowAnchor::Latest,
            direction: bcode_session_models::ProjectionWindowDirection::Backward,
            target: bcode_session_models::ProjectionWindowTarget {
                min_items: Some(16),
                min_estimated_rows: None,
                min_bytes: None,
                width_columns: None,
            },
            limits: bcode_session_models::ProjectionWindowLimits {
                max_items: 64,
                max_events_scanned: 1_024,
                max_bytes: 1024 * 1024,
            },
        },
        reasoning_policy: bcode_session_view_models::ReasoningPresentationPolicy::All,
        client_name: "follower".into(),
        interaction_kind: None,
    };
    let (mut sender, mut updates) = tokio::sync::mpsc::channel(64);
    let following = client.clone();
    let task = tokio::spawn(async move {
        follow_session_view(following, follow, &mut sender).await;
    });
    // Wait for a snapshot with so many pending permissions and interactions.
    let mut offered = async |permissions: usize, interactions: usize| {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match updates.recv().await.expect("following goes on") {
                    SessionViewFollowUpdate::Snapshot(snapshot)
                        if snapshot.permissions.len() == permissions
                            && snapshot.interactions.len() == interactions =>
                    {
                        break snapshot;
                    }
                    SessionViewFollowUpdate::Snapshot(_) => {}
                    SessionViewFollowUpdate::Disconnected { message, .. } => panic!("{message}"),
                }
            }
        })
        .await
        .expect("the snapshot arrives")
    };
    offered(0, 0).await;
    assert_eq!(native.observe().await, 3);
    let asked = offered(2, 1).await;
    let erase = asked
        .permissions
        .iter()
        .find(|permission| permission.arguments_json == r#"{"command":"rm -r out"}"#)
        .expect("the whole input is shown");
    assert!(
        client
            .resolve_permission(erase.permission_id.clone(), false)
            .await
            .unwrap()
    );
    let left = offered(1, 1).await;
    assert_ne!(left.permissions[0].permission_id, erase.permission_id);
    task.abort();
}

/// A child's native session, and what a tool call of its parent does with it.
struct Child {
    native: Native,
    parent: SessionId,
}

impl Child {
    async fn working() -> Self {
        let fixture = fixture_session(true, true).await;
        let native = Native::of(fixture, Reply::Taken).await;
        let summary = native.state.sessions.session_summary(native.session).await;
        let parent = summary.unwrap().parent_id.unwrap();
        native
            .state
            .active_plugin_invocations
            .lock()
            .unwrap()
            .insert(
                (parent, "respond".into()),
                crate::ActivePluginInvocation {
                    producer_plugin_id: "bcode.harness".into(),
                    inputs: tokio::sync::mpsc::channel(1).0,
                },
            );
        Self { native, parent }
    }

    /// The parent's turn approves `request_id` with these options, or in bypass.
    async fn approve(
        &self,
        request_id: &str,
        execution: TurnExecutionOptions,
    ) -> Result<(), crate::harness::ManagedHarnessError> {
        let mode = execution.permission_mode;
        crate::permission_mode::set(&self.native.state, self.parent, mode).await;
        let turn = crate::harness::tool_queue::tests::install_turn;
        turn(&self.native.state, self.parent, execution).await;
        let caller = ManagedCaller::Invocation {
            session_id: self.parent,
            plugin_id: "bcode.harness".into(),
            invocation_id: "respond".into(),
        };
        let approval = HarnessResponseValue::Approval {
            approved: true,
            reason: None,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let call = self.native.respond_call(&id, request_id, approval).await;
        let answered = self.native.backend().execute(&caller, call).await;
        answered.map(|_| ())
    }
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "the sessions live as long as their test"
)]
#[tokio::test]
async fn a_parent_approves_only_what_its_present_turn_may_do_without_asking() {
    use crate::harness::ManagedHarnessError::UserAnswers;
    let child = Child::working().await;
    assert_eq!(child.native.observe().await, 3);
    let bypass = || TurnExecutionOptions {
        permission_mode: TurnPermissionMode::Bypass,
        ..TurnExecutionOptions::default()
    };
    for (execution, what) in [
        (TurnExecutionOptions::default(), "no rule allows it"),
        (
            TurnExecutionOptions {
                tool_allowlist: Some(vec!["filesystem.read".into()]),
                ..bypass()
            },
            "bypass does not add a tool to the turn",
        ),
        (
            TurnExecutionOptions {
                tools: bcode_session_models::TurnToolPolicy::ReadOnly,
                ..bypass()
            },
            "nor does it let a read-only turn run commands",
        ),
        (
            TurnExecutionOptions {
                permission_mode: TurnPermissionMode::AlwaysAsk,
                ..TurnExecutionOptions::default()
            },
            "a turn that always asks",
        ),
    ] {
        let mut changes = child.native.state.activity_changes.subscribe();
        assert_eq!(
            child.approve("run", execution).await,
            Err(UserAnswers),
            "{what}"
        );
        // Whoever looked while it was being judged hears that it waits.
        let mut told = std::iter::from_fn(|| changes.try_recv().ok());
        assert!(
            told.any(|session| session == Some(child.native.session)),
            "{what}"
        );
        assert_eq!(answers(child.native.session), Vec::new(), "{what}");
        // It is offered to the user all the same.
        assert_eq!(child.native.waiting().await.len(), 2, "{what}");
    }
    assert_eq!(child.approve("run", bypass()).await, Ok(()));
    let given = answers(child.native.session);
    assert!(
        matches!(&given[..], [(id, HarnessResponseValue::Approval { approved: true, .. })] if id == "run"),
        "{given:?}"
    );
    // The one answer is given, so there is nothing left to approve.
    assert!(child.approve("run", bypass()).await.is_err());
    assert_eq!(answers(child.native.session).len(), 1);
}

/// A parent in bypass may approve anything, but not in the place of an answer that exists.
#[expect(
    clippy::significant_drop_tightening,
    reason = "the sessions live as long as their test"
)]
#[tokio::test]
async fn a_parent_approves_nothing_that_does_not_wait_for_an_answer() {
    use crate::harness::ManagedHarnessError::Conflict;
    let bypass = || TurnExecutionOptions {
        permission_mode: TurnPermissionMode::Bypass,
        ..TurnExecutionOptions::default()
    };
    // The host denied it for an agent that nobody attends, and the denial is on its way.
    let child = Child::working().await;
    let native = &child.native;
    let mut config = native.state.session_config(native.session).await;
    let permission = &mut config.agent.entry("build".into()).or_default().permission;
    permission.refuse_instead_of_asking = Some(true);
    let configs = &native.state.session_configs;
    configs.lock().await.insert(native.session, config);
    assert_eq!(native.observe().await, 3);
    assert_eq!(native.waiting().await, BTreeMap::new());
    assert_eq!(child.approve("run", bypass()).await, Err(Conflict));
    assert_eq!(answers(native.session), Vec::new());
    let backend = native.backend();
    until(async || {
        let _ = backend.apply_agent_policy(native.session).await;
        answers(native.session).len() == 2
    })
    .await;
    assert!(answers(native.session).iter().all(|(_, answer)| {
        matches!(
            answer,
            HarnessResponseValue::Approval {
                approved: false,
                ..
            }
        )
    }));

    // It is not recorded yet, so nobody can judge it.
    let child = Child::working().await;
    let native = &child.native;
    assert_eq!(child.approve("run", bypass()).await, Err(Conflict));
    // It is recorded, but the live view does not know it yet.
    let harness = native
        .state
        .sessions
        .session_external_harness_state(native.session)
        .await
        .unwrap()
        .unwrap();
    let generation = harness.owner.generation;
    let page = HarnessObservationPage {
        observations: asked(&native.session.to_string(), generation),
        next_after: Some("asked".into()),
        ..native_observation::approval_page(&native.session.to_string(), generation)
    };
    native
        .state
        .sessions
        .commit_external_harness_page(&harness.owner, Some("works"), &page, Vec::new())
        .await
        .unwrap();
    assert_eq!(child.approve("run", bypass()).await, Err(Conflict));
    assert_eq!(answers(native.session), Vec::new());
}
