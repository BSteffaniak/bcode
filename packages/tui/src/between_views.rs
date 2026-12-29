//! What goes from one view to the next.
//!
//! One view ends before the next one takes the terminal, and the daemon may be gone meanwhile. What
//! was typed and not handled yet has one owner outside of all views, [`TypedAhead`]: whoever reads
//! the terminal adds to it, and a view that is ready takes from it, in order. What a conversation has
//! already, such as messages that wait, stays with that conversation in [`Carried`].

use super::app::DoubtfulMessage;
use super::chat_loop;
use super::managed_controls::ManagedAnswer;
use super::pending_submission::PendingSubmission;
use bmux_keyboard::KeyCode;
use bmux_tui::event::Event;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Keys and pasted text that no view has handled yet, oldest first. All clones are the same.
#[derive(Debug, Clone, Default)]
pub struct TypedAhead(Arc<Mutex<VecDeque<Event>>>);

impl TypedAhead {
    /// Keep `event` if it is a key or pasted text. A held key must not grow it for ever.
    pub fn push(&self, event: Event) {
        const MOST: usize = 4096;
        if let Ok(mut events) = self.0.lock()
            && matches!(event, Event::Key(_) | Event::Paste(_))
            && events.len() < MOST
        {
            events.push_back(event);
        }
    }

    /// The oldest one, for a view that handles it now.
    #[must_use]
    pub fn next(&self) -> Option<Event> {
        self.0.lock().ok()?.pop_front()
    }

