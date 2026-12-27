//! Bcode's side of the tests: an instance, the plugin and one conversation.

use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HARNESS_SCHEMA_VERSION, HarnessAuthBinding,
    HarnessAuthCustody, HarnessConfigureRequest, HarnessControlRequest, HarnessDeliveryState,
    HarnessExecutionEvent, HarnessFailure, HarnessInstance, HarnessInteraction,
    HarnessModelsRequest, HarnessModelsRequestKind, HarnessModelsResponseKind,
    HarnessNativeVerdict, HarnessNativeVerdictKind as Verdict, HarnessObservation,
    HarnessObservationKind as Kind, HarnessObservationPage, HarnessObserveRequest,
    HarnessOpenRequest, HarnessPlacement, HarnessReceipt, HarnessRecoveryRequest,
    HarnessRecoveryRequestKind, HarnessRequest, HarnessRequestKind, HarnessResponse,
    HarnessResponseValue, HarnessServiceResponseKind as Reply, HarnessSessionBinding,
    HarnessSessionSetting, HarnessSessionTarget, HarnessSubmission,
    HarnessTerminalDisposition as End, HarnessWorkState, MANAGED_TOOL_BRIDGE_VERSION,
    ManagedToolAdvertisement, ManagedToolOperation, ManagedToolOutcome, ManagedToolQueueRequest,
    ManagedToolQueueResponse, ManagedToolQueueScope, ManagedToolResponse,
};
use bcode_opencode_harness_plugin::OpenCodeHarness;
use bcode_plugin_sdk::{
    InvocationHostPort, NativeServiceContext, PluginConfigContext, ServiceBridge,
    ServiceCancellation, ServiceEventEmitter, ServiceRequest, TransientProgressLimits,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Long enough for a loaded machine. A test that passes never waits this long.
pub const PATIENCE: Duration = Duration::from_secs(30);

fn context(config: &Value, state_root: PathBuf) -> NativeServiceContext {
    NativeServiceContext {
        plugin_id: "bcode.opencode-harness".into(),
        request: ServiceRequest {
            interface_id: String::new(),
            operation: String::new(),
            payload: Vec::new(),
        },
        config: PluginConfigContext {
            config: config.clone(),
            state_root: Some(state_root),
            ..PluginConfigContext::default()
        },
        events: ServiceEventEmitter::default(),
        cancellation: ServiceCancellation::default(),
        bridge: ServiceBridge::default(),
        host: InvocationHostPort::default(),
        transient_progress_limits: TransientProgressLimits::default(),
    }
}

/// Bcode's side: an instance with its data directory, and the plugin.
pub struct Bcode {
    pub directory: TempDir,
    pub instance: HarnessInstance,
    pub harness: OpenCodeHarness,
    /// Settings of the plugin.
    pub config: Value,
}

impl Bcode {
    pub fn new(program: &Path) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("opencode");
        std::fs::create_dir(&data).unwrap();
        let data = data.to_str().unwrap().to_owned();
        let instance = HarnessInstance {
            instance_id: "opencode".into(),
            plugin_id: "bcode.opencode-harness".into(),
            executable: program.to_str().unwrap().into(),
            config_namespace: data.clone(),
            auth: HarnessAuthBinding {
                provider_id: "bcode.opencode".into(),
                profile: "native".into(),
                credential_namespace: data,
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        Self {
            directory,
            instance,
            harness: OpenCodeHarness::default(),
            config: Value::Null,
        }
    }

    fn context(&self) -> NativeServiceContext {
        context(&self.config, self.directory.path().join("state"))
    }

    /// Set a switch of the instance in the plugin's settings.
    pub fn switch_on(&mut self, setting: &str) {
        self.config = json!({"instances": {"opencode": {
            "executable": self.instance.executable,
            "data_dir": self.instance.config_namespace,
            setting: true,
        }}});
    }

    /// Whether OpenCode counts any session as running.
    pub fn has_claim(&self) -> bool {
        let sessions = self.json("sessions.json");
        sessions.as_object().unwrap().values().any(|session| {
            let at = |key: &str| session["time"][key].as_u64().unwrap_or_default();
            at("busy") > at("idle")
        })
    }

    /// Bcode starts again and remembers nothing.
    pub fn restart(&mut self) {
        self.harness.release();
        self.harness = OpenCodeHarness::default();
    }

    /// Set something in the stand-in.
    pub fn set(&self, name: &str, value: &str) {
        std::fs::write(self.data(name), value).unwrap();
    }

    pub fn data(&self, name: &str) -> PathBuf {
        Path::new(&self.instance.config_namespace).join(name)
    }

    pub fn json(&self, name: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.data(name)).unwrap()).unwrap()
    }

    /// Bodies of the requests that OpenCode got with `method` on a path that ends with `path`.
    pub fn requests(&self, method: &str, path: &str) -> Vec<Value> {
        std::fs::read_to_string(self.data("requests.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request[0] == method && request[1].as_str().unwrap().ends_with(path))
            .map(|request| request[2].clone())
            .collect()
    }

    pub fn server_runs(&self) -> bool {
        let pid = std::fs::read_to_string(self.data("server.pid")).unwrap();
        std::process::Command::new("sh")
            .args(["-c", "kill -0 \"$1\"", "sh", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    pub fn call(&self, kind: HarnessRequestKind) -> Reply {
        let request = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "request".into(),
            instance: self.instance.clone(),
            kind,
        };
        self.harness.serve(&request, &self.context()).unwrap().kind
    }

    pub fn open_request(&self, generation: u64) -> HarnessOpenRequest {
        HarnessOpenRequest {
            context: None,
            open_id: format!("open-{generation}"),
            session_id: "conversation".into(),
            generation,
            working_directory: self.directory.path().to_str().unwrap().into(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
        }
    }

    pub fn open(&self, request: HarnessOpenRequest) -> Conversation<'_> {
        match self.call(HarnessRequestKind::Open { request }) {
            Reply::Opened { response } => {
                self.conversation(&HarnessSessionTarget::Confirmed { session: response })
            }
            other => panic!("not opened: {other:?}"),
        }
    }

    pub fn conversation(&self, target: &HarnessSessionTarget) -> Conversation<'_> {
        let HarnessSessionTarget::Confirmed { session } = target else {
            panic!("not confirmed: {target:?}");
        };
        Conversation {
            bcode: self,
            binding: session.clone(),
            after: None,
            live: String::new(),
            rules: Vec::new(),
            verdicts: Vec::new(),
        }
    }

    pub fn start(&self) -> Conversation<'_> {
        self.open(self.open_request(1))
    }

    pub fn resume_request(&self, binding: &HarnessSessionBinding) -> HarnessOpenRequest {
        let generation = binding.generation + 1;
        HarnessOpenRequest {
            resume: Some(HarnessSessionBinding {
                generation,
                ..binding.clone()
            }),
            ..self.open_request(generation)
        }
    }

    pub fn models(&self, kind: HarnessModelsRequestKind) -> HarnessModelsResponseKind {
        let request = HarnessModelsRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "models".into(),
            instance: self.instance.clone(),
            kind,
        };
        self.harness
            .serve_models(&request, &self.context())
            .unwrap()
            .kind
    }

    pub fn recovery(
        &self,
        operation: &str,
        kind: HarnessRecoveryRequestKind,
    ) -> Result<(), bcode_opencode_harness_plugin::server::OpenCodeError> {
        let request = HarnessRecoveryRequest {
            schema_version: HARNESS_RECOVERY_SCHEMA_VERSION,
            request_id: "recovery".into(),
            instance: self.instance.clone(),
            kind,
        };
        self.harness
            .recovery_evidence(operation, request, &self.context())
            .map(|_| ())
    }
}

pub struct Conversation<'a> {
    pub bcode: &'a Bcode,
    pub binding: HarnessSessionBinding,
    pub after: Option<String>,
    /// Live text seen so far.
    pub live: String,
    /// What Bcode's rules say about edits: a part of the path and the verdict. Others pass.
    pub rules: Vec<(&'static str, Verdict)>,
    verdicts: Vec<HarnessNativeVerdict>,
}

impl Conversation<'_> {
    pub fn target(&self) -> HarnessSessionTarget {
        HarnessSessionTarget::Confirmed {
            session: self.binding.clone(),
        }
    }

    pub fn submission(&self, id: &str, text: &str) -> HarnessSubmission {
        HarnessSubmission {
            submission_id: id.into(),
            attempt_id: format!("{id}-attempt"),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            text: text.into(),
            placement: HarnessPlacement::NextTurn,
        }
    }

    pub fn steer(&self, id: &str, turn: &str) -> HarnessSubmission {
        HarnessSubmission {
            placement: HarnessPlacement::Steer {
                expected_native_turn_id: turn.into(),
            },
            ..self.submission(id, "say steered")
        }
    }

    pub fn submit(&self, submission: HarnessSubmission) -> Result<HarnessReceipt, HarnessFailure> {
        match self.bcode.call(HarnessRequestKind::Submit {
            target: self.target(),
            submission,
        }) {
            Reply::Receipt { response } => Ok(response),
            Reply::Failure { response } => Err(response),
            other => panic!("no receipt: {other:?}"),
        }
    }

    /// Send a prompt that starts a turn, and return the turn's ID.
    pub fn send(&self, id: &str, text: &str) -> String {
        let receipt = self.submit(self.submission(id, text)).unwrap();
        assert_eq!(receipt.state, HarnessDeliveryState::NativeAccepted);
        receipt.native_request_id.unwrap()
    }

    pub fn page(&mut self) -> HarnessObservationPage {
        let request = HarnessObserveRequest {
            target: self.target(),
            after: self.after.clone(),
            limit: 32,
            wait_millis: 1_000,
            retention: None,
            native_verdicts: std::mem::take(&mut self.verdicts),
        };
        match self.bcode.call(HarnessRequestKind::Observe { request }) {
            Reply::Observations { response } => {
                self.after.clone_from(&response.next_after);
                for update in &response.live {
                    self.live.push_str(&update.text);
                }
                self.verdicts = response
                    .native_calls
                    .iter()
                    .map(|call| {
                        assert_eq!(call.tool_name, "edit");
                        let mut rules = self.rules.iter();
                        let rule = rules.find(|(path, _)| call.input_json.contains(path));
                        let decision = rule.map_or(Verdict::Pass, |(_, verdict)| *verdict);
                        HarnessNativeVerdict {
                            call_id: call.call_id.clone(),
                            decision,
                            reason: (decision == Verdict::Deny).then(|| "rule".to_owned()),
                        }
                    })
                    .collect();
                response
            }
            other => panic!("no observations: {other:?}"),
        }
    }

    /// Observe until one observation fits, and return all up to its page.
    pub fn until(&mut self, found: impl Fn(&Kind) -> bool) -> Vec<Kind> {
        let deadline = Instant::now() + PATIENCE;
        let mut all = Vec::new();
        while !all.iter().any(&found) {
            assert!(Instant::now() < deadline, "missing in {all:#?}");
            let page = self.page();
            all.extend(
                page.observations
                    .into_iter()
                    .map(|seen: HarnessObservation| seen.kind),
            );
        }
        all
    }

    /// Observe until the turn ends.
    pub fn finish(&mut self) -> Vec<Kind> {
        self.until(|kind| matches!(kind, Kind::NativeTurnTerminal { .. }))
    }

    pub fn asked(&mut self) -> HarnessInteraction {
        self.until(|kind| matches!(kind, Kind::Interaction { .. }))
            .into_iter()
            .find_map(|kind| match kind {
                Kind::Interaction { interaction } => Some(interaction),
                _ => None,
            })
            .unwrap()
    }

    pub fn respond(&self, id: &str, to: &HarnessInteraction, value: HarnessResponseValue) -> Reply {
        self.bcode.call(HarnessRequestKind::Respond {
            target: self.target(),
            response: HarnessResponse {
                response_id: id.into(),
                request_id: to.request_id.clone(),
                session_id: self.binding.session_id.clone(),
                generation: self.binding.generation,
                value,
            },
        })
    }

    pub fn control(&self, id: &str, expected: Option<&str>) -> HarnessControlRequest {
        HarnessControlRequest {
            mutation_id: id.into(),
            target: self.target(),
            expected_submission_id: expected.map(str::to_owned),
        }
    }

    pub fn interrupt(&self, id: &str, expected: Option<&str>) {
        let request = self.control(id, expected);
        acknowledged(&self.bcode.call(HarnessRequestKind::Interrupt { request }));
    }

    pub fn close(&self) {
        let request = self.control("close", None);
        acknowledged(&self.bcode.call(HarnessRequestKind::Close { request }));
    }

    pub fn configure(&self, id: &str, setting: HarnessSessionSetting) -> Reply {
        self.bcode.call(HarnessRequestKind::Configure {
            request: HarnessConfigureRequest {
                mutation_id: id.into(),
                target: self.target(),
                setting,
            },
        })
    }
}

