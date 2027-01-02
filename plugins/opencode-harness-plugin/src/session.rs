//! One conversation with `OpenCode`: `harness/v1` operations on a private server.
use crate::display::{Display, bounded_id, truncate, usage};
use crate::edits::Edits;
use crate::forms::{Answered, Form};
use crate::models::ModelRef;
use crate::permissions::{Verdict, read_ask, verdict};
use crate::retention::Retention;
use crate::server::{
    CallError, Launch, OpenCodeError, PLUGIN_ID, Server, Wake, base_config, lifted_questions,
    modelless_config,
};
use bcode_harness_mcp_bridge::{McpBridgeServer, Queue, SERVER_NAME};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HARNESS_USAGE_LIMIT_DIAGNOSTIC, HarnessActivity, HarnessApprovalInput,
    HarnessAttemptIdentity, HarnessAttention, HarnessCompleteness, HarnessConnectivity,
    HarnessContinuation, HarnessDeliveryState, HarnessExecutionEvent, HarnessExecutionStatus,
    HarnessInstance, HarnessInteraction, HarnessInteractionKind, HarnessLiveStream,
    HarnessLiveUpdate, HarnessNativeCall, HarnessNativeVerdict, HarnessNotificationState,
    HarnessObservation, HarnessObservationKind, HarnessOpenRequest, HarnessPermissionMode,
    HarnessPlacement, HarnessReceipt, HarnessResponse, HarnessResponseValue,
    HarnessRetentionContext, HarnessRetentionPage, HarnessSessionBinding, HarnessSessionSetting,
    HarnessSubmission, HarnessTerminalDisposition, HarnessUsageLimit, HarnessWorkKind,
    HarnessWorkState, MAX_HARNESS_APPROVAL_INPUT_BYTES, MAX_HARNESS_ITEMS,
    MAX_HARNESS_PREVIEW_BYTES, MAX_HARNESS_WIRE_BYTES, NATIVE_CONTEXT_NAMESPACE,
};
use bcode_plugin_sdk::harness::RetryMemory;
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Submissions and answers remembered for a retry.
const MAX_REMEMBERED: usize = 64;
/// Events read at once.
const MAX_EVENTS: usize = 512;
/// Subagents that are followed.
const MAX_SUBAGENTS: usize = 256;
/// How long `OpenCode` may take to connect to Bcode's tools.
const TOOLS_PATIENCE: Duration = Duration::from_secs(5);
/// How long an interrupt is repeated for a turn that `OpenCode` is only about to start.
const INTERRUPT_PATIENCE: Duration = Duration::from_secs(1);
/// Key of the instruction entry that carries Bcode's instructions.
const INSTRUCTIONS_KEY: &str = "bcode";
/// Agent that `OpenCode` runs in plan mode.
const PLAN_AGENT: &str = "plan";
/// How long the turn and its subagents may take to stop before their server ends.
const STOP_PATIENCE: Duration = Duration::from_millis(1_500);
/// Wait between two looks whether something has stopped.
const STOP_POLL: Duration = Duration::from_millis(50);
/// How long before `busy` `OpenCode` notes that it goes on with a turn, in milliseconds.
const JUST_BEFORE: u64 = 10_000;
/// How long the turns that a crash cut off may take to end.
const SETTLE_PATIENCE: Duration = Duration::from_secs(5);
/// What `OpenCode`'s conversation says where a crash cut it off.
const CUT_OFF: &str = "The server ended while this was running. Nothing continues it by itself.";
/// Longest summary in an approval's question.
const MAX_SUMMARY_BYTES: usize = 400;

/// What to open.
pub struct Opening<'a> {
    /// The program and its place.
    pub launch: &'a Launch,
    /// Instance that the conversation belongs to.
    pub instance: &'a HarnessInstance,
    /// The host's request.
    pub open: &'a HarnessOpenRequest,
    /// Agent from Bcode's configuration. Without one, `OpenCode`'s own default is used.
    pub agent: Option<&'a str>,
    /// Model that the user selected.
    pub model: Option<&'a str>,
    /// Queue of the calls of Bcode's tools.
    pub queue: Arc<Mutex<Queue>>,
}

/// A prompt that `OpenCode` took, until its turn ends.
struct Sent {
    attempt: HarnessAttemptIdentity,
    message_id: String,
    /// The turn it belongs to: its own, or the one it steers.
    turn_id: String,
    /// The model got it.
    delivered: bool,
}

/// One execution of the conversation's own session.
struct Turn {
    /// The first prompt's message ID, or an ID made for a turn that `OpenCode` started by itself.
    id: String,
    /// Started by a prompt from Bcode.
    own: bool,
    started: bool,
    /// The last text the agent wrote.
    text: Option<String>,
}

struct Subagent {
    label: String,
    /// The run in progress: its work ID and the prompt that it belongs to.
    run: Option<(String, Option<HarnessAttemptIdentity>)>,
    runs: u32,
}

/// Something that `OpenCode` asks the user.
pub(crate) struct Request {
    pub(crate) asked: Asked,
    /// Session that asks: the conversation's own, or one of its subagents.
    session: String,
    pub(crate) interaction: HarnessInteraction,
    /// The whole input, if the preview is shortened.
    whole_input: Option<String>,
}

pub(crate) enum Asked {
    Permission {
        id: String,
        call_id: Option<String>,
        action: String,
        resources: Vec<String>,
    },
    Form(Form),
}

/// A conversation with `OpenCode` on its own server.
pub struct Session {
    server: Server,
    bridge: Option<McpBridgeServer>,
    binding: HarnessSessionBinding,
    directory: String,
    /// Agent outside plan mode.
    agent: String,
    /// Kept here and not in `OpenCode`, so that it holds for every subagent too, whenever that one
    /// was started.
    mode: HarnessPermissionMode,
    /// Rules of the plan agent, once plan mode was chosen.
    plan_rules: Vec<Value>,
    /// Wire names of Bcode's tools.
    tools: Vec<String>,
    model: Option<String>,
    turn: Option<Turn>,
    sent: Vec<Sent>,
    subagents: BTreeMap<String, Subagent>,
    /// Inputs of the tool calls that subagents run, for their permission requests.
    subagent_calls: BTreeMap<String, Value>,
    requests: BTreeMap<String, Request>,
    /// Edits that the mode accepts, waiting for what Bcode's rules say.
    edits: Edits,
    submissions: RetryMemory<(HarnessSubmission, HarnessReceipt)>,
    responses: RetryMemory<(HarnessResponse, Result<(), OpenCodeError>)>,
    display: Display,
    retention: Retention,
    staged: VecDeque<HarnessObservation>,
    observation_seq: u64,
    notices: BTreeSet<&'static str>,
    lost: bool,
    gap: bool,
    /// The server is being ended.
    ending: bool,
}

/// A stable ID for the same input, in the form that `OpenCode` wants.
fn derived_id(prefix: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    digest
        .iter()
        .take(16)
        .fold(prefix.to_owned(), |id, byte| format!("{id}{byte:02x}"))
}

/// The agent to use, out of `agents`: `wanted`, or else what `OpenCode` would take.
fn choose_agent(
    agents: &[Value],
    wanted: Option<&str>,
    default: Option<&str>,
) -> Result<String, OpenCodeError> {
    let usable = |id: &str| {
        agents.iter().any(|agent| {
            agent["id"] == id && agent["mode"] != "subagent" && agent["hidden"] != true
        })
    };
    if let Some(wanted) = wanted {
        return usable(wanted)
            .then(|| wanted.to_owned())
            .ok_or(OpenCodeError::Rejected);
    }
    default
        .into_iter()
        .chain(["build"])
        .find(|id| usable(id))
        .or_else(|| {
            agents
                .iter()
                .filter_map(|agent| agent["id"].as_str())
                .find(|id| usable(id))
        })
        .map(str::to_owned)
        .ok_or(OpenCodeError::Rejected)
}

fn rules_of<'a>(agents: &'a [Value], agent: &str) -> Option<&'a [Value]> {
    let agent = agents.iter().find(|known| known["id"] == agent)?;
    agent["permissions"].as_array().map(Vec::as_slice)
}

/// Whether `OpenCode` counts `session` as running. After a crash it still does, and its shared
/// background service then goes on with the session.
fn is_claimed(session: &Value) -> bool {
    let at = |key: &str| session["time"][key].as_u64();
    at("busy").is_some_and(|busy| at("idle").is_none_or(|idle| busy > idle))
}

/// Every subagent session below `root`, as `OpenCode` lists them.
fn descendants(server: &Server, root: &str) -> Result<Vec<Value>, OpenCodeError> {
    let mut found: Vec<Value> = Vec::new();
    let mut parents = VecDeque::from([root.to_owned()]);
    while let Some(parent) = parents.pop_front() {
        let limit = (MAX_SUBAGENTS - found.len()).to_string();
        let children = server
            .get(
                "/api/session",
                &[("parentID", parent.as_str()), ("limit", &limit)],
            )
            .map_err(CallError::read)?;
        for child in children["data"].as_array().into_iter().flatten() {
            if let Some(id) = bounded_id(&child["id"]) {
                parents.push_back(id.to_owned());
                found.push(child.clone());
            }
        }
        if found.len() >= MAX_SUBAGENTS {
            break;
        }
    }
    found.truncate(MAX_SUBAGENTS);
    Ok(found)
}

/// The agent that the user's `OpenCode` configuration names as default. Later documents win.
fn default_agent(documents: &Value) -> Option<&str> {
    let mut documents = documents.as_array().into_iter().flatten().rev();
    documents.find_map(|document| document["info"]["default_agent"].as_str())
}

