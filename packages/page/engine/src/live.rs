//! Live pages: scripts, input forwarding, ticks and the `bcode` bridge.
//!
//! * **Engine hooks.** Every document gets the `bcode` bridge object (`window.bcode.send`),
//!   console output goes to the log ([`LogConsole`]), and `localStorage` of pages whose policy
//!   persists storage is kept under the session's page store
//!   (`pages/storage/<page-id>.json`, bounded by the page storage limit).
//! * **Live work.** Input for a focused page and ticks of visible scripted pages run as one
//!   bounded job at a time outside drawing ([`LiveWork::run`]): the job dispatches the queued
//!   events, ticks the documents, drains their activations and lays out the documents that
//!   changed. The host accepts the new renderings for the same places.
//! * **Scheduling.** [`LiveScheduler`] queues a host's input per page, starts one job at a
//!   time, and keeps the earliest `next_wake` of the visible pages (never sooner than
//!   [`MIN_TICK_INTERVAL`]); offscreen pages are not ticked. Hosts name their pages with
//!   their own keys.
//! * **Activations.** Only activations caused by the user's own input act: links and script
//!   navigation follow the host's link policy, form submissions and `bcode.send` calls become
//!   a message ([`PageMessage`]) the host delivers. Activations scripts request on their own
//!   (timers, loading) are reported and dropped.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_page_models::{PageRef, StoragePolicy};
use bcode_session_models::SessionId;
use bmux_html::models::{Activation, ConsoleLevel, ConsoleMessage, InputEvent, Modifiers};
use bmux_keyboard::{KeyCode, KeyStroke};

use super::{PageCancellation, PageLayoutWorker, PageRendering};

/// Global name of the page bridge object.
pub const BRIDGE_GLOBAL: &str = "bcode";
/// Methods of the page bridge object.
pub const BRIDGE_METHODS: [&str; 1] = ["send"];
/// Soonest a scripted page is ticked again after a tick (about 30 frames per second).
pub const MIN_TICK_INTERVAL: Duration = Duration::from_millis(33);
/// Most input events queued for pages before older ones are dropped.
pub const MAX_QUEUED_EVENTS: usize = 256;
/// Most bytes of a [`PageMessage`] body (a `bcode.send` payload or submitted form) before it
/// is truncated; the message's heading and truncation mark come on top.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// Most messages a host delivers for one page per job. Hosts enforce it: the activations of
/// a [`LiveOutcome`] are not capped.
pub const MAX_MESSAGES_PER_JOB: usize = 4;

/// The most `[page.limits] library_mb` admits: what the page store keeps of one asset.
pub const MAX_LIBRARY_BYTES: u64 = 16 * 1024 * 1024;

/// How pages run in this terminal, from `[page]` configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEngineConfig {
    /// Whether page scripts may run (`[page] js`).
    pub scripts: bool,
    /// Resource bounds (`[page.limits]`).
    pub limits: bmux_html::models::ResourceLimits,
    /// Largest library a page loads, in bytes (`[page.limits] library_mb`).
    pub max_library_bytes: u64,
}

impl Default for PageEngineConfig {
    fn default() -> Self {
        Self {
            scripts: true,
            limits: bmux_html::models::ResourceLimits::default(),
            max_library_bytes: bcode_page_models::DEFAULT_MAX_LIBRARY_BYTES,
        }
    }
}

impl PageEngineConfig {
    /// The engine configuration of `[page]`.
    #[must_use]
    pub fn of(config: &bcode_config::PageConfig) -> Self {
        let defaults = bmux_html::models::ResourceLimits::default();
        Self {
            scripts: config.js == bcode_config::page::PageScriptMode::On,
            limits: bmux_html::models::ResourceLimits {
                island_max_px: config.limits.island_max_px,
                script_memory_bytes: u64::from(config.limits.memory_mb) * 1024 * 1024,
                script_turn_ms: u64::from(config.limits.cpu_ms_per_tick),
                ..defaults
            },
            max_library_bytes: (u64::from(config.limits.library_mb) * 1024 * 1024)
                .min(MAX_LIBRARY_BYTES),
        }
    }
}

/// Logs the console output of pages, never to the terminal.
///
/// Only the first line of a message is logged: errors and warnings at debug level, the rest at
/// trace level.
pub struct LogConsole;

impl bmux_html::ConsoleSink for LogConsole {
    fn message(&self, base: &str, message: &ConsoleMessage) {
        let text = message.text.lines().next().unwrap_or_default();
        match message.level {
            ConsoleLevel::Error | ConsoleLevel::Warn => {
                tracing::debug!(target: "bcode_page_engine", %base, level = ?message.level, "{text}");
            }
            ConsoleLevel::Info | ConsoleLevel::Debug => {
                tracing::trace!(target: "bcode_page_engine", %base, level = ?message.level, "{text}");
            }
        }
    }
}

