//! Explicit terminal ownership across pre-session and session screens.

use std::future::Future;
use std::io::{self, Stdout};

use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::damage::Damage;
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::LocalRect;
use bmux_tui::prelude::{Style, TextBlock, TextWrap};
use bmux_tui::terminal::Terminal;
use bmux_tui::terminal_io::TerminalGuard;

use crate::between_views::{BetweenViews, Carried, LeftBehind, TypedAhead};
use crate::runtime::ChatEnd;
use crate::wait_input::{TerminalWaitInput, WaitInput};
use crate::{TuiError, TuiLaunchOptions};

/// Caller-owned recovery choice after a normalized error is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalRecoveryAction {
    /// Retry only when the domain operation can safely be repeated.
    Retry,
    /// Return to the preceding screen.
    Back,
    /// Close the interactive journey.
    Close,
}

/// One alternate-screen/raw-input lifetime, without requiring a session.
///
/// Screens borrow its writer sequentially and await input shutdown before returning.
/// Dropping the shell restores the terminal, including on errors.
///
/// After [`Self::run_chat`] or [`Self::run_plugin_surface`] returns an error, or a screen
/// fails, the shell opens no further screen ([`Self::can_continue`]); call [`Self::finish`].
// Each flag is an independent fact about this lifetime.
#[allow(clippy::struct_excessive_bools)]
pub struct TerminalShell {
    // Declared before the terminal guard: loaded plugin frontends are released before the
    // terminal is restored.
    presentation_cache: Option<crate::runtime::PresentationCacheScope>,
    guard: Option<TerminalGuard<Stdout>>,
    stop_requested: bool,
    /// What was typed for a view and not handled yet.
    typed: TypedAhead,
    // Retain a failed wait's presentation/cleanup independently from its operation result.
    // No fresh terminal may replace uncertain output authority.
    screen_error: Option<TuiError>,
    handoff_blocked: bool,
    chat_opened: bool,
    selected_frontend: Option<Box<crate::plugin_tui::SelectedFrontendStartup>>,
    explicit_frontend_selected: bool,
    starts_with: Option<SessionListStart>,
    /// What the next chat screen tells first.
    notice: Option<String>,
}

/// The session list, as the first thing that a chat screen shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionListStart {
    /// Why it is shown, when the user asked for something else.
    pub reason: Option<String>,
}

/// The last line of a text that arrives in pieces.
#[derive(Default)]
struct LastLine {
    full: Vec<u8>,
    open: Vec<u8>,
}

impl LastLine {
    /// The most of a line that is kept.
    const MAX: usize = 1024;

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if *byte != b'\n' {
                if self.open.len() < Self::MAX {
                    self.open.push(*byte);
                }
            } else if self.open.iter().all(u8::is_ascii_whitespace) {
                self.open.clear();
            } else {
                self.full = std::mem::take(&mut self.open);
            }
        }
    }

    /// The line without control characters and without the word that it is an error.
    fn text(&self) -> Option<String> {
        let is_empty = self.open.iter().all(u8::is_ascii_whitespace);
        let line = if is_empty { &self.full } else { &self.open };
        let line: String = (String::from_utf8_lossy(line).chars())
            .filter(|character| !character.is_control())
            .collect();
        let line = line.trim();
        let line = line.strip_prefix("error: ").unwrap_or(line);
        (!line.is_empty()).then(|| line.to_owned())
    }
}

/// Pass on what `from` says to `to`, and remember the last line of it.
async fn pass_on(
    from: Option<impl tokio::io::AsyncRead + Unpin>,
    mut to: impl tokio::io::AsyncWrite + Unpin,
    last: &mut LastLine,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let Some(mut from) = from else {
        return;
    };
    let mut buffer = [0; 1024];
    while let Ok(count @ 1..) = from.read(&mut buffer).await {
        last.add(&buffer[..count]);
        let _ = to.write_all(&buffer[..count]).await;
        let _ = to.flush().await;
    }
}

// Own the yielded writer while another program has the terminal. Cancellation must not leave a
// surviving shell without terminal ownership.
struct YieldedTerminal<'a> {
    slot: &'a mut Option<TerminalGuard<Stdout>>,
    writer: Option<Stdout>,
}

impl YieldedTerminal<'_> {
    fn restore(&mut self) -> io::Result<()> {
        if let Some(writer) = self.writer.take() {
            *self.slot = Some(TerminalGuard::enter(writer)?);
        }
        Ok(())
    }
}

impl Drop for YieldedTerminal<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// What a conversation screen opens.
pub enum Opening {
    /// An existing session, or a new one of Bcode's own agent for `None`.
    Session(Option<bcode_session_models::SessionId>),
    /// An agent's conversation, which goes on with another model of that agent.
    Model {
        session_id: bcode_session_models::SessionId,
        model_id: String,
    },
    /// An external agent that is starting.
    Agent(crate::AgentStart),
    /// A conversation whose agent could not be used: another choice comes before any message.
    Unstarted(crate::agent_start::ChosenAgent),
}

impl Opening {
    const fn session(&self) -> Option<bcode_session_models::SessionId> {
        match self {
            Self::Session(session_id) => *session_id,
            Self::Model { session_id, .. } => Some(*session_id),
            Self::Agent(_) | Self::Unstarted(_) => None,
        }
    }
}

/// The text of `request` that `opening` shows: text without a session goes along with the choice,
/// other text stays with its own conversation.
fn goes_along(opening: &Opening, request: &crate::ExecutionPickerRequest) -> Option<String> {
    (request.session_id.is_none() || opening.session() == request.session_id)
        .then(|| request.draft.clone())
}

/// Bcode closes between two conversations: text without a session is there again next time.
async fn keep_for_next_time(request: &crate::ExecutionPickerRequest) {
    if request.session_id.is_none() && !request.draft.is_empty() {
        crate::runtime::keep_launch_draft(request.working_directory.clone(), request.draft.clone())
            .await;
    }
}

/// Where `texts`, written for `chosen`, go when its session cannot be opened. Not to a conversation of
/// Bcode's own agent: Enter must not send them there.
fn after_failed_open(
    chosen: crate::agent_start::ChosenAgent,
    texts: &[String],
) -> (Opening, Option<String>) {
    (
        Opening::Unstarted(chosen),
        (!texts.is_empty()).then(|| texts.join("\n\n")),
    )
}

/// The draft of a session, followed by what was written while it opened.
fn joined_draft(stored: Option<String>, written: String) -> Option<String> {
    match stored.filter(|stored| !stored.trim().is_empty()) {
        Some(stored) if written.trim().is_empty() || stored == written => Some(stored),
        Some(stored) => Some(format!("{stored}\n\n{written}")),
        None => (!written.is_empty()).then_some(written),
    }
}

/// An attached managed session, with the messages written while its agent started.
struct ManagedEntry {
    connection: bcode_client::ManagedSessionConnection,
    attached: bcode_client::AttachedSessionHistory,
}

/// Attach exactly the session that the start acknowledged.
async fn attach_started(
    started: &crate::StartedAgent,
    request: bcode_session_models::ProjectionWindowRequest,
) -> Result<
    (
        bcode_client::ManagedSessionConnection,
        bcode_client::AttachedSessionHistory,
    ),
    TuiError,
> {
    let (connection, attached) = bcode_client::ManagedSessionClient::default_endpoint()
        .attach_session_projection_window(started.session_id, request)
        .await?;
    let binding = connection.binding().await?;
    validate_selected_target(started.target.as_ref(), &binding.target)?;
    Ok((connection, attached))
}

fn validate_selected_attachment(
    expected: &bcode_harness_models::HarnessSessionTarget,
    actual: &bcode_harness_models::HarnessSessionTarget,
) -> Result<(), TuiError> {
    use bcode_harness_models::HarnessSessionTarget;
    let compatible = match (expected, actual) {
        (
            HarnessSessionTarget::Prepared { session: prepared },
            HarnessSessionTarget::Confirmed { session: binding },
        ) => expected
            .validate_confirmation(&prepared.open_id, binding)
            .is_ok(),
        _ => expected == actual,
    };
    if !compatible {
        return Err(io::Error::other(
            "Selected managed target changed before attachment; no fallback or replay",
        )
        .into());
    }
    Ok(())
}

impl TerminalShell {
    /// Enter the terminal once for an interactive journey.
    ///
    /// # Errors
    /// Returns terminal setup errors.
    pub fn enter() -> Result<Self, TuiError> {
        Ok(Self {
            presentation_cache: Some(crate::runtime::PresentationCacheScope::enter()),
            guard: Some(TerminalGuard::enter(io::stdout())?),
            stop_requested: false,
            typed: TypedAhead::default(),
            screen_error: None,
            handoff_blocked: false,
            chat_opened: false,
            selected_frontend: None,
            explicit_frontend_selected: false,
            starts_with: None,
            notice: None,
        })
    }

    /// Have the next chat screen start with the session list.
    pub fn start_with_session_list(&mut self, start: SessionListStart) {
        self.starts_with = Some(start);
    }