pub fn acknowledged(reply: &Reply) {
    assert!(matches!(reply, Reply::Acknowledged { .. }), "{reply:?}");
}

pub fn failure(reply: &Reply) -> HarnessFailure {
    match reply {
        Reply::Failure { response } => *response,
        other => panic!("no failure: {other:?}"),
    }
}

pub const fn approval(approved: bool) -> HarnessResponseValue {
    HarnessResponseValue::Approval {
        approved,
        reason: None,
    }
}

/// Wait until `done`.
pub fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How each submission ended.
pub fn ends(kinds: &[Kind]) -> Vec<(String, End, Option<String>)> {
    kinds
        .iter()
        .filter_map(|kind| match kind {
            Kind::Execution {
                event:
                    HarnessExecutionEvent::SubmissionTerminal {
                        attempt,
                        disposition,
                        output,
                        ..
                    },
            } => Some((attempt.submission_id.clone(), *disposition, output.clone())),
            _ => None,
        })
        .collect()
}

pub fn diagnostics(kinds: &[Kind]) -> Vec<&str> {
    kinds
        .iter()
        .filter_map(|kind| match kind {
            Kind::Diagnostic { code, .. } => Some(code.as_str()),
            _ => None,
        })
        .collect()
}

pub fn tool_output(kinds: &[Kind]) -> (String, bool) {
    kinds
        .iter()
        .find_map(|kind| match kind {
            Kind::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .unwrap()
}

/// Whether a turn that `OpenCode` started itself has this state.
pub fn continuation(wanted: HarnessWorkState) -> impl Fn(&Kind) -> bool {
    move |kind| {
        matches!(
            kind,
            Kind::Execution { event: HarnessExecutionEvent::Continuation { state, .. } }
                if *state == wanted
        )
    }
}

pub fn is_withdrawn(kind: &Kind) -> bool {
    matches!(kind, Kind::InteractionWithdrawn { .. })
}

pub fn question_tool() -> ManagedToolAdvertisement {
    ManagedToolAdvertisement {
        canonical_name: "question".into(),
        wire_name: "question".into(),
        description: "Ask the user".into(),
        input_schema: json!({"type": "object", "properties": {}}),
    }
}

/// The next request from the tool queue, answered with `outcome`.
pub fn next_tool_request(
    bcode: &Bcode,
    scope: &ManagedToolQueueScope,
    outcome: impl FnOnce(&ManagedToolOperation) -> Option<ManagedToolOutcome>,
) -> ManagedToolOperation {
    let deadline = Instant::now() + PATIENCE;
    let request = loop {
        let drained = bcode.harness.tool_queue(ManagedToolQueueRequest::Drain {
            scope: scope.clone(),
            wait_millis: 0,
        });
        let ManagedToolQueueResponse::Requests { mut requests } = drained else {
            panic!("no requests: {drained:?}");
        };
        if let Some(request) = requests.pop() {
            break request;
        }
        assert!(Instant::now() < deadline, "no request arrived");
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(outcome) = outcome(&request.operation) {
        let completed = bcode.harness.tool_queue(ManagedToolQueueRequest::Complete {
            scope: scope.clone(),
            response: ManagedToolResponse {
                version: MANAGED_TOOL_BRIDGE_VERSION,
                request_id: request.request_id,
                outcome,
            },
        });
        assert_eq!(completed, ManagedToolQueueResponse::Completed);
    }
    request.operation
}

pub fn prepared(operation: &ManagedToolOperation) -> Option<ManagedToolOutcome> {
    match operation {
        ManagedToolOperation::Prepare { invocation_id, .. } => Some(ManagedToolOutcome::Prepared {
            invocation_id: invocation_id.clone(),
            preparation_sha256: "b".repeat(64),
        }),
        other => panic!("not prepared: {other:?}"),
    }
}
