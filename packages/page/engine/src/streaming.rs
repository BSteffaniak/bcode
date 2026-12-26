//! Pages that are still being written: one streaming document per stream key.
//!
//! A page that streams in (an inline `page` fence, or the `html` argument of a page tool call)
//! keeps one engine document from its first bytes to its last: every layout re-parses the
//! source written so far and reconciles the document with it, so cost follows what changed
//! ([`bmux_html::StreamingDocument`]). The key is the page's stream identity (a message and
//! fence ordinal, or a tool call id), not its rendering, because every update would be a new
//! rendering.
//!
//! * **One job per key, latest wins.** Layouts of one key run one at a time; a request that
//!   a newer one for the same key overtook while it waited is superseded and returns
//!   [`StreamingLayout::Superseded`].
//! * **Minimum interval.** Layouts of one key start at least `interval` apart, so a fast model
//!   on a large page does not keep a core busy.
//! * **Nothing runs or loads.** Streaming documents never run scripts, deny the network and
//!   resolve no libraries; diagram blocks show as sized placeholders.
//! * **Bounded.** At most [`MAX_STREAMING_DOCUMENTS`] streams are kept (the least recently
//!   used is dropped); they do not count against the cached page documents. [`finalize`]
//!   drops a stream once its page is complete; the host then lays the final page out as an
//!   ordinary page.
//!
//! [`finalize`]: crate::PageLayoutWorker::finalize_streaming

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Most streaming documents kept at once.
pub const MAX_STREAMING_DOCUMENTS: usize = 8;

/// The result of one streaming layout request.
#[derive(Debug, Clone)]
pub enum StreamingLayout {
    /// The page laid out from the source of this request.
    Laid(crate::PageRendering),
    /// A newer request for the same stream overtook this one and lays the page out instead,
    /// or the stream was dropped while this request waited.
    Superseded,
}

/// One stream's document and its scheduling state.
struct Stream {
    document: Arc<bmux_html::StreamingDocument>,
    /// Serializes this stream's layouts.
    job: Arc<Mutex<()>>,
    /// Number of the latest request.
    latest: u64,
    /// When the last layout started.
    last_layout: Option<Instant>,
    /// When the stream was last used (eviction order).
    used: Instant,
}

/// A registered request: its number, the stream's document and the stream's job lock.
type Request = (u64, Arc<bmux_html::StreamingDocument>, Arc<Mutex<()>>);

/// The streams of one worker.
#[derive(Default)]
pub(crate) struct Streams {
    streams: Mutex<BTreeMap<String, Stream>>,
}

impl Streams {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Stream>> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register a request for `key`: its number, the stream's document and job lock, creating
    /// the stream with `create` when it is new.
    pub(crate) fn request(
        &self,
        key: &str,
        create: impl FnOnce() -> Result<bmux_html::StreamingDocument, String>,
    ) -> Result<Request, String> {
        let mut streams = self.lock();
        let now = Instant::now();
        if !streams.contains_key(key) {
            let document = Arc::new(create()?);
            streams.insert(
                key.to_owned(),
                Stream {
                    document,
                    job: Arc::new(Mutex::new(())),
                    latest: 0,
                    last_layout: None,
                    used: now,
                },
            );
            while streams.len() > MAX_STREAMING_DOCUMENTS {
                let Some(oldest) = streams
                    .iter()
                    .filter(|(name, _)| name.as_str() != key)
                    .min_by_key(|(_, stream)| stream.used)
                    .map(|(name, _)| name.clone())
                else {
                    break;
                };
                streams.remove(&oldest);
            }
        }
        let stream = streams
            .get_mut(key)
            .ok_or_else(|| "the stream was dropped".to_owned())?;
        stream.latest += 1;
        stream.used = now;
        let request = (
            stream.latest,
            Arc::clone(&stream.document),
            Arc::clone(&stream.job),
        );
        drop(streams);
        Ok(request)
    }

    /// Whether request `number` is still the latest of `key`.
    pub(crate) fn is_latest(&self, key: &str, number: u64) -> bool {
        self.lock()
            .get(key)
            .is_some_and(|stream| stream.latest == number)
    }

    /// How long a layout of `key` must wait to keep `interval` after the previous one.
    pub(crate) fn wait(&self, key: &str, interval: Duration) -> Duration {
        self.lock()
            .get(key)
            .and_then(|stream| stream.last_layout)
            .map_or(Duration::ZERO, |last| {
                interval.saturating_sub(last.elapsed())
            })
    }

    /// Record that a layout of `key` starts now.
    pub(crate) fn started(&self, key: &str) {
        if let Some(stream) = self.lock().get_mut(key) {
            stream.last_layout = Some(Instant::now());
        }
    }

    /// Drop the stream of `key`.
    pub(crate) fn remove(&self, key: &str) -> bool {
        self.lock().remove(key).is_some()
    }