    /// Select compatible executable frontend artifacts for the next chat startup.
    /// Admission failure never substitutes daemon code or a bundled implementation.
    /// It covers one chat screen: a later one in this shell, such as after switching sessions,
    /// fails with `frontend_selection_consumed` unless a frontend is selected again.
    pub fn set_selected_frontend(&mut self, startup: crate::plugin_tui::SelectedFrontendStartup) {
        self.explicit_frontend_selected = true;
        self.selected_frontend = Some(Box::new(startup));
    }

    /// Borrow a fresh screen presenter without leaving the alternate screen.
    ///
    /// # Errors
    /// Returns terminal dimension or writer errors, or refuses after an earlier screen failure.
    pub fn terminal(&mut self) -> Result<Terminal<&mut Stdout>, TuiError> {
        admit_screen(self.handoff_blocked, self.screen_error.is_some())?;
        let area = crate::terminal_area()?;
        let writer = self
            .guard
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal shell is yielded to native authentication"))?
            .writer_mut()
            .ok_or_else(|| io::Error::other("terminal shell writer unavailable"))?;
        Ok(Terminal::new(writer, area))
    }

    /// Prevent a new screen after a failed runtime whose terminal authority is uncertain.
    pub(crate) const fn block_handoff(&mut self) {
        self.handoff_blocked = true;
    }

