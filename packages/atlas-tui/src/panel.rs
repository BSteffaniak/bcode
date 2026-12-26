//! Session panels: the presentation state of one session on the plane, keyed by [`PanelId`].
//!
//! A panel holds the latest shared snapshot of its session and Atlas's ephemeral presentation
//! state (scroll, expansions, composer text, the dock's focus). Canonical state stays with the
//! session layers: a panel only turns input into [`SessionViewAction`]s and feed commands.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability;
use bcode_session_models::{SessionId, SubmissionId, TurnExecutionOptions};
use bcode_session_view_models::{
    InteractionViewState, InteractionViewSummary, PermissionView, PromptPlacementView,
    SessionViewAction, SessionViewSnapshot, ToolInvocationViewStatus, TranscriptViewItemKind,
};
use bcode_tui_components::permission::decision::{
    PermissionAction, PermissionChoice, PermissionDialogOutcome, PermissionDialogResolution,
    PermissionDialogState,
};
use bmux_keyboard::KeyStroke;
use bmux_text_edit::TextEditBuffer;
use bmux_tui::event::Event;
use bmux_tui_components::text_input::{
    TextInputControl, TextInputOutcome, TextInputPolicy, TextInputState,
};

use crate::bands::live::transcript::TranscriptUi;
use crate::feed::{FeedCommand, NOT_PAGEABLE};
use crate::interaction::{self, Answer, Prompt};
use crate::keymap::{Action, AtlasKeymap, DOCK_SCOPE, PANEL_SCOPE};

/// Transcript items a trim keeps while following the tail. A trim is asked for only once more
/// than half as many again are resident.
pub const RESIDENT_ITEMS: usize = 400;

/// How long a new request must have been on the screen, without a key meant to decide it, before
/// one does: what was typed before the user could read it is not an answer to it.
pub const DOCK_GUARD: Duration = Duration::from_millis(500);

/// Start of notices about loading older history.
const OLDER_NOTICE: &str = "older history: ";

/// The decisions `permission` offers, in order, with their labels: the policy the main TUI's
/// permission dialog uses.
#[must_use]
pub fn permission_choices(permission: &PermissionView) -> Vec<(PermissionChoice, &'static str)> {
    let dialog = PermissionDialogState::new(permission.clone());
    dialog
        .choices()
        .into_iter()
        .map(|choice| (choice, dialog.choice_label(choice)))
        .collect()
}

/// Which of `choices` the approve, approve-and-remember or deny key takes: the first remembered
/// approval for the second.
#[must_use]
pub fn permission_shortcut(
    choices: &[(PermissionChoice, &'static str)],
    action: Action,
) -> Option<usize> {
    choices.iter().position(|(choice, _)| match action {
        Action::Approve => *choice == PermissionChoice::Approve,
        Action::ApproveAlways => matches!(
            choice,
            PermissionChoice::RememberAllow | PermissionChoice::RememberOption(_)
        ),
        Action::Deny => *choice == PermissionChoice::Deny,
        _ => false,
    })
}

/// Stable identity of a session panel on the plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PanelId(pub u64);

/// Where the keyboard goes inside a panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The composer.
    #[default]
    Composer,
    /// The dock's pending permission or question.
    Dock,
}

/// What the dock currently asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending<'a> {
    /// A permission request.
    Permission(&'a PermissionView),
    /// A question or other interaction.
    Interaction(&'a InteractionViewSummary),
}

impl Pending<'_> {
    /// The request's identity.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Permission(permission) => &permission.permission_id,
            Self::Interaction(interaction) => &interaction.interaction_id,
        }
    }
}

/// A daemon action a panel asks the client runtime to run.
#[derive(Debug, Clone)]
pub struct Dispatch {
    /// The renderer-neutral action.
    pub action: SessionViewAction,
    /// The interaction adapter to declare while running it.
    pub adapter: Option<PluginInteractionAdapterCapability>,
    /// What the user asked for, for status and errors.
    pub label: &'static str,
    /// The permission request or question this answers.
    pub request: Option<String>,
    /// For a send prepared with `PrepareComposerSubmission`: the ordinary submission to run
    /// when the session has no managed (external-harness) target or preparing fails. A managed
    /// target runs the prepared `SubmitManagedMessage` instead.
    pub native: Option<Box<SessionViewAction>>,
}

