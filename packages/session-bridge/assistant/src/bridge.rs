//! The connection to Bcode: its tools registration, conversations and tool calls.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bcode_session_bridge::models::{
    BridgeEvent, BridgeRequest, BridgeResponse, ContextBlock, Hello, ModelChoice as BridgeModel,
    OriginFilter, SessionSummary, SessionView, ToolInvocation, ToolOutcome, VersionRange,
};
use bcode_session_bridge::{BridgeClient, BridgeEvents};
use bcode_session_bridge_assistant_models::{ConversationSummary, ModelChoice};
pub use bcode_session_bridge_runtime::{
    ActiveRuntime, AttachError, NamedExecutable, RuntimeMode, Selection,
};
use bcode_session_bridge_runtime::{AutoPreference, RuntimeOptions};
use tokio::sync::mpsc;

use crate::tools::{self, Tools};
use crate::{Application, AssistantError, lock};

/// Most transcript items in each observed snapshot.
const OBSERVED_ITEMS: u32 = 200;
/// Sessions listed per page.
const LIST_PAGE: u32 = 100;
/// How long [`Bridge::close`] waits for the bridge to exit.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How to start the session bridge.
#[derive(Debug, Clone)]
pub struct AttachOptions {
    /// An installed Bcode named explicitly.
    pub named: NamedExecutable,
    /// Environment variables removed before the bridge starts (and so from
    /// a Bcode daemon it starts), and from shell commands an embedded Bcode runs. An embedded
    /// Bcode itself still sees them, and keeps the set of the process's first attach.
    pub remove_env: BTreeSet<String>,
    /// Environment variables set for an installed Bcode's bridge.
    pub env: BTreeMap<String, String>,
    /// Bridge protocol versions to offer.
    pub versions: VersionRange,
    /// Working directory of an installed Bcode's bridge (Bcode reads project
    /// configuration from there); the application's own when `None`. [`crate::Assistant::attach`]
    /// also runs conversations there, which needs an absolute path.
    pub directory: Option<PathBuf>,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            named: NamedExecutable::default(),
            remove_env: BTreeSet::new(),
            env: BTreeMap::new(),
            versions: VersionRange::supported(),
            directory: None,
        }
    }
}

impl AttachOptions {
    fn runtime_options(self, app: &Application, mode: RuntimeMode) -> RuntimeOptions {
        RuntimeOptions {
            app: app.id.clone(),
            mode,
            auto_preference: AutoPreference::Embedded,
            named: self.named,
            naming_hint: app.naming_hint.clone(),
            private_env: self.remove_env,
            env: self.env,
            directory: self.directory,
            versions: self.versions,
            #[cfg(feature = "embedded")]
            embedded: Some(bcode_session_bridge_embedded::embedded()),
            #[cfg(not(feature = "embedded"))]
            embedded: None,
        }
    }
}

/// Something the bridge reported.
#[derive(Debug)]
pub enum Served {
    /// A complete snapshot of an observed session.
    Observation {
        /// The observation.
        observation_id: String,
        /// The snapshot.
        view: Box<SessionView>,
    },
    /// An observation ended; observe again to continue.
    ObservationEnded {
        /// The observation.
        observation_id: String,
        /// Why.
        reason: String,
    },
    /// The tools were lost (the daemon restarted) and registered again, or
    /// why that failed.
    Reattached(Result<(), String>),
    /// Another instance claimed a session; its tool calls go there now.
    ClaimLost {
        /// The session.
        session_id: String,
    },
    /// The bridge closed.
    Closed,
}

/// A connection to Bcode. Cloning shares it.
#[derive(Debug, Clone)]
pub struct Bridge {
    app: Arc<Application>,
    client: BridgeClient,
    claimed: Arc<Mutex<BTreeSet<String>>>,
    runtime: Arc<ActiveRuntime>,
}

/// A Bcode session as the history list shows it.
fn conversation_summary(session: &SessionSummary) -> ConversationSummary {
    #[allow(clippy::cast_precision_loss)] // Millisecond epochs fit f64's mantissa.
    let updated = session.updated_at_ms as f64 / 1000.0;
    ConversationSummary {
        session_id: session.id.clone(),
        title: session
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "New conversation".to_owned()),
        updated,
    }
}

/// Which Bcode [`Bridge::attach`] would use, and why.
///
/// # Errors
///
/// * [`AttachError::Unavailable`] when the selected Bcode does not exist
pub fn which(
    app: &Application,
    mode: RuntimeMode,
    named: &NamedExecutable,
) -> Result<Selection, AttachError> {
    bcode_session_bridge_runtime::resolve(
        mode,
        AutoPreference::Embedded,
        named,
        embedded_available(),
        &app.naming_hint,
    )
}

