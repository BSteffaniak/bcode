//! Native frames through the real observation stream into the real canonical store.
use super::*;
use bcode_claude_code::{AttributionStage, SubmissionAttribution, SubmissionUuid};
use bcode_harness_models::{
    HarnessExecutionEvent, HarnessHydrationReply, HarnessHydrationResolution,
    HarnessNotificationState, HarnessRetentionContext, HarnessWorkState,
};
use bcode_session::{SessionManager, lease::SessionLeaseOwnerContext};
use bcode_session_models::ExternalHarnessOwner;

const ATTEMPT: &str = "00000000-0000-4000-8000-000000000001";
const TASK: &str = "bvp476uw6";
const RUN: &str = "0my43mr11-4763c62a";
const TOOL: &str = "toolu_background";

/// The managed host's side of observation: every page is committed before it is acknowledged,
/// and lookups are answered from what was committed.
pub(super) struct Host {
    pub(super) sessions: SessionManager,
    pub(super) owner: ExternalHarnessOwner,
    prepared: HarnessPreparedSession,
    stream: StreamState,
    after: Option<String>,
    recorded: Vec<HarnessObservation>,
    /// Answer a lookup that finds something with evidence that contradicts itself.
    corrupt_lookups: bool,
    _root: tempfile::TempDir,
}

fn instance(prepared: &HarnessPreparedSession) -> HarnessInstance {
    HarnessInstance {
        instance_id: prepared.instance_id.clone(),
        plugin_id: PLUGIN_ID.into(),
        executable: "/not-invoked".into(),
        config_namespace: "test".into(),
        auth: HarnessAuthBinding {
            provider_id: "test".into(),
            profile: "native".into(),
            credential_namespace: "test".into(),
            custody: HarnessAuthCustody::NativeManaged,
        },
    }
}

/// Record the open request and its prepared answer.
async fn open(
    sessions: &SessionManager,
    owner: &ExternalHarnessOwner,
    prepared: &HarnessPreparedSession,
) {
    let open = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: "open".into(),
        instance: instance(prepared),
        kind: HarnessRequestKind::Open {
            request: HarnessOpenRequest {
                context: None,
                open_id: prepared.open_id.clone(),
                session_id: prepared.session_id.clone(),
                generation: prepared.generation,
                working_directory: "/tmp".into(),
                resume: None,
                parent_assistance: None,
                bridged_tools: Vec::new(),
            },
        },
    };
    sessions
        .claim_external_harness_request(owner, &open)
        .await
        .unwrap();
    sessions
        .complete_external_harness_request(
            owner,
            &open,
            &HarnessServiceResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: open.request_id.clone(),
                operation: HarnessOperation::Open,
                kind: HarnessServiceResponseKind::Prepared {
                    response: prepared.clone(),
                },
            },
        )
        .await
        .unwrap();
}

impl Host {
    pub(super) async fn submitted() -> Self {
        let root = tempfile::tempdir().unwrap();
        let sessions = SessionManager::persistent_with_metrics_and_lease_owner(
            root.path(),
            bcode_metrics::MetricsRegistry::disabled(),
            SessionLeaseOwnerContext {
                build_fingerprint: Some("artifact".into()),
                daemon_instance_id: Some("daemon".into()),
                ..SessionLeaseOwnerContext::default()
            },
        )
        .unwrap();
        let session = sessions
            .create_session(None, root.path().into())
            .await
            .unwrap();
        let (mut prepared, _, mut stream) = eof_stream_fixture();
        prepared.session_id = session.id.to_string();
        prepared.generation = 1;
        let target = HarnessSessionTarget::Prepared {
            session: prepared.clone(),
        };
        stream.normalizer = Normalizer::with_target(target.clone(), prepared.open_id.clone());
        stream.normalizer.configure_execution(true, true);
        stream.normalizer.enable_retention();
        let owner = ExternalHarnessOwner {
            session_id: session.id,
            generation: prepared.generation,
            artifact_id: "artifact".into(),
            daemon_id: "daemon".into(),
        };
        let instance = instance(&prepared);
        sessions
            .configure_external_harness(
                &owner,
                instance.clone(),
                capabilities::capabilities(
                    bcode_claude_code::SettlementSupport::VerifiedSessionState,
                ),
            )
            .await
            .unwrap();
        open(&sessions, &owner, &prepared).await;
        let submission = HarnessSubmission {
            submission_id: "submission".into(),
            attempt_id: ATTEMPT.into(),
            session_id: prepared.session_id.clone(),
            generation: prepared.generation,
            text: "work in the background".into(),
            placement: HarnessPlacement::NextTurn,
        };
        sessions
            .claim_external_harness_request(
                &owner,
                &HarnessRequest {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: "submit".into(),
                    instance,
                    kind: HarnessRequestKind::Submit {
                        target,
                        submission: submission.clone(),
                    },
                },
            )
            .await
            .unwrap();
        stream.normalizer.retain_submission(&submission).unwrap();
        let confirmation = stream.normalizer.confirmation("native").unwrap();
        assert!(stream.push(confirmation));
        Self {
            sessions,
            owner,
            prepared,
            stream,
            after: None,
            recorded: Vec::new(),
            corrupt_lookups: false,
            _root: root,
        }
    }