    /// Whether another screen can open, also to show why the last operation failed.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        self.guard.is_some() && !self.handoff_blocked && self.screen_error.is_none()
    }

    /// Whether a conversation was opened during this journey.
    #[must_use]
    pub const fn chat_opened(&self) -> bool {
        self.chat_opened
    }

    /// Whether the most recent initialization wait saw an exit request or a screen failure.
    ///
    /// Callers retain/reconcile its actual result before honoring this request.
    #[must_use]
    pub const fn stop_requested(&self) -> bool {
        self.stop_requested
    }

    /// Run the setup without creating a session or restoring the terminal.
    ///
    /// `launch` holds the options of the conversation that the setup may start. With `None`, as
    /// inside a conversation, the setup offers neither that start nor its permission mode.
    ///
    /// # Errors
    /// Returns setup, configuration, or terminal errors. [`Self::can_continue`] tells whether
    /// the caller can still show them here.
    pub async fn run_setup(
        &mut self,
        allow_discovery: bool,
        launch: Option<TuiLaunchOptions>,
    ) -> Result<crate::SetupResult, TuiError> {
        self.run_setup_connecting(allow_discovery, None, launch)
            .await
    }

    /// [`Self::run_setup`], opened at connecting the provider with the ID or display name
    /// `provider`. An unknown one is named, and the choice of providers is shown.
    ///
    /// # Errors
    /// Returns setup, configuration, or terminal errors.
    pub async fn run_setup_connecting(
        &mut self,
        allow_discovery: bool,
        provider: Option<&str>,
        launch: Option<TuiLaunchOptions>,
    ) -> Result<crate::SetupResult, TuiError> {
        Box::pin(crate::run_setup_in_shell(
            self,
            allow_discovery,
            provider,
            launch,
        ))
        .await
    }

    /// Run chat in this terminal lifetime.
    ///
    /// # Errors
    /// Returns client, configuration, plugin, or terminal errors.
    #[allow(clippy::future_not_send)]
    pub async fn run_chat(
        &mut self,
        session_id: Option<bcode_session_models::SessionId>,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        Box::pin(self.run_opening(Opening::Session(session_id), plugins, options, None)).await
    }

    /// Open the conversation of an agent that is starting, at once. It takes text meanwhile and
    /// goes over to the agent's session when that is there.
    ///
    /// # Errors
    /// Returns client, configuration, plugin, or terminal errors. A start that fails is told in
    /// the conversation instead.
    #[allow(clippy::future_not_send)]
    pub async fn run_agent_start(
        &mut self,
        start: crate::AgentStart,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        Box::pin(self.run_opening(Opening::Agent(start), plugins, options, None)).await
    }

    /// Load what the conversation is drawn with in the background, so that it opens at once later.
    /// This starts no agent and changes nothing.
    pub fn preload_chat(&self, plugins: &[bcode_plugin::StaticBundledPlugin]) {
        if self.selected_frontend.is_none() {
            let plugins = plugins.to_vec();
            tokio::spawn(async move {
                let _ = crate::runtime::prepare_presentation(&plugins).await;
            });
        }
    }

    /// Run conversations until the user closes one, going from one to the next as they choose.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn run_opening(
        &mut self,
        mut opening: Opening,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
        mut draft: Option<String>,
    ) -> Result<(), TuiError> {
        loop {
            let between = BetweenViews::new(self.typed.clone());
            let result =
                Box::pin(self.run_chat_screen(opening, plugins, options, draft.take(), &between))
                    .await;
            let result = complete_runtime_screen(&mut self.handoff_blocked, result);
            let request = match with_untold(result, &between)? {
                ChatEnd::Closed => return self.tell_untold(between.take_untold()).await,
                ChatEnd::Started(opened) => {
                    return Box::pin(self.run_started_agent(opened, plugins, options)).await;
                }
                ChatEnd::ExecutionPicker(request) => request,
            };
            self.tell_untold(between.carried.take_untold()).await?;
            opening = Box::pin(self.select_or_return(&request)).await?;
            draft = goes_along(&opening, &request);
            if self.stop_requested() {
                keep_for_next_time(&request).await;
                return self.tell_untold(between.take_untold()).await;
            }
        }
    }

    /// Open what was chosen for `request`, with its text where that belongs.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn run_chosen(
        &mut self,
        opening: Opening,
        request: crate::ExecutionPickerRequest,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        let draft = goes_along(&opening, &request);
        Box::pin(self.run_opening(opening, plugins, options, draft)).await
    }

    /// What to open for `request`; its own conversation if the choice could not be carried out.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn select_or_return(
        &mut self,
        request: &crate::ExecutionPickerRequest,
    ) -> Result<Opening, TuiError> {
        let error = match Box::pin(self.select_execution(request)).await {
            Ok(opening) => return Ok(opening),
            Err(error) => error,
        };
        // It was meant for what was chosen, not for the conversation that comes back.
        self.typed.do_not_send();
        // Protocol messages are already written for the user; skip the wrapper text.
        let reason = match &error {
            crate::TuiError::Client(bcode_client::ClientError::Protocol(message)) => {
                message.clone()
            }
            other => other.to_string(),
        };
        let reason = if reason.ends_with('.') {
            reason
        } else {
            format!("{reason}.")
        };
        self.show_error_without_retry(&format!(
            "Could not switch: {reason} You are back in your conversation; nothing else changed."
        ))
        .await?;
        Ok(request.origin())
    }

    /// Go over to the session of an agent that started behind its conversation.
    #[allow(clippy::future_not_send)]
    async fn run_started_agent(
        &mut self,
        opened: crate::agent_start::OpenedAgent,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        let crate::agent_start::OpenedAgent {
            chosen,
            started,
            in_its_session,
            draft,
            waiting,
        } = opened;
        let mut texts: Vec<String> = (waiting.iter())
            .map(|message| message.text().to_owned())
            .collect();
        texts.extend((!draft.trim().is_empty()).then(|| draft.clone()));
        let request =
            crate::history_flow::initial_transcript_window_request(self.terminal()?.area());
        // The terminal is not read meanwhile: keys stay in it for the session's own screen.
        let attached = attach_started(&started, request).await;
        let error = match attached {
            Ok((connection, mut attached)) => {
                let draft = if in_its_session {
                    Some(draft)
                } else if draft.is_empty() && waiting.is_empty() {
                    None
                } else {
                    Some(joined_draft(attached.draft.take(), draft).unwrap_or_default())
                };
                let left = LeftBehind {
                    waiting,
                    draft,
                    ..LeftBehind::default()
                };
                let between = BetweenViews {
                    typed: self.typed.clone(),
                    carried: Carried::of(left),
                };
                let result = Box::pin(self.managed_journey(
                    bcode_client::ManagedSessionClient::default_endpoint(),
                    started.session_id,
                    started.target,
                    plugins,
                    options,
                    Some(ManagedEntry {
                        connection,
                        attached,
                    }),
                    &between,
                ))
                .await;
                match result {
                    // The conversation never opened, so all text still is here.
                    Err(error) if !between.carried.was_opened() => error,
                    result => return self.end_journey(&between, result).await,
                }
            }
            Err(error) => error,
        };
        self.show_error_without_retry(&format!(
            "The agent is ready, but its conversation could not be opened: {error}. Open it from Sessions. Nothing was sent, and your text is kept."
        ))
        .await?;
        let (mut opening, draft) = after_failed_open(chosen, &texts);
        if in_its_session {
            opening = Opening::Session(Some(started.session_id));
        }
        Box::pin(self.run_opening(opening, plugins, options, draft)).await
    }

    #[allow(clippy::future_not_send)]
    async fn run_chat_screen(
        &mut self,
        opening: Opening,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
        draft: Option<String>,
        between: &BetweenViews,
    ) -> Result<ChatEnd, TuiError> {
        self.chat_opened = true;
        // An explicit selection is one launch's executable authority; a later chat
        // screen in this shell (for example after switching sessions) must not
        // silently substitute bundled frontends for it.
        if self.selected_frontend.is_none() && self.explicit_frontend_selected {
            return Err(TuiError::PluginService {
                code: "frontend_selection_consumed".to_owned(),
                message: "explicit frontend startup must be supplied again; bundled substitution is disabled".to_owned(),
            });
        }
        let preparation = {
            let selected = self.selected_frontend.take();
            async move {
                match selected {
                    Some(startup) => {
                        Box::pin(crate::runtime::prepare_selected_presentation(*startup)).await
                    }
                    None => crate::runtime::prepare_presentation(plugins).await,
                }
            }
        };
        let entry = match opening {
            Opening::Session(session_id) => Ok((session_id, None)),
            Opening::Model {
                session_id,
                model_id,
            } => Ok((
                Some(session_id),
                Some(crate::runtime::ModelChange::new(session_id, model_id)),
            )),
            Opening::Agent(start) => Err(crate::runtime::AgentEntry::Starting(start)),
            Opening::Unstarted(chosen) => Err(crate::runtime::AgentEntry::Unstarted(chosen)),
        };
        let (session_id, change) = match entry {
            Ok(session) => session,
            Err(entry) => {
                // No progress screen here: it would take the keys that are meant for the composer.
                return Box::pin(crate::runtime::run_agent_entry_chat(
                    &mut self.terminal()?,
                    entry,
                    Box::pin(preparation).await?,
                    plugins,
                    options,
                    draft.unwrap_or_default(),
                    between.clone(),
                ))
                .await;
            }
        };
        // Connecting and loading the presentation are independent; neither waits on the other.
        if draft.is_some() {
            // Until the conversation has it.
            between.carried.put(LeftBehind::written(Vec::new(), draft));
        }
        let Some((connection, presentation)) = Box::pin(self.wait_for_view(
            "Opening the conversation…",
            Box::pin(async {
                tokio::try_join!(
                    Box::pin(crate::runtime::prepare_connection(session_id)),
                    Box::pin(preparation)
                )
            }),
        ))
        .await?
        else {
            return Ok(ChatEnd::Closed);
        };
        if self.stop_requested() {
            return Ok(ChatEnd::Closed);
        }
        let start = crate::runtime::ChatStart {
            change,
            session_list: self.starts_with.take(),
            notice: self.notice.take(),
        };
        Box::pin(crate::runtime::run_prepared_chat_with_presentation(
            &mut self.terminal()?,
            connection,
            presentation,
            plugins,
            options,
            start,
            between.clone(),
        ))
        .await
    }

    /// Attach the exact canonical managed session without constructing a model client.
    /// The caller retains the sealed connection for managed controls and must consume
    /// its filtered stream; no raw transport or model submission route is returned.
    /// An exit request does not cancel the attachment; check [`Self::stop_requested`].
    /// # Errors
    /// Returns terminal, canonical binding, bounded projection or attach errors.
    pub async fn prepare_managed_chat(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
        request: bcode_session_models::ProjectionWindowRequest,
    ) -> Result<
        Option<(
            bcode_client::ManagedSessionConnection,
            bcode_client::AttachedSessionHistory,
        )>,
        TuiError,
    > {
        Box::pin(
            self.wait_for_view("Connecting to the managed session…", async {
                client
                    .attach_session_projection_window(session_id, request)
                    .await
                    .map_err(TuiError::from)
            }),
        )
        .await
    }

    /// Run the existing root conversation UI with sealed managed application access.
    /// # Errors
    /// Returns canonical attachment, configuration or terminal errors without fallback.
    #[allow(clippy::future_not_send)]
    pub async fn run_managed_chat(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        self.run_managed_chat_bound(client, session_id, None, plugins, options)
            .await
    }

    /// Attach exactly the target acknowledged by selected canonical creation.
    /// Prepared identity may only advance to matching confirmed identity; no replacement route
    /// or ownership generation is accepted and no native operation is replayed.
    /// # Errors
    /// Returns target validation, attachment, terminal, or changed-binding errors.
    pub async fn run_selected_managed_chat(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        target: bcode_harness_models::HarnessSessionTarget,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        target
            .validate()
            .map_err(|_| io::Error::other("Invalid selected session target"))?;
        let session_id = target
            .session_id()
            .parse()
            .map_err(|_| io::Error::other("Invalid selected session identity"))?;
        let target = Some(target);
        self.run_managed_chat_bound(client, session_id, target, plugins, options)
            .await
    }

    /// No further view follows: show why, with the text that is stored nowhere else.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn fail_journey(
        &mut self,
        between: &BetweenViews,
        message: String,
    ) -> Result<(), TuiError> {
        let message = between.told_in(message);
        self.show_error_without_retry(&message).await.map(drop)
    }

    /// No further view follows, for whatever `result`: the user reads the text that is stored nowhere
    /// else, if there is any.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn end_journey(
        &mut self,
        between: &BetweenViews,
        result: Result<(), TuiError>,
    ) -> Result<(), TuiError> {
        match result {
            Ok(()) => self.tell_untold(between.take_untold()).await,
            // No view had it, so that this is not a failure of the terminal.
            Err(error) if between.carried.is_held() && self.can_continue() => {
                match between.take_untold() {
                    Some(text) => self
                        .show_error_without_retry(&format!("{error}\n\n{text}"))
                        .await
                        .map(drop),
                    None => Err(error),
                }
            }
            result => with_untold(result, between),
        }
    }

    /// Show `text`, which is stored nowhere, before the screens that had it are gone.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn tell_untold(&mut self, text: Option<String>) -> Result<(), TuiError> {
        let Some(text) = text else {
            return Ok(());
        };
        let text = format!("{}\n\n{text}", crate::runtime::NOT_STORED);
        if self.can_continue() {
            self.show_error_without_retry(&text).await.map(drop)
        } else {
            Err(io::Error::other(text).into())
        }
    }

    /// Attach a managed session; `None` when the user closed Bcode meanwhile.
    #[allow(clippy::future_not_send)]
    async fn managed_entry(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
    ) -> Result<Option<ManagedEntry>, TuiError> {
        let request =
            crate::history_flow::initial_transcript_window_request(self.terminal()?.area());
        let prepared = Box::pin(self.prepare_managed_chat(client, session_id, request)).await?;
        if self.stop_requested() {
            return Ok(None);
        }
        Ok(prepared.map(|(connection, attached)| ManagedEntry {
            connection,
            attached,
        }))
    }

    /// Attach a managed session again. Its history is on the screen already, and stays there. `None`
    /// when the user closed Bcode meanwhile.
    async fn managed_reentry(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
    ) -> Result<Option<ManagedEntry>, TuiError> {
        let window =
            crate::history_flow::initial_transcript_window_request(self.terminal()?.area());
        let attached = self.wait_behind_the_conversation(async {
            client
                .attach_session_projection_window(session_id, window)
                .await
                .map_err(TuiError::from)
        });
        let attached = Box::pin(attached).await?;
        Ok(attached.map(|(connection, attached)| ManagedEntry {
            connection,
            attached,
        }))
    }

    /// The agent of `session_id` does not run because of `reason`, and nothing is left to attach to:
    /// the session opens as an ordinary one, with its history, and asks for a model. What `between`
    /// holds goes into the composer.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn open_without_agent(
        &mut self,
        session_id: bcode_session_models::SessionId,
        reason: String,
        between: &BetweenViews,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        between.typed.do_not_send();
        let (text, doubtful) = crate::runtime::text_and_doubt(between.carried.take());
        self.notice = Some(match doubtful {
            Some(doubtful) => format!("{reason}\n\n{doubtful}"),
            None => reason,
        });
        let opening = Opening::Session(Some(session_id));
        Box::pin(self.run_opening(opening, plugins, options, text)).await
    }

    #[allow(clippy::future_not_send)]
    async fn run_managed_chat_bound(
        &mut self,
        client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
        selected_target: Option<bcode_harness_models::HarnessSessionTarget>,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
    ) -> Result<(), TuiError> {
        let between = BetweenViews::new(self.typed.clone());
        let result = Box::pin(self.managed_journey(
            client,
            session_id,
            selected_target,
            plugins,
            options,
            None,
            &between,
        ))
        .await;
        self.end_journey(&between, result).await
    }

    #[allow(clippy::future_not_send, clippy::too_many_arguments)]
    async fn managed_journey(
        &mut self,
        mut client: bcode_client::ManagedSessionClient,
        session_id: bcode_session_models::SessionId,
        mut selected_target: Option<bcode_harness_models::HarnessSessionTarget>,
        plugins: &[bcode_plugin::StaticBundledPlugin],
        options: TuiLaunchOptions,
        mut started: Option<ManagedEntry>,
        between: &BetweenViews,
    ) -> Result<(), TuiError> {
        use crate::runtime::{ManagedJourneyEnd as End, ManagedJourneyStep as Step};
        self.chat_opened = true;
        let expected_config = bcode_config::encode_effective_config(&bcode_config::load_config()?)?;
        let mut expected_binding = None;
        let mut budget = crate::runtime::ManagedReentryBudget::default();
        let mut notes = crate::runtime::ManagedEntryNotes {
            between: between.clone(),
            ..crate::runtime::ManagedEntryNotes::default()
        };
        loop {
            require_unchanged_config(&expected_config)?;
            let entry = if let Some(entry) = started.take() {
                notes.status = Some("Ready".to_owned());
                entry
            } else if notes.resumed || notes.resume_unavailable.is_some() {
                match Box::pin(self.managed_reentry(client, session_id)).await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => return Ok(()),
                    Err(error) if notes.resume_unavailable.is_some() => {
                        tracing::warn!(%error, "the conversation opens without its agent");
                        let reason = notes.resume_unavailable.unwrap_or_default();
                        let open =
                            self.open_without_agent(session_id, reason, between, plugins, options);
                        return Box::pin(open).await;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                let Some(entry) = Box::pin(self.managed_entry(client, session_id)).await? else {
                    return Ok(());
                };
                entry
            };
            let ManagedEntry {
                connection,
                attached,
            } = entry;
            let binding = connection.binding().await?;
            validate_selected_target(selected_target.as_ref(), &binding.target)?;
            let claim = (binding.instance, binding.target.generation());
            if expected_binding
                .as_ref()
                .is_some_and(|previous| previous != &claim)
            {
                return Err(io::Error::other(
                    "Managed instance or generation changed during auth recovery; no fallback",
                )
                .into());
            }
            let generation = claim.1;
            expected_binding = Some(claim);
            notes.resumes = budget;
            let exit = Box::pin(crate::runtime::run_managed_chat(
                &mut self.terminal()?,
                connection,
                attached,
                plugins,
                options,
                notes.for_entry(),
            ))
            .await?;
            match crate::runtime::next_managed_step(exit, generation, &mut budget) {
                Step::Continue {
                    generation: next,
                    status: next_status,
                } => {
                    // Recovery advances ownership: the selected-creation target no longer
                    // applies, and the next attachment must present exactly the new claim.
                    if next != generation {
                        notes.resumed = true;
                        selected_target = None;
                        expected_binding = expected_binding.map(|(instance, _)| (instance, next));
                    }
                    notes.status = Some(next_status);
                }
                Step::End(End::ExecutionPicker(request)) => {
                    self.tell_untold(between.carried.take_untold()).await?;
                    return Box::pin(self.run_execution_selection(*request, plugins, options))
                        .await;
                }
                Step::End(End::Closed) => {
                    return Ok(());
                }
                Step::End(End::Failed(message)) => {
                    // The conversation stays readable, and says why.
                    if let Some(message) = notes.keep_readable(message) {
                        return self.fail_journey(between, message).await;
                    }
                }
                Step::End(End::Navigate(target)) => {
                    self.tell_untold(between.carried.take_untold()).await?;
                    return Box::pin(self.run_chat(target, plugins, options)).await;
                }
                Step::End(End::Auth(commands)) => {
                    between.typed.clear();
                    self.recover_managed_auth(&commands).await?;
                    commands.detach_commands().await;
                }
            }
            // This is explicit auth or ownership recovery, not execution replay: only the
            // same canonical session is attached again, never Start or a prompt.
            client = bcode_client::ManagedSessionClient::default_endpoint();
        }
    }

    async fn recover_managed_auth(
        &mut self,
        commands: &bcode_client::ManagedSessionCommandHandle,
    ) -> Result<(), TuiError> {
        let interface = commands.terminal_auth_interface().await;
        let interface = match interface {
            Ok(Some(interface)) => interface,
            Ok(None) => {
                self.show_error_without_retry("Bcode cannot open the sign-in of this agent. Sign in with the agent's own program, then open the session again.").await?;
                return Ok(());
            }
            Err(_) => {
                self.show_error_without_retry("Bcode could not find out how to sign in to this agent. Sign in with the agent's own program, then open the session again.").await?;
                return Ok(());
            }
        };
        #[cfg(unix)]
        {
            let mut flow = commands.auth_flow().await?;
            let result = Box::pin(self.run_managed_auth_handoff(&mut flow, interface)).await;
            let message = match result {
                Ok((_, status)) => managed_auth_outcome(&status.readiness),
                Err(_) => {
                    "Native login outcome is unavailable; inspect /auth status before explicitly attempting login again. No automatic retry."
                }
            };
            self.show_error_without_retry(message).await?;
        }
        #[cfg(not(unix))]
        {
            drop(interface);
            self.show_error_without_retry("Native terminal authentication is unsupported on this platform; no fallback was selected.").await?;
        }
        Ok(())
    }

    /// Have Bcode's own program go on with a session in another place in this terminal.
    /// Call only after the root runtime and its input reader have stopped.
    /// # Errors
    /// Returns terminal ownership failures. What goes wrong in the other place is shown.
    pub(crate) async fn run_elsewhere(
        &mut self,
        open: &crate::execution_flow::OpenElsewhere,
    ) -> Result<(), TuiError> {
        let program = std::env::current_exe()?;
        let (ended, last_error) = self.run_program(program, &open.arguments).await?;
        let why = match ended {
            Ok(status) if status.success() => return Ok(()),
            Ok(_) => last_error,
            Err(error) => Some(error.to_string()),
        };
        let place = &open.place;
        let message = why.map_or_else(
            || format!("The session on {place} did not open, or the connection ended."),
            |why| format!("The session on {place} did not open, or the connection ended: {why}"),
        );
        let command = open.arguments.join(" ");
        self.show_error_without_retry(&format!("{message}\nTo try it in a shell: bcode {command}"))
            .await?;
        Ok(())
    }

    /// Yield this terminal to a program until it ends. Returns how it ended and the last line that
    /// it wrote as an error, which is gone from the screen by then.
    async fn run_program(
        &mut self,
        program: std::path::PathBuf,
        arguments: &[String],
    ) -> Result<(io::Result<std::process::ExitStatus>, Option<String>), TuiError> {
        let guard = self
            .guard
            .take()
            .ok_or_else(|| io::Error::other("terminal shell is already yielded"))?;
        let writer = guard.leave()?;
        let mut yielded = YieldedTerminal {
            slot: &mut self.guard,
            writer: Some(writer),
        };
        let child = tokio::process::Command::new(program)
            .args(arguments)
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let ended = match child {
            Ok(mut child) => {
                let mut last = LastLine::default();
                let errors = child.stderr.take();
                let ended = {
                    let pass_on = pass_on(errors, tokio::io::stderr(), &mut last);
                    let ended = child.wait();
                    tokio::pin!(pass_on, ended);
                    // Something that the program left running may keep its errors open.
                    tokio::select! {
                        ended = &mut ended => {
                            let rest = std::time::Duration::from_millis(100);
                            let _ = tokio::time::timeout(rest, pass_on).await;
                            ended
                        }
                        () = &mut pass_on => ended.await,
                    }
                };
                (ended, last.text())
            }
            Err(error) => (Err(error), None),
        };
        yielded.restore()?;
        Ok(ended)
    }

    /// Explicitly yield this terminal to the existing native-managed login flow.
    /// Call only after the root runtime and its input reader have stopped, and
    /// after consent for the interface resolved from selected instance metadata.
    /// This does not infer readiness from child exit, retry login, or change custody.
    /// Returns whether the login process exited successfully, and the re-inspected flow
    /// snapshot; only the snapshot describes readiness.
    /// # Errors
    /// Returns terminal ownership, sealed auth admission or native handoff failures.
    #[cfg(unix)]
    pub async fn run_managed_auth_handoff(
        &mut self,
        flow: &mut bcode_client::ManagedSessionAuthFlow,
        interface_id: String,
    ) -> Result<
        (
            bool,
            bcode_provider_auth_models::managed::ManagedFlowSnapshot,
        ),
        TuiError,
    > {
        let guard = self
            .guard
            .take()
            .ok_or_else(|| io::Error::other("terminal shell is already yielded"))?;
        let writer = guard.leave()?;
        let mut yielded = YieldedTerminal {
            slot: &mut self.guard,
            writer: Some(writer),
        };
        let result = flow.terminal_handoff(interface_id).await;
        // Restore on both success and failure; cancellation also restores through
        // the ownership guard. No auth payload enters the ordinary chat channel.
        yielded.restore()?;
        result.map_err(TuiError::from)
    }

    /// Dispatch a supported plugin startup surface while borrowing this terminal owner.
    ///
    /// The generic standalone launcher shows progress while the plugin surface prepares; other
    /// adapters retain their existing loading behavior but never enter a second terminal guard.
    /// Repository paths must be resolved by CLI.
    ///
    /// # Errors
    /// Returns unresolved path/options, unsupported surface, launcher, or terminal errors.
    #[allow(clippy::future_not_send)]
    pub async fn run_plugin_surface(
        &mut self,
        surface_kind: String,
        repo_path: Option<std::path::PathBuf>,
        options: std::collections::BTreeMap<String, String>,
    ) -> Result<(), TuiError> {
        let result = Box::pin(self.dispatch_plugin_surface(surface_kind, repo_path, options)).await;
        complete_runtime_screen(&mut self.handoff_blocked, result)
    }

    #[allow(clippy::future_not_send)]
    async fn dispatch_plugin_surface(
        &mut self,
        surface_kind: String,
        repo_path: Option<std::path::PathBuf>,
        options: std::collections::BTreeMap<String, String>,
    ) -> Result<(), TuiError> {
        let repo = crate::resolved_surface_repo_path(&surface_kind, repo_path)?;
        match surface_kind.as_str() {
            "eval-run-picker" => {
                Box::pin(crate::eval_launcher::run_picker(
                    &mut self.terminal()?,
                    repo,
                ))
                .await
            }
            "eval-run-viewer" => {
                Box::pin(crate::eval_launcher::run_viewer(
                    &mut self.terminal()?,
                    repo,
                    options.get("run").map(std::path::PathBuf::from),
                ))
                .await
            }
            "metrics-dashboard" => {
                Box::pin(crate::metrics_launcher::run_dashboard(
                    &mut self.terminal()?,
                    repo,
                    options.get("metrics_path").map(std::path::PathBuf::from),
                ))
                .await
            }
            _ => Box::pin(self.run_standalone_plugin_surface(surface_kind, repo, options)).await,
        }
    }

    /// Open any registered plugin surface as a standalone startup surface: the plugins are
    /// loaded once, the plugin declaring `surface_kind` opens it, and it runs until it closes.
    #[allow(clippy::future_not_send)]
    async fn run_standalone_plugin_surface(
        &mut self,
        surface_kind: String,
        repo_path: std::path::PathBuf,
        options: std::collections::BTreeMap<String, String>,
    ) -> Result<(), TuiError> {
        self.stop_requested = false;
        let prepared = self
            .wait(
                "Opening…",
                crate::plugin_surface_launcher::prepare(
                    crate::plugin_surface_launcher::StartupSurface {
                        plugin_id: None,
                        instance_id: surface_kind.clone(),
                        surface_kind,
                        repo_path,
                        options: crate::plugin_surface_launcher::open_options(options),
                    },
                ),
            )
            .await?;
        let Some(prepared) = prepared.filter(|_| !self.stop_requested()) else {
            return Ok(());
        };
        Box::pin(crate::plugin_surface_launcher::run_prepared(
            &mut self.terminal()?,
            prepared,
        ))
        .await
        .map(|_| ())
    }

    /// Show `text` at once and return. The terminal is not read, so that keys pressed meanwhile are
    /// there for the next screen.
    ///
    /// # Errors
    /// Returns terminal errors.
    pub fn announce(&mut self, text: &str) -> Result<(), TuiError> {
        paint_text(&mut self.terminal()?, text).map_err(Into::into)
    }

    /// Display caller-owned initialization progress while awaiting an operation.
    ///
    /// Escape or Ctrl-C requests a safe stop: progress changes while the operation drains.
    /// The actual result is returned (including a created session identity); this method never
    /// drops mutating work or claims committed effects were cancelled. `None` is reserved for
    /// verified cancellation and is not currently returned. Check `stop_requested` after retaining
    /// the operation's result. The future must itself finish or reconcile ambiguous effects.
    ///
    /// # Errors
    /// Returns operation errors. Input/presentation failures request a stop while the operation
    /// drains; on success the actual result remains available to the caller for reconciliation.
    /// Fails without running the operation when no screen can be borrowed (see [`Self::terminal`]).
    pub async fn wait<T>(
        &mut self,
        label: &str,
        future: impl Future<Output = Result<T, TuiError>>,
    ) -> Result<Option<T>, TuiError> {
        self.wait_typing(label.into(), &TypedAhead::default(), future)
            .await
    }

    /// [`Self::wait`] before a conversation opens: what is typed meanwhile is for that.
    pub(crate) async fn wait_for_view<T>(
        &mut self,
        label: &str,
        future: impl Future<Output = Result<T, TuiError>>,
    ) -> Result<Option<T>, TuiError> {
        let typed = self.typed.clone();
        self.wait_typing(label.into(), &typed, future).await
    }

    /// Await `future` while the conversation that it is for stays on the screen. What is typed
    /// meanwhile is for that; Ctrl-C closes Bcode, which is `None`.
    pub(crate) async fn wait_behind_the_conversation<T>(
        &mut self,
        future: impl Future<Output = Result<T, TuiError>>,
    ) -> Result<Option<T>, TuiError> {
        let typed = self.typed.clone();
        let result = self
            .wait_typing(WaitScreen::Conversation, &typed, future)
            .await;
        if self.stop_requested {
            return Ok(None);
        }
        result
    }

    async fn wait_typing<T>(
        &mut self,
        screen: WaitScreen<'_>,
        typed: &TypedAhead,
        future: impl Future<Output = Result<T, TuiError>>,
    ) -> Result<Option<T>, TuiError> {
        self.stop_requested = false;
        let mut terminal = self.terminal()?;
        let mut input = TerminalWaitInput::start();
        let (result, stop, presentation_error) =
            wait_operation(&mut terminal, &mut input, typed, screen, future).await;
        drop(terminal);
        let cleanup = presentation_error.map_or(Ok(()), Err);
        self.stop_requested = stop || cleanup.is_err();
        // Preserve committed work for reconciliation even if the screen failed.
        self.screen_error = cleanup.err();
        result.map(Some)
    }

    /// What was typed for a view and not handled yet.
    pub(crate) fn typed_ahead(&self) -> TypedAhead {
        self.typed.clone()
    }

    /// Show a caller-normalized, secret-safe error until an explicit recovery choice.
    ///
    /// This method does not classify errors or decide whether retry is safe.
    ///
    /// # Errors
    /// Returns input or presentation errors.
    pub async fn show_error(
        &mut self,
        safe_message: &str,
    ) -> Result<TerminalRecoveryAction, TuiError> {
        self.show_recovery(safe_message, true).await
    }

    /// Show an error for which retry is unsafe, offering only back or close.
    ///
    /// # Errors
    /// Returns input or presentation errors.
    pub async fn show_error_without_retry(
        &mut self,
        safe_message: &str,
    ) -> Result<TerminalRecoveryAction, TuiError> {
        self.show_recovery(safe_message, false).await
    }

    async fn show_recovery(
        &mut self,
        safe_message: &str,
        allow_retry: bool,
    ) -> Result<TerminalRecoveryAction, TuiError> {
        let mut terminal = self.terminal()?;
        let instructions = if allow_retry {
            "Enter / R: retry   Esc / B: back   Ctrl-C / Q: close"
        } else {
            "Esc / B: back   Ctrl-C / Q: close"
        };
        let text = format!("{safe_message}\n\n{instructions}");
        if let Err(error) = paint_text(&mut terminal, &text) {
            let result = finish_screen(Err(error.into()), &mut terminal);
            self.handoff_blocked = true;
            return result;
        }
        let mut input = bmux_tui_runtime::ManagedTerminalInput::start(32);
        let result = read_recovery(&mut terminal, &mut input, &text, allow_retry).await;
        self.handoff_blocked = result.is_err();
        result
    }

    /// Restore the terminal after the entire journey.
    ///
    /// # Errors
    /// Returns terminal restoration errors, and any screen failure retained from [`Self::wait`].
    pub fn finish(mut self) -> Result<(), TuiError> {
        let result = self.screen_error.take().map_or(Ok(()), Err);
        self.presentation_cache.take();
        let cleanup = self.guard.take().map_or(Ok(()), |guard| {
            guard.leave().map(|_| ()).map_err(Into::into)
        });
        with_cleanup(result, cleanup)
    }

    /// Finish the journey without replacing its primary failure with a cleanup failure.
    ///
    /// # Errors
    /// Returns the original error and any independently failed terminal cleanup.
    pub(crate) fn finish_with_result<T>(self, result: Result<T, TuiError>) -> Result<T, TuiError> {
        with_cleanup(result, self.finish())
    }
}

