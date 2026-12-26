//! Portable dictation contracts. Backend/framework types never cross this boundary.
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
/// Domain result.
pub type Result<T> = std::result::Result<T, Error>;
/// Explicit errors; messages must not contain audio, transcripts, or credentials.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid input.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// Invalid user configuration. Names settings and allowed values, not configured values,
    /// so frontends may show it.
    #[error("invalid configuration: {0}")]
    Configuration(String),
    /// The local Vox service or its runtime directory is unsafe, or the service answers wrongly.
    #[error("Vox service: {0}")]
    Connection(String),
    /// Required capability not available.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Delivery stopped after a part of the text, for this reason.
    #[error("delivered only in part: {0}")]
    Partial(String),
    /// No text is kept that could be delivered once more.
    #[error("no text to retry")]
    NothingToRetry,
    /// Another operation owns the resource.
    #[error("Vox is busy")]
    Busy,
    /// Operation cancelled.
    #[error("cancelled")]
    Cancelled,
    /// OS IO failure.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Backend failed, with safe context.
    #[error("backend failure: {0}")]
    Backend(String),
}
/// Thread-safe cancellation signal.
#[derive(Clone, Default, Debug)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    /// New independent signal.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Cancel all copies.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    /// Whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    /// Fail when cancelled.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if cancellation was requested.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}
/// Owned mono floating-point recording.
#[derive(Clone, Debug)]
pub struct Recording {
    /// Samples in [-1,1].
    pub samples: Vec<f32>,
    /// Frames per second.
    pub sample_rate: u32,
}
/// Recording handle owned by one operation. Capture adapters need not be Send.
pub trait Capture {
    /// Stop recording and finalize buffered audio.
    ///
    /// # Errors
    /// Returns capture device, buffering, or invalid recording errors.
    fn finish(self: Box<Self>) -> Result<Recording>;
}
/// Microphone factory; create and finish on the runtime worker.
pub trait AudioSource: Send {
    /// Start capture with a bounded duration.
    ///
    /// # Errors
    /// Returns invalid duration, unavailable device, or capture initialization errors.
    fn start(&mut self, max_seconds: u32) -> Result<Box<dyn Capture>>;
}
/// Recognition settings for one finalized recording.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecognitionOptions {
    /// Optional language hint.
    pub language: Option<String>,
    /// Priority vocabulary terms.
    pub vocabulary: Vec<String>,
}
/// Final text from recognition.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Transcript {
    /// Plain final text; never automatically logged.
    pub text: String,
}
/// Speech recognizer; recognition blocks the calling thread.
pub trait Recognizer: Send {
    /// Recognize or cancel without delivering partial output.
    ///
    /// # Errors
    /// Returns invalid input, unavailable model/backend, inference, or cancellation errors.
    fn recognize(
        &mut self,
        recording: &Recording,
        options: &RecognitionOptions,
        cancel: &Cancellation,
    ) -> Result<Transcript>;
    /// Whether [`RecognitionOptions::vocabulary`] takes effect. If not, callers leave it out
    /// and tell the user; see
    /// [`drop_unsupported_hints`](crate::recognition::drop_unsupported_hints).
    fn supports_vocabulary(&self) -> bool {
        true
    }
}
/// Speech gate returns whether a recording contains speech.
pub trait SpeechGate: Send {
    /// Reject silence before inference.
    ///
    /// # Errors
    /// Returns invalid audio or gate backend errors.
    fn has_speech(&mut self, recording: &Recording) -> Result<bool>;
}
/// Final text transformation, independent of delivery.
pub trait TextProcessor: Send {
    /// Apply configured deterministic edits.
    ///
    /// # Errors
    /// Returns invalid configuration or input exceeding processing bounds.
    fn process(&self, text: &str) -> Result<String>;
}
/// Explicit delivery policy; no automatic clipboard fallback.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// Type Unicode into current focus.
    #[default]
    Typing,
    /// Explicit clipboard-based paste.
    Clipboard,
    /// Write final text to stdout.
    Stdout,
    /// Return text to an embedding frontend.
    Host,
}
/// Delivery is attempted once. Failure may mean partial delivery: never auto-retry.
pub trait TextSink: Send {
    /// Deliver literal text using this sink's policy.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if this sink can never deliver the text and
    /// [`Error::Unsupported`] if it cannot now, both only if nothing was delivered, and
    /// [`Error::Partial`] if delivery was refused after a part. The user sees the messages of
    /// these three, so they must never contain any of the text. Also returns cancellation and
    /// transport errors; any of them may follow partial delivery.
    /// Callers must not retry automatically.
    fn deliver(&mut self, text: &str, cancel: &Cancellation) -> Result<()>;

    /// Wait briefly for what the user's request to retry may itself hold up, such as the keys
    /// of a shortcut. Called only before a retry; `deliver` then refuses as always.
    fn before_retry(&mut self, _cancel: &Cancellation) {}
}
/// Generic control action.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Start recording.
    Start,
    /// Stop and transcribe.
    Stop,
    /// Toggle start/stop.
    Toggle,
    /// Cancel current work.
    Cancel,
    /// Deliver a text once more of which nothing was delivered.
    Retry,
}
/// Portable runtime state.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    /// No operation. The adapters may still be loading.
    #[default]
    Idle,
    /// Capturing.
    Recording {
        /// Unique operation number.
        operation: u64,
    },
    /// Processing.
    Transcribing {
        /// Unique operation number.
        operation: u64,
    },
    /// Delivering final output.
    Delivering {
        /// Unique operation number.
        operation: u64,
    },
    /// Safe diagnostic only.
    Failed {
        /// Actionable message without audio, transcripts or credentials; may be shown.
        message: String,
    },
}