/// `localStorage` of pages whose policy persists storage, kept under the session's page store.
#[derive(Default)]
pub struct PageStorage {
    /// Persisted documents by base URL: their storage file.
    files: Mutex<BTreeMap<String, PathBuf>>,
    /// Largest stored content, in bytes.
    limit: u64,
}

impl PageStorage {
    /// Storage bounded by `limit` bytes per page.
    #[must_use]
    pub const fn new(limit: u64) -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            limit,
        }
    }

    fn files(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PathBuf>> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Persist the storage of the document loaded at `base` to `file`.
    pub fn register(&self, base: &str, file: PathBuf) {
        self.files().insert(base.to_owned(), file);
    }

    fn file(&self, base: &str) -> Option<PathBuf> {
        self.files().get(base).cloned()
    }
}

impl bmux_html::StorageHook for PageStorage {
    fn load(&self, base: &str) -> BTreeMap<String, String> {
        let Some(file) = self.file(base) else {
            return BTreeMap::new();
        };
        let Ok(metadata) = std::fs::metadata(&file) else {
            return BTreeMap::new();
        };
        if metadata.len() > self.limit.saturating_mul(2).saturating_add(1024) {
            tracing::debug!(target: "bcode_page_engine", file = %file.display(), "page storage exceeds its bound; starting empty");
            return BTreeMap::new();
        }
        std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn store(&self, base: &str, entries: &BTreeMap<String, String>) {
        let Some(file) = self.file(base) else {
            return;
        };
        let size: usize = entries
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum();
        if u64::try_from(size).unwrap_or(u64::MAX) > self.limit {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(entries) else {
            return;
        };
        let write = || -> std::io::Result<()> {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temporary = file.with_extension("json.tmp");
            std::fs::write(&temporary, bytes)?;
            std::fs::rename(&temporary, &file)
        };
        if let Err(error) = write() {
            tracing::debug!(target: "bcode_page_engine", file = %file.display(), %error, "cannot persist page storage");
        }
    }
}

/// The document base of a page: one origin per page, so `localStorage` stays per page.
#[must_use]
pub fn document_base(page: &PageRef) -> String {
    format!(
        "bmux-page://{}/",
        page.page_id.as_str().to_ascii_lowercase()
    )
}

/// The storage file of a page in `session` under the session's page store, when there is a
/// session and the page's policy persists storage.
#[must_use]
pub fn storage_file(session: Option<SessionId>, page: &PageRef) -> Option<PathBuf> {
    (page.policy.storage == StoragePolicy::Persisted).then_some(())?;
    let session = session?;
    Some(
        bcode_config::default_state_dir()
            .join("sessions")
            .join(session.to_string())
            .join("artifacts")
            .join("pages")
            .join("storage")
            .join(format!("{}.json", page.page_id)),
    )
}

/// Whether a page reacts to input beyond following links: it may run scripts, or it has form
/// controls or buttons.
#[must_use]
pub fn is_live(scripts: bool, page: &PageRef, rendering: Option<&PageRendering>) -> bool {
    let scripted = scripts
        && page.policy.js == bcode_page_models::ScriptPolicy::On
        && bmux_html::HtmlEngine::scripts_supported()
        && page.html.as_deref().is_some_and(has_script);
    scripted
        || rendering.is_some_and(|rendering| {
            rendering
                .snapshot
                .focusables
                .iter()
                .any(|focusable| focusable.role != bmux_html::models::FocusRole::Link)
        })
}

/// Whether HTML holds a script element or an inline event handler.
fn has_script(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("<script")
        || lower.match_indices(" on").any(|(index, _)| {
            let rest = &lower[index + 3..];
            let name: String = rest.chars().take_while(char::is_ascii_lowercase).collect();
            !name.is_empty() && rest[name.len()..].trim_start().starts_with('=')
        })
}

/// The key event, with its DOM key value, for a key press the page should see; `None` for
/// other keys.
#[must_use]
pub fn dom_key(stroke: KeyStroke) -> Option<InputEvent> {
    let modifiers = Modifiers {
        shift: stroke.modifiers.shift,
        ctrl: stroke.modifiers.ctrl,
        alt: stroke.modifiers.alt,
        meta: stroke.modifiers.meta || stroke.modifiers.super_key,
    };
    let key = match stroke.key {
        KeyCode::Char(ch) if stroke.modifiers.shift => ch.to_uppercase().collect(),
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Space => " ".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Backspace => "Backspace".to_owned(),
        KeyCode::Delete => "Delete".to_owned(),
        KeyCode::Escape => "Escape".to_owned(),
        KeyCode::Up => "ArrowUp".to_owned(),
        KeyCode::Down => "ArrowDown".to_owned(),
        KeyCode::Left => "ArrowLeft".to_owned(),
        KeyCode::Right => "ArrowRight".to_owned(),
        KeyCode::Home => "Home".to_owned(),
        KeyCode::End => "End".to_owned(),
        _ => return None,
    };
    Some(InputEvent::Key { key, modifiers })
}

/// One page a live job works on, named by the host's key `K`.
#[derive(Debug, Clone)]
pub struct LiveTarget<K> {
    /// The host's name for where the page shows.
    pub key: K,
    /// Identity of the rendering the host shows there; an outcome for another source is
    /// stale.
    pub source_key: String,
    /// The page.
    pub page: Arc<PageRef>,
    /// Width the page lays out at.
    pub width: u16,
    /// Events from the user's input, in order.
    pub events: Vec<InputEvent>,
    /// Whether to tick the document.
    pub tick: bool,
}

/// One live job: input and ticks for some pages.
pub struct LiveWork<K> {
    /// Host-unique job id.
    pub id: u64,
    worker: PageLayoutWorker,
    targets: Vec<LiveTarget<K>>,
    dark: bool,
    graphics: bool,
}

impl<K> std::fmt::Debug for LiveWork<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWork")
            .field("id", &self.id)
            .field("targets", &self.targets.len())
            .finish_non_exhaustive()
    }
}