fn same_directory(left: &str, right: &str) -> bool {
    left == right
        || matches!(
            (std::fs::canonicalize(left), std::fs::canonicalize(right)),
            (Ok(left), Ok(right)) if left == right
        )
}

/// Serve Bcode's tools to `server`. They are added while it runs, because the commands that
/// `OpenCode` runs can read its configuration, but must not get the key to these tools.
fn offer_tools(
    server: &Server,
    directory: &str,
    queue: Arc<Mutex<Queue>>,
) -> Result<McpBridgeServer, OpenCodeError> {
    let bridge = McpBridgeServer::start(queue).map_err(|_| OpenCodeError::Disconnected)?;
    let config = json!({ "config": {
        "type": "remote",
        "url": bridge.url(),
        "headers": { "Authorization": bridge.authorization() },
        "oauth": false,
        "codemode": false,
        // A tool may wait for the user. Bcode bounds its own calls.
        "timeout": { "execution": 86_400_000 },
    }});
    server
        .call(
            Method::PUT,
            &format!("/api/experimental/mcp/{SERVER_NAME}"),
            &[("location[directory]", directory)],
            Some(&config),
        )
        .map_err(CallError::mutation)?;
    Ok(bridge)
}

/// Opening that did not fail yet: what is known before the session exists.
struct Prepared {
    server: Server,
    bridge: Option<McpBridgeServer>,
    agent: String,
    tools: Vec<String>,
    model: Option<ModelRef>,
    /// Policies of the user that let calls run without a question.
    lifted: Vec<String>,
}

impl Prepared {
    fn new(opening: &Opening) -> Result<Self, OpenCodeError> {
        let open = opening.open;
        let directory = open.working_directory.as_str();
        if !Path::new(directory).is_dir() {
            return Err(OpenCodeError::Configuration);
        }
        let tools: Vec<String> = open
            .bridged_tools
            .iter()
            .map(|tool| tool.wire_name.clone())
            .collect();
        let server = Server::start(opening.launch, &base_config(opening.launch, &tools))?;
        if let Some(binding) = &open.resume
            && semver::Version::parse(&binding.native_version)
                .ok()
                .is_none_or(|recorded| recorded > *server.version())
        {
            // An older OpenCode may misread what a newer one stored.
            return Err(OpenCodeError::Unsupported);
        }
        server.follow_events()?;
        let agents = server.agents(directory)?;
        let documents = server
            .get("/api/config", &[("location[directory]", directory)])
            .map_err(CallError::read)?;
        let agent = choose_agent(&agents, opening.agent, default_agent(&documents))?;
        let model = opening
            .model
            .map(|model| ModelRef::find(&server, directory, model))
            .transpose()?;
        let bridge = if tools.is_empty() {
            None
        } else {
            Some(offer_tools(&server, directory, Arc::clone(&opening.queue))?)
        };
        Ok(Self {
            server,
            bridge,
            agent,
            tools,
            model,
            lifted: lifted_questions(&documents),
        })
    }

    fn create(&self, id: &str, directory: &str) -> Result<(), OpenCodeError> {
        let mut body = json!({
            "id": id,
            "location": { "directory": directory },
            "agent": self.agent,
        });
        if let Some(model) = &self.model {
            body["model"] = model.to_value();
        }
        // The ID makes this safe to repeat: OpenCode answers with the session that has it.
        let created = self
            .server
            .post("/api/session", &body)
            .or_else(|_| self.server.post("/api/session", &body))
            .map_err(CallError::mutation)?;
        if created["data"]["id"] != id {
            return Err(OpenCodeError::Protocol);
        }
        self.apply(id)
    }

    /// Returns whether `OpenCode` has the conversation in this database.
    fn resume(&self, id: &str, directory: &str) -> Result<bool, OpenCodeError> {
        let found = match self.server.get(&format!("/api/session/{id}"), &[]) {
            Err(CallError::Refused(404)) => return Ok(false),
            found => found.map_err(CallError::read)?,
        };
        let place = found["data"]["location"]["directory"]
            .as_str()
            .ok_or(OpenCodeError::Protocol)?;
        if found["data"]["id"] != id || !same_directory(place, directory) {
            return Err(OpenCodeError::Rejected);
        }
        self.apply(id).map(|()| true)
    }

    /// Set what a session that existed before may have otherwise.
    fn apply(&self, id: &str) -> Result<(), OpenCodeError> {
        let session = format!("/api/session/{id}");
        self.server
            .post(&format!("{session}/agent"), &json!({ "agent": self.agent }))
            .map_err(CallError::mutation)?;
        if let Some(model) = &self.model {
            self.server
                .post(
                    &format!("{session}/model"),
                    &json!({ "model": model.to_value() }),
                )
                .map_err(CallError::mutation)?;
        }
        Ok(())
    }
}