    /// Whether everything was handled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.lock().map_or(true, |events| events.is_empty())
    }

    /// It was meant for a screen that is gone.
    pub fn clear(&self) {
        if let Ok(mut events) = self.0.lock() {
            events.clear();
        }
    }

    /// The view that takes it is not the one it was meant for: the text goes into the composer, and
    /// the user decides whether it is sent there.
    pub fn do_not_send(&self) {
        if let Ok(mut events) = self.0.lock() {
            for event in events.iter_mut().filter(|event| is_enter(event)) {
                *event = Event::Paste("\n".into());
            }
        }
    }

    /// No view follows: take the text that was written, to tell it to the user.
    #[must_use]
    pub fn take_text(&self) -> String {
        let mut text = String::new();
        while let Some(event) = self.next() {
            match event {
                Event::Paste(pasted) => text.push_str(&pasted),
                event if is_enter(&event) => text.push('\n'),
                Event::Key(key) if !(key.modifiers.ctrl || key.modifiers.alt) => match key.key {
                    KeyCode::Char(character) => text.push(character),
                    KeyCode::Space => text.push(' '),
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        text.trim().to_owned()
    }
}

fn is_enter(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.key == KeyCode::Enter)
}

/// A message that was given to the daemon and not answered for.
#[derive(Debug)]
pub struct InDoubt {
    pub request: bcode_session_models::ExternalHarnessRequest,
    /// How the view showed it, unless the conversation had it already.
    pub row: Option<PendingSubmission>,
    /// How far the view had read the conversation.
    pub absent_until: Option<u64>,
}

/// What a view of a conversation left behind.
#[derive(Debug, Default)]
pub struct LeftBehind {
    /// The message on its way, of which nobody knows whether the daemon got it.
    pub in_doubt: Option<InDoubt>,
    /// Messages that nobody received, oldest first.
    pub waiting: Vec<PendingSubmission>,
    /// The composer, unless the daemon's draft still is what that view showed.
    pub draft: Option<String>,
    /// The daemon has the text of `waiting` and `draft`.
    pub stored: bool,
    /// Answers to the agent's questions that were on their way.
    pub answers: Vec<ManagedAnswer>,
    /// The agent asked something, so what was typed since may be a part of the answer.
    pub asked: bool,
}

impl LeftBehind {
    /// Text that was written before the first view of the conversation.
    #[must_use]
    pub fn written(waiting: Vec<String>, draft: Option<String>) -> Self {
        Self {
            waiting: waiting
                .into_iter()
                .map(PendingSubmission::waiting)
                .collect(),
            draft,
            ..Self::default()
        }
    }

    /// Whether the message in doubt can only be settled by what the daemon has on record: another
    /// `generation` of the agent does not take the old request again.
    #[must_use]
    pub fn needs_the_record(&self, generation: u64) -> bool {
        self.in_doubt.as_ref().is_some_and(|message| {
            message.request.target().1 != generation && message.row.is_some()
        })
    }

    /// The daemon's queue was read, which holds the submissions `held`, and `attached` afterwards. A
    /// delivery is recorded before a message leaves the queue and before the agent gets it. So one
    /// that is in neither never reached the agent, and goes out as the first of those that wait.
    pub fn settle_by_the_record(
        &mut self,
        held: &[String],
        attached: &bcode_client::AttachedSessionHistory,
    ) {
        let settled = self.in_doubt.take_if(|message| {
            if message.row.is_none() {
                return false;
            }
            let Some(doubtful) = doubtful(message, &attached.history, false) else {
                return false;
            };
            let covered = attached.projection_window.as_ref().is_some_and(|window| {
                !window.has_newer
                    && (!window.has_older
                        || window.source_range.zip(message.absent_until).is_some_and(
                            |(range, seen)| range.start_sequence <= seen.saturating_add(1),
                        ))
            });
            covered
                && !doubtful.was_taken()
                && !held.iter().any(|id| {
                    bcode_session_view::external_projection::original_submission_id(id)
                        == doubtful.id().0
                })
        });
        if let Some(row) = settled.and_then(|message| message.row) {
            self.waiting.insert(0, row.anew());
        }
    }

    /// Take the message in doubt for a view with `history`. It may be asked for again with the same
    /// identities while the agent runs as the same `generation`.
    pub fn take_doubtful(
        &mut self,
        history: &[bcode_session_models::SessionEvent],
        generation: Option<u64>,
    ) -> Option<DoubtfulMessage> {
        let message = self.in_doubt.take()?;
        let repeatable = generation == Some(message.request.target().1);
        doubtful(&message, history, repeatable)
    }

    /// The text that is stored nowhere else, in words for the user.
    #[must_use]
    fn untold(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(text) = self
            .in_doubt
            .as_ref()
            .and_then(|message| chat_loop::submitted_text(&message.request))
        {
            parts.push(format!(
                "It is not certain that this message arrived: {}",
                chat_loop::written_text(text)
            ));
        }
        if !self.stored {
            let unsent: Vec<&str> = self
                .waiting
                .iter()
                .map(PendingSubmission::text)
                .chain(self.draft.as_deref())
                .filter(|text| !text.trim().is_empty())
                .collect();
            if !unsent.is_empty() {
                parts.push(not_sent(&unsent.join("\n\n")));
            }
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }
}

fn not_sent(text: &str) -> String {
    format!("This was not sent: {text}")
}

fn doubtful(
    message: &InDoubt,
    history: &[bcode_session_models::SessionEvent],
    repeatable: bool,
) -> Option<DoubtfulMessage> {
    let text = chat_loop::written_text(chat_loop::submitted_text(&message.request)?).to_owned();
    DoubtfulMessage::new(
        message.request.clone(),
        text,
        message.row.clone(),
        message.absent_until,
        history,
        repeatable,
    )
}

/// What goes from one view of a conversation to the next of the same journey. All clones are the
/// same.
#[derive(Debug, Clone, Default)]
pub struct Carried {
    left: Arc<Mutex<Option<LeftBehind>>>,
    opened: Arc<AtomicBool>,
}

impl Carried {
    /// `left` goes into the first view of a journey.
    #[must_use]
    pub fn of(left: LeftBehind) -> Self {
        let carried = Self::default();
        carried.put(left);
        carried
    }

    /// A view ended and left this.
    pub fn put(&self, left: LeftBehind) {
        if let Ok(mut slot) = self.left.lock() {
            *slot = Some(left);
        }
    }

    /// A view begins with this. Nothing may fail between here and that view, because the text is
    /// nowhere else.
    #[must_use]
    pub fn take(&self) -> LeftBehind {
        self.opened.store(true, Ordering::Release);
        self.left
            .lock()
            .ok()
            .and_then(|mut left| left.take())
            .unwrap_or_default()
    }

    /// Whether a view took what it began with.
    #[must_use]
    pub fn was_opened(&self) -> bool {
        self.opened.load(Ordering::Acquire)
    }

    /// Whether no view has it at the moment.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.left.lock().is_ok_and(|left| left.is_some())
    }

    /// Whether what it holds has to be settled by the daemon's record; see
    /// [`LeftBehind::needs_the_record`].
    #[must_use]
    pub fn needs_the_record(&self, generation: u64) -> bool {
        self.left.lock().is_ok_and(|left| {
            left.as_ref()
                .is_some_and(|left| left.needs_the_record(generation))
        })
    }

    /// Take the text that is stored nowhere else, in words for the user.
    #[must_use]
    pub fn take_untold(&self) -> Option<String> {
        self.left.lock().ok()?.take()?.untold()
    }
}

/// Everything that goes from one view of a conversation to the next.
#[derive(Debug, Clone, Default)]
pub struct BetweenViews {
    pub typed: TypedAhead,
    pub carried: Carried,
}

impl BetweenViews {
    /// Nothing written so far goes along, only what is `typed` ahead.
    #[must_use]
    pub fn new(typed: TypedAhead) -> Self {
        Self {
            typed,
            carried: Carried::default(),
        }
    }

    /// No view follows: take all text that is stored nowhere else, in words for the user.
    #[must_use]
    pub fn take_untold(&self) -> Option<String> {
        let typed = self.typed.take_text();
        let typed = (!typed.is_empty()).then(|| not_sent(&typed));
        match (self.carried.take_untold(), typed) {
            (Some(left), Some(typed)) => Some(format!("{left}\n\n{typed}")),
            (left, typed) => left.or(typed),
        }
    }

    /// No view follows: `message`, and with it the text that is stored nowhere else.
    #[must_use]
    pub fn told_in(&self, message: String) -> String {
        match self.take_untold() {
            Some(text) => format!("{message}\n\n{text}"),
            None => message,
        }
    }
}