/// Stop the Bcode embedded in the application, if it runs, waiting up to `wait` for it
/// to release its conversations and plugins. This is final: it cannot be started again in this
/// process.
///
/// # Panics
///
/// * When the process hosts the embedded Bcode and this is awaited outside a Tokio runtime with
///   its timer enabled
pub async fn shutdown_embedded(wait: Duration) {
    #[cfg(feature = "embedded")]
    bcode_session_bridge_embedded::shutdown(wait).await;
    #[cfg(not(feature = "embedded"))]
    let _ = wait;
}

/// Whether this build has the embedded Bcode.
#[must_use]
pub const fn embedded_available() -> bool {
    cfg!(feature = "embedded")
}

impl Bridge {
    /// Attach to the Bcode `mode` selects.
    ///
    /// [`RuntimeMode::Auto`] uses an installed Bcode that was named explicitly, which is then
    /// never replaced, and otherwise the embedded one: a `bcode` that merely happens to be on
    /// `PATH` serves only a build without one.
    ///
    /// # Errors
    ///
    /// * [`AttachError::Unavailable`] when the selected Bcode does not exist
    /// * [`AttachError::VersionMismatch`] when it shares no protocol version with this one, or
    ///   is too old to have a session bridge
    /// * [`AttachError::Failed`] when the bridge cannot start or answer
    pub async fn attach(
        app: Application,
        options: AttachOptions,
        mode: RuntimeMode,
    ) -> Result<(Self, BridgeEvents), AttachError> {
        let attached =
            bcode_session_bridge_runtime::attach(&options.runtime_options(&app, mode)).await?;
        tracing::info!(
            "{}'s assistant uses the {} ({})",
            app.id,
            attached.runtime().label(),
            attached.reason()
        );
        Ok(Self::wrap(app, attached))
    }