/// An error after which no screen can open tells the text that is stored nowhere else.
fn with_untold<T>(result: Result<T, TuiError>, between: &BetweenViews) -> Result<T, TuiError> {
    result.map_err(|error| match between.take_untold() {
        Some(text) => io::Error::other(format!("{error}\n\n{text}")).into(),
        None => error,
    })
}

// A runtime error may include failed pointer restoration. Without typed proof of clean
// ownership release, fail closed and return the original error to journey finalization.
const fn complete_runtime_screen<T>(
    handoff_blocked: &mut bool,
    result: Result<T, TuiError>,
) -> Result<T, TuiError> {
    *handoff_blocked |= result.is_err();
    result
}

fn admit_screen(handoff_blocked: bool, pending_screen_error: bool) -> Result<(), TuiError> {
    if handoff_blocked || pending_screen_error {
        return Err(
            io::Error::other("terminal screen failed; finish the shell before reopening").into(),
        );
    }
    Ok(())
}

fn with_cleanup<T>(
    result: Result<T, TuiError>,
    cleanup: Result<(), TuiError>,
) -> Result<T, TuiError> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => Err(crate::runtime_error_with_cleanup(error, Some(cleanup))),
    }
}

fn finish_screen<T, W: std::io::Write>(
    result: Result<T, TuiError>,
    terminal: &mut Terminal<&mut W>,
) -> Result<T, TuiError> {
    with_cleanup(result, terminal.restore_pointer().map_err(Into::into))
}

