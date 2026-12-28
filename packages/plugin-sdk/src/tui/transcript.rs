//! Bcode's own transcript, lent to a plugin that shows a session of another computer.
//!
//! A plugin that reaches another Bcode has that session's events, but not the transcript that
//! draws them: it belongs to the terminal frontend, which in turn contains the plugins. So the
//! frontend lends it. [`install`] offers it once per process, and a plugin asks for it with
//! [`lender`], also where it owns the terminal itself. Without a lender, as in a plugin that is
//! loaded from its own library, a plugin shows something plainer.
//!
//! What is lent is only for sessions that this computer does not have, whose content is **not
//! trusted**. It draws them as the user configured sessions to look, and starts nothing on its
//! own: it opens a web link that the reader activates, and nothing else.
//!
//! The plugin supplies what is recorded ([`TranscriptSource`]) and what happens
//! ([`ForeignTranscript::update`]). How much is kept is bounded by the transcript, which asks for
//! older events as the reader gets there.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use bcode_session_models::{
    SessionEvent, SessionHistoryPage, SessionHistoryQuery, SessionId, SessionLiveEvent,
};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::paint::PaintCx;

/// A page of recorded events, or why it cannot be read now. A failed read is asked for again
/// after a while.
pub type TranscriptHistoryFuture =
    Pin<Box<dyn Future<Output = Result<SessionHistoryPage, String>> + Send + 'static>>;

/// What is recorded of the session.
pub trait TranscriptSource: Send + Sync {
    /// Read one bounded page. Events that this Bcode does not know are left out of it.
    fn history(&self, query: SessionHistoryQuery) -> TranscriptHistoryFuture;
}

/// Something that happened in the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptUpdate {
    /// An event that is recorded too.
    Recorded(Box<SessionEvent>),
    /// One that exists only while it happens, such as a part of an answer.
    Live(Box<SessionLiveEvent>),
    /// Events may be missing: the newest ones are read again.
    Gap,
}

/// What a lent transcript needs.
pub struct TranscriptRequest {
    /// The session, by its identifier on the other computer.
    pub session_id: SessionId,
    /// What is recorded of it.
    pub source: Arc<dyn TranscriptSource>,
    /// Where the transcript reads and lays out.
    pub runtime: tokio::runtime::Handle,
    /// Asks for [`ForeignTranscript::poll`], from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// One session, drawn as Bcode draws sessions.
///
/// It is driven by whoever shows it: [`Self::poll`] when [`TranscriptRequest::wake`] was called or
/// [`Self::next_deadline`] passed, and [`Self::paint`] for a frame. Dropping it ends its work.
pub trait ForeignTranscript: Send {
    /// Whether what happens arrives here now. It begins so. While it does not, nothing is drawn as
    /// moving on, as nobody knows whether it does.
    fn set_followed(&mut self, followed: bool);

    /// Take in what happened, in its order.
    fn update(&mut self, updates: Vec<TranscriptUpdate>, now: Instant);

    /// Take in what was read and what is due. Returns whether to draw a frame.
    fn poll(&mut self, now: Instant) -> bool;

    /// When [`Self::poll`] is due without a call to wake up.
    fn next_deadline(&self) -> Option<Instant>;

    /// Whether nothing of the session was read yet.
    fn is_empty(&self) -> bool;

    /// Draw into everything that `cx` may draw on.
    fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant);

    /// Take a key, a paste or the pointer, whose position is where it is on the terminal.
    /// Whatever is ignored belongs to somebody else.
    fn event(&mut self, event: &Event, now: Instant) -> EventOutcome;

    /// Whether the reader is inside of it or has selected some of it, so that keys are for it
    /// first.
    fn has_focus(&self) -> bool;

    /// Scroll by so many rows, up when negative.
    fn scroll(&mut self, rows: i64, now: Instant);

    /// Show the beginning of the session.
    fn scroll_to_start(&mut self, now: Instant);

    /// Show the newest, and follow it.
    fn scroll_to_end(&mut self, now: Instant);

    /// What there is to tell the reader about the last thing they did, once.
    fn take_notice(&mut self) -> Option<String>;
}

/// Lends transcripts.
pub trait TranscriptLender: Send + Sync {
    /// A transcript of this session.
    fn open(&self, request: TranscriptRequest) -> Box<dyn ForeignTranscript>;
}

static LENDER: OnceLock<Arc<dyn TranscriptLender>> = OnceLock::new();

/// Offer transcripts to the plugins of this process. The terminal frontend does this once; later
/// calls change nothing.
pub fn install(lender: Arc<dyn TranscriptLender>) {
    let _ = LENDER.set(lender);
}

/// Who lends transcripts in this process.
#[must_use]
pub fn lender() -> Option<Arc<dyn TranscriptLender>> {
    LENDER.get().cloned()
}