    /// Number of streams kept.
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// The document base of the stream `key`: its own origin, which resolves no libraries.
#[must_use]
pub fn stream_base(key: &str) -> String {
    let digest = bcode_page::sha256_hex(key.as_bytes());
    format!("bmux-page://stream-{}/", &digest[..16])
}

/// The engine policy of a streaming page: no scripts, no network, `limits`.
#[must_use]
pub const fn stream_policy(
    limits: bmux_html::models::ResourceLimits,
) -> bmux_html::models::PagePolicy {
    bmux_html::models::PagePolicy {
        script: bmux_html::models::ScriptPolicy::Off,
        network: bmux_html::models::NetworkPolicy::Deny,
        limits,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{MAX_STREAMING_DOCUMENTS, StreamingLayout};
    use crate::{PageCancellation, PageLayoutWorker};

    fn worker() -> PageLayoutWorker {
        PageLayoutWorker::with_engine(bmux_html::HtmlEngine::simulator())
    }

    fn laid(layout: Result<StreamingLayout, String>) -> crate::PageRendering {
        match layout.expect("layout") {
            StreamingLayout::Laid(rendering) => rendering,
            StreamingLayout::Superseded => panic!("superseded"),
        }
    }

    fn text(rendering: &crate::PageRendering) -> String {
        rendering
            .snapshot
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    const OPTIONS: (u16, bool, bool) = (60, false, false);

    #[test]
    fn a_stream_keeps_one_document_until_it_is_finalized() {
        let worker = worker();
        let cancel = PageCancellation::default();
        let first =
            laid(worker.layout_streaming("m1:0", "<p>Hel", OPTIONS, Duration::ZERO, &cancel));
        assert!(first.snapshot.streaming);
        assert!(text(&first).contains("Hel"));
        let second = laid(worker.layout_streaming(
            "m1:0",
            "<p>Hello there</p>",
            OPTIONS,
            Duration::ZERO,
            &cancel,
        ));
        let second = text(&second);
        assert!(
            second.contains("Hello") && second.contains("there"),
            "{second}"
        );
        assert_eq!(worker.streaming_documents(), 1);
        assert!(worker.finalize_streaming("m1:0"));
        assert_eq!(worker.streaming_documents(), 0);
        assert!(!worker.finalize_streaming("m1:0"));
    }

    #[test]
    fn layouts_of_one_stream_keep_the_minimum_interval() {
        let worker = worker();
        let cancel = PageCancellation::default();
        let interval = Duration::from_millis(120);
        let _ = laid(worker.layout_streaming("k", "<p>a", OPTIONS, interval, &cancel));
        let started = Instant::now();
        let _ = laid(worker.layout_streaming("k", "<p>ab", OPTIONS, interval, &cancel));
        assert!(started.elapsed() >= Duration::from_millis(100));
        // Other streams do not wait for this one.
        let started = Instant::now();
        let _ = laid(worker.layout_streaming("other", "<p>x", OPTIONS, interval, &cancel));
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn a_newer_request_supersedes_one_still_waiting() {
        let worker = worker();
        let cancel = PageCancellation::default();
        let interval = Duration::from_millis(300);
        let _ = laid(worker.layout_streaming("k", "<p>one", OPTIONS, interval, &cancel));
        let waiting = {
            let worker = worker.clone();
            std::thread::spawn(move || {
                worker.layout_streaming(
                    "k",
                    "<p>one two",
                    OPTIONS,
                    interval,
                    &PageCancellation::default(),
                )
            })
        };
        std::thread::sleep(Duration::from_millis(60));
        let newest =
            laid(worker.layout_streaming("k", "<p>one two three", OPTIONS, interval, &cancel));
        assert!(matches!(
            waiting.join().expect("thread"),
            Ok(StreamingLayout::Superseded)
        ));
        assert!(text(&newest).contains("three"));
    }

    #[test]
    fn streams_are_bounded_and_cancellation_is_honoured() {
        let worker = worker();
        let cancel = PageCancellation::default();
        for index in 0..MAX_STREAMING_DOCUMENTS + 3 {
            let _ = laid(worker.layout_streaming(
                &format!("stream-{index}"),
                "<p>x",
                OPTIONS,
                Duration::ZERO,
                &cancel,
            ));
        }
        assert_eq!(worker.streaming_documents(), MAX_STREAMING_DOCUMENTS);
        cancel.cancel();
        assert!(
            worker
                .layout_streaming("late", "<p>x", OPTIONS, Duration::ZERO, &cancel)
                .is_err()
        );
    }

    #[test]
    fn diagram_blocks_stream_as_placeholders() {
        let worker = worker();
        let rendering = laid(worker.layout_streaming(
            "d",
            "<pre class=\"mermaid\">graph TD\nA-->B\nB-->C\nC-->D</pre><p>after",
            OPTIONS,
            Duration::ZERO,
            &PageCancellation::default(),
        ));
        let text = text(&rendering);
        assert!(text.contains("Diagram…"), "{text}");
        assert!(!text.contains("A-->B"), "{text}");
        assert!(text.contains("after"), "{text}");
    }
}
