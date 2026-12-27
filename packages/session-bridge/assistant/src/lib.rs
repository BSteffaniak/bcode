#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! An application's assistant: Bcode conversations that use the application's own tools.
//!
//! An application describes itself ([`Application`]) and its tools ([`Tools`]), then
//! [`Assistant::attach`]es to an installed Bcode or the one embedded in it (feature
//! `embedded`). From then on it sends messages and draws what arrives: [`AssistantEvent`]s with complete [`Transcript`]s of
//! the open conversation, and the questions its own tools ask it
//! ([`HostRequest`](models::HostRequest)), such as what is on screen or whether the user
//! confirms a write.
//!
//! Bcode's permission policy decides each call before the application sees it. Tools that
//! change things are registered as confirmed by the application where the bridge knows that
//! policy, so the application must ask the user about every one.
//!
//! Everything runs on Tokio, with I/O and time enabled (the embedded Bcode starts its own runtime).
//!
//! [`Transcript`]: models::Transcript

mod bridge;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tools;
mod transcript;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bcode_session_bridge::BridgeEvents;
pub use bcode_session_bridge::models::ContextBlock;
use bcode_session_bridge::models::{AgentProfile, Origin, ToolDescriptor, bounded_text};
pub use bcode_session_bridge_assistant_models as models;
use bcode_session_bridge_assistant_models::{AssistantEvent, ConversationSummary, ModelChoice};
#[cfg(feature = "embedded")]
pub use bcode_session_bridge_embedded::DAEMON_THREAD_PREFIX;
use tokio::sync::mpsc;

pub use bridge::{
    ActiveRuntime, AttachError, AttachOptions, Bridge, NamedExecutable, RuntimeMode, Selection,
    embedded_available, shutdown_embedded, which,
};
pub use tools::{Host, ToolError, ToolSpec, Tools};

/// Longest origin context value Bcode accepts.
const MAX_CONTEXT_VALUE: usize = 256;

/// Pause before following a conversation again after its observation ended; it doubles with each
/// further end, up to [`MAX_FOLLOW_PAUSE`].
const FIRST_FOLLOW_PAUSE: Duration = Duration::from_millis(250);
/// Longest pause before following again. An observation that lasted this long worked, so the
/// pauses start over after it.
const MAX_FOLLOW_PAUSE: Duration = Duration::from_secs(30);

/// Words in an environment variable's name that mark it as a credential.
const SECRET_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "PRIVATE_KEY",
    "API_KEY",
    "ACCESS_KEY",
];

/// Errors from the assistant.
#[derive(Debug, thiserror::Error)]
pub enum AssistantError {
    /// Bcode refused or the bridge is gone.
    #[error("{message}")]
    Bcode {
        /// Bcode's stable code; `bridge` when the bridge client failed without one (such as a
        /// transport failure), or `unexpected_response` when [`Bridge::submit`] got another
        /// kind of answer.
        code: String,
        /// What went wrong.
        message: String,
    },
}

impl From<bcode_session_bridge::BridgeClientError> for AssistantError {
    fn from(error: bcode_session_bridge::BridgeClientError) -> Self {
        Self::Bcode {
            code: error.code().unwrap_or("bridge").to_owned(),
            message: error.to_string(),
        }
    }
}

/// The application, as Bcode and the model know it.
#[derive(Debug, Clone)]
pub struct Application {
    /// Its id in Bcode: the origin of its conversations and the namespace of its tools.
    pub id: String,
    /// The name of its agent profile (`<id>.<agent>`).
    pub agent: String,
    /// What the agent does, for pickers.
    pub description: String,
    /// The agent's standing instructions.
    pub instructions: String,
    /// Bcode's own tools the agent may use as well (`filesystem.read`), still subject to
    /// Bcode's permission policy.
    pub bcode_tools: Vec<String>,
    /// What [`Tools::context`] names (`environment`), as a key in a conversation's origin.
    pub context_key: String,
    /// Whether [`Assistant::list_conversations`] lists only those of the current context (all
    /// of them while [`Tools::context`] is `None` or empty).
    pub context_only: bool,
    /// How users name an installed Bcode, for messages (`BCODE_BIN or [assistant] bcode`).
    pub naming_hint: String,
}