/// What handling input asks of the host.
#[derive(Debug, Clone)]
pub enum Effect {
    /// Run a daemon action.
    Dispatch(Box<Dispatch>),
    /// Command the panel's feed.
    Feed(FeedCommand),
    /// Leave Atlas.
    Quit,
}

/// The result of one input.
#[derive(Debug, Default)]
pub struct Handled {
    /// The input was consumed.
    pub consumed: bool,
    /// The panel must be drawn again.
    pub redraw: bool,
    /// Work for the host.
    pub effects: Vec<Effect>,
}

impl Handled {
    /// Consumed without any effect.
    const fn ignored() -> Self {
        Self {
            consumed: true,
            redraw: false,
            effects: Vec::new(),
        }
    }

    const fn redraw() -> Self {
        Self {
            consumed: true,
            redraw: true,
            effects: Vec::new(),
        }
    }

    fn effect(effect: Effect) -> Self {
        Self {
            consumed: true,
            redraw: true,
            effects: vec![effect],
        }
    }
}

/// One session on the plane.
// Independent presentation flags of one panel, not states of one machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub struct SessionPanel {
    /// Panel identity.
    pub id: PanelId,
    /// The followed session.
    pub session_id: SessionId,
    /// The latest snapshot, once the feed delivered one.
    pub snapshot: Option<Box<SessionViewSnapshot>>,
    /// Transcript presentation state.
    pub transcript: TranscriptUi,
    /// The composer's text and cursor.
    pub composer: RefCell<TextInputState>,
    /// The composer's behaviour.
    pub composer_policy: TextInputPolicy,
    /// Keyboard focus inside the panel.
    pub focus: Focus,
    /// The answer in progress to the pending question, keyed by interaction.
    pub answer: Option<(String, Answer)>,
    /// The composer is typing an answer to the pending question.
    pub typing_answer: bool,
    /// The latest action error or notice.
    pub notice: Option<String>,
    /// An older page is loading.
    pub paging: bool,
    /// The last older page failed or brought nothing; no page is asked for again until the
    /// reader scrolls up.
    pub paging_failed: bool,
    /// Resident items when the loading page was asked for.
    pub paging_baseline: usize,
    /// Text of the last submission, restored to an empty composer when it fails.
    pub last_submitted: Option<String>,
    /// The feed could not attach.
    pub failed: Option<String>,
    /// The feed lost its daemon connection (usually an idle stop) and waits to reattach.
    pub dormant: bool,
    /// Presses on the dock and the composer during the last event routing, drained by
    /// [`Self::drain_dock`].
    pub dock_pressed: RefCell<Vec<String>>,
    /// The pending request the dock last took the keyboard for.
    pub docked: Option<String>,
    /// The request painted since the last committed frame.
    pub dock_painted: RefCell<Option<String>>,
    /// The request on the screen, and since when no key meant to decide it was ignored.
    shown: Option<(String, Instant)>,
    /// The request whose answer was sent: it takes no other until that one fails.
    submitted: Option<String>,
    /// The denial waiting for a confirmation.
    pub confirming: Option<PermissionDialogState>,
}

impl SessionPanel {
    /// An empty panel for `session_id`.
    #[must_use]
    pub fn new(id: PanelId, session_id: SessionId) -> Self {
        let mut policy = TextInputPolicy::chat_composer();
        policy.viewport.max_rows = Some(8);
        Self {
            id,
            session_id,
            snapshot: None,
            transcript: TranscriptUi::default(),
            composer: RefCell::new(TextInputState::new(TextEditBuffer::new())),
            composer_policy: policy,
            focus: Focus::Composer,
            answer: None,
            typing_answer: false,
            notice: None,
            paging: false,
            paging_failed: false,
            paging_baseline: 0,
            last_submitted: None,
            failed: None,
            dormant: false,
            dock_pressed: RefCell::new(Vec::new()),
            docked: None,
            dock_painted: RefCell::new(None),
            shown: None,
            submitted: None,
            confirming: None,
        }
    }