/// What a live job did for one page.
#[derive(Debug, Clone)]
pub struct LiveOutcome<K> {
    /// The page worked on.
    pub target: LiveTarget<K>,
    /// A new rendering, when the document changed.
    pub rendering: Option<PageRendering>,
    /// Activations of the user's input.
    pub activations: Vec<Activation>,
    /// Activations scripts requested on their own (timers, loading).
    pub background: Vec<Activation>,
    /// The document's focused node after the input.
    pub focus: Option<bmux_html::models::NodeId>,
    /// Whether input was dispatched, so `focus` is current, changed or not (the host then
    /// mirrors it).
    pub focus_changed: bool,
    /// When the document next needs a tick.
    pub next_wake: Option<Instant>,
    /// A readable failure.
    pub error: Option<String>,
}

/// A finished live job.
#[derive(Debug, Clone)]
pub struct LiveCompletion<K> {
    /// The job id.
    pub id: u64,
    /// Per page.
    pub outcomes: Vec<LiveOutcome<K>>,
}

impl<K: Send + 'static> LiveWork<K> {
    /// A job for `targets`.
    #[must_use]
    pub const fn new(
        id: u64,
        worker: PageLayoutWorker,
        targets: Vec<LiveTarget<K>>,
        dark: bool,
        graphics: bool,
    ) -> Self {
        Self {
            id,
            worker,
            targets,
            dark,
            graphics,
        }
    }

    /// Run the job on a blocking task. The completion has no outcomes if that task fails.
    ///
    /// # Panics
    ///
    /// Panics when polled outside a Tokio runtime.
    pub async fn run(self) -> LiveCompletion<K> {
        let id = self.id;
        tokio::task::spawn_blocking(move || self.run_blocking())
            .await
            .unwrap_or_else(|_| LiveCompletion {
                id,
                outcomes: Vec::new(),
            })
    }

    /// Run the job on this thread (the document work itself runs on each document's worker).
    #[must_use]
    pub fn run_blocking(self) -> LiveCompletion<K> {
        let outcomes = self
            .targets
            .into_iter()
            .map(|target| {
                let started = Instant::now();
                let outcome = self.worker.live(target, self.dark, self.graphics);
                tracing::debug!(
                    target: "bcode_page_engine",
                    page = %outcome.target.page.page_id,
                    events = outcome.target.events.len(),
                    tick = outcome.target.tick,
                    relaid = outcome.rendering.is_some(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "live page work"
                );
                outcome
            })
            .collect();
        LiveCompletion {
            id: self.id,
            outcomes,
        }
    }
}