    fn native(&mut self, event: Event) {
        let observations = self.stream.normalizer.event(event);
        assert!(self.stream.push(observations));
    }

    async fn context(&self, target: &HarnessSessionTarget) -> Option<HarnessRetentionContext> {
        let mut context = self
            .sessions
            .session_harness_retention_context(&self.owner, target, self.after.as_deref())
            .await
            .unwrap();
        if self.corrupt_lookups {
            for reply in context
                .iter_mut()
                .flat_map(|context| &mut context.hydration)
            {
                contradict(reply);
            }
        }
        context
    }

    /// Observe and commit until the stream has nothing more to offer.
    async fn observe(&mut self) {
        for _ in 0..100 {
            let target = self
                .sessions
                .session_external_harness_state(self.owner.session_id)
                .await
                .unwrap()
                .unwrap()
                .target
                .unwrap();
            let request = HarnessObserveRequest {
                retention: self.context(&target).await,
                target,
                after: self.after.clone(),
                limit: 32,
                wait_millis: 0,
                native_verdicts: Vec::new(),
            };
            let HarnessServiceResponseKind::Observations { response: page } = self
                .stream
                .observation_page(&self.prepared, &request, &Settlement::Unsupported)
                .expect("observation goes on")
            else {
                panic!("observation page required");
            };
            if page.retention.is_none() {
                return;
            }
            let page = HarnessObservationPage {
                approval_inputs: Vec::new(),
                native_calls: Vec::new(),
                ..page
            };
            self.sessions
                .commit_external_harness_page(&self.owner, self.after.as_deref(), &page, Vec::new())
                .await
                .unwrap_or_else(|error| panic!("refused {error}: {:#?}", page.observations));
            self.after = page.next_after;
            self.recorded.extend(page.observations);
        }
        panic!("the stream never becomes idle");
    }

    /// Every recorded revision of background work: identity, whether its origin is known,
    /// state and notification.
    fn work(&self) -> Vec<(&str, bool, HarnessWorkState, HarnessNotificationState)> {
        self.recorded
            .iter()
            .filter_map(|item| match &item.kind {
                HarnessObservationKind::Execution {
                    event:
                        HarnessExecutionEvent::BackgroundWork {
                            work_id,
                            origin,
                            state,
                            notification,
                            ..
                        },
                } => Some((work_id.as_str(), origin.is_some(), *state, *notification)),
                _ => None,
            })
            .collect()
    }

    fn offers_request(&self, id: &str) -> bool {
        self.recorded.iter().any(|item| {
            matches!(&item.kind, HarnessObservationKind::Interaction { interaction }
                if interaction.request_id == id)
        })
    }
}

/// Make a found lookup name two identities for one native task.
fn contradict(reply: &mut HarnessHydrationReply) {
    let HarnessHydrationResolution::Found { observations } = &mut reply.resolution else {
        return;
    };
    let mut other = observations.last().unwrap().clone();
    other.observation_id.push_str("-other");
    if let HarnessObservationKind::Execution {
        event: HarnessExecutionEvent::BackgroundWork { work_id, .. },
    } = &mut other.kind
    {
        work_id.push_str("-other");
    }
    observations.push(other);
}

fn attribution(frame: &str, stage: AttributionStage) -> Event {
    let uuid = SubmissionUuid::new(ATTEMPT.into()).unwrap();
    Event::Attribution(SubmissionAttribution {
        native_frame_uuid: frame.into(),
        primary: uuid.clone(),
        consumed: vec![uuid],
        resumed: false,
        stage,
    })
}