const fn managed_auth_outcome(
    readiness: &bcode_provider_auth_models::managed::AuthReadiness,
) -> &'static str {
    use bcode_provider_auth_models::managed::AuthReadiness;
    match readiness {
        AuthReadiness::Ready | AuthReadiness::Verified => {
            "Native authentication readiness was observed by the host. Return to the same conversation; no prompt was replayed."
        }
        AuthReadiness::LoginRequired => {
            "Native authentication still requires login. Return to /auth status; no automatic retry or account fallback."
        }
        AuthReadiness::Unknown => {
            "Native authentication readiness remains unknown. Child exit does not prove readiness; no automatic retry."
        }
        AuthReadiness::Blocked { .. } => {
            "Native authentication is blocked. No account or billing fallback was selected."
        }
    }
}

// The production and offline-test paths share the exact input/drain loop. No terminal guard
// is created here: all frames belong to the caller's existing terminal lifetime.
/// How long an operation may run before its progress screen replaces the previous screen.
const WAIT_SCREEN_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// What is on the screen during a wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitScreen<'a> {
    /// A progress screen with this label.
    Progress(&'a str),
    /// The conversation, which stays. Escape is a key for it like others.
    Conversation,
}

impl<'a> From<&'a str> for WaitScreen<'a> {
    fn from(label: &'a str) -> Self {
        Self::Progress(label)
    }
}