impl Application {
    fn profile_id(&self) -> String {
        format!("{}.{}", self.id, self.agent)
    }

    /// The origin of a conversation about `context`.
    fn origin(&self, context: Option<&str>) -> Origin {
        Origin {
            app_id: self.id.clone(),
            display_name: Some(self.id.clone()),
            context: context
                .filter(|value| !value.is_empty())
                .map(|value| {
                    (
                        self.context_key.clone(),
                        bounded_text(value, MAX_CONTEXT_VALUE),
                    )
                })
                .into_iter()
                .collect(),
            background: false,
        }
    }

    /// The agent profile: Bcode's `build` agent narrowed to these tools.
    fn profile(&self, own: &[ToolDescriptor]) -> AgentProfile {
        // Bcode rejects a profile that names a tool twice.
        let mut tools: Vec<String> = own.iter().map(|tool| tool.name.clone()).collect();
        for tool in &self.bcode_tools {
            if !tools.contains(tool) {
                tools.push(tool.clone());
            }
        }
        AgentProfile {
            id: self.profile_id(),
            name: format!("{} {}", self.id, self.agent),
            description: self.description.clone(),
            base_agent: "build".to_owned(),
            instructions: self.instructions.clone(),
            tools,
        }
    }
}

/// The variables among the process's whose names mark them as credentials.
///
/// These are `*TOKEN*`, `*SECRET*`, `*PASSWORD*`, API and cloud keys, including model providers'.
/// Withhold them with [`AttachOptions::remove_env`].
#[must_use]
pub fn credential_env() -> BTreeSet<String> {
    std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| is_credential(name))
        .collect()
}

fn is_credential(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    SECRET_WORDS.iter().any(|word| name.contains(word))
}

/// An observation that ended.
#[derive(Debug, Clone)]
struct Ended {
    observation: String,
    reason: String,
}

#[derive(Debug, Default)]
struct State {
    session_id: Option<String>,
    /// The observation following the conversation. One that ended stays here until another
    /// replaces it.
    observation: Option<String>,
    /// The last observation that ended while another one, or none, was following. The end of an
    /// observation can be handled before the answer that names it.
    ended: Option<Ended>,
    /// When [`Self::observation`] began.
    since: Option<tokio::time::Instant>,
    /// Observations of the conversation that ended soon after they began, in a row.
    short: u32,
}

impl State {
    /// Follow `session_id` from now on (nothing when `None`); returns the observation to stop.
    fn switch(&mut self, session_id: Option<&str>) -> Option<String> {
        self.session_id = session_id.map(str::to_owned);
        self.short = 0;
        self.observation.take()
    }

    /// Take `observation` as the one following `session_id`; returns its end when that was
    /// already handled. Gives it back when the conversation is no longer open, or followed
    /// already.
    fn follow(&mut self, session_id: &str, observation: String) -> Result<Option<Ended>, String> {
        if self.session_id.as_deref() != Some(session_id) || self.observation.is_some() {
            return Err(observation);
        }
        self.since = Some(tokio::time::Instant::now());
        let ended = self.ended.take_if(|ended| ended.observation == observation);
        self.observation = Some(observation);
        Ok(ended)
    }

    /// The open conversation and the pause before following it again, when `ended` followed it.
    fn pause_after(&mut self, ended: &Ended) -> Option<(String, Duration)> {
        if self.observation.as_ref() != Some(&ended.observation) {
            self.ended = Some(ended.clone());
            return None;
        }
        let session_id = self.session_id.clone()?;
        Some((session_id, self.pause()))
    }

    /// Count the end of the current observation; returns the pause before following again.
    fn pause(&mut self) -> Duration {
        if self
            .since
            .is_some_and(|since| since.elapsed() >= MAX_FOLLOW_PAUSE)
        {
            self.short = 0;
        }
        let pause = FIRST_FOLLOW_PAUSE
            .saturating_mul(1_u32.checked_shl(self.short).unwrap_or(u32::MAX))
            .min(MAX_FOLLOW_PAUSE);
        self.short = self.short.saturating_add(1);
        pause
    }
}

struct Inner<T: Tools> {
    bridge: Bridge,
    tools: T,
    events: mpsc::UnboundedSender<AssistantEvent<T::Query>>,
    state: Mutex<State>,
    directory: PathBuf,
    runtime: String,
}