impl PageLayoutWorker {
    /// Deliver `target`'s events, tick it when asked, and lay it out again when it changed.
    #[must_use]
    pub fn live<K>(&self, target: LiveTarget<K>, dark: bool, graphics: bool) -> LiveOutcome<K> {
        let mut outcome = LiveOutcome {
            rendering: None,
            activations: Vec::new(),
            background: Vec::new(),
            focus: None,
            focus_changed: false,
            next_wake: None,
            error: None,
            target,
        };
        let page = self.prepared(&outcome.target.page, dark, graphics);
        let document = match self.document(&page) {
            Ok(document) => document,
            Err(error) => {
                outcome.error = Some(error);
                return outcome;
            }
        };
        let mut dirty = bmux_html::models::Dirty::CLEAN;
        for event in &outcome.target.events {
            match document.dispatch(event.clone()) {
                Ok(dispatched) => {
                    dirty = dirty.union(dispatched.dirty);
                    outcome.activations.extend(dispatched.activations);
                    outcome.focus = dispatched.focus;
                    outcome.focus_changed = true;
                }
                Err(error) => {
                    outcome.error = Some(error.to_string());
                    return outcome;
                }
            }
        }
        if outcome.target.tick {
            match document.tick(self.document_time(Instant::now())) {
                Ok(ticked) => dirty = dirty.union(ticked),
                Err(error) => outcome.error = Some(error.to_string()),
            }
        }
        outcome.background = document.take_activations().unwrap_or_default();
        // Console output already reached the log sink; drain the document's bounded copy.
        let _ = document.take_console();
        outcome.next_wake = document
            .next_wake()
            .ok()
            .flatten()
            .map(|wake| self.wall_time(wake));
        if !dirty.is_clean() {
            outcome.rendering = Some(self.render_document(
                &document,
                outcome.target.width,
                dark,
                graphics,
                &PageCancellation::default(),
            ));
        }
        outcome
    }
}

/// A message a page sends to its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageMessage {
    /// The page.
    pub page_id: String,
    /// Page title.
    pub title: String,
    /// The user-visible message text.
    pub text: String,
}

impl PageMessage {
    /// The message of a `bcode.send(payload)` call (`payload` is JSON).
    #[must_use]
    pub fn send(page: &PageRef, payload: &str) -> Self {
        Self::sent(page.page_id.as_str(), page.display_title(), payload)
    }

    /// The message of a `bcode.send(payload)` call from the browser view.
    #[must_use]
    pub fn browser(message: &bcode_page_models::PageBridgeMessage) -> Self {
        Self::sent(
            message.page_id.as_str(),
            message.title.as_deref().unwrap_or(message.page_id.as_str()),
            &message.payload,
        )
    }

    fn sent(page_id: &str, title: &str, payload: &str) -> Self {
        let value = serde_json::from_str::<serde_json::Value>(payload).ok();
        let body = match value {
            Some(serde_json::Value::String(text)) => text,
            Some(serde_json::Value::Null) | None => payload.to_owned(),
            Some(value) => {
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| payload.to_owned())
            }
        };
        Self::new(page_id, title, "sent", &body)
    }

    /// The message of a submitted form.
    #[must_use]
    pub fn submit(page: &PageRef, fields: &[(String, String)]) -> Self {
        let body = fields
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        Self::new(
            page.page_id.as_str(),
            page.display_title(),
            "form submitted",
            &body,
        )
    }

    fn new(page_id: &str, title: &str, what: &str, body: &str) -> Self {
        let mut body = body.trim().to_owned();
        if body.len() > MAX_MESSAGE_BYTES {
            let mut end = MAX_MESSAGE_BYTES;
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body.truncate(end);
            body.push_str("\n… (truncated)");
        }
        Self {
            page_id: page_id.to_owned(),
            title: title.to_owned(),
            text: format!("[page {page_id} {what}]\n{body}"),
        }
    }
}

/// What the host does with one activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationEffect {
    /// Follow a link through the page link policy.
    Follow(String),
    /// Deliver a message to the session.
    Deliver(PageMessage),
    /// Nothing.
    None,
}

/// The effect of an activation of `page`.
#[must_use]
pub fn activation_effect(page: &PageRef, activation: &Activation) -> ActivationEffect {
    match activation {
        // A new window is a link to follow: pages have no tabs of their own.
        Activation::Link { href, .. }
        | Activation::Navigate { href }
        | Activation::OpenWindow { href, .. } => ActivationEffect::Follow(href.clone()),
        Activation::Submit { fields, .. } => {
            ActivationEffect::Deliver(PageMessage::submit(page, fields))
        }
        Activation::HostMessage {
            bridge,
            method,
            payload,
        } if bridge == BRIDGE_GLOBAL && method == "send" => {
            ActivationEffect::Deliver(PageMessage::send(page, payload))
        }
        Activation::HostMessage { .. }
        | Activation::Toggled { .. }
        | Activation::PostMessage { .. }
        | Activation::CloseWindow { .. } => ActivationEffect::None,
    }
}

mod scheduler;
pub use scheduler::{LiveScheduler, LiveSlot, SlotLookup, earliest};

#[cfg(test)]
mod tests;