impl WaitScreen<'_> {
    fn wants_stop(self, key: bmux_keyboard::KeyStroke) -> bool {
        match self {
            Self::Progress(_) => wants_stop(key.key, key.modifiers.ctrl),
            Self::Conversation => {
                key.modifiers.ctrl && matches!(key.key, bmux_keyboard::KeyCode::Char('c'))
            }
        }
    }
}

/// Await `future` for a root that runs in `terminal` while the conversation stays on the screen, as
/// [`TerminalShell::wait_behind_the_conversation`] does.
pub async fn wait_behind_the_conversation<T, W: std::io::Write>(
    terminal: &mut Terminal<&mut W>,
    typed: &TypedAhead,
    future: impl Future<Output = Result<T, TuiError>>,
) -> Result<Option<T>, TuiError> {
    wait_reading(terminal, &mut TerminalWaitInput::start(), typed, future).await
}

/// [`wait_behind_the_conversation`] with the terminal events of `input`.
pub async fn wait_reading<T, W: std::io::Write>(
    terminal: &mut Terminal<&mut W>,
    input: &mut impl WaitInput,
    typed: &TypedAhead,
    future: impl Future<Output = Result<T, TuiError>>,
) -> Result<Option<T>, TuiError> {
    let screen = WaitScreen::Conversation;
    let (result, stop, error) = wait_operation(terminal, input, typed, screen, future).await;
    match error {
        Some(error) => Err(error),
        None if stop => Ok(None),
        None => result.map(Some),
    }
}

/// Run `future` behind `screen`. What is typed meanwhile, apart from a request to stop, is added to
/// `typed`.
async fn wait_operation<'a, T, W: std::io::Write>(
    terminal: &mut Terminal<&mut W>,
    input: &mut impl WaitInput,
    typed: &TypedAhead,
    screen: impl Into<WaitScreen<'a>>,
    future: impl Future<Output = Result<T, TuiError>>,
) -> (Result<T, TuiError>, bool, Option<TuiError>) {
    let screen = screen.into();
    let mut presentation_error = None;
    let mut future = std::pin::pin!(future);
    // A quick operation never paints: the previous screen stays until the next one replaces
    // it, so no progress screen flashes between them.
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + WAIT_SCREEN_GRACE,
        std::time::Duration::from_millis(100),
    );
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut phase = 0_usize;
    let mut stop = false;
    let mut input_open = true;
    let mut paint = true;
    let result = loop {
        tokio::select! {
            result = &mut future => break result,
            event = input.recv(), if input_open => {
                if let Some(Ok(event)) = &event {
                    terminal.observe_event(event);
                }
                match event {
                    Some(Ok(Event::Key(key))) if screen.wants_stop(key) => stop = true,
                    Some(Ok(Event::Resize(size))) => terminal.resize(Rect::new(0, 0, size.width, size.height)),
                    Some(Ok(event)) => typed.push(event),
                    Some(Err(error)) => {
                        presentation_error.get_or_insert_with(|| error.into());
                        stop = true;
                        input_open = false;
                    }
                    None => { stop = true; input_open = false; }
                }
            }
            _ = ticks.tick(), if paint && (stop || screen != WaitScreen::Conversation) => {
                let status = match screen {
                    WaitScreen::Progress(label) if !stop => label,
                    _ => "Finishing initialization safely before closing…",
                };
                let text = format!("{} {status}\n\nEsc / Ctrl-C to request exit", ["⠋", "⠙", "⠹", "⠸"][phase % 4]);
                phase = phase.wrapping_add(1);
                if let Err(error) = paint_text(terminal, &text) {
                    presentation_error.get_or_insert_with(|| error.into());
                    stop = true;
                    paint = false;
                }
            }
        }
    };
    // What was read before the end still comes, also a request to close.
    input.finish();
    while let Some(event) = input.recv().await {
        if let Ok(event) = &event {
            terminal.observe_event(event);
        }
        match event {
            Ok(Event::Key(key)) if screen.wants_stop(key) => stop = true,
            Ok(event) => typed.push(event),
            Err(error) => {
                presentation_error.get_or_insert_with(|| error.into());
                stop = true;
            }
        }
    }
    let presentation_error = finish_screen(presentation_error.map_or(Ok(()), Err), terminal).err();
    (
        result,
        stop || presentation_error.is_some(),
        presentation_error,
    )
}

async fn read_recovery<W: std::io::Write>(
    terminal: &mut Terminal<&mut W>,
    input: &mut bmux_tui_runtime::ManagedTerminalInput,
    text: &str,
    allow_retry: bool,
) -> Result<TerminalRecoveryAction, TuiError> {
    // Keep the receive loop in this future rather than capturing borrowed screen
    // state in a nested async block. Every exit still joins input before restoration.
    let result = loop {
        let event = input.recv().await;
        if let Some(Ok(Some(event))) = &event
            && terminal.observe_event(event)
            && let Err(error) = paint_text(terminal, text)
        {
            break Err(error.into());
        }
        match event {
            Some(Ok(Some(Event::Key(key)))) => {
                if let Some(action) = recovery_action(key.key, key.modifiers.ctrl)
                    .filter(|action| allow_retry || *action != TerminalRecoveryAction::Retry)
                {
                    break Ok(action);
                }
            }
            Some(Ok(Some(Event::Resize(size)))) => {
                terminal.resize(Rect::new(0, 0, size.width, size.height));
                if let Err(error) = paint_text(terminal, text) {
                    break Err(error.into());
                }
            }
            Some(Err(error)) => break Err(error.into()),
            None => {
                break Err(io::Error::other("terminal input closed during recovery").into());
            }
            _ => {}
        }
    };
    input.shutdown().await;
    finish_screen(result, terminal)
}

fn wants_stop(key: bmux_keyboard::KeyCode, ctrl: bool) -> bool {
    key == bmux_keyboard::KeyCode::Escape || (key == bmux_keyboard::KeyCode::Char('c') && ctrl)
}

const fn recovery_action(
    key: bmux_keyboard::KeyCode,
    ctrl: bool,
) -> Option<TerminalRecoveryAction> {
    use bmux_keyboard::KeyCode;
    match key {
        KeyCode::Char('c') if ctrl => Some(TerminalRecoveryAction::Close),
        KeyCode::Char('q') => Some(TerminalRecoveryAction::Close),
        KeyCode::Escape | KeyCode::Char('b') => Some(TerminalRecoveryAction::Back),
        KeyCode::Enter | KeyCode::Char('r') => Some(TerminalRecoveryAction::Retry),
        _ => None,
    }
}

fn paint_text<W: std::io::Write>(
    terminal: &mut Terminal<&mut W>,
    text: &str,
) -> Result<(), io::Error> {
    terminal.draw_damage(Damage::Full, |frame| {
        let block = TextBlock::new(text).wrap(TextWrap::Word);
        let layout = block.layout(
            Constraints::new(0, u64::from(frame.area().width), 0, None),
            &mut LayoutCx::new(),
        );
        for (index, row) in block
            .projection(&layout)
            .iter()
            .take(usize::from(frame.area().height))
            .enumerate()
        {
            frame.write_line_with_fallback_style(
                LocalRect::new(
                    0,
                    i64::try_from(index).unwrap_or(i64::MAX),
                    frame.area().width,
                    1,
                ),
                &row.line,
                Style::new(),
            );
        }
    })?;
    Ok(())
}

fn validate_selected_target(
    expected: Option<&bcode_harness_models::HarnessSessionTarget>,
    actual: &bcode_harness_models::HarnessSessionTarget,
) -> Result<(), TuiError> {
    if let Some(expected) = expected {
        validate_selected_attachment(expected, actual)?;
    }
    Ok(())
}