impl Session {
    /// Start a server and create or resume the session of `opening`.
    ///
    /// The session's ID comes from the host's open request, so repeating an open whose answer was
    /// lost finds the same session instead of making another.
    ///
    /// # Errors
    /// * `Unsupported` for a version that this adapter does not work with, or an older one than
    ///   the conversation was held with.
    /// * `Rejected` if `OpenCode` has no such agent or model, or the conversation is of another
    ///   project. A conversation that is not in the database opens as an ended one that says so.
    /// * `Configuration` for unusable paths, and otherwise as [`Server::start`].
    pub fn open(opening: &Opening) -> Result<Self, OpenCodeError> {
        let open = opening.open;
        let directory = open.working_directory.clone();
        let prepared = Prepared::new(opening)?;
        let mut found = true;
        let binding = if let Some(binding) = &open.resume {
            found = prepared.resume(&binding.native_session_id, &directory)?;
            binding.clone()
        } else {
            let id = derived_id("ses_", &[&open.session_id, &open.open_id]);
            prepared.create(&id, &directory)?;
            HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: open.session_id.clone(),
                instance_id: opening.instance.instance_id.clone(),
                native_session_id: id,
                native_version: prepared.server.version().to_string(),
                generation: open.generation,
            }
        };
        let mut session = Self {
            server: prepared.server,
            bridge: prepared.bridge,
            binding,
            directory,
            agent: prepared.agent,
            mode: HarnessPermissionMode::Default,
            plan_rules: Vec::new(),
            tools: prepared.tools,
            model: None,
            turn: None,
            sent: Vec::new(),
            subagents: BTreeMap::new(),
            subagent_calls: BTreeMap::new(),
            requests: BTreeMap::new(),
            edits: Edits::default(),
            submissions: RetryMemory::new(MAX_REMEMBERED),
            responses: RetryMemory::new(MAX_REMEMBERED),
            display: Display::default(),
            retention: Retention::default(),
            staged: VecDeque::new(),
            observation_seq: 0,
            notices: BTreeSet::new(),
            lost: false,
            gap: false,
            ending: false,
        };
        if !found {
            session.miss(opening.launch.own_database);
            return Ok(session);
        }
        if !session.asks_for_commands()? {
            session.lose();
            // Nothing was missed.
            session.gap = false;
            return Ok(session);
        }
        session.warn_of_lifted_questions(&prepared.lifted);
        if open.resume.is_some() {
            // First, because whatever wakes the session would take them along.
            session.withdraw_leftovers()?;
            session.settle_crash(opening.launch)?;
        }
        session.set_instructions(open.context.as_ref().map(|context| context.text.as_str()))?;
        session.await_tools()?;
        let info = session
            .server
            .get(&session.path(""), &[])
            .map_err(CallError::read)?;
        session.model = ModelRef::from_value(&info["data"]["model"]).map(|model| model.to_string());
        // The rest of the conversation has no common limit.
        session.server.end_by(None);
        Ok(session)
    }

    /// End a conversation that is not in the database that was opened. The host takes no text with a
    /// failed start.
    fn miss(&mut self, own_database: bool) {
        let (this, change) = if own_database {
            (
                "Bcode's own OpenCode database",
                "remove `own_database = true`",
            )
        } else {
            (
                "the database of your own OpenCode",
                "set `own_database = true`",
            )
        };
        self.diagnose(
            "opencode_conversation_missing",
            format!(
                "This conversation is not in {this}. If it was held in the other one, {change} in the settings of this OpenCode instance to go on with it"
            ),
        );
        self.lose();
        // Nothing was missed.
        self.gap = false;
    }

    /// Say where calls can run without a question, and so without Bcode's rules.
    fn warn_of_lifted_questions(&mut self, lifted: &[String]) {
        if !lifted.is_empty() {
            let named = truncate(&lifted.join("`, `"), MAX_SUMMARY_BYTES).0;
            self.diagnose(
                "opencode_questions_lifted",
                format!(
                    "Your OpenCode configuration has the policy `{named}`. It wins over Bcode's: matching calls run without a question, and Bcode's rules do not see them"
                ),
            );
        }
    }

    /// Whether every command asks, and say why nothing runs if not.
    fn asks_for_commands(&mut self) -> Result<bool, OpenCodeError> {
        let asks = self.server.asks_for_shell(&self.directory)?;
        if !asks {
            self.diagnose(
                "opencode_shell_unasked",
                format!(
                    "OpenCode does not run Bcode's plugin `{PLUGIN_ID}`, without which some commands would run without a question. Bcode therefore starts no turn. If your OpenCode configuration has a `plugin.use` policy that denies this plugin, allow it"
                ),
            );
        }
        Ok(asks)
    }

    fn path(&self, rest: &str) -> String {
        format!("/api/session/{}{rest}", self.binding.native_session_id)
    }

    /// Take back prompts that an earlier process left undelivered. `OpenCode` would give them to
    /// the model together with the next prompt, long after the user sent them.
    fn withdraw_leftovers(&mut self) -> Result<(), OpenCodeError> {
        let inbox = self
            .server
            .get(&self.path("/inbox"), &[])
            .map_err(CallError::read)?;
        let mut withdrawn = 0_usize;
        for item in inbox["data"].as_array().into_iter().flatten() {
            if item["type"] == "user"
                && let Some(id) = bounded_id(&item["id"])
            {
                self.server
                    .call(
                        Method::DELETE,
                        &self.path(&format!("/inbox/{id}")),
                        &[],
                        None,
                    )
                    .map_err(CallError::mutation)?;
                withdrawn += 1;
            }
        }
        if withdrawn > 0 {
            self.diagnose(
                "opencode_undelivered_withdrawn",
                format!(
                    "{withdrawn} message(s) from before the interruption never reached the model and were withdrawn; send them again if they still matter"
                ),
            );
        }
        Ok(())
    }

    /// Learn the subagents of a resumed conversation, and end what a crash left running in
    /// `OpenCode`'s books. Its shared background service, which the user's own `OpenCode` starts,
    /// would go on with it, unseen by Bcode and without its questions.
    ///
    /// A session is released by any end of an execution. `OpenCode` has no call for that, so a second
    /// server that can use no model wakes the session, which fails at once. If the user's own policies
    /// give that server a model, nothing is woken.
    fn settle_crash(&mut self, launch: &Launch) -> Result<(), OpenCodeError> {
        let root = self.binding.native_session_id.clone();
        let children = descendants(&self.server, &root)?;
        let mut claimed = Vec::new();
        for child in &children {
            let Some(id) = bounded_id(&child["id"]) else {
                continue;
            };
            self.know_subagent(id, child);
            if is_claimed(child) {
                claimed.push((id.to_owned(), child["time"]["busy"].as_u64()));
            }
        }
        // The deepest first: the end of a subagent is reported to its parent.
        claimed.reverse();
        let own = self
            .server
            .get(&self.path(""), &[])
            .map_err(CallError::read)?;
        if is_claimed(&own["data"]) {
            claimed.push((root, own["data"]["time"]["busy"].as_u64()));
        }
        let taken_over = claimed.iter().any(|(id, busy)| {
            // Not known: leave it alone.
            self.restarted_at(id).map_or(true, |at| {
                at.zip(*busy)
                    .is_some_and(|(at, busy)| at.saturating_add(JUST_BEFORE) >= busy)
            })
        });
        if taken_over {
            self.diagnose(
                "opencode_taken_over",
                "OpenCode's own background service went on with this conversation after the interruption, outside of Bcode; it may still do so"
                    .to_owned(),
            );
            return Ok(());
        }
        if self.went_on_elsewhere(&children)? {
            self.diagnose(
                "opencode_finished_elsewhere",
                "OpenCode's own background service went on with this conversation after the interruption, outside of Bcode, and is done; Bcode does not show what it did"
                    .to_owned(),
            );
        }
        if !claimed.is_empty() {
            let claimed: Vec<String> = claimed.into_iter().map(|(id, _)| id).collect();
            if !Self::release(launch, &self.directory, &claimed) {
                self.diagnose(
                    "opencode_not_released",
                    "The interrupted turn could not be ended in OpenCode's storage; OpenCode's own background service may go on with it, outside of Bcode"
                        .to_owned(),
                );
                return Ok(());
            }
        }
        // The user's OpenCode does not see what is in Bcode's own database.
        if !launch.own_database {
            self.report_unfinished_subagents();
        }
        Ok(())
    }

    /// When the newest message of `kind` in `session` that `fits` was written.
    fn newest(
        &self,
        session: &str,
        kind: &str,
        fits: impl Fn(&Value) -> bool,
    ) -> Result<Option<u64>, OpenCodeError> {
        let messages = self
            .server
            .get(
                &format!("/api/session/{session}/message"),
                &[("type", kind), ("limit", "200"), ("order", "desc")],
            )
            .map_err(CallError::read)?;
        let messages = messages["data"].as_array().ok_or(OpenCodeError::Protocol)?;
        Ok(messages
            .iter()
            .filter(|message| fits(message))
            .filter_map(|message| message["time"]["created"].as_u64())
            .max())
    }

    /// When `OpenCode`'s background service last continued `session` after a crash. It says so in the
    /// conversation just before it goes on.
    fn restarted_at(&self, session: &str) -> Result<Option<u64>, OpenCodeError> {
        self.newest(session, "synthetic", |message| {
            message["metadata"]["notice"] == "restart"
        })
    }

    /// Whether that service went on with the conversation or one of its `children` since the last
    /// prompt. What it did before that was told when Bcode opened the conversation for the prompt.
    fn went_on_elsewhere(&self, children: &[Value]) -> Result<bool, OpenCodeError> {
        let root = self.binding.native_session_id.as_str();
        let prompted = self.newest(root, "user", |_| true)?;
        let ran_since = children
            .iter()
            .filter(|child| child["time"]["busy"].as_u64() > prompted)
            .filter_map(|child| bounded_id(&child["id"]));
        for session in std::iter::once(root).chain(ran_since) {
            if self
                .restarted_at(session)?
                .is_some_and(|at| Some(at) > prompted)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// End the executions of `sessions` that a crash cut off. Returns whether all of them ended.
    fn release(launch: &Launch, directory: &str, sessions: &[String]) -> bool {
        let Ok(server) = Server::start(launch, &modelless_config(launch)) else {
            return false;
        };
        // The user's configuration may allow a model all the same, and the turn would go on with it.
        if server.offers_no_model(directory) != Ok(true) {
            return false;
        }
        let deadline = Instant::now() + SETTLE_PATIENCE;
        sessions.iter().all(|session| {
            let path = format!("/api/session/{session}");
            if server
                .post(&format!("{path}/synthetic"), &json!({ "text": CUT_OFF }))
                .is_err()
            {
                return false;
            }
            loop {
                match server.get(&path, &[]) {
                    Ok(found) if !is_claimed(&found["data"]) => return true,
                    Ok(_) if Instant::now() < deadline => std::thread::sleep(STOP_POLL),
                    _ => return false,
                }
            }
        })
    }

    /// `OpenCode` also keeps a list of background subagents, and offers no way to end an entry whose
    /// server is gone.
    fn report_unfinished_subagents(&mut self) {
        let jobs = self.server.get(
            "/api/experimental/job",
            &[
                ("sessionID", self.binding.native_session_id.as_str()),
                ("descendants", "true"),
                ("status", "running"),
            ],
        );
        let unfinished = jobs
            .ok()
            .and_then(|jobs| jobs["data"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter(|job| job["kind"] == "subagent")
            .count();
        if unfinished > 0 {
            self.diagnose(
                "opencode_subagent_unfinished",
                format!(
                    "{unfinished} background subagent(s) were cut off and OpenCode cannot take them back; OpenCode's own background service may go on with them, outside of Bcode"
                ),
            );
        }
    }

    fn set_instructions(&self, text: Option<&str>) -> Result<(), OpenCodeError> {
        let path = format!(
            "/api/experimental/session/{}/instructions/entries/{INSTRUCTIONS_KEY}",
            self.binding.native_session_id
        );
        let body = text.map(|text| json!({ "value": text }));
        let method = if body.is_some() {
            Method::PUT
        } else {
            Method::DELETE
        };
        let result = self.server.call(method, &path, &[], body.as_ref());
        match result {
            // There was no entry.
            Err(CallError::Refused(404)) if text.is_none() => Ok(()),
            other => other.map(|_| ()).map_err(CallError::mutation),
        }
    }

    fn await_tools(&mut self) -> Result<(), OpenCodeError> {
        if self.bridge.is_none() {
            return Ok(());
        }
        let connected =
            self.server
                .settled("/api/mcp", &self.directory, TOOLS_PATIENCE, |servers| {
                    let server = servers
                        .iter()
                        .find(|server| server["name"] == SERVER_NAME)?;
                    match server["status"]["status"].as_str() {
                        Some("connected") => Some(true),
                        Some("failed") => Some(false),
                        _ => None,
                    }
                });
        match connected {
            Ok(true) => Ok(()),
            Ok(false) | Err(OpenCodeError::Rejected) => {
                self.diagnose(
                    "opencode_tools_unavailable",
                    "OpenCode did not connect to Bcode's tools; they are missing in this conversation"
                        .to_owned(),
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// The confirmed session.
    #[must_use]
    pub const fn binding(&self) -> &HarnessSessionBinding {
        &self.binding
    }

    /// The model of the next turn, if `OpenCode` named it.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Set once the server process ended.
    #[must_use]
    pub fn reap_flag(&self) -> Arc<AtomicBool> {
        self.server.reap_flag()
    }

    /// Wakes when something may have changed.
    #[must_use]
    pub fn wake(&self) -> Wake {
        self.server.wake()
    }

    /// Whether the server still runs and is followed.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        !self.lost && self.server.is_running()
    }

    /// Whether observations are ready, or live text nears its bound.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.staged.is_empty()
            || self.gap
            || self.display.live_near_capacity()
            || self.edits.unoffered()
    }

    /// Whether live text waits.
    #[must_use]
    pub fn live_pending(&self) -> bool {
        self.display.live_pending()
    }

    /// Take the waiting live text.
    pub fn take_live(&mut self) -> Vec<HarnessLiveUpdate> {
        self.display.take_live()
    }

    /// Take the host's acknowledgement of a page.
    ///
    /// # Errors
    /// See [`Retention::apply`].
    pub fn apply_retention(
        &mut self,
        context: &HarnessRetentionContext,
    ) -> Result<(), OpenCodeError> {
        self.retention
            .apply(context, &self.binding.session_id, self.binding.generation)
    }

    /// Describe the page that delivers `observations`.
    ///
    /// # Errors
    /// See [`Retention::deliver`].
    pub fn retention_page(
        &mut self,
        observations: &[HarnessObservation],
    ) -> Result<HarnessRetentionPage, OpenCodeError> {
        self.retention.deliver(observations)
    }

    /// Stop what runs and end the server. The session stays in `OpenCode`'s storage and can be
    /// resumed.
    pub fn close(&mut self) {
        if let Some(bridge) = self.bridge.take() {
            bridge.end_questions();
        }
        self.end_server();
    }

    /// End the server, after a bounded time in which the turn and its subagents can stop. `OpenCode`
    /// keeps a turn that ends with its server for later: its shared background service would go on
    /// with it, unseen by Bcode and without its questions.
    fn end_server(&mut self) {
        // Reading the events below can ask for the end again.
        if !std::mem::replace(&mut self.ending, true) {
            self.server.end_by(Some(Instant::now() + STOP_PATIENCE));
            self.stop_all();
        }
        self.server.end();
    }

    fn stop_all(&mut self) {
        let root = self.binding.native_session_id.clone();
        let mut quiet = false;
        while self.server.can_be_asked() {
            while let Some(event) = self.server.next_event() {
                self.event(&event);
            }
            let mut running = false;
            let subagents: Vec<String> = self
                .subagents
                .iter()
                .filter(|(_, subagent)| subagent.run.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            for session in subagents.iter().chain([&root]) {
                let Ok(found) = self.server.get(&format!("/api/session/{session}"), &[]) else {
                    return;
                };
                if is_claimed(&found["data"]) {
                    running = true;
                    if self.stop(session).is_err() {
                        return;
                    }
                }
            }
            // The end of a subagent can wake its parent, so one quiet look is not enough.
            if !running && (quiet || subagents.is_empty() && self.turn.is_none()) {
                return;
            }
            quiet = !running;
            std::thread::sleep(STOP_POLL);
        }
    }

    /// Send a prompt, once.
    ///
    /// `OpenCode` takes each message ID only once, and the ID comes from the submission's own, so
    /// not even a second process sends the same submission again. A retry gets the first receipt.
    ///
    /// # Errors
    /// * `Stale` for another session or generation, or a submission ID with other content.
    /// * `Busy` for a new turn while one runs or asks something.
    /// * `Bounds` if too many submissions have an open outcome.
    /// * `Disconnected` if the server is gone. Nothing was sent.
    pub fn submit(
        &mut self,
        submission: &HarnessSubmission,
    ) -> Result<HarnessReceipt, OpenCodeError> {
        self.binding
            .validate_owner(&submission.session_id, submission.generation)
            .map_err(|_| OpenCodeError::Stale)?;
        if let Some((known, receipt)) = self.submissions.get(&submission.submission_id) {
            return if known == submission {
                Ok(receipt.clone())
            } else {
                Err(OpenCodeError::Stale)
            };
        }
        self.pump();
        if !self.is_connected() {
            return Err(OpenCodeError::Disconnected);
        }
        if !self.asks_for_commands()? {
            return Err(OpenCodeError::Disconnected);
        }
        let message_id = derived_id(
            "msg_",
            &[
                &submission.session_id,
                &submission.submission_id,
                &submission.attempt_id,
            ],
        );
        let receipt = |state| HarnessReceipt {
            submission_id: submission.submission_id.clone(),
            attempt_id: submission.attempt_id.clone(),
            session_id: submission.session_id.clone(),
            generation: submission.generation,
            state,
            native_request_id: Some(message_id.clone()),
        };
        let (delivery, turn_id) = match &submission.placement {
            HarnessPlacement::NextTurn => match &self.turn {
                Some(turn) if turn.own => return Err(OpenCodeError::Busy),
                _ if !self.sent.is_empty() => return Err(OpenCodeError::Busy),
                // OpenCode works on its own, for example on what a subagent brought back. The
                // prompt gets a turn after that.
                Some(_) => ("queue", message_id.clone()),
                None => ("steer", message_id.clone()),
            },
            HarnessPlacement::Steer {
                expected_native_turn_id,
            } => match &self.turn {
                Some(turn) if turn.id == *expected_native_turn_id => ("steer", turn.id.clone()),
                _ => return Ok(receipt(HarnessDeliveryState::Rejected)),
            },
        };
        let uncertain = receipt(HarnessDeliveryState::Uncertain);
        if !self
            .submissions
            .begin(&submission.submission_id, (submission.clone(), uncertain))
        {
            return Err(OpenCodeError::Bounds);
        }
        // Known before it is sent, so that the events about it find it.
        self.sent.push(Sent {
            attempt: HarnessAttemptIdentity {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
            },
            message_id: message_id.clone(),
            turn_id: turn_id.clone(),
            delivered: false,
        });
        let state = self.send(&message_id, &submission.text, delivery);
        let accepted = state == HarnessDeliveryState::NativeAccepted;
        if !accepted {
            self.sent.retain(|sent| sent.message_id != message_id);
        } else if submission.placement == HarnessPlacement::NextTurn {
            self.push(HarnessObservationKind::SubmissionAccepted {
                submission_id: submission.submission_id.clone(),
                attempt_id: submission.attempt_id.clone(),
                native_turn_id: turn_id.clone(),
            });
            if self.turn.is_none() {
                self.turn = Some(Turn {
                    id: turn_id,
                    own: true,
                    started: false,
                    text: None,
                });
            }
        }
        let receipt = receipt(state);
        self.submissions.settle(
            &submission.submission_id,
            (submission.clone(), receipt.clone()),
        );
        Ok(receipt)
    }

    /// Whether `OpenCode` has the message `id`, delivered or not. `None` if it does not say.
    fn has_message(&self, id: &str) -> Option<bool> {
        // A message moves from the inbox to the conversation. Looked for in this order, it cannot
        // be missed because it moves in between.
        let inbox = self.server.get(&self.path("/inbox"), &[]).ok();
        let waits = inbox
            .as_ref()
            .and_then(|inbox| inbox["data"].as_array())
            .map(|items| items.iter().any(|item| item["id"] == id));
        if waits == Some(true) || self.is_delivered(id)? {
            return Some(true);
        }
        waits
    }

    fn is_delivered(&self, id: &str) -> Option<bool> {
        match self.server.get(&self.path(&format!("/message/{id}")), &[]) {
            Ok(_) => Some(true),
            Err(CallError::Refused(404)) => Some(false),
            Err(_) => None,
        }
    }

    fn send(&mut self, id: &str, text: &str, delivery: &str) -> HarnessDeliveryState {
        match self.has_message(id) {
            Some(false) => {}
            // An earlier process sent it. What became of it is not known here.
            Some(true) => return HarnessDeliveryState::Uncertain,
            // Nothing was sent.
            None => return HarnessDeliveryState::Rejected,
        }
        let body = json!({ "id": id, "text": text, "delivery": delivery });
        match self.server.post(&self.path("/prompt"), &body) {
            Ok(answer) if answer["data"]["id"] == id => HarnessDeliveryState::NativeAccepted,
            Err(CallError::Refused(_)) => HarnessDeliveryState::Rejected,
            Ok(_) | Err(CallError::Lost) => {
                if self.has_message(id) == Some(true) {
                    return HarnessDeliveryState::NativeAccepted;
                }
                // It may still arrive. Without the server it cannot start behind Bcode's back.
                self.end_server();
                HarnessDeliveryState::Uncertain
            }
        }
    }

    /// Answer a permission request or a question.
    ///
    /// Permission is given for the one call only. An answer that says nothing is a refusal.
    ///
    /// # Errors
    /// * `Stale` for another session or generation, a request that is no longer open, or a
    ///   response ID with other content.
    /// * `Protocol` for an answer that does not fit the request, which stays open.
    /// * `Disconnected` if the server is gone, and `Uncertain` if its answer was lost.
    pub fn respond(&mut self, response: &HarnessResponse) -> Result<(), OpenCodeError> {
        self.binding
            .validate_owner(&response.session_id, response.generation)
            .map_err(|_| OpenCodeError::Stale)?;
        if let Some((known, outcome)) = self.responses.get(&response.response_id) {
            return if known == response {
                *outcome
            } else {
                Err(OpenCodeError::Stale)
            };
        }
        self.pump();
        if !self.is_connected() {
            return Err(OpenCodeError::Disconnected);
        }
        let request = self
            .requests
            .get_mut(&response.request_id)
            .ok_or(OpenCodeError::Stale)?;
        response
            .validate_for(&request.interaction)
            .map_err(|_| OpenCodeError::Protocol)?;
        let of_session = format!("/api/session/{}", request.session);
        let (method, path, body, next) = match &mut request.asked {
            Asked::Permission { id, .. } => {
                let mut body = json!({ "decision": "reject" });
                if let HarnessResponseValue::Approval { approved, reason } = &response.value {
                    if *approved {
                        body["decision"] = json!("once");
                    }
                    if let Some(reason) = reason {
                        body["message"] = json!(reason);
                    }
                }
                let path = format!("{of_session}/permission/{id}/reply");
                (Some(Method::POST), path, Some(body), false)
            }
            Asked::Form(form) if response.value == HarnessResponseValue::Cancel => {
                let path = format!("{of_session}/form/{}", form.id);
                (Some(Method::DELETE), path, None, false)
            }
            Asked::Form(form) => match form.answer(&response.value) {
                Answered::Unfit => return Err(OpenCodeError::Protocol),
                Answered::More => (None, String::new(), None, true),
                Answered::Complete(answer) => {
                    let path = format!("{of_session}/form/{}/reply", form.id);
                    let body = json!({ "answer": answer });
                    (Some(Method::POST), path, Some(body), false)
                }
            },
        };
        let uncertain = (response.clone(), Err(OpenCodeError::Uncertain));
        if !self.responses.begin(&response.response_id, uncertain) {
            return Err(OpenCodeError::Bounds);
        }
        // Answered from here on: an answer whose outcome is unclear is not given again.
        let request = self.requests.remove(&response.request_id);
        if next
            && let Some(Request {
                asked: Asked::Form(form),
                ..
            }) = request
        {
            self.ask_form(form);
        }
        let outcome = match method {
            None => Ok(()),
            Some(method) => match self.server.call(method, &path, &[], body.as_ref()) {
                Ok(_) => Ok(()),
                Err(CallError::Refused(404 | 409)) => Err(OpenCodeError::Stale),
                Err(error) => Err(error.mutation()),
            },
        };
        if outcome == Err(OpenCodeError::Uncertain) {
            // OpenCode may wait forever. Ending it ends the wait.
            self.end_server();
        } else {
            self.responses
                .settle(&response.response_id, (response.clone(), outcome));
        }
        outcome
    }

    /// Stop the running turn and its subagents. The end is observed later.
    ///
    /// Nothing is stopped if nothing runs, or if `expected_submission_id` names a submission
    /// whose turn is over.
    ///
    /// # Errors
    /// * `Disconnected` if the server is gone.
    /// * `Uncertain` if it is not known whether `OpenCode` got the request.
    pub fn interrupt(&mut self, expected_submission_id: Option<&str>) -> Result<(), OpenCodeError> {
        self.pump();
        if !self.is_connected() {
            return Err(OpenCodeError::Disconnected);
        }
        if let Some(expected) = expected_submission_id
            && !self
                .sent
                .iter()
                .any(|sent| sent.attempt.submission_id == expected)
        {
            return Ok(());
        }
        let running: Vec<String> = self
            .subagents
            .iter()
            .filter(|(_, subagent)| subagent.run.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for subagent in &running {
            self.stop(subagent)?;
        }
        if self.turn.is_some()
            && let Some(bridge) = &self.bridge
        {
            bridge.end_questions();
        }
        let id = self.binding.native_session_id.clone();
        let wake = self.wake();
        let deadline = Instant::now() + INTERRUPT_PATIENCE;
        while Instant::now() < deadline {
            // Counted before the look, so that nothing that comes meanwhile is slept through.
            let seen = wake.seen();
            self.pump();
            // Without a turn, one still begins if a subagent was stopped: OpenCode tells the agent.
            let waits = self.turn.is_some() || !self.sent.is_empty();
            if !waits && running.is_empty() {
                break;
            }
            if waits && self.stop(&id)? {
                break;
            }
            // The turn is over, or OpenCode has not started it yet.
            let _ = wake.wait_changed(seen, INTERRUPT_PATIENCE / 20);
        }
        Ok(())
    }

    fn stop(&self, session: &str) -> Result<bool, OpenCodeError> {
        let path = format!("/api/session/{session}/interrupt");
        match self.server.post(&path, &json!({})) {
            Ok(answer) => Ok(answer["interrupted"] == true),
            Err(error) => Err(error.mutation()),
        }
    }

    /// Change the model or the permission mode from the next model call on.
    ///
    /// # Errors
    /// * `Rejected` for a model that `OpenCode` does not offer.
    /// * `Unsupported` for plan mode without a `plan` agent.
    /// * `Disconnected` if the server is gone, and `Uncertain` if its answer was lost.
    pub fn configure(&mut self, setting: &HarnessSessionSetting) -> Result<(), OpenCodeError> {
        if !self.is_connected() {
            return Err(OpenCodeError::Disconnected);
        }
        match setting {
            HarnessSessionSetting::Model { model_id } => {
                let model = ModelRef::find(&self.server, &self.directory, model_id)?;
                self.server
                    .post(&self.path("/model"), &json!({ "model": model.to_value() }))
                    .map_err(CallError::mutation)?;
                self.model = Some(model.to_string());
            }
            HarnessSessionSetting::PermissionMode { mode } => {
                self.change_mode(*mode)?;
            }
        }
        Ok(())
    }

    /// The mode is applied to each request as it comes, from whatever agent. `OpenCode` only learns
    /// which agent the conversation itself uses.
    fn change_mode(&mut self, mode: HarnessPermissionMode) -> Result<(), OpenCodeError> {
        let before = self.mode;
        let agent = if mode == HarnessPermissionMode::Plan {
            let agents = self.server.agents(&self.directory)?;
            self.plan_rules = rules_of(&agents, PLAN_AGENT)
                .ok_or(OpenCodeError::Unsupported)?
                .to_vec();
            PLAN_AGENT.to_owned()
        } else {
            self.agent.clone()
        };
        // The stricter of both modes holds until OpenCode has confirmed.
        self.mode = if [before, mode].contains(&HarnessPermissionMode::Plan) {
            HarnessPermissionMode::Plan
        } else {
            HarnessPermissionMode::Default
        };
        match self
            .server
            .post(&self.path("/agent"), &json!({ "agent": agent }))
        {
            Ok(_) => {
                self.mode = mode;
                // Accepted only by the mode before.
                for request in self.edits.take_all() {
                    self.consider(request);
                }
            }
            Err(error @ CallError::Refused(_)) => {
                self.mode = before;
                return Err(error.mutation());
            }
            Err(error) => return Err(error.mutation()),
        }
        if mode == HarnessPermissionMode::Plan {
            // What is already asked and cannot be allowed any more.
            let forbidden: Vec<(String, String, Option<String>)> = self
                .requests
                .values()
                .filter_map(|request| match &request.asked {
                    Asked::Permission {
                        id,
                        call_id,
                        action,
                        resources,
                    } if self.mode_verdict(&request.session, action, resources)
                        == Verdict::Deny =>
                    {
                        Some((request.session.clone(), id.clone(), call_id.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (session, id, call_id) in forbidden {
                if let Some(native_tool_id) = call_id {
                    self.push(
                        bcode_harness_models::HarnessFailureSignal::ToolPermissionRefused {
                            native_tool_id,
                        }
                        .observation(),
                    );
                }
                self.decide(&session, &id, "reject");
            }
        }
        Ok(())
    }

    /// What the permission mode says about a request: it can deny, leave it to the user, or allow it
    /// if Bcode's rules do not deny it.
    fn mode_verdict(&self, session: &str, action: &str, resources: &[String]) -> Verdict {
        match self.mode {
            HarnessPermissionMode::Plan
                if verdict(&self.plan_rules, action, resources) == Verdict::Deny =>
            {
                Verdict::Deny
            }
            HarnessPermissionMode::AcceptEdits
                if action == "edit" && self.rules_allow(session, action, resources) =>
            {
                Verdict::Allow
            }
            _ => Verdict::Ask,
        }
    }

    /// Whether the rules of the agent that asks allow this without a question. `OpenCode` asks in
    /// either case.
    fn rules_allow(&self, session: &str, action: &str, resources: &[String]) -> bool {
        let Ok(found) = self.server.get(&format!("/api/session/{session}"), &[]) else {
            return false;
        };
        let Ok(agents) = self.server.agents(&self.directory) else {
            return false;
        };
        let agent = found["data"]["agent"].as_str().unwrap_or_default();
        rules_of(&agents, agent).is_some_and(|rules| {
            let of_session = found["data"]["permissions"].as_array();
            let rules: Vec<Value> = rules
                .iter()
                .chain(of_session.into_iter().flatten())
                .cloned()
                .collect();
            verdict(&rules, action, resources) == Verdict::Allow
        })
    }

    /// The accepted edits that Bcode's rules have to judge first, for the next page.
    pub fn native_calls(&mut self) -> Vec<HarnessNativeCall> {
        self.edits.offer()
    }

    /// Take what Bcode's rules say about accepted edits. One that nothing denies is allowed.
    pub fn judge(&mut self, verdicts: &[HarnessNativeVerdict]) {
        // What is no longer asked or accepted must not be answered.
        self.pump();
        for (request, denied) in self.edits.judge(verdicts) {
            match denied {
                Some(reason) => self.answer(
                    &request,
                    &json!({
                        "decision": "reject", "message": reason,
                    }),
                ),
                // A mode change whose answer was lost leaves the stricter mode.
                None if self.mode != HarnessPermissionMode::AcceptEdits => self.consider(request),
                None => self.answer(&request, &json!({ "decision": "once" })),
            }
        }
        // The rules cannot judge these for certain.
        for request in self.edits.take_unjudged() {
            self.ask(request);
        }
    }

    fn answer(&mut self, request: &Request, body: &Value) {
        if let Asked::Permission { id, .. } = &request.asked {
            self.reply(&request.session, id, body);
        }
    }

    /// Answer a request without the user.
    fn decide(&mut self, session: &str, id: &str, decision: &str) {
        self.reply(session, id, &json!({ "decision": decision }));
    }

    fn reply(&mut self, session: &str, id: &str, body: &Value) {
        let path = format!("/api/session/{session}/permission/{id}/reply");
        match self.server.post(&path, body) {
            // It is no longer asked.
            Ok(_) | Err(CallError::Refused(404 | 409)) => {}
            Err(_) => self.end_server(),
        }
    }

    /// Take up to `limit` observations.
    ///
    /// # Errors
    /// * `Uncertain` while the host has not acknowledged the last page.
    pub fn observe(
        &mut self,
        limit: usize,
    ) -> Result<(Vec<HarnessObservation>, HarnessCompleteness), OpenCodeError> {
        if !self.retention.ready() {
            return Err(OpenCodeError::Uncertain);
        }
        self.pump();
        let mut page = Vec::new();
        let mut bytes = 0_usize;
        while page.len() < limit.max(1)
            && let Some(next) = self.staged.front()
        {
            bytes += serde_json::to_vec(next).map_or(0, |encoded| encoded.len());
            if !page.is_empty() && bytes > MAX_HARNESS_WIRE_BYTES / 2 {
                break;
            }
            page.extend(self.staged.pop_front());
        }
        let completeness = if std::mem::take(&mut self.gap) {
            HarnessCompleteness::Gap
        } else if self.staged.is_empty() {
            HarnessCompleteness::Complete
        } else {
            HarnessCompleteness::Partial
        };
        Ok((page, completeness))
    }

    /// The whole inputs of the approvals in `observations` whose preview is shortened.
    #[must_use]
    pub fn approval_inputs(
        &self,
        observations: &[HarnessObservation],
    ) -> Vec<HarnessApprovalInput> {
        let mut room = MAX_HARNESS_APPROVAL_INPUT_BYTES;
        observations
            .iter()
            .filter_map(|observation| {
                let HarnessObservationKind::Interaction { interaction } = &observation.kind else {
                    return None;
                };
                let input = self
                    .requests
                    .get(&interaction.request_id)?
                    .whole_input
                    .as_ref()?;
                // Measured as the page is, where the text is escaped once more.
                room = room.checked_sub(serde_json::to_string(input).ok()?.len())?;
                Some(HarnessApprovalInput {
                    request_id: interaction.request_id.clone(),
                    input_json: input.clone(),
                })
            })
            .take(MAX_HARNESS_ITEMS)
            .collect()
    }

    /// What is known about the session now.
    #[must_use]
    pub fn status(&self) -> HarnessExecutionStatus {
        let connected = self.is_connected();
        let asks = |kind| {
            self.requests
                .values()
                .any(|request| request.interaction.kind == kind)
        };
        HarnessExecutionStatus {
            connectivity: if connected {
                HarnessConnectivity::Connected
            } else {
                HarnessConnectivity::Disconnected
            },
            activity: if !connected {
                // Nothing tells what a running turn did.
                HarnessActivity::Unknown
            } else if self.turn.is_some() || !self.sent.is_empty() {
                HarnessActivity::Running
            } else {
                HarnessActivity::Idle
            },
            attention: if asks(HarnessInteractionKind::Approval) {
                HarnessAttention::Approval
            } else if asks(HarnessInteractionKind::Question) {
                HarnessAttention::Question
            } else {
                HarnessAttention::None
            },
            continuation: HarnessContinuation::Unknown,
            completeness: if self.gap {
                HarnessCompleteness::Gap
            } else {
                HarnessCompleteness::Complete
            },
        }
    }

    /// Read what `OpenCode` said since the last look.
    pub fn pump(&mut self) {
        for _ in 0..MAX_EVENTS {
            let Some(event) = self.server.next_event() else {
                break;
            };
            self.event(&event);
        }
        if !self.lost && self.server.events_ended() {
            self.lose();
        }
    }

    /// The server is gone, or its events are. What came before is kept, and nothing is claimed
    /// about the rest: a running turn gets no end.
    fn lose(&mut self) {
        self.lost = true;
        self.end_server();
        for kind in self.display.end() {
            self.push(kind);
        }
        self.withdraw(|_| true);
        self.turn = None;
        self.sent.clear();
        self.subagents.clear();
        self.subagent_calls.clear();
        self.gap = true;
        let status = self.status();
        self.push(HarnessObservationKind::Status { status });
    }

    fn event(&mut self, event: &Value) {
        let data = &event["data"];
        match event["type"].as_str().unwrap_or_default() {
            "permission.asked" => return self.ask_permission(data),
            "permission.replied" => {
                return self.withdraw(|request| {
                    matches!(&request.asked, Asked::Permission { id, .. } if data["requestID"] == **id)
                });
            }
            "form.created" => return self.form_created(&data["form"]),
            "form.replied" | "form.cancelled" => {
                return self.withdraw(
                    |request| matches!(&request.asked, Asked::Form(form) if data["id"] == *form.id),
                );
            }
            _ => {}
        }
        let Some(session) = bounded_id(&data["sessionID"]) else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if session == self.binding.native_session_id {
            self.own_event(kind, data, event);
        } else {
            self.subagent_event(session, kind, data);
        }
    }

    fn own_event(&mut self, kind: &str, data: &Value, event: &Value) {
        match kind {
            "session.execution.started" => self.started(event),
            "session.execution.succeeded" => self.ended(HarnessTerminalDisposition::Completed),
            "session.execution.interrupted" => {
                self.ended(HarnessTerminalDisposition::Interrupted);
            }
            "session.execution.failed" => {
                self.report_failure(&data["error"]);
                // Before the end of the turn, so that no reader takes it for an ordinary failure.
                if let Some(limit) = usage_limit(&data["error"], SystemTime::now()) {
                    self.push(limit.observation());
                }
                self.ended(HarnessTerminalDisposition::Failed);
            }
            "session.inbox.delivered" => {
                if let Some(id) = data["inboxID"].as_str() {
                    self.delivered(id);
                }
            }
            "session.text.delta" => self.delta(HarnessLiveStream::Text, data),
            "session.reasoning.delta" => self.delta(HarnessLiveStream::Reasoning, data),
            "session.text.ended" => {
                if let (Some(turn), Some(text)) = (&mut self.turn, data["text"].as_str())
                    && !text.trim().is_empty()
                {
                    turn.text =
                        Some(truncate(text, bcode_harness_models::MAX_HARNESS_TEXT_BYTES).0);
                }
                self.segment_ended(HarnessLiveStream::Text, data);
            }
            "session.reasoning.ended" => self.segment_ended(HarnessLiveStream::Reasoning, data),
            "session.tool.input.started" => {
                if let (Some(id), Some(name)) = (bounded_id(&data["id"]), data["name"].as_str()) {
                    self.display.tool_named(id, name);
                }
            }
            "session.tool.called" => {
                if let Some(id) = bounded_id(&data["id"]) {
                    let kind = self.display.tool_called(id, &data["input"]);
                    self.push(kind);
                }
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(id) = bounded_id(&data["id"]) {
                    let failed = kind == "session.tool.failed";
                    for kind in self.display.tool_ended(id, data, failed) {
                        self.push(kind);
                    }
                }
            }
            "session.step.started" => {
                if let Some(model) = ModelRef::from_value(&data["model"]) {
                    self.model = Some(model.to_string());
                }
            }
            "session.step.ended" | "session.step.failed" if data["tokens"].is_object() => {
                let kind = usage(data, self.model.as_deref());
                self.push(kind);
            }
            "session.retry.scheduled" => {
                let (_, reason) = failure(&data["error"]);
                self.diagnose("native_retry", format!("{reason}; OpenCode tries again"));
            }
            "session.compaction.ended" => self.push(HarnessObservationKind::Vendor {
                namespace: NATIVE_CONTEXT_NAMESPACE.to_owned(),
                detail: json!({ "code": "compacted" }),
            }),
            _ => {}
        }
    }

    fn segment(data: &Value) -> Option<String> {
        let message = bounded_id(&data["assistantMessageID"])?;
        Some(format!("{message}:{}", data["ordinal"].as_u64()?))
    }

    fn delta(&mut self, stream: HarnessLiveStream, data: &Value) {
        if let (Some(segment), Some(text)) = (Self::segment(data), data["delta"].as_str()) {
            self.display
                .delta(&segment_id(&segment, stream), stream, text);
        }
    }

    fn segment_ended(&mut self, stream: HarnessLiveStream, data: &Value) {
        if let (Some(segment), Some(text)) = (Self::segment(data), data["text"].as_str())
            && let Some(kind) = self
                .display
                .finish(&segment_id(&segment, stream), stream, text)
        {
            self.push(kind);
        }
    }

    /// `OpenCode` began to work: on the prompt that was sent, or on something of its own.
    fn started(&mut self, event: &Value) {
        if let Some(turn) = &mut self.turn {
            turn.started = true;
            return;
        }
        let id = bounded_id(&event["id"])
            .map_or_else(|| uuid::Uuid::new_v4().simple().to_string(), str::to_owned);
        let turn = Turn {
            id: format!("opencode-{id}"),
            own: false,
            started: true,
            text: None,
        };
        self.push_continuation(&turn, HarnessWorkState::Running);
        self.turn = Some(turn);
    }

    /// A prompt reached the model.
    fn delivered(&mut self, message_id: &str) {
        let Some(sent) = self
            .sent
            .iter_mut()
            .find(|sent| sent.message_id == message_id)
        else {
            return;
        };
        sent.delivered = true;
        let current = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.id == sent.turn_id);
        let attempt = sent.attempt.clone();
        if current {
            if sent.turn_id != sent.message_id {
                self.push(HarnessObservationKind::SubmissionConsumed {
                    submission_id: attempt.submission_id,
                    attempt_id: attempt.attempt_id,
                    native_frame_id: message_id.to_owned(),
                });
            }
            return;
        }
        // It waited for the end of what ran before, and begins a turn of its own.
        if sent.turn_id != sent.message_id {
            message_id.clone_into(&mut sent.turn_id);
            self.push(HarnessObservationKind::SubmissionAccepted {
                submission_id: attempt.submission_id,
                attempt_id: attempt.attempt_id,
                native_turn_id: message_id.to_owned(),
            });
        }
        if let Some(before) = self.turn.take().filter(|turn| !turn.own) {
            self.push_continuation(&before, HarnessWorkState::Completed);
        }
        self.turn = Some(Turn {
            id: message_id.to_owned(),
            own: true,
            started: true,
            text: None,
        });
    }

    /// The work of the conversation's own session ended.
    fn ended(&mut self, disposition: HarnessTerminalDisposition) {
        for kind in self.display.end() {
            self.push(kind);
        }
        let own = self.binding.native_session_id.clone();
        self.withdraw(|request| request.session == own);
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let completed = disposition == HarnessTerminalDisposition::Completed;
        let reached = self
            .sent
            .iter()
            .any(|sent| sent.turn_id == turn.id && sent.delivered);
        if turn.own && completed && !reached {
            // What ended was something of OpenCode's own that began just before the prompt.
            turn.started = false;
            self.turn = Some(turn);
            return;
        }
        if let Some(bridge) = &self.bridge {
            bridge.end_questions();
        }
        if !completed {
            // OpenCode keeps what it did not deliver and would add it to the next prompt.
            self.withdraw_undelivered();
        }
        if turn.own {
            if completed && let Some(text) = &turn.text {
                self.push_with(
                    HarnessObservationKind::Result { text: text.clone() },
                    vec![turn.id.clone()],
                );
            }
            self.end_sent(&turn, disposition);
            self.push(HarnessObservationKind::NativeTurnTerminal {
                native_turn_id: turn.id,
                disposition,
            });
        } else {
            self.end_sent(&turn, disposition);
            self.push_continuation(&turn, work_state(disposition));
            // A prompt that waited behind it and was taken back ends with it.
            if !completed {
                for sent in std::mem::take(&mut self.sent) {
                    let own_turn = (sent.turn_id == sent.message_id).then(|| sent.turn_id.clone());
                    self.push_terminal(sent, disposition, None);
                    if let Some(native_turn_id) = own_turn {
                        self.push(HarnessObservationKind::NativeTurnTerminal {
                            native_turn_id,
                            disposition,
                        });
                    }
                }
            }
        }
    }

    /// Report the end of the prompts of `turn`. One that steered it too late is not among them if
    /// the turn completed: `OpenCode` gives it to the model right after, in a turn of its own.
    fn end_sent(&mut self, turn: &Turn, disposition: HarnessTerminalDisposition) {
        let completed = disposition == HarnessTerminalDisposition::Completed;
        let over: Vec<Sent> = self
            .sent
            .extract_if(.., |sent| {
                sent.turn_id == turn.id && (sent.delivered || !completed)
            })
            .collect();
        for sent in over {
            self.push_terminal(sent, disposition, turn.text.clone());
        }
    }

    fn withdraw_undelivered(&mut self) {
        let waiting: Vec<String> = self
            .sent
            .iter()
            .filter(|sent| !sent.delivered)
            .map(|sent| sent.message_id.clone())
            .collect();
        let mut withdrawn = 0_usize;
        for id in &waiting {
            let path = self.path(&format!("/inbox/{id}"));
            let deleted = self.server.call(Method::DELETE, &path, &[], None);
            match self.is_delivered(id) {
                Some(false) if deleted.is_ok() => withdrawn += 1,
                Some(true) => {}
                _ => {
                    // It could run later without anybody asking for it.
                    self.end_server();
                    return;
                }
            }
        }
        if withdrawn > 0 {
            self.diagnose(
                "opencode_undelivered_withdrawn",
                format!(
                    "{withdrawn} message(s) had not reached the model when the turn ended and were withdrawn"
                ),
            );
        }
    }

    fn push_terminal(
        &mut self,
        sent: Sent,
        disposition: HarnessTerminalDisposition,
        output: Option<String>,
    ) {
        // Named by its message: several prompts can end with one turn.
        self.push(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::SubmissionTerminal {
                attempt: sent.attempt,
                native_turn_id: None,
                native_frame_id: Some(sent.message_id),
                disposition,
                output,
            },
        });
    }

    fn push_continuation(&mut self, turn: &Turn, state: HarnessWorkState) {
        self.push(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::Continuation {
                continuation_id: turn.id.clone(),
                origin: None,
                source_work_id: None,
                native_turn_id: Some(turn.id.clone()),
                state,
                output: turn.text.clone(),
            },
        });
    }

    fn report_failure(&mut self, error: &Value) {
        let (code, message) = failure(error);
        self.diagnose(code, message);
    }

    fn know_subagent(&mut self, id: &str, session: &Value) {
        let agent = session["agent"].as_str().unwrap_or("subagent");
        let label = match session["title"].as_str().map(str::trim) {
            Some(title) if !title.is_empty() => format!("{agent}: {title}"),
            _ => agent.to_owned(),
        };
        if self.subagents.len() < MAX_SUBAGENTS {
            self.subagents.insert(
                id.to_owned(),
                Subagent {
                    label: truncate(&label, MAX_SUMMARY_BYTES).0,
                    run: None,
                    runs: 0,
                },
            );
        }
    }

    fn subagent_event(&mut self, id: &str, kind: &str, data: &Value) {
        let state = match kind {
            "session.created" => {
                self.know_subagent(id, data);
                return;
            }
            "session.execution.started" => HarnessWorkState::Running,
            "session.execution.succeeded" => HarnessWorkState::Completed,
            "session.execution.failed" => HarnessWorkState::Failed,
            "session.execution.interrupted" => HarnessWorkState::Interrupted,
            "session.step.ended" | "session.step.failed" if data["tokens"].is_object() => {
                self.push(usage(data, None));
                return;
            }
            "session.tool.called" => {
                if let Some(call) = bounded_id(&data["id"])
                    && self.subagent_calls.len() < MAX_SUBAGENTS
                {
                    self.subagent_calls
                        .insert(call.to_owned(), data["input"].clone());
                }
                return;
            }
            "session.tool.success" | "session.tool.failed" => {
                if let Some(call) = data["id"].as_str() {
                    self.subagent_calls.remove(call);
                }
                return;
            }
            _ => return,
        };
        let origin = self
            .turn
            .as_ref()
            .and_then(|turn| self.sent.iter().find(|sent| sent.turn_id == turn.id))
            .map(|sent| sent.attempt.clone());
        let Some(subagent) = self.subagents.get_mut(id) else {
            return;
        };
        let label = subagent.label.clone();
        let (run, word) = if state == HarnessWorkState::Running {
            // A subagent that is called again does new work.
            subagent.runs += 1;
            let run = (format!("{id}-{}", subagent.runs), origin);
            subagent.run = Some(run.clone());
            (run, "running")
        } else {
            let Some(run) = subagent.run.take() else {
                return;
            };
            let word = match state {
                HarnessWorkState::Completed => "completed",
                HarnessWorkState::Failed => "failed",
                _ => "interrupted",
            };
            (run, word)
        };
        self.push(HarnessObservationKind::Subagent {
            native_agent_id: id.to_owned(),
            status: format!("{label} · {word}"),
        });
        if state.is_terminal() {
            let id = id.to_owned();
            self.withdraw(|request| request.session == id);
        }
        self.push(HarnessObservationKind::Execution {
            event: HarnessExecutionEvent::BackgroundWork {
                work_id: run.0,
                native_task_id: None,
                origin: run.1,
                parent_work_id: None,
                work_kind: HarnessWorkKind::Subagent,
                label,
                state,
                notification: if state.is_terminal() {
                    HarnessNotificationState::NotExpected
                } else {
                    HarnessNotificationState::Unknown
                },
            },
        });
    }

    /// Who asks, if it is not the conversation's own agent.
    fn asker(&self, session: &str) -> String {
        if session == self.binding.native_session_id {
            return String::new();
        }
        let label = self
            .subagents
            .get(session)
            .map_or("subagent", |subagent| subagent.label.as_str());
        format!(" for OpenCode subagent {label}")
    }

    fn ask_permission(&mut self, data: &Value) {
        let (Some(id), Some(session)) = (bounded_id(&data["id"]), bounded_id(&data["sessionID"]))
        else {
            return;
        };
        let call_id = bounded_id(&data["source"]["id"]).map(str::to_owned);
        let input = call_id.as_deref().and_then(|call| {
            self.display
                .tool_input(call)
                .or_else(|| self.subagent_calls.get(call))
        });
        let Some(ask) = read_ask(data, input, &self.tools) else {
            return self.refuse_permission(session, id, call_id);
        };
        let (preview, shortened) = truncate(&ask.input_json, MAX_HARNESS_PREVIEW_BYTES);
        let interaction = HarnessInteraction {
            request_id: format!("opencode-{id}"),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            kind: HarnessInteractionKind::Approval,
            prompt: format!(
                "Approve native tool{}: {}",
                self.asker(session),
                truncate(&ask.summary, MAX_SUMMARY_BYTES).0
            ),
            scope: ask.tool_name.clone(),
            choices: Vec::new(),
            tool_name: Some(ask.tool_name),
            input_preview: Some(preview),
        };
        if interaction.validate().is_err() {
            return self.refuse_permission(session, id, call_id);
        }
        self.consider(Request {
            asked: Asked::Permission {
                id: id.to_owned(),
                call_id,
                action: ask.action,
                resources: ask.resources,
            },
            session: session.to_owned(),
            interaction,
            whole_input: shortened.then_some(ask.input_json),
        });
    }

    /// Do with a permission request what the mode says.
    fn consider(&mut self, request: Request) {
        let Asked::Permission {
            call_id,
            action,
            resources,
            ..
        } = &request.asked
        else {
            return;
        };
        match self.mode_verdict(&request.session, action, resources) {
            Verdict::Allow => {
                if let Err(request) = self.edits.hold(request) {
                    self.ask(*request);
                }
            }
            Verdict::Deny => {
                if let Some(native_tool_id) = call_id.clone() {
                    self.push(
                        bcode_harness_models::HarnessFailureSignal::ToolPermissionRefused {
                            native_tool_id,
                        }
                        .observation(),
                    );
                }
                self.answer(&request, &json!({ "decision": "reject" }));
            }
            Verdict::Ask => self.ask(request),
        }
    }

    /// Nobody can be asked this, and no answer means no.
    fn refuse_permission(&mut self, session: &str, id: &str, call_id: Option<String>) {
        if let Some(native_tool_id) = call_id {
            self.push(
                bcode_harness_models::HarnessFailureSignal::ToolPermissionRefused {
                    native_tool_id,
                }
                .observation(),
            );
        }
        self.decide(session, id, "reject");
        self.diagnose(
            "opencode_permission_refused",
            "OpenCode asked for a permission that Bcode could not show; it was refused".to_owned(),
        );
    }

    fn form_created(&mut self, form: &Value) {
        if let Some(form) = Form::read(form) {
            return self.ask_form(form);
        }
        let (Some(id), Some(session)) = (bounded_id(&form["id"]), bounded_id(&form["sessionID"]))
        else {
            return;
        };
        self.cancel_form(session, id);
    }

    fn cancel_form(&mut self, session: &str, id: &str) {
        let path = format!("/api/session/{session}/form/{id}");
        if self.server.call(Method::DELETE, &path, &[], None).is_err() {
            self.end_server();
        }
        self.diagnose(
            "opencode_question_unsupported",
            "OpenCode asked a question of a kind that Bcode cannot show; it was cancelled"
                .to_owned(),
        );
    }

    /// Ask the field of `form` that waits for an answer.
    fn ask_form(&mut self, form: Form) {
        let interaction = HarnessInteraction {
            request_id: format!("opencode-{}-{}", form.id, form.position()),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            kind: HarnessInteractionKind::Question,
            prompt: form.prompt(),
            scope: "question".to_owned(),
            choices: form.choices(),
            tool_name: None,
            input_preview: None,
        };
        if interaction.validate().is_err() {
            return self.cancel_form(&form.session, &form.id);
        }
        self.ask(Request {
            session: form.session.clone(),
            asked: Asked::Form(form),
            interaction,
            whole_input: None,
        });
    }

    fn ask(&mut self, request: Request) {
        let correlations = match &request.asked {
            Asked::Permission {
                call_id: Some(call_id),
                ..
            } => vec![call_id.clone()],
            _ => Vec::new(),
        };
        self.push_with(
            HarnessObservationKind::Interaction {
                interaction: request.interaction.clone(),
            },
            correlations,
        );
        self.requests
            .insert(request.interaction.request_id.clone(), request);
    }

    /// Take back the requests that no answer can reach any more.
    fn withdraw(&mut self, over: impl Fn(&Request) -> bool) {
        // Nobody saw these.
        self.edits.forget(&over);
        let gone: Vec<String> = self
            .requests
            .iter()
            .filter(|(_, request)| over(request))
            .map(|(id, _)| id.clone())
            .collect();
        for request_id in gone {
            self.requests.remove(&request_id);
            self.push(HarnessObservationKind::InteractionWithdrawn { request_id });
        }
    }

    fn diagnose(&mut self, code: &str, message: String) {
        self.push(HarnessObservationKind::Diagnostic {
            code: code.to_owned(),
            message,
        });
    }

    fn push(&mut self, kind: HarnessObservationKind) {
        self.push_with(kind, Vec::new());
    }

    fn push_with(&mut self, kind: HarnessObservationKind, native_correlations: Vec<String>) {
        self.observation_seq += 1;
        let observation = HarnessObservation {
            observation_id: format!(
                "opencode-{}-{}",
                self.binding.generation, self.observation_seq
            ),
            session_id: self.binding.session_id.clone(),
            generation: self.binding.generation,
            native_correlations,
            completeness: HarnessCompleteness::Complete,
            kind,
        };
        if observation.validate().is_ok() {
            self.staged.push_back(observation);
        } else if self.notices.insert("invalid") {
            self.diagnose(
                "opencode_output_left_out",
                "OpenCode sent something that Bcode cannot show; it was left out".to_owned(),
            );
        }
    }
}

fn segment_id(segment: &str, stream: HarnessLiveStream) -> String {
    match stream {
        HarnessLiveStream::Text => format!("{segment}:text"),
        HarnessLiveStream::Reasoning => format!("{segment}:reasoning"),
    }
}

const fn work_state(disposition: HarnessTerminalDisposition) -> HarnessWorkState {
    match disposition {
        HarnessTerminalDisposition::Completed => HarnessWorkState::Completed,
        HarnessTerminalDisposition::Interrupted => HarnessWorkState::Interrupted,
        HarnessTerminalDisposition::Failed => HarnessWorkState::Failed,
    }
}

/// Code and message for a native error. The native message may hold secrets, so that only the
/// error's type is told.
fn failure(error: &Value) -> (&'static str, String) {
    let native = error["type"].as_str().unwrap_or_default();
    let (code, message) = match native {
        "provider.auth" => (
            "native_unauthorized",
            "The model provider refused OpenCode's sign-in; sign in again",
        ),
        "provider.quota"
        | "provider.chatgpt-limit"
        | "provider.chatgpt-workspace-limit"
        | "provider.budget-limit"
        | "provider.model-budget-limit"
        | "provider.go-limit"
        | "provider.free-limit" => (
            HARNESS_USAGE_LIMIT_DIAGNOSTIC,
            "The usage limit of OpenCode's model provider is reached",
        ),
        "provider.rate-limit" => (
            "native_rate_limited",
            "OpenCode's model provider limits the rate of requests",
        ),
        "provider.no-route" => (
            "native_model_unavailable",
            "OpenCode has no access to the selected model",
        ),
        "provider.transport" | "provider.timeout" | "provider.internal" => (
            "native_connection_failed",
            "OpenCode could not reach its model provider",
        ),
        _ => ("native_turn_failed", "OpenCode could not finish the turn"),
    };
    let plain = !native.is_empty()
        && native.len() <= 64
        && native
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    let message = if plain {
        format!("{message} ({native})")
    } else {
        message.to_owned()
    };
    (code, message)
}

/// The usage limit in a native error, if it resets by itself: those of `OpenCode`'s own free and Go
/// plans and of `ChatGPT` subscriptions, and any other whose provider says when to come back. Budgets
/// and used-up credit wait for somebody.
fn usage_limit(error: &Value, now: SystemTime) -> Option<HarnessUsageLimit> {
    let wait = error["retryAfterMs"].as_u64();
    match error["type"].as_str()? {
        "provider.go-limit" | "provider.free-limit" | "provider.chatgpt-limit" => {}
        "provider.quota" if wait.is_some() => {}
        _ => return None,
    }
    let resets_at_ms = wait.and_then(|wait| {
        let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        u64::try_from(now.as_millis()).ok()?.checked_add(wait)
    });
    Some(HarnessUsageLimit {
        resets_at_ms,
        window: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_limit_that_resets_by_itself_is_a_usage_limit() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let limit = |error: Value| usage_limit(&error, now).map(|limit| limit.resets_at_ms);
        for kind in ["go-limit", "free-limit", "chatgpt-limit"] {
            let kind = format!("provider.{kind}");
            assert_eq!(limit(json!({ "type": kind })), Some(None), "{kind}");
            assert_eq!(
                limit(json!({ "type": kind, "retryAfterMs": 500 })),
                Some(Some(1_000_500)),
                "{kind}"
            );
        }
        // Used-up credit has the same type as a limit of which the provider tells the end.
        assert_eq!(limit(json!({ "type": "provider.quota" })), None);
        assert_eq!(
            limit(json!({ "type": "provider.quota", "retryAfterMs": 500 })),
            Some(Some(1_000_500))
        );
        for kind in [
            "provider.budget-limit",
            "provider.model-budget-limit",
            "provider.chatgpt-workspace-limit",
            "provider.rate-limit",
            "provider.auth",
        ] {
            let error = json!({ "type": kind, "retryAfterMs": 500 });
            assert_eq!(limit(error), None, "{kind}");
        }
        assert_eq!(limit(json!({})), None);
    }

    #[test]
    fn ids_repeat_for_the_same_input_only() {
        let id = derived_id("msg_", &["session", "submission", "attempt"]);
        assert_eq!(
            id,
            derived_id("msg_", &["session", "submission", "attempt"])
        );
        assert_ne!(
            id,
            derived_id("msg_", &["session", "submissiona", "ttempt"])
        );
        assert_eq!(id.len(), "msg_".len() + 32);
    }

    #[test]
    fn the_agent_is_the_one_opencode_would_take_unless_one_is_configured() {
        let agent =
            |id: &str, mode: &str, hidden: bool| json!({"id": id, "mode": mode, "hidden": hidden});
        let agents = [
            agent("title", "primary", true),
            agent("writer", "all", false),
            agent("build", "primary", false),
            agent("explore", "subagent", false),
        ];
        let choose = |wanted, default| choose_agent(&agents, wanted, default);
        assert_eq!(choose(None, None).unwrap(), "build");
        assert_eq!(choose(None, Some("writer")).unwrap(), "writer");
        assert_eq!(choose(None, Some("explore")).unwrap(), "build");
        assert_eq!(choose(Some("writer"), None).unwrap(), "writer");
        assert_eq!(choose(Some("explore"), None), Err(OpenCodeError::Rejected));
        assert_eq!(choose_agent(&agents[..2], None, None).unwrap(), "writer");
    }

    #[test]
    fn a_failure_tells_its_type_and_never_the_native_text() {
        let (code, message) =
            failure(&json!({"type": "provider.auth", "message": "bad key sk-secret"}));
        assert_eq!(code, "native_unauthorized");
        assert!(message.ends_with("(provider.auth)"));
        let (code, message) = failure(&json!({"type": "sk secret"}));
        assert_eq!(code, "native_turn_failed");
        assert!(!message.contains("secret"));
    }
}