    /// Replace the snapshot; returns feed commands it calls for (trimming while following).
    pub fn apply_snapshot(&mut self, snapshot: Box<SessionViewSnapshot>) -> Vec<Effect> {
        let resident: std::collections::BTreeSet<&str> = snapshot
            .transcript
            .items
            .iter()
            .map(|item| item.id.get())
            .collect();
        self.transcript.retain(&resident);
        let count = snapshot.transcript.items.len();
        self.snapshot = Some(snapshot);
        self.failed = None;
        if self.answer.as_ref().is_some_and(|(id, _)| {
            !matches!(self.pending(), Some(Pending::Interaction(i)) if i.interaction_id == *id)
        }) {
            self.answer = None;
            self.typing_answer = false;
        }
        // A new request takes the keyboard while the composer is empty; once the user moved
        // the keyboard away, later snapshots of the same request leave it where it is.
        let pending = self.pending().map(|pending| pending.id().to_owned());
        if pending.is_none() {
            self.focus = Focus::Composer;
        } else if pending != self.docked
            && self.composer.borrow().buffer().is_empty()
            && !self.typing_answer
        {
            self.focus = Focus::Dock;
        }
        if self.submitted != pending {
            self.submitted = None;
        }
        if !matches!((self.pending(), &self.confirming), (Some(Pending::Permission(asked)), Some(dialog))
            if asked == dialog.permission())
        {
            self.confirming = None;
        }
        self.docked = pending;
        let mut effects = Vec::new();
        if count > RESIDENT_ITEMS + RESIDENT_ITEMS / 2 && self.transcript.following() {
            effects.push(Effect::Feed(FeedCommand::Trim {
                keep: RESIDENT_ITEMS,
            }));
        }
        effects
    }

    /// The composer text.
    #[must_use]
    pub fn composer_text(&self) -> String {
        self.composer.borrow().buffer().text().to_owned()
    }

    /// Replace the composer text.
    pub fn set_composer_text(&mut self, text: &str) {
        *self.composer.get_mut() = TextInputState::new(TextEditBuffer::from_text(text));
    }