pub fn require_unchanged_config(expected: &str) -> Result<(), TuiError> {
    if bcode_config::encode_effective_config(&bcode_config::load_config()?)? != expected {
        return Err(io::Error::other(
            "Managed configuration changed during auth recovery; reattach explicitly",
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_error_tells_the_text_that_is_stored_nowhere_else() {
        let between = BetweenViews::default();
        let failed = || Err::<(), _>(TuiError::from(io::Error::other("the daemon is gone")));
        let error = with_untold(failed(), &between).unwrap_err().to_string();
        assert_eq!(error, failed().unwrap_err().to_string());
        between
            .carried
            .put(LeftBehind::written(vec!["one".into()], Some("two".into())));
        between.typed.push(Event::Paste("three".into()));
        let error = with_untold(failed(), &between).unwrap_err().to_string();
        for text in ["the daemon is gone", "one\n\ntwo", "three"] {
            assert!(error.contains(text), "{error}");
        }
    }

    #[test]
    fn selected_attachment_rejects_replacement_identity_or_generation() {
        use bcode_harness_models::{HarnessPreparedSession, HarnessSessionTarget};
        let expected = HarnessSessionTarget::Prepared {
            session: HarnessPreparedSession {
                open_id: "open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 1,
                native_version: "verified-version".into(),
                requested_native_session_id: None,
            },
        };
        assert!(super::validate_selected_attachment(&expected, &expected).is_ok());
        for replacement in [
            HarnessPreparedSession {
                open_id: "other-open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 1,
                native_version: "verified-version".into(),
                requested_native_session_id: None,
            },
            HarnessPreparedSession {
                open_id: "open".into(),
                session_id: "session".into(),
                instance_id: "instance".into(),
                generation: 2,
                native_version: "verified-version".into(),
                requested_native_session_id: None,
            },
        ] {
            assert!(
                super::validate_selected_attachment(
                    &expected,
                    &HarnessSessionTarget::Prepared {
                        session: replacement
                    }
                )
                .is_err()
            );
        }
    }

    #[test]
    fn text_for_a_session_that_cannot_be_opened_waits_for_another_choice() {
        let chosen = crate::agent_start::ChosenAgent {
            label: "Example".into(),
            model: "Model".into(),
        };
        let texts = ["first".to_owned(), "second".to_owned()];
        let (opening, draft) = super::after_failed_open(chosen.clone(), &texts);
        assert!(matches!(opening, super::Opening::Unstarted(agent) if agent == chosen));
        assert_eq!(draft.as_deref(), Some("first\n\nsecond"));
    }

    #[test]
    fn a_stored_draft_and_new_text_both_stay() {
        let joined = |stored: Option<&str>, written: &str| {
            super::joined_draft(stored.map(str::to_owned), written.to_owned())
        };
        assert_eq!(joined(None, ""), None);
        assert_eq!(joined(None, "new").as_deref(), Some("new"));
        assert_eq!(joined(Some("old"), "").as_deref(), Some("old"));
        assert_eq!(joined(Some("same"), "same").as_deref(), Some("same"));
        assert_eq!(joined(Some("old"), "new").as_deref(), Some("old\n\nnew"));
    }

    #[test]
    fn native_child_exit_is_not_auth_readiness() {
        use bcode_provider_auth_models::managed::AuthReadiness;
        assert!(super::managed_auth_outcome(&AuthReadiness::Unknown).contains("unknown"));
        assert!(
            super::managed_auth_outcome(&AuthReadiness::LoginRequired).contains("still requires")
        );
        assert!(
            super::managed_auth_outcome(&AuthReadiness::Ready).contains("observed by the host")
        );
    }
    use super::*;
    use bmux_keyboard::{KeyCode, KeyStroke};

    #[test]
    fn failed_runtime_refuses_recovery_handoff_and_preserves_all_finalization_errors() {
        let mut handoff_blocked = false;
        admit_screen(handoff_blocked, false).unwrap();
        let runtime_error = crate::runtime_error_with_cleanup(
            TuiError::PluginService {
                code: "chat_failed".into(),
                message: "chat runtime failed".into(),
            },
            Some(io::Error::other("pointer restoration failed")),
        );
        let result = complete_runtime_screen::<()>(&mut handoff_blocked, Err(runtime_error));
        assert!(handoff_blocked);
        assert!(admit_screen(handoff_blocked, false).is_err());
        let error = with_cleanup(
            result,
            Err(io::Error::other("guard restoration failed").into()),
        )
        .unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("chat runtime failed"));
        assert!(diagnostic.contains("pointer restoration failed"));
        assert!(diagnostic.contains("guard restoration failed"));
    }

    #[test]
    fn plugin_runtime_error_blocks_handoff_without_replacing_the_original_error() {
        // All dispatcher exits pass through this completion boundary, including
        // validation errors before a terminal is constructed.
        let mut blocked = false;
        let error = complete_runtime_screen::<()>(
            &mut blocked,
            Err(TuiError::PluginService {
                code: "surface_failed".into(),
                message: "surface failed".into(),
            }),
        )
        .unwrap_err();
        assert!(matches!(error, TuiError::PluginService { code, .. } if code == "surface_failed"));
        assert!(admit_screen(blocked, false).is_err());
        complete_runtime_screen(&mut blocked, Ok(())).unwrap();
        assert!(admit_screen(blocked, false).is_err());
    }

    #[test]
    fn successful_runtime_allows_handoff_unless_a_wait_failure_is_pending() {
        let mut blocked = false;
        assert_eq!(complete_runtime_screen(&mut blocked, Ok(17)).unwrap(), 17);
        assert!(admit_screen(blocked, false).is_ok());
        assert!(admit_screen(blocked, true).is_err());
    }

    #[test]
    fn finalization_retains_primary_and_cleanup_failures() {
        let error = with_cleanup::<()>(
            Err(io::Error::other("primary operation failed").into()),
            Err(io::Error::other("terminal restoration failed").into()),
        )
        .unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("primary operation failed"));
        assert!(diagnostic.contains("terminal restoration failed"));
        assert_eq!(with_cleanup(Ok(17), Ok(())).unwrap(), 17);
    }

    struct FailedOutput;

    impl std::io::Write for FailedOutput {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("screen output failed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("screen flush failed"))
        }
    }

    #[tokio::test]
    async fn failed_wait_screen_retains_settled_operation_and_diagnostic() {
        let mut writer = FailedOutput;
        let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 40, 4));
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([]);
        let attempts = std::cell::Cell::new(0);
        let (result, stopped, screen_error) = wait_operation(
            &mut terminal,
            &mut input,
            &TypedAhead::default(),
            "Loading…",
            async {
                attempts.set(attempts.get() + 1);
                // Outlast the grace period so the progress screen paints.
                tokio::time::sleep(WAIT_SCREEN_GRACE * 2).await;
                Ok(17)
            },
        )
        .await;
        assert_eq!(result.unwrap(), 17);
        assert_eq!(attempts.get(), 1);
        assert!(stopped);
        assert!(
            screen_error
                .unwrap()
                .to_string()
                .contains("screen output failed")
        );
        assert!(input.recv().await.is_none());
    }

    #[tokio::test]
    async fn failed_recovery_resize_stops_input_and_retains_error() {
        let mut writer = FailedOutput;
        let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 40, 4));
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([Ok(Some(
            Event::Resize(bmux_tui::geometry::Size::new(20, 4)),
        ))]);
        let error = read_recovery(&mut terminal, &mut input, "Recovery", false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("screen output failed"));
        assert!(input.recv().await.is_none());
    }

    #[tokio::test]
    async fn wait_input_failure_retains_operation_result_without_retry() {
        let mut bytes = Vec::new();
        let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 40, 4));
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([Err(
            io::Error::other("reader failed"),
        )]);
        let (result, stopped, screen_error) = wait_operation(
            &mut terminal,
            &mut input,
            &TypedAhead::default(),
            "Loading…",
            async { Ok(23) },
        )
        .await;
        assert_eq!(result.unwrap(), 23);
        assert!(stopped);
        assert!(screen_error.unwrap().to_string().contains("reader failed"));
        assert!(input.recv().await.is_none());
    }

    struct ProgressWriter {
        bytes: Vec<u8>,
        safe_stop: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl std::io::Write for ProgressWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            if self
                .bytes
                .windows(b"Finishing initialization safely".len())
                .any(|window| window == b"Finishing initialization safely")
                && let Some(sender) = self.safe_stop.take()
            {
                let _ = sender.send(());
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn delayed_loader_drains_once_then_back_or_close_without_retry() {
        use bmux_keyboard::Modifiers;
        use std::cell::Cell;
        for close in [false, true] {
            let (safe_stop, observed_stop) = tokio::sync::oneshot::channel();
            let mut writer = ProgressWriter {
                bytes: Vec::new(),
                safe_stop: Some(safe_stop),
            };
            let mut terminal = Terminal::new(&mut writer, Rect::new(0, 0, 72, 8));
            let attempts = Cell::new(0);
            let committed = Cell::new(false);
            let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([Ok(Some(
                Event::Key(KeyStroke::simple(KeyCode::Escape)),
            ))]);
            let (result, stopped, _screen_error) = wait_operation(
                &mut terminal,
                &mut input,
                &TypedAhead::default(),
                "Opening review…",
                async {
                    attempts.set(attempts.get() + 1);
                    // Do not commit until the same foreground terminal has presented the
                    // stop request. This proves input/progress remain live during preparation.
                    tokio::time::timeout(std::time::Duration::from_secs(2), observed_stop)
                        .await
                        .expect("responsive safe-stop progress")
                        .expect("progress writer alive");
                    committed.set(true);
                    Err::<(), _>(std::io::Error::other("offline loader failed after commit").into())
                },
            )
            .await;
            assert!(result.is_err());
            assert!(stopped);
            assert!(committed.get());
            let safe_error = "Review unavailable; operations may have taken effect.";
            paint_text(&mut terminal, safe_error).unwrap();
            let choice = if close {
                KeyStroke {
                    key: KeyCode::Char('c'),
                    modifiers: Modifiers {
                        ctrl: true,
                        ..Modifiers::NONE
                    },
                }
            } else {
                KeyStroke::simple(KeyCode::Escape)
            };
            let mut recovery = bmux_tui_runtime::ManagedTerminalInput::from_events([
                // Retry keys must not replay the already-committed operation.
                Ok(Some(Event::Key(KeyStroke::simple(KeyCode::Enter)))),
                Ok(Some(Event::Key(KeyStroke::simple(KeyCode::Char('r'))))),
                Ok(Some(Event::Key(choice))),
            ]);
            let action = read_recovery(&mut terminal, &mut recovery, safe_error, false)
                .await
                .unwrap();
            assert_eq!(
                action,
                if close {
                    TerminalRecoveryAction::Close
                } else {
                    TerminalRecoveryAction::Back
                }
            );
            assert_eq!(attempts.get(), 1);
            paint_text(&mut terminal, "Returned without reopening terminal").unwrap();
            // Inspect emitted terminal behavior, not implementation/source names.
            assert!(
                !writer
                    .bytes
                    .windows(b"\x1b[?1049l".len())
                    .any(|window| window == b"\x1b[?1049l")
            );
        }
    }

    #[tokio::test]
    async fn a_quick_operation_leaves_the_previous_screen_in_place() {
        let mut bytes = Vec::new();
        let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 40, 4));
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([]);
        let (result, _stopped, screen_error) = wait_operation(
            &mut terminal,
            &mut input,
            &TypedAhead::default(),
            "Loading chat",
            async {
                tokio::time::sleep(WAIT_SCREEN_GRACE / 5).await;
                Ok(5)
            },
        )
        .await;
        assert_eq!(result.unwrap(), 5);
        assert!(screen_error.is_none());
        drop(terminal);
        assert!(
            !bytes
                .windows(b"Loading chat".len())
                .any(|window| window == b"Loading chat"),
            "no progress screen flashes for a quick operation"
        );
    }

    #[tokio::test]
    async fn ready_loader_retains_already_queued_close_request_and_result() {
        let mut bytes = Vec::new();
        let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 40, 4));
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events([Ok(Some(
            Event::Key(KeyStroke::simple(KeyCode::Escape)),
        ))]);
        let (result, stopped, _screen_error) = wait_operation(
            &mut terminal,
            &mut input,
            &TypedAhead::default(),
            "Loading…",
            async { Ok(17) },
        )
        .await;
        assert_eq!(result.unwrap(), 17);
        assert!(stopped);
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_typed_during_a_wait_is_kept_in_order() {
        let mut bytes = Vec::new();
        let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 80, 24));
        let key = |code| Event::Key(bmux_keyboard::KeyStroke::simple(code));
        let typed_keys = [
            key(KeyCode::Char('q')),
            Event::Paste("text".into()),
            key(KeyCode::Enter),
        ];
        let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events(
            typed_keys.clone().map(|event| Ok(Some(event))),
        );
        let typed = TypedAhead::default();
        let (result, _, _) = wait_operation(&mut terminal, &mut input, &typed, "Loading…", async {
            tokio::time::sleep(WAIT_SCREEN_GRACE * 2).await;
            Ok(17)
        })
        .await;
        assert_eq!(result.unwrap(), 17);
        assert_eq!(
            std::iter::from_fn(|| typed.next()).collect::<Vec<_>>(),
            typed_keys
        );
    }

    /// A terminal with room for one event, which gives out the rest only while it finishes.
    struct Finishing {
        events: tokio::sync::mpsc::Receiver<io::Result<Event>>,
        last: Option<(tokio::sync::mpsc::Sender<io::Result<Event>>, Vec<Event>)>,
    }

    impl WaitInput for Finishing {
        async fn recv(&mut self) -> Option<io::Result<Event>> {
            self.events.recv().await
        }

        fn finish(&mut self) {
            if let Some((sender, last)) = self.last.take() {
                tokio::spawn(async move {
                    for event in last {
                        sender.send(Ok(event)).await.unwrap();
                    }
                });
            }
        }
    }

    #[tokio::test]
    async fn what_was_read_when_a_wait_ends_is_taken_while_the_reading_finishes() {
        let key = |code| Event::Key(KeyStroke::simple(code));
        let text = vec![
            key(KeyCode::Char('a')),
            Event::Paste("b".into()),
            key(KeyCode::Enter),
        ];
        for closes in [false, true] {
            let mut bytes = Vec::new();
            let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 40, 4));
            let mut last = text.clone();
            if closes {
                last.push(key(KeyCode::Escape));
            }
            let (sender, events) = tokio::sync::mpsc::channel(1);
            let mut input = Finishing {
                events,
                last: Some((sender, last)),
            };
            let typed = TypedAhead::default();
            let (result, stopped, screen_error) =
                wait_operation(&mut terminal, &mut input, &typed, "Loading…", async {
                    Ok(17)
                })
                .await;
            assert_eq!(result.unwrap(), 17);
            assert!(screen_error.is_none());
            assert_eq!(stopped, closes);
            assert_eq!(
                std::iter::from_fn(|| typed.next()).collect::<Vec<_>>(),
                text
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_conversation_that_stays_on_the_screen_takes_keys_and_can_be_closed() {
        for closes in [false, true] {
            let mut bytes = Vec::new();
            let mut terminal = Terminal::new(&mut bytes, Rect::new(0, 0, 80, 24));
            let written = [
                Event::Key(bmux_keyboard::KeyStroke::simple(KeyCode::Escape)),
                Event::Paste("text".into()),
            ];
            let mut events = written.to_vec();
            events.extend(closes.then_some(Event::Key(bmux_keyboard::KeyStroke {
                key: KeyCode::Char('c'),
                modifiers: bmux_keyboard::Modifiers {
                    ctrl: true,
                    ..bmux_keyboard::Modifiers::NONE
                },
            })));
            let events: Vec<_> = events.into_iter().map(|event| Ok(Some(event))).collect();
            let mut input = bmux_tui_runtime::ManagedTerminalInput::from_events(events);
            let typed = TypedAhead::default();
            let screen = WaitScreen::Conversation;
            let slow = async {
                tokio::time::sleep(WAIT_SCREEN_GRACE * 4).await;
                Ok(17)
            };
            let (result, stop, _) =
                wait_operation(&mut terminal, &mut input, &typed, screen, slow).await;
            assert_eq!(result.unwrap(), 17);
            // The end of these events is the end of the input, which asks for the end too.
            assert!(stop);
            let kept: Vec<_> = std::iter::from_fn(|| typed.next()).collect();
            assert_eq!(kept, written, "Escape is a key for the conversation");
        }
    }

    #[test]
    fn only_ctrl_c_closes_a_conversation_that_stays() {
        let ctrl_c = bmux_keyboard::KeyStroke {
            key: KeyCode::Char('c'),
            modifiers: bmux_keyboard::Modifiers {
                ctrl: true,
                ..bmux_keyboard::Modifiers::NONE
            },
        };
        let escape = bmux_keyboard::KeyStroke::simple(KeyCode::Escape);
        assert!(WaitScreen::Conversation.wants_stop(ctrl_c));
        assert!(!WaitScreen::Conversation.wants_stop(escape));
        assert!(WaitScreen::Progress("Loading…").wants_stop(escape));
    }

    #[test]
    fn exit_requests_are_explicit() {
        assert!(wants_stop(KeyCode::Escape, false));
        assert!(wants_stop(KeyCode::Char('c'), true));
        assert!(!wants_stop(KeyCode::Char('c'), false));
        assert!(!wants_stop(KeyCode::Enter, false));
    }

    #[test]
    fn recovery_maps_retry_back_and_close_separately() {
        assert_eq!(
            recovery_action(KeyCode::Enter, false),
            Some(TerminalRecoveryAction::Retry)
        );
        assert_eq!(
            recovery_action(KeyCode::Escape, false),
            Some(TerminalRecoveryAction::Back)
        );
        assert_eq!(
            recovery_action(KeyCode::Char('c'), true),
            Some(TerminalRecoveryAction::Close)
        );
        assert_eq!(recovery_action(KeyCode::Char('c'), false), None);
    }

    #[tokio::test]
    async fn the_last_error_of_a_program_is_passed_on_and_kept() {
        for (said, kept) in [
            ("", None),
            ("one\nerror: no machine\n\n", Some("no machine")),
            ("one\ncut off", Some("cut off")),
            ("\u{1b}Ünïcode 東京\r\n", Some("Ünïcode 東京")),
        ] {
            let (mut last, mut shown) = (super::LastLine::default(), Vec::new());
            super::pass_on(Some(said.as_bytes()), &mut shown, &mut last).await;
            assert_eq!(shown, said.as_bytes());
            assert_eq!(last.text().as_deref(), kept, "{said:?}");
        }
    }
}