/// What [`Assistant::attach`] returns: the assistant and what it reports.
///
/// Keep both: the tools stop being served after the receiver, or every clone of the assistant,
/// is dropped.
pub type Attached<T> = (
    Assistant<T>,
    mpsc::UnboundedReceiver<AssistantEvent<<T as Tools>::Query>>,
);

/// An application's connection to Bcode. Cloning shares it.
pub struct Assistant<T: Tools> {
    inner: Arc<Inner<T>>,
}

impl<T: Tools> Clone for Assistant<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: Tools> std::fmt::Debug for Assistant<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Assistant")
            .field("runtime", &self.inner.runtime)
            .field("session", &self.session_id())
            .finish_non_exhaustive()
    }
}

impl<T: Tools> Assistant<T> {
    /// Attach to the Bcode `mode` selects, register the tools `make` builds around the line to
    /// the application, and start serving. Conversations run in
    /// [`AttachOptions::directory`], or the current directory.
    ///
    /// The first event is [`AssistantEvent::Ready`]; [`AssistantEvent::Unavailable`] arrives
    /// when the bridge closes.
    ///
    /// # Errors
    ///
    /// * Why Bcode could not be attached (not installed, too old, failed to start) or refused
    ///   the tools, as a message for the user
    pub async fn attach(
        app: Application,
        options: AttachOptions,
        mode: RuntimeMode,
        make: impl FnOnce(Host<T::Query>) -> T,
    ) -> Result<Attached<T>, String> {
        let directory = options
            .directory
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        let (bridge, events) = Bridge::attach(app, options, mode)
            .await
            .map_err(|error| error.to_string())?;
        Self::start(bridge, events, directory, make).await
    }

    /// Serve over an already attached bridge, with conversations running in `directory`
    /// (absolute).
    ///
    /// # Errors
    ///
    /// * Why the tools could not be registered (Bcode refused them or the bridge is gone), as
    ///   a message for the user
    pub async fn start(
        bridge: Bridge,
        bridge_events: BridgeEvents,
        directory: PathBuf,
        make: impl FnOnce(Host<T::Query>) -> T,
    ) -> Result<Attached<T>, String> {
        let (events, receiver) = mpsc::unbounded_channel();
        let tools = make(Host::new(events.clone()));
        bridge
            .register(&tools)
            .await
            .map_err(|error| error.to_string())?;
        let models = bridge.models().await.unwrap_or_else(|error| {
            tracing::warn!("assistant: could not list models: {error}");
            Vec::new()
        });
        let runtime = runtime_label(&bridge);
        let inner = Arc::new(Inner {
            bridge: bridge.clone(),
            tools: tools.clone(),
            events: events.clone(),
            state: Mutex::new(State::default()),
            directory,
            runtime: runtime.clone(),
        });
        let (served, served_events) = mpsc::unbounded_channel();
        tokio::spawn(async move { bridge.serve(bridge_events, tools, served).await });
        tokio::spawn(pump(Arc::downgrade(&inner), served_events));
        let _ = events.send(AssistantEvent::Ready { runtime, models });
        Ok((Self { inner }, receiver))
    }

    /// The application's tools, to change what they work on.
    #[must_use]
    pub fn tools(&self) -> &T {
        &self.inner.tools
    }

    /// Which Bcode serves (`installed (/usr/bin/bcode) · bcode 1.2.3`).
    #[must_use]
    pub fn runtime(&self) -> &str {
        &self.inner.runtime
    }

    /// The conversations' working directory.
    #[must_use]
    pub fn directory(&self) -> &std::path::Path {
        &self.inner.directory
    }