/// A turn that starts a background command and ends, as Claude Code 2.1.355 reports it.
fn foreground_turn() -> Vec<Event> {
    const REPLY: &str = "11111111-1111-4111-8111-000000000001";
    const RESULT: &str = "11111111-1111-4111-8111-000000000002";
    vec![
        Event::Message(NativeMessage::System(
            json!({"type":"system","subtype":"init"}),
        )),
        attribution(REPLY, AttributionStage::Reply),
        Event::Message(NativeMessage::Assistant(json!({
            "type":"assistant","uuid":REPLY,"parent_tool_use_id":null,
            "message":{"content":[{"type":"tool_use","id":TOOL,"name":"Bash",
                "input":{"command":"sleep 5","run_in_background":true}}]}}))),
        Event::Message(NativeMessage::System(json!({
            "type":"system","subtype":"background_tasks_changed",
            "tasks":[{"task_id":TASK,"run_id":RUN,"task_type":"local_bash",
                "description":"Sleep"}]}))),
        Event::Message(NativeMessage::System(json!({
            "type":"system","subtype":"task_started","task_id":TASK,"run_id":RUN,
            "tool_use_id":TOOL,"task_type":"local_bash","description":"Sleep",
            "is_backgrounded":true}))),
        Event::Message(NativeMessage::User(json!({
            "type":"user","parent_tool_use_id":null,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":TOOL,
                "content":"Command running in background","is_error":false}]},
            "tool_use_result":{"stdout":"","stderr":"","interrupted":false,
                "backgroundTaskId":TASK,"backgroundOutputPath":"/tmp/output"}}))),
        attribution(
            RESULT,
            AttributionStage::Result {
                is_error: false,
                queued_turn_count: Some(0),
            },
        ),
        Event::Message(NativeMessage::Result(json!({
            "type":"result","uuid":RESULT,"subtype":"success","is_error":false,
            "result":"started"}))),
    ]
}

/// The command ends, and the agent starts a turn of its own that asks to run a tool.
fn completion_and_own_turn() -> Vec<Event> {
    vec![
        Event::Message(NativeMessage::System(json!({
            "type":"system","subtype":"task_updated","task_id":TASK,"run_id":RUN,
            "patch":{"status":"completed"}}))),
        Event::Message(NativeMessage::System(json!({
            "type":"system","subtype":"task_notification","task_id":TASK,"run_id":RUN,
            "tool_use_id":TOOL,"status":"completed","summary":"completed (exit code 0)"}))),
        Event::Message(NativeMessage::System(json!({
            "type":"system","subtype":"background_tasks_changed","tasks":[]}))),
        Event::Message(NativeMessage::Assistant(json!({
            "type":"assistant","uuid":"11111111-1111-4111-8111-000000000003",
            "parent_tool_use_id":null,
            "message":{"content":[{"type":"tool_use","id":"toolu_own","name":"Bash",
                "input":{"command":"true"}}]}}))),
        callback("Bash", json!({"command":"true"})),
    ]
}

#[tokio::test]
async fn background_command_keeps_one_recorded_identity_until_the_agents_own_turn() {
    for each_frame_acknowledged in [true, false] {
        let mut host = Host::submitted().await;
        for turn in [foreground_turn(), completion_and_own_turn()] {
            for event in turn {
                host.native(event);
                if each_frame_acknowledged {
                    host.observe().await;
                }
            }
            host.observe().await;
        }
        let work = host.work();
        assert!(work.iter().all(|entry| entry.0 == work[0].0), "{work:?}");
        assert_eq!(
            work.last().map(|entry| (entry.1, entry.2, entry.3)),
            Some((
                true,
                HarnessWorkState::Completed,
                HarnessNotificationState::Observed
            )),
            "{work:?}"
        );
        assert!(host.offers_request("callback"));
    }
}

#[tokio::test]
async fn a_lookup_that_cannot_be_reconciled_does_not_end_observation() {
    let mut host = Host::submitted().await;
    for event in foreground_turn() {
        host.native(event);
        host.observe().await;
    }
    host.corrupt_lookups = true;
    for event in completion_and_own_turn() {
        host.native(event);
        host.observe().await;
    }
    let work = host.work();
    assert!(work.iter().all(|entry| entry.0 == work[0].0), "{work:?}");
    assert!(host.offers_request("callback"));
}