    /// Whether a turn is running.
    #[must_use]
    pub fn turn_running(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.runtime.active_turn_id.is_some())
    }

    /// Whether any resident tool call is still running.
    #[must_use]
    pub fn tools_running(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.transcript.items.iter().any(|item| {
                matches!(&item.kind, TranscriptViewItemKind::ToolInvocation { tool }
                    if matches!(tool.status, ToolInvocationViewStatus::Running | ToolInvocationViewStatus::Requested))
            })
        })
    }

    /// The pending permission request or interaction the dock shows: permissions first.
    #[must_use]
    pub fn pending(&self) -> Option<Pending<'_>> {
        let snapshot = self.snapshot.as_ref()?;
        if let Some(permission) = snapshot
            .permissions
            .iter()
            .find(|permission| !permission.resolved)
        {
            return Some(Pending::Permission(permission));
        }
        snapshot
            .interactions
            .iter()
            .find(|interaction| {
                !interaction.resolved
                    && matches!(
                        interaction.state,
                        InteractionViewState::Pending
                            | InteractionViewState::ValidationError
                            | InteractionViewState::ActionError
                    )
            })
            .map(Pending::Interaction)
    }

    /// The prompt of the pending interaction and the answer in progress.
    pub fn question(&mut self) -> Option<(String, Prompt, &mut Answer)> {
        let Some(Pending::Interaction(interaction)) = self.pending() else {
            return None;
        };
        let id = interaction.interaction_id.clone();
        let prompt = Prompt::of(interaction);
        let questions: &[interaction::Question] = match &prompt {
            Prompt::Questions(questions) => questions,
            Prompt::Generic { .. } => &[],
        };
        if self
            .answer
            .as_ref()
            .is_none_or(|(answering, _)| *answering != id)
        {
            self.answer = None;
        }
        let (_, answer) = self
            .answer
            .get_or_insert_with(|| (id.clone(), Answer::new(questions)));
        Some((id, prompt, answer))
    }

    /// The keymap scope the keyboard is in.
    #[must_use]
    pub fn scope(&self) -> &'static str {
        if self.focus == Focus::Dock && self.pending().is_some() {
            DOCK_SCOPE
        } else {
            PANEL_SCOPE
        }
    }

    /// The frame painted last is on the screen since `now`.
    pub fn frame_committed(&mut self, now: Instant) {
        if let Some(id) = self.dock_painted.take()
            && self.shown.as_ref().is_none_or(|(shown, _)| *shown != id)
        {
            self.shown = Some((id, now));
        }
    }

    /// Whether the answer to the pending request is on its way.
    #[must_use]
    pub fn sending(&self) -> bool {
        self.submitted.is_some()
            && self.submitted.as_deref() == self.pending().as_ref().map(Pending::id)
    }

    /// Whether input at `now` may decide the pending request: it has been on the screen for
    /// [`DOCK_GUARD`], and no answer to it is on its way. Input that comes too early starts the
    /// time over, so that a line being typed does not run into the end of it.
    fn decidable(&mut self, now: Instant) -> bool {
        if self.sending() {
            return false;
        }
        let Some(pending) = self.pending().map(|pending| pending.id().to_owned()) else {
            return false;
        };
        match &mut self.shown {
            Some((shown, since)) if *shown == pending => {
                let ready = now.saturating_duration_since(*since) >= DOCK_GUARD;
                if !ready {
                    *since = now;
                }
                ready
            }
            _ => false,
        }
    }

    /// Handle one key or paste at `now`.
    pub fn handle_input(
        &mut self,
        event: &Event,
        keymap: &AtlasKeymap,
        viewport_rows: u64,
        now: Instant,
    ) -> Handled {
        let dock = self.scope() == DOCK_SCOPE;
        if let Event::Key(stroke) = event
            && let Some(action) = keymap.action(self.scope(), *stroke)
        {
            let decides = matches!(
                action,
                Action::Approve
                    | Action::ApproveAlways
                    | Action::Deny
                    | Action::ChoiceToggle
                    | Action::Submit
                    | Action::Dismiss
                    | Action::TypeAnswer
                    | Action::Skip
            );
            if dock && decides && !self.decidable(now) {
                return Handled::ignored();
            }
            return self.run(action, viewport_rows);
        }
        if dock {
            return self.dock_key(event, now);
        }
        self.compose(event)
    }

    /// Apply the presses on the dock and the composer recorded during event routing at `now`: a
    /// press moves the keyboard there, and a choice or button acts as its key does.
    pub fn drain_dock(&mut self, viewport_rows: u64, now: Instant) -> Handled {
        use crate::bands::live::{
            CANCEL, CHOICE_PRESS, COMPOSER_PRESS, CONFIRM, DISMISS_PRESS, DOCK_PRESS,
            PERMISSION_PRESS, SKIP_PRESS, SUBMIT_PRESS, TYPE_PRESS,
        };
        let presses = std::mem::take(self.dock_pressed.get_mut());
        let mut handled = Handled::default();
        for press in presses {
            let pending = self.pending().is_some();
            let step = match press.as_str() {
                COMPOSER_PRESS => {
                    if self.focus == Focus::Composer {
                        continue;
                    }
                    self.focus = Focus::Composer;
                    self.confirming = None;
                    Handled::redraw()
                }
                DOCK_PRESS if pending => {
                    self.focus = Focus::Dock;
                    self.typing_answer = false;
                    Handled::redraw()
                }
                DOCK_PRESS => continue,
                // What is left decides the request.
                _ if !self.decidable(now) => Handled::ignored(),
                SUBMIT_PRESS => self.run(Action::Submit, viewport_rows),
                TYPE_PRESS => self.run(Action::TypeAnswer, viewport_rows),
                SKIP_PRESS => self.run(Action::Skip, viewport_rows),
                DISMISS_PRESS => self.run(Action::Dismiss, viewport_rows),
                decision if decision.starts_with(PERMISSION_PRESS) => {
                    // The press names the request it was drawn for: another one that took its
                    // place since is not decided by it.
                    let Some((choice, id)) = decision[PERMISSION_PRESS.len()..].split_once('.')
                    else {
                        continue;
                    };
                    if self.pending().is_none_or(|pending| pending.id() != id) {
                        continue;
                    }
                    match (choice, choice.parse()) {
                        (CONFIRM, _) => self.confirm_denial(),
                        (CANCEL, _) => {
                            self.confirming = None;
                            Handled::redraw()
                        }
                        (_, Ok(index)) => self.decide_permission(index),
                        _ => continue,
                    }
                }
                choice => {
                    let Some(index) = choice
                        .strip_prefix(CHOICE_PRESS)
                        .and_then(|index| index.parse::<usize>().ok())
                    else {
                        continue;
                    };
                    self.focus = Focus::Dock;
                    self.typing_answer = false;
                    if let Some((_, Prompt::Questions(questions), answer)) = self.question() {
                        answer.cursor = index;
                        answer.choose(&questions, index);
                    }
                    Handled::redraw()
                }
            };
            handled.consumed |= step.consumed;
            handled.redraw |= step.redraw;
            handled.effects.extend(step.effects);
        }
        handled
    }

    fn dock_key(&mut self, event: &Event, now: Instant) -> Handled {
        let digit = match event {
            Event::Key(KeyStroke {
                key: bmux_keyboard::KeyCode::Char(digit @ '1'..='9'),
                modifiers,
                ..
            }) if modifiers.is_empty() => digit,
            _ => {
                // Other keys are not the dock's: they type into the composer.
                self.focus = Focus::Composer;
                self.confirming = None;
                return self.compose(event);
            }
        };
        if !self.decidable(now) {
            return Handled::ignored();
        }
        let index = (*digit as usize) - ('1' as usize);
        if matches!(self.pending(), Some(Pending::Permission(_))) {
            return self.decide_permission(index);
        }
        if let Some((_, Prompt::Questions(questions), answer)) = self.question() {
            answer.choose(&questions, index);
            return Handled::redraw();
        }
        Handled::default()
    }

    fn compose(&mut self, event: &Event) -> Handled {
        let control = TextInputControl::new(&self.composer_policy);
        let outcome = control.handle_event(self.composer.get_mut(), event);
        match outcome {
            TextInputOutcome::Ignored => Handled::default(),
            TextInputOutcome::Submitted => self.submit(),
            TextInputOutcome::Edited
            | TextInputOutcome::Redraw
            | TextInputOutcome::EdgeUp
            | TextInputOutcome::EdgeDown => Handled::redraw(),
        }
    }

    /// Send the composer: an answer to the pending question when typing one, else a message
    /// (steering the running turn when one runs). A typed answer moves on to the next
    /// open question; the response is sent once none is left.
    pub fn submit(&mut self) -> Handled {
        let text = self.composer_text();
        if text.trim().is_empty() {
            return Handled::redraw();
        }
        if self.typing_answer {
            let Some((id, prompt, answer)) = self.question() else {
                self.typing_answer = false;
                return Handled::redraw();
            };
            return match prompt {
                Prompt::Questions(questions) => {
                    let current = answer.question;
                    if !questions[current].custom {
                        return self.refuse_typing();
                    }
                    answer.custom[current] = Some(text);
                    self.set_composer_text("");
                    self.typing_answer = false;
                    self.advance_answer(id, &questions)
                }
                Prompt::Generic { .. } => {
                    self.set_composer_text("");
                    self.typing_answer = false;
                    self.resolve_interaction(id, interaction::generic_response(&text))
                }
            };
        }
        let placement = if self.turn_running() {
            PromptPlacementView::Steering
        } else {
            PromptPlacementView::FollowUp
        };
        self.set_composer_text("");
        self.last_submitted = Some(text.clone());
        self.notice = None;
        let submission_id = uuid::Uuid::new_v4().to_string();
        let native = SessionViewAction::SubmitMessage {
            submission_id: SubmissionId(submission_id.clone()),
            session_id: Some(self.session_id),
            launch_working_directory: None,
            text: text.clone(),
            placement,
            execution: Box::new(TurnExecutionOptions::default()),
        };
        // Capture a managed (external-harness) target first: such a session takes the prepared
        // envelope; any other runs the ordinary submission.
        let expected_native_turn_id = (placement == PromptPlacementView::Steering)
            .then(|| {
                self.snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.runtime.active_turn_id.clone())
            })
            .flatten();
        Handled::effect(Effect::Dispatch(Box::new(Dispatch {
            action: SessionViewAction::PrepareComposerSubmission {
                session_id: self.session_id,
                attempt_id: submission_id.clone(),
                submission_id,
                text,
                placement,
                expected_native_turn_id,
            },
            adapter: None,
            label: "send",
            request: None,
            native: Some(Box::new(native)),
        })))
    }

    /// Send the response when every question is answered or, if optional, skipped; else go to
    /// the next one that is not.
    fn advance_answer(&mut self, id: String, questions: &[interaction::Question]) -> Handled {
        let Some((_, _, answer)) = self.question() else {
            return Handled::default();
        };
        if answer.complete(questions) {
            let resolution = interaction::answered(questions, answer);
            return self.resolve_interaction(id, resolution);
        }
        answer.next_open(questions);
        self.focus = Focus::Dock;
        Handled::redraw()
    }

    fn refuse_typing(&mut self) -> Handled {
        self.notice = Some("this question takes one of its choices, not a typed answer".to_owned());
        Handled::redraw()
    }

    /// Send `resolution`. The answer stays until the snapshot shows the request settled, so a
    /// refused one can be sent again.
    fn resolve_interaction(
        &mut self,
        interaction_id: String,
        resolution: bcode_session_models::ToolExchangeResolution,
    ) -> Handled {
        let (adapter, resolution) = match self.pending() {
            Some(Pending::Interaction(interaction)) => (
                interaction::adapter_for(interaction),
                interaction::resolution_for(interaction, resolution),
            ),
            _ => (None, resolution),
        };
        self.focus = Focus::Composer;
        self.notice = None;
        self.submitted = Some(interaction_id.clone());
        Handled::effect(Effect::Dispatch(Box::new(Dispatch {
            request: Some(interaction_id.clone()),
            action: SessionViewAction::ResolveExchange {
                interaction_id,
                resolution,
            },
            adapter,
            label: "answer",
            native: None,
        })))
    }

    /// Decide the pending permission request with the choice at `index` of
    /// [`permission_choices`], as the main TUI's dialog does. A denial that is remembered or
    /// takes the whole batch asks for a confirmation first, during which no choice is taken.
    fn decide_permission(&mut self, index: usize) -> Handled {
        let Some(Pending::Permission(permission)) = self.pending() else {
            return Handled::default();
        };
        if self.confirming.is_some() {
            return Handled::ignored();
        }
        let mut dialog = PermissionDialogState::new(permission.clone());
        dialog.set_batch_remaining(self.batch_remaining(permission));
        let mut outcome = dialog.select_action(index);
        if outcome == PermissionDialogOutcome::ConfirmationRequired(PermissionChoice::Deny) {
            // Denying this one call is not remembered: the key is enough.
            outcome = dialog.confirm_pending_decline();
        }
        match outcome {
            PermissionDialogOutcome::Resolve(resolution) => self.send_decision(resolution),
            PermissionDialogOutcome::ConfirmationRequired(_) => {
                self.confirming = Some(dialog);
                self.focus = Focus::Dock;
                self.notice = None;
                Handled::redraw()
            }
            _ => Handled::default(),
        }
    }

    /// The requests of `permission`'s batch still open.
    fn batch_remaining(&self, permission: &PermissionView) -> Option<usize> {
        let batch = &permission.batch.as_ref()?.batch_id;
        let open = self.snapshot.as_ref()?.permissions.iter().filter(|other| {
            !other.resolved && other.batch.as_ref().is_some_and(|of| of.batch_id == *batch)
        });
        Some(open.count())
    }

    /// Send the denial that waits for a confirmation.
    fn confirm_denial(&mut self) -> Handled {
        let outcome = self
            .confirming
            .take()
            .map(|mut dialog| dialog.handle_action(PermissionAction::SelectConfirm));
        match outcome {
            Some(PermissionDialogOutcome::Resolve(resolution)) => self.send_decision(resolution),
            _ => Handled::default(),
        }
    }

    fn send_decision(&mut self, resolution: PermissionDialogResolution) -> Handled {
        let Some(Pending::Permission(permission)) = self.pending() else {
            return Handled::default();
        };
        let request = Some(permission.permission_id.clone());
        let approved = resolution.approved;
        let action = match &permission.batch {
            Some(batch) if resolution.apply_to_batch => SessionViewAction::ResolvePermissionBatch {
                batch_id: batch.batch_id.clone(),
                approved,
            },
            _ => SessionViewAction::ResolvePermission {
                permission_id: permission.permission_id.clone(),
                approved,
                // Exclusive with `remember_scope`, which stores the proposed rules instead.
                remember: resolution.remember,
                remember_scope: resolution
                    .remember_option
                    .and_then(|index| permission.remember_options.get(index))
                    .map(|option| option.scope),
            },
        };
        self.notice = None;
        self.submitted.clone_from(&request);
        Handled::effect(Effect::Dispatch(Box::new(Dispatch {
            action,
            request,
            adapter: None,
            label: if approved { "approve" } else { "deny" },
            native: None,
        })))
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, action: Action, viewport_rows: u64) -> Handled {
        let page = i64::try_from(viewport_rows.saturating_sub(2).max(1)).unwrap_or(i64::MAX);
        match action {
            Action::Quit => Handled::effect(Effect::Quit),
            Action::Interrupt => {
                if !self.composer.borrow().buffer().is_empty() {
                    self.set_composer_text("");
                    self.typing_answer = false;
                    return Handled::redraw();
                }
                if self.turn_running() {
                    return Handled::effect(Effect::Dispatch(Box::new(Dispatch {
                        action: SessionViewAction::CancelTurn {
                            session_id: self.session_id,
                            clear_queue: false,
                        },
                        adapter: None,
                        label: "cancel",
                        request: None,
                        native: None,
                    })));
                }
                Handled::default()
            }
            Action::Newline => {
                let policy = self.composer_policy;
                let state = self.composer.get_mut();
                state.buffer_mut().insert_newline();
                state.sync_scroll_to_cursor(&policy);
                Handled::redraw()
            }
            Action::PageUp => {
                self.paging_failed = false;
                self.transcript
                    .list
                    .get_mut()
                    .scroll_by(-page, viewport_rows);
                Handled::redraw()
            }
            Action::PageDown => {
                self.transcript
                    .list
                    .get_mut()
                    .scroll_by(page, viewport_rows);
                Handled::redraw()
            }
            Action::Top => {
                self.paging_failed = false;
                self.transcript.list.get_mut().scroll_to_top();
                Handled::redraw()
            }
            Action::Bottom => {
                self.transcript
                    .list
                    .get_mut()
                    .scroll_to_bottom(viewport_rows);
                Handled::redraw()
            }
            Action::ToggleTools => {
                self.toggle_tools();
                Handled::redraw()
            }
            Action::SwitchFocus => {
                if self.confirming.take().is_some() {
                    return Handled::redraw();
                }
                if self.pending().is_some() {
                    self.focus = match self.focus {
                        Focus::Composer => Focus::Dock,
                        Focus::Dock => Focus::Composer,
                    };
                    self.typing_answer = false;
                    return Handled::redraw();
                }
                Handled::default()
            }
            Action::Approve | Action::ApproveAlways | Action::Deny => {
                let choice = match self.pending() {
                    Some(Pending::Permission(permission)) => {
                        permission_shortcut(&permission_choices(permission), action)
                    }
                    _ => None,
                };
                choice.map_or_else(Handled::default, |index| self.decide_permission(index))
            }
            Action::ChoicePrevious | Action::ChoiceNext | Action::ChoiceToggle => {
                if let Some((_, Prompt::Questions(questions), answer)) = self.question() {
                    let count = questions
                        .get(answer.question)
                        .map_or(0, |question| question.choices.len());
                    match action {
                        Action::ChoicePrevious => {
                            answer.highlight(answer.cursor.saturating_sub(1));
                        }
                        Action::ChoiceNext => {
                            answer.highlight((answer.cursor + 1).min(count.saturating_sub(1)));
                        }
                        _ => {
                            let cursor = answer.cursor;
                            answer.choose(&questions, cursor);
                        }
                    }
                    return Handled::redraw();
                }
                Handled::default()
            }
            Action::Submit if self.confirming.is_some() => self.confirm_denial(),
            Action::Submit => self.submit_answer(),
            Action::Dismiss => {
                let Some((id, prompt, _)) = self.question() else {
                    return Handled::default();
                };
                let resolution = match prompt {
                    Prompt::Questions(_) => interaction::dismissed(),
                    Prompt::Generic { .. } => {
                        bcode_session_models::ToolExchangeResolution::Cancelled
                    }
                };
                self.resolve_interaction(id, resolution)
            }
            Action::Navigate(_)
            | Action::ZoomIn
            | Action::ZoomOut
            | Action::FitAll
            | Action::Snap
            | Action::Parent
            | Action::Search
            | Action::Settings
            | Action::Copy
            | Action::CopyItem => Handled::default(),
            Action::TypeAnswer => self.type_answer(),
            Action::Skip => self.skip_question(),
        }
    }

    /// Type an answer to the current question, when it takes one.
    fn type_answer(&mut self) -> Handled {
        let Some((_, prompt, answer)) = self.question() else {
            return Handled::default();
        };
        if let Prompt::Questions(questions) = prompt
            && !questions[answer.question].custom
        {
            return self.refuse_typing();
        }
        self.typing_answer = true;
        self.focus = Focus::Composer;
        self.notice = None;
        Handled::redraw()
    }

    /// Leave the current question blank, when it is optional. Nothing else does.
    fn skip_question(&mut self) -> Handled {
        let Some((id, Prompt::Questions(questions), answer)) = self.question() else {
            return Handled::default();
        };
        if questions[answer.question].required {
            self.notice = Some("this question needs an answer".to_owned());
            return Handled::redraw();
        }
        answer.skip();
        self.notice = None;
        self.advance_answer(id, &questions)
    }

    /// Take the highlighted choice and go on.
    fn submit_answer(&mut self) -> Handled {
        let Some((id, prompt, answer)) = self.question() else {
            return Handled::default();
        };
        match prompt {
            Prompt::Questions(questions) => {
                answer.take_highlighted(&questions);
                if !answer.answers(answer.question) {
                    // A question without choices.
                    return self.type_answer();
                }
                self.advance_answer(id, &questions)
            }
            Prompt::Generic { .. } => self.type_answer(),
        }
    }

    fn toggle_tools(&mut self) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let tools: Vec<String> = snapshot
            .transcript
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.kind,
                    TranscriptViewItemKind::ToolInvocation { .. }
                        | TranscriptViewItemKind::ToolRequest { .. }
                )
            })
            .map(|item| item.id.get().to_owned())
            .collect();
        let expand = tools
            .iter()
            .any(|key| !self.transcript.toggled.contains(key));
        for key in tools {
            if self.transcript.toggled.contains(&key) != expand {
                self.transcript.toggle(&key);
            }
        }
    }

    /// Whether there is older history to load and the reader is near the top of what is loaded.
    fn near_older(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.transcript.has_older_history)
            && self
                .transcript
                .list
                .borrow()
                .resolved()
                .is_some_and(|resolved| resolved.top_offset < resolved.viewport_height)
    }

    /// Ask for an older page when the reader nears the top of the loaded history.
    pub fn wants_older(&mut self) -> Option<Effect> {
        if self.paging || self.paging_failed || !self.near_older() {
            return None;
        }
        self.paging = true;
        self.paging_baseline = self
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.transcript.items.len());
        self.clear_older_notice();
        Some(Effect::Feed(FeedCommand::LoadOlder))
    }

    /// The reader scrolled up in a panel whose feed cannot page: say what to do when there is
    /// older history to load.
    pub fn refuse_older(&mut self) {
        if self.near_older() {
            self.notice = Some(format!("{OLDER_NOTICE}{NOT_PAGEABLE}"));
        }
    }

    /// The panel's feed was replaced or ended: it answers no earlier request for older history.
    pub fn feed_changed(&mut self) {
        self.paging = false;
        self.paging_failed = false;
        self.clear_older_notice();
    }

    fn clear_older_notice(&mut self) {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| notice.starts_with(OLDER_NOTICE))
        {
            self.notice = None;
        }
    }

    /// An older page settled.
    pub fn page_settled(&mut self, error: Option<String>) {
        self.paging = false;
        let resident = self
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.transcript.items.len());
        // A page that brought nothing would be asked for again at once: stop until the reader
        // scrolls up.
        self.paging_failed = error.is_some() || resident <= self.paging_baseline;
        if let Some(error) = error {
            self.notice = Some(format!("{OLDER_NOTICE}{error}"));
        }
    }

    /// An action, the answer to `request` when it has one, finished. After an error the
    /// request can be answered again.
    pub fn action_settled(
        &mut self,
        label: &'static str,
        request: Option<&str>,
        error: Option<String>,
    ) {
        match error {
            Some(error) => {
                if request.is_some() && request == self.submitted.as_deref() {
                    self.submitted = None;
                }
                if label == "send"
                    && let Some(text) = self.last_submitted.take()
                    && self.composer.borrow().buffer().is_empty()
                {
                    self.set_composer_text(&text);
                }
                self.notice = Some(format!("{label} failed: {error}"));
            }
            None => {
                if label == "send" {
                    self.last_submitted = None;
                }
            }
        }
    }
}