    /// The open conversation, if any.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        lock(&self.inner.state).session_id.clone()
    }

    /// Start a new conversation about the tools' current context and observe it.
    ///
    /// # Errors
    ///
    /// * Bcode's message when it refuses or the bridge is gone
    pub async fn new_conversation(&self) -> Result<String, String> {
        let context = self.inner.tools.context();
        let session = self
            .inner
            .bridge
            .create_conversation(context.as_deref(), &self.inner.directory)
            .await
            .map_err(|e| e.to_string())?;
        self.observe(&session.id).await?;
        Ok(session.id)
    }

    /// Open a saved conversation (claiming it for the application's tools) and observe
    /// it.
    ///
    /// # Errors
    ///
    /// * Bcode's message when it refuses, or the session or the bridge is gone
    pub async fn open_conversation(&self, session_id: &str) -> Result<(), String> {
        self.inner
            .bridge
            .claim(session_id)
            .await
            .map_err(|e| e.to_string())?;
        self.observe(session_id).await
    }

    async fn observe(&self, session_id: &str) -> Result<(), String> {
        let previous = lock(&self.inner.state).switch(Some(session_id));
        if let Some(previous) = previous {
            let _ = self.inner.bridge.stop_observing(&previous).await;
        }
        if let Some(ended) = self.start_observing(session_id).await? {
            self.follow_again(ended);
        }
        Ok(())
    }

    /// Observe `session_id`, unless another conversation is opened meanwhile. Returns the
    /// observation when it has already ended.
    async fn start_observing(&self, session_id: &str) -> Result<Option<Ended>, String> {
        let observation = self
            .inner
            .bridge
            .observe(session_id)
            .await
            .map_err(|e| e.to_string())?;
        let followed = lock(&self.inner.state).follow(session_id, observation);
        match followed {
            Ok(ended) => Ok(ended),
            Err(unwanted) => {
                let _ = self.inner.bridge.stop_observing(&unwanted).await;
                Ok(None)
            }
        }
    }

    /// Observe the open conversation again in the background when `ended` was following it.
    fn follow_again(&self, ended: Ended) {
        // Weak, so that a long pause does not keep an assistant the application dropped.
        tokio::spawn(follow_again(Arc::downgrade(&self.inner), ended));
    }

    /// Observe the open conversation again now, or close it when Bcode does not find it.
    /// Returns the new observation when it has already ended.
    async fn retry(&self, session_id: &str, ended: &Ended) -> Option<Ended> {
        let current = |state: &State| state.observation.as_ref() == Some(&ended.observation);
        if !current(&lock(&self.inner.state)) {
            return None;
        }
        let missing = self.inner.bridge.is_missing(session_id).await;
        {
            let mut state = lock(&self.inner.state);
            if !current(&state) {
                return None;
            }
            state.observation = None;
            if missing {
                state.switch(None);
            }
        }
        let reason = &ended.reason;
        let error = if missing {
            format!("the conversation was not found ({reason})")
        } else {
            match self.start_observing(session_id).await {
                Ok(ended) => return ended,
                Err(error) => {
                    format!("lost the conversation ({reason}) and could not reopen it: {error}")
                }
            }
        };
        let _ = self.inner.events.send(AssistantEvent::Error(error));
        None
    }

    /// The application's saved conversations, newest first; also sent as
    /// [`AssistantEvent::Conversations`].
    ///
    /// Older ones can be missing: only the 100 most recently active Bcode sessions, of any
    /// application, are searched.
    ///
    /// # Errors
    ///
    /// * Bcode's message when listing fails
    pub async fn list_conversations(&self) -> Result<Vec<ConversationSummary>, String> {
        let context = self
            .inner
            .tools
            .context()
            .filter(|_| self.inner.bridge.application().context_only);
        let list = self
            .inner
            .bridge
            .list_conversations(context.as_deref())
            .await
            .map_err(|e| e.to_string())?;
        let _ = self
            .inner
            .events
            .send(AssistantEvent::Conversations(list.clone()));
        Ok(list)
    }

    /// Send a message (starting a conversation when none is open) with
    /// `context` for the model to read, and with `model` and reasoning `effort`
    /// (when `None`, those selected in the conversation, else Bcode's defaults). Returns the
    /// turn id.
    ///
    /// # Errors
    ///
    /// * Bcode's message when it refuses the turn (or the conversation that has to be started
    ///   or claimed for it) or the bridge is gone
    pub async fn submit(
        &self,
        text: &str,
        context: Vec<ContextBlock>,
        model: Option<&ModelChoice>,
        effort: Option<&str>,
    ) -> Result<String, String> {
        let session_id = match self.session_id() {
            Some(id) => id,
            None => self.new_conversation().await?,
        };
        self.inner
            .bridge
            .submit(&session_id, text, context, model, effort)
            .await
            .map_err(|e| e.to_string())
    }

    /// Delete a saved conversation (closing it when it is open), then send
    /// the remaining ones as [`AssistantEvent::Conversations`].
    ///
    /// # Errors
    ///
    /// * Bcode's message when it refuses or the bridge is gone; an open conversation is closed
    ///   even then
    /// * Bcode's message when listing the remaining ones fails, after the deletion
    pub async fn delete_conversation(&self, session_id: &str) -> Result<(), String> {
        let observation = {
            let mut state = lock(&self.inner.state);
            if state.session_id.as_deref() == Some(session_id) {
                state.switch(None)
            } else {
                None
            }
        };
        if let Some(observation) = observation {
            let _ = self.inner.bridge.stop_observing(&observation).await;
        }
        self.inner
            .bridge
            .delete(session_id)
            .await
            .map_err(|e| e.to_string())?;
        self.list_conversations().await.map(|_| ())
    }

    /// Cancel the open conversation's running turn.
    ///
    /// # Errors
    ///
    /// * When no conversation is open, or Bcode refuses
    pub async fn cancel_turn(&self) -> Result<(), String> {
        let session_id = self.require_session()?;
        self.inner
            .bridge
            .cancel_turn(&session_id)
            .await
            .map_err(|e| e.to_string())
    }

    /// Answer a Bcode permission prompt.
    ///
    /// `remember` stores the answer for later calls only when an active skill's policy caused
    /// the prompt; for most other prompts it has no effect and is not reported. Some, such as one
    /// recovered after a daemon restart, are refused with it and keep waiting: answer without it.
    ///
    /// # Errors
    ///
    /// * When it was already answered or is refused with `remember`, or the bridge is gone
    pub async fn resolve_permission(
        &self,
        request_id: &str,
        approve: bool,
        remember: bool,
    ) -> Result<(), String> {
        self.inner
            .bridge
            .resolve_permission(request_id, approve, remember)
            .await
            .map_err(|e| e.to_string())
    }

    /// The argv that opens the open conversation in `bcode tui`.
    ///
    /// # Errors
    ///
    /// * When no conversation is open, or the bridge is gone
    pub async fn open_command(&self) -> Result<Vec<String>, String> {
        let session_id = self.require_session()?;
        self.inner
            .bridge
            .open_command(&session_id)
            .await
            .map_err(|e| e.to_string())
    }

    /// The models Bcode offers now.
    ///
    /// # Errors
    ///
    /// * When Bcode cannot list them or the bridge is gone
    pub async fn models(&self) -> Result<Vec<ModelChoice>, String> {
        self.inner.bridge.models().await.map_err(|e| e.to_string())
    }

    /// Close the bridge (running turns go on in Bcode).
    pub async fn close(&self) {
        self.inner.bridge.close().await;
    }

    /// The application's own summary of a call of one of its tools.
    fn summarize(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        let name = name
            .strip_prefix(self.inner.bridge.application().id.as_str())?
            .strip_prefix('.')?;
        self.inner.tools.summarize(name, arguments)
    }

    fn require_session(&self) -> Result<String, String> {
        self.session_id()
            .ok_or_else(|| "no conversation is open".to_owned())
    }
}