    /// Speak the bridge protocol over `reader` and `writer` (a bridge the
    /// application started itself, or a scripted one in tests).
    ///
    /// # Errors
    ///
    /// * [`AttachError::VersionMismatch`] when the bridge shares no protocol
    ///   version with `versions`
    /// * [`AttachError::Failed`] when the transport fails
    pub async fn connect<R, W>(
        app: Application,
        reader: R,
        writer: W,
        versions: VersionRange,
    ) -> Result<(Self, BridgeEvents), AttachError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
        W: tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let attached =
            bcode_session_bridge_runtime::Attached::connect(reader, writer, &app.id, versions)
                .await?;
        Ok(Self::wrap(app, attached))
    }

    fn wrap(
        app: Application,
        attached: bcode_session_bridge_runtime::Attached,
    ) -> (Self, BridgeEvents) {
        let runtime = attached.runtime().clone();
        (
            Self {
                app: Arc::new(app),
                client: attached.client,
                claimed: Arc::new(Mutex::new(BTreeSet::new())),
                runtime: Arc::new(runtime),
            },
            attached.events,
        )
    }

    /// Which Bcode serves this connection.
    #[must_use]
    pub fn runtime(&self) -> &ActiveRuntime {
        &self.runtime
    }

    /// What the bridge negotiated.
    #[must_use]
    pub const fn hello(&self) -> &Hello {
        self.client.hello()
    }

    /// The application this serves.
    #[must_use]
    pub fn application(&self) -> &Application {
        &self.app
    }

    /// Register the application's tools and agent profile.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode rejects them or the bridge is gone
    pub async fn register<T: Tools>(&self, tools: &T) -> Result<(), AssistantError> {
        let tools = tools::descriptors(&self.app.id, &tools.specs(), self.client.hello().version);
        let profile = self.app.profile(&tools);
        self.client
            .register_tools(&self.app.id, tools, vec![profile])
            .await?;
        Ok(())
    }

    /// Create a conversation in `directory` (absolute) about `context`,
    /// claimed for the application's tools (which [`Self::register`] must have
    /// registered first).
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode rejects it or the bridge is gone
    pub async fn create_conversation(
        &self,
        context: Option<&str>,
        directory: &Path,
    ) -> Result<SessionSummary, AssistantError> {
        let session = self
            .client
            .create_session(
                None,
                directory.display().to_string(),
                Some(self.app.origin(context)),
                Some(self.app.profile_id()),
                None,
            )
            .await?;
        lock(&self.claimed).insert(session.id.clone());
        Ok(session)
    }

    /// Offer the application's tools in `session_id` from its next turn on.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode refuses (the tools are not registered), or the
    ///   session or the bridge is gone
    pub async fn claim(&self, session_id: &str) -> Result<(), AssistantError> {
        self.client.claim_session(session_id).await?;
        lock(&self.claimed).insert(session_id.to_owned());
        Ok(())
    }

    /// The application's conversations, newest activity first; only those about `context` when
    /// it is given and not empty.
    ///
    /// Older ones can be missing: only the 100 most recently active Bcode sessions, of any
    /// application, are searched.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when listing fails or the bridge is gone
    pub async fn list_conversations(
        &self,
        context: Option<&str>,
    ) -> Result<Vec<ConversationSummary>, AssistantError> {
        let filter = OriginFilter {
            app_id: Some(self.app.id.clone()),
            context: self.app.origin(context).context,
        };
        let page = self
            .client
            .list_sessions(Some(filter), None, None, LIST_PAGE)
            .await?;
        Ok(page.sessions.iter().map(conversation_summary).collect())
    }

    /// Observe a conversation; snapshots arrive as
    /// `Served::Observation` with the returned id.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode rejects the session id or the bridge is gone
    pub async fn observe(&self, session_id: &str) -> Result<String, AssistantError> {
        Ok(self.client.observe(session_id, OBSERVED_ITEMS).await?)
    }

    /// Stop an observation.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when the bridge is gone
    pub async fn stop_observing(&self, observation_id: &str) -> Result<(), AssistantError> {
        Ok(self.client.stop_observing(observation_id).await?)
    }

    /// Whether Bcode says that it does not find a conversation: it was deleted, or its storage
    /// cannot be reached. Its claim is forgotten then.
    pub(crate) async fn is_missing(&self, session_id: &str) -> bool {
        let missing = matches!(
            self.client.summary(session_id).await,
            Err(error) if error.code() == Some("session_not_found")
        );
        if missing {
            lock(&self.claimed).remove(session_id);
        }
        missing
    }

    /// Send a message with its context blocks, as the application's agent, with
    /// `choice`'s model (when `None`, the one selected in the conversation, else Bcode's
    /// default). Unclaimed conversations are claimed first. Returns the turn id.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode refuses the claim or the turn,
    ///   or the bridge is gone
    pub async fn submit(
        &self,
        session_id: &str,
        text: &str,
        context: Vec<ContextBlock>,
        choice: Option<&ModelChoice>,
        effort: Option<&str>,
    ) -> Result<String, AssistantError> {
        if !lock(&self.claimed).contains(session_id) {
            self.claim(session_id).await?;
        }
        let request = BridgeRequest::Submit {
            session_id: session_id.to_owned(),
            text: text.to_owned(),
            context,
            model: choice.map(|choice| BridgeModel {
                provider: Some(choice.provider.clone()).filter(|provider| !provider.is_empty()),
                model: choice.model.clone(),
            }),
            effort: effort.map(str::to_owned),
            agent: Some(self.app.profile_id()),
        };
        match self.client.request(request).await? {
            BridgeResponse::Submitted { turn_id, .. } => Ok(turn_id),
            _ => Err(AssistantError::Bcode {
                code: "unexpected_response".to_owned(),
                message: "Bcode's session bridge sent an unexpected response".to_owned(),
            }),
        }
    }

    /// Cancel a conversation's running turn.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode refuses or the bridge is gone
    pub async fn cancel_turn(&self, session_id: &str) -> Result<(), AssistantError> {
        Ok(self.client.cancel_turn(session_id).await?)
    }

    /// Answer a Bcode permission request.
    ///
    /// `remember` stores the answer for later calls only when an active skill's policy caused
    /// the request; for most other requests it has no effect and is not reported. Some, such as
    /// one recovered after a daemon restart, are refused with it and keep waiting: answer without
    /// it.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when it was already answered or is refused with `remember`,
    ///   or the bridge is gone
    pub async fn resolve_permission(
        &self,
        permission_id: &str,
        approve: bool,
        remember: bool,
    ) -> Result<(), AssistantError> {
        Ok(self
            .client
            .resolve_permission(permission_id, approve, remember)
            .await?)
    }

    /// The models Bcode offers.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode cannot list them or the bridge is gone
    pub async fn models(&self) -> Result<Vec<ModelChoice>, AssistantError> {
        Ok(self
            .client
            .list_models()
            .await?
            .into_iter()
            .map(|model| ModelChoice {
                label: model.display_name.unwrap_or_else(|| model.model.clone()),
                provider: model.provider,
                model: model.model,
                efforts: model.efforts,
                input_usd_per_million: model.input_usd_per_million,
                output_usd_per_million: model.output_usd_per_million,
            })
            .collect())
    }

    /// Delete a conversation.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode refuses or the bridge is gone
    pub async fn delete(&self, session_id: &str) -> Result<(), AssistantError> {
        self.client.delete(session_id).await?;
        lock(&self.claimed).remove(session_id);
        Ok(())
    }

    /// The command that opens a conversation in `bcode tui`.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when Bcode rejects the session id or the bridge is gone
    pub async fn open_command(&self, session_id: &str) -> Result<Vec<String>, AssistantError> {
        Ok(self.client.open_command(session_id).await?)
    }

    /// Close the bridge (which drops the application's tools; running turns go on) and
    /// wait briefly for it to exit.
    pub async fn close(&self) {
        let _ = tokio::time::timeout(CLOSE_WAIT, self.client.close()).await;
    }

    /// Handle the bridge's events until it closes: snapshots go to `sink`,
    /// tool calls run concurrently against `tools` (each until it answers,
    /// its deadline passes, or Bcode cancels it), and after `tools_lost` the
    /// tools are registered again and the conversations claimed again. It also
    /// stops when it finds `sink` closed; calls still running then are aborted.
    pub async fn serve<T: Tools>(
        &self,
        mut events: BridgeEvents,
        tools: T,
        sink: mpsc::UnboundedSender<Served>,
    ) {
        let mut running: BTreeMap<String, tokio::task::AbortHandle> = BTreeMap::new();
        while let Some(event) = events.recv().await {
            running.retain(|_, call| !call.is_finished());
            let forwarded = match event {
                BridgeEvent::Observation {
                    observation_id,
                    view,
                    ..
                } => sink.send(Served::Observation {
                    observation_id,
                    view,
                }),
                BridgeEvent::ObservationEnded {
                    observation_id,
                    reason,
                } => sink.send(Served::ObservationEnded {
                    observation_id,
                    reason,
                }),
                // Nothing here follows a session by its events.
                BridgeEvent::SessionEvents { .. } => Ok(()),
                BridgeEvent::ToolInvoke(call) => {
                    let invocation_id = call.invocation_id.clone();
                    let task = tokio::spawn(answer_call(self.clone(), call, tools.clone()));
                    running.insert(invocation_id, task.abort_handle());
                    Ok(())
                }
                BridgeEvent::ToolCancel { invocation_id } => {
                    if let Some(call) = running.remove(&invocation_id) {
                        call.abort();
                    }
                    Ok(())
                }
                BridgeEvent::ClaimLost { session_id } => {
                    lock(&self.claimed).remove(&session_id);
                    sink.send(Served::ClaimLost { session_id })
                }
                BridgeEvent::ToolsLost { reason } => {
                    tracing::info!(
                        "assistant: Bcode dropped the tools ({reason}); registering again"
                    );
                    // Registering waits for responses, which the bridge
                    // delivers only while its events keep being read.
                    let bridge = self.clone();
                    let tools = tools.clone();
                    let sink = sink.clone();
                    tokio::spawn(async move {
                        let _ = sink.send(Served::Reattached(bridge.reattach(&tools).await));
                    });
                    Ok(())
                }
            };
            if forwarded.is_err() {
                break;
            }
        }
        for call in running.values() {
            call.abort();
        }
        let _ = sink.send(Served::Closed);
    }

    /// Register again and claim every conversation claimed before.
    async fn reattach<T: Tools>(&self, tools: &T) -> Result<(), String> {
        self.register(tools)
            .await
            .map_err(|error| error.to_string())?;
        let claimed: Vec<String> = lock(&self.claimed).iter().cloned().collect();
        for session_id in claimed {
            if let Err(error) = self.client.claim_session(&session_id).await {
                tracing::warn!("assistant: could not claim {session_id} again: {error}");
                lock(&self.claimed).remove(&session_id);
            }
        }
        Ok(())
    }
}

/// Run one tool call and answer it.
async fn answer_call<T: Tools>(bridge: Bridge, call: ToolInvocation, tools: T) {
    let deadline = Duration::from_millis(u64::from(call.deadline_ms));
    let outcome = tokio::time::timeout(
        deadline,
        tools::invoke(
            &tools,
            &bridge.app.id,
            &call.tool_name,
            &call.arguments_json,
        ),
    )
    .await
    .unwrap_or_else(|_| ToolOutcome::Failed {
        code: "TIMEOUT".to_owned(),
        message: format!("{} did not finish the call in time", bridge.app.id),
    });
    if let Err(error) = bridge
        .client
        .tool_result(&call.invocation_id, outcome)
        .await
    {
        tracing::warn!("assistant: could not answer a tool call: {error}");
    }
}