fn runtime_label(bridge: &Bridge) -> String {
    let runtime = match bridge.runtime() {
        ActiveRuntime::Embedded => "embedded".to_owned(),
        ActiveRuntime::Installed { executable } => format!("installed ({})", executable.display()),
        ActiveRuntime::External => "external".to_owned(),
    };
    format!("{runtime} · bcode {}", bridge.hello().bcode_version)
}

/// Follow the open conversation again after `ended`, with growing pauses, until an observation
/// holds, the conversation is not found, or another one is opened.
async fn follow_again<T: Tools>(inner: Weak<Inner<T>>, mut ended: Ended) {
    loop {
        let Some((session_id, pause)) = inner
            .upgrade()
            .and_then(|inner| lock(&inner.state).pause_after(&ended))
        else {
            return;
        };
        tokio::time::sleep(pause).await;
        let Some(inner) = inner.upgrade() else {
            return;
        };
        match (Assistant { inner }).retry(&session_id, &ended).await {
            Some(again) => ended = again,
            None => return,
        }
    }
}

/// Turn bridge reports into app events.
async fn pump<T: Tools>(
    inner: Weak<Inner<T>>,
    mut served: mpsc::UnboundedReceiver<bridge::Served>,
) {
    while let Some(event) = served.recv().await {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let assistant = Assistant { inner };
        let event = match event {
            bridge::Served::Observation { view, .. } => {
                if assistant.session_id().as_deref() != Some(view.session_id.as_str()) {
                    continue;
                }
                AssistantEvent::Transcript(transcript::project(&view, &|name, arguments| {
                    assistant.summarize(name, arguments)
                }))
            }
            bridge::Served::ObservationEnded {
                observation_id,
                reason,
            } => {
                assistant.follow_again(Ended {
                    observation: observation_id,
                    reason,
                });
                continue;
            }
            bridge::Served::Reattached(Ok(())) => continue,
            bridge::Served::Reattached(Err(error)) => AssistantEvent::Error(format!(
                "Bcode restarted and the tools could not be registered again: {error}"
            )),
            bridge::Served::ClaimLost { session_id } => AssistantEvent::ClaimLost(session_id),
            bridge::Served::Closed => {
                AssistantEvent::Unavailable("Bcode's session bridge closed".to_owned())
            }
        };
        if assistant.inner.events.send(event).is_err() {
            return;
        }
    }
}

/// Lock `mutex`, ignoring poisoning (the data are plain values).
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use std::time::Duration;

    use super::testing::{Requests, event, scripted, tool_call};
    use super::*;

    fn app() -> Application {
        Application {
            id: "shop".to_owned(),
            agent: "ops".to_owned(),
            description: "Looks after a shop".to_owned(),
            instructions: "Be kind.".to_owned(),
            bcode_tools: vec!["filesystem.read".to_owned(), "shop.order".to_owned()],
            context_key: "branch".to_owned(),
            context_only: true,
            naming_hint: "[assistant] bcode".to_owned(),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Ask {
        Screen,
        Refund,
    }

    #[derive(Clone)]
    struct ShopTools(Host<Ask>);

    impl Tools for ShopTools {
        type Query = Ask;

        fn specs(&self) -> Vec<ToolSpec> {
            let schema = || json!({"type": "object"});
            let spec = |name, read_only| ToolSpec {
                name,
                description: "",
                read_only,
                schema,
            };
            vec![
                spec("order", true),
                spec("screen", true),
                spec("refund", false),
            ]
        }

        async fn call(&self, name: &str, arguments: Value) -> Result<Value, ToolError> {
            match name {
                "order" => Ok(json!({"id": arguments["id"], "paid": true})),
                "screen" => self.0.ask(Ask::Screen).await,
                "refund" => self.0.ask(Ask::Refund).await,
                _ => Err(ToolError::new("UNKNOWN_TOOL", name)),
            }
        }

        fn context(&self) -> Option<String> {
            Some("north".to_owned())
        }

        fn summarize(&self, name: &str, arguments: &Value) -> Option<String> {
            (name == "order").then(|| format!("order {}", arguments["id"]))
        }
    }

    async fn result_of(requests: &Requests, id: &str) -> Value {
        for _ in 0..500 {
            let found = lock(requests)
                .iter()
                .find(|r| r["op"] == "tool_result" && r["invocation_id"] == id)
                .cloned();
            if let Some(found) = found {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no result for {id}")
    }

    fn request(requests: &Requests, op: &str) -> Value {
        lock(requests)
            .iter()
            .find(|r| r["op"] == op)
            .cloned()
            .unwrap_or_else(|| panic!("no {op}"))
    }

    fn ops(requests: &Requests) -> Vec<String> {
        lock(requests)
            .iter()
            .map(|r| r["op"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// What Bcode sends for a turn: what to show, and calls of each kind of tool.
    fn a_turn(op: &str, _: usize) -> Vec<Value> {
        if op != "submit" {
            return Vec::new();
        }
        vec![
            event(&json!({
                "event": "observation",
                "observation_id": "o1",
                "sequence": 1,
                "view": {
                    "session_id": "new",
                    "items": [
                        {"id": "1", "kind": "user", "text": "where is it?"},
                        {"id": "2", "kind": "tool", "text": "", "tool": {
                            "tool_call_id": "c", "name": "shop.order",
                            "status": "running", "arguments": "{\"id\": 7}"
                        }}
                    ],
                    "turn_active": true,
                    "client_count": 1,
                    "usage": {"tokens": 1}
                }
            })),
            tool_call("i1", "shop.order", &json!({"id": 7})),
            tool_call("i2", "shop.screen", &json!({})),
            tool_call("i3", "shop.refund", &json!({})),
            tool_call("i4", "other.order", &json!({})),
        ]
    }

    #[tokio::test]
    async fn a_turn_shows_its_transcript_and_runs_the_tools() {
        let (bridge, events, requests) = scripted(app(), a_turn).await;
        let (assistant, mut events) =
            Assistant::start(bridge, events, PathBuf::from("/w"), ShopTools)
                .await
                .expect("starts");
        assert!(matches!(
            events.recv().await,
            Some(AssistantEvent::Ready { runtime, models })
                if runtime.contains("bcode test") && models.len() == 1
        ));
        let context = vec![ContextBlock {
            label: "screen".to_owned(),
            text: "orders".to_owned(),
            request_only: false,
        }];
        assistant
            .submit("where is it?", context, None, None)
            .await
            .expect("submits");

        let mut transcript = None;
        let mut asked = 0;
        while transcript.is_none() || asked < 2 {
            let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .expect("in time")
                .expect("still open");
            match event {
                AssistantEvent::Transcript(shown) => transcript = Some(shown),
                AssistantEvent::Host(request) => {
                    asked += 1;
                    let answer = match request.query {
                        Ask::Screen => Ok(json!("orders")),
                        Ask::Refund => Err("the user declined".to_owned()),
                    };
                    request.reply.send(answer).expect("the tool waits");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(matches!(
            &transcript.expect("shown").items[1],
            models::TranscriptItem::Tool { summary, .. } if summary == "order 7"
        ));
        assert!(
            result_of(&requests, "i1")
                .await
                .to_string()
                .contains("paid")
        );
        assert!(
            result_of(&requests, "i2")
                .await
                .to_string()
                .contains("orders")
        );
        assert!(
            result_of(&requests, "i3")
                .await
                .to_string()
                .contains("the user declined")
        );
        assert!(
            result_of(&requests, "i4")
                .await
                .to_string()
                .contains("UNKNOWN_TOOL")
        );

        let registered = request(&requests, "register_tools");
        let profile = &registered["profiles"][0];
        assert_eq!(profile["id"], "shop.ops");
        assert_eq!(
            profile["tools"],
            json!([
                "shop.order",
                "shop.screen",
                "shop.refund",
                "filesystem.read"
            ]),
            "no tool is named twice"
        );
        let created = request(&requests, "create_session");
        assert_eq!(created["origin"]["context"]["branch"], "north");
        assert_eq!(request(&requests, "submit")["agent"], "shop.ops");
    }

    #[tokio::test]
    async fn conversations_are_claimed_once_and_listed_by_context() {
        let (bridge, events, requests) = scripted(app(), |_, _| Vec::new()).await;
        let (assistant, _events) = Assistant::start(bridge, events, PathBuf::from("/w"), ShopTools)
            .await
            .expect("starts");
        assistant.open_conversation("s1").await.expect("opens");
        for text in ["hi", "again"] {
            assistant
                .submit(text, Vec::new(), None, None)
                .await
                .expect("submits");
        }
        let listed = assistant.list_conversations().await.expect("lists");
        assert!((listed[0].updated - 2.0).abs() < f64::EPSILON);
        assert_eq!(
            ops(&requests)[1..],
            [
                "register_tools",
                "list_models",
                "claim_session",
                "observe",
                "submit",
                "submit",
                "list_sessions"
            ]
        );
        let filter = request(&requests, "list_sessions").to_string();
        assert!(filter.contains("\"branch\":\"north\""), "{filter}");
    }

    #[tokio::test]
    async fn lost_tools_are_registered_and_claimed_again() {
        let (bridge, events, requests) = scripted(app(), |op, n| {
            if op == "submit" && n == 1 {
                vec![event(&json!({"event": "tools_lost", "reason": "restart"}))]
            } else {
                Vec::new()
            }
        })
        .await;
        let (assistant, _events) = Assistant::start(bridge, events, PathBuf::from("/w"), ShopTools)
            .await
            .expect("starts");
        assistant
            .submit("hi", Vec::new(), None, None)
            .await
            .expect("submits");
        for _ in 0..500 {
            if ops(&requests)
                .last()
                .is_some_and(|op| op == "claim_session")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ops = ops(&requests);
        assert_eq!(ops[ops.len() - 2..], ["register_tools", "claim_session"]);
    }

    /// A Bcode where every observation ends at once.
    fn ending(op: &str, n: usize) -> Vec<Value> {
        if op == "observe" {
            vec![event(&json!({
                "event": "observation_ended",
                "observation_id": format!("o{n}"),
                "reason": "gone"
            }))]
        } else {
            Vec::new()
        }
    }

    fn count(requests: &Requests, op: &str) -> usize {
        ops(requests).iter().filter(|seen| *seen == op).count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_conversation_that_cannot_be_followed_is_tried_again_with_growing_pauses() {
        let (bridge, events, requests) = scripted(app(), ending).await;
        let (assistant, _events) = Assistant::start(bridge, events, PathBuf::from("/w"), ShopTools)
            .await
            .expect("starts");
        assistant.open_conversation("s1").await.expect("opens");
        let mut previous = Duration::ZERO;
        for attempt in 2..=12 {
            let waiting = tokio::time::Instant::now();
            while count(&requests, "observe") < attempt {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let pause = waiting.elapsed();
            assert!(
                pause > previous || pause >= MAX_FOLLOW_PAUSE,
                "attempt {attempt} came after {pause:?}, the one before after {previous:?}"
            );
            assert!(pause < MAX_FOLLOW_PAUSE + Duration::from_secs(1));
            previous = pause;
        }
        assert_eq!(assistant.session_id().as_deref(), Some("s1"));

        // Opening another conversation ends the attempts for this one.
        assistant.open_conversation("s2").await.expect("opens");
        let before = count(&requests, "observe");
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(count(&requests, "observe") > before);
        assert!(
            lock(&requests)
                .iter()
                .filter(|r| r["op"] == "observe")
                .skip(before)
                .all(|r| r["session_id"] == "s2")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_conversation_that_is_not_found_is_closed_and_not_followed_again() {
        let (bridge, events, requests) = scripted(app(), ending).await;
        let (assistant, mut events) =
            Assistant::start(bridge, events, PathBuf::from("/w"), ShopTools)
                .await
                .expect("starts");
        assistant
            .open_conversation(testing::MISSING_SESSION)
            .await
            .expect("opens");
        let error = loop {
            if let AssistantEvent::Error(error) = events.recv().await.expect("still open") {
                break error;
            }
        };
        assert!(error.contains("not found"), "{error}");
        assert_eq!(assistant.session_id(), None);
        tokio::time::sleep(MAX_FOLLOW_PAUSE * 4).await;
        assert_eq!(count(&requests, "observe"), 1);
    }

    #[test]
    fn an_observation_that_lasted_starts_the_pauses_over() {
        let mut state = State::default();
        assert_eq!(state.pause(), FIRST_FOLLOW_PAUSE);
        assert_eq!(state.pause(), FIRST_FOLLOW_PAUSE * 2);
        state.short = 100;
        assert_eq!(state.pause(), MAX_FOLLOW_PAUSE);
        state.since = tokio::time::Instant::now().checked_sub(MAX_FOLLOW_PAUSE);
        assert_eq!(state.pause(), FIRST_FOLLOW_PAUSE);
    }

    #[tokio::test]
    async fn a_named_bcode_that_is_missing_is_not_replaced() {
        let dir = tempfile::tempdir().expect("a directory");
        let options = AttachOptions {
            named: NamedExecutable {
                flag: Some(dir.path().join("bcode")),
                configured: None,
            },
            ..AttachOptions::default()
        };
        let error = Bridge::attach(app(), options, RuntimeMode::Installed)
            .await
            .expect_err("not installed");
        assert!(matches!(error, AttachError::Unavailable(_)), "{error}");
    }

    #[test]
    fn origins_are_bounded_and_credentials_recognized() {
        assert!(app().origin(None).context.is_empty());
        let long = app().origin(Some(&"x".repeat(1000)));
        assert!(long.context["branch"].len() <= MAX_CONTEXT_VALUE);
        assert!(is_credential("SHOP_TOKEN_ID") && is_credential("db_password"));
        assert!(!is_credential("PATH"));
    }
}
