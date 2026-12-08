//! Live pages: scripts, input forwarding, ticks and the `bcode` bridge.
//!
//! * **Engine hooks.** Every document gets the `bcode` bridge object (`window.bcode.send`),
//!   console output goes to the debug log (never the terminal), and `localStorage` of pages
//!   whose policy persists storage is kept under the session's page store
//!   (`pages/storage/<page-id>.json`, bounded by the page storage limit).
//! * **Live work.** Input for a focused page and ticks of visible scripted pages run as one
//!   bounded job at a time outside drawing ([`LiveWork::run`]): the job dispatches the queued
//!   events, ticks the documents, drains their activations and lays out the documents that
//!   changed. The host accepts the new renderings for the same visual slots.
//! * **Scheduling.** After a job the host keeps the earliest `next_wake` of the visible pages
//!   (never sooner than [`MIN_TICK_INTERVAL`]); offscreen pages are not ticked.
//! * **Activations.** Only activations caused by the user's own input act: links and script
//!   navigation follow the page link policy, form submissions and `bcode.send` calls become a
//!   user message to the session through the normal submission path. Activations scripts
//!   request on their own (timers, loading) are reported and dropped.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_page_models::{PageRef, StoragePolicy};
use bcode_session_models::SessionId;
use bcode_tui_transcript::layout::producers::page::PageRendering;
use bcode_tui_transcript::units::UnitKey;
use bmux_html::models::{Activation, ConsoleLevel, ConsoleMessage, InputEvent, Modifiers};
use bmux_keyboard::{KeyCode, KeyStroke};

use super::PageLayoutWorker;

/// Global name of the page bridge object.
pub const BRIDGE_GLOBAL: &str = "bcode";
/// Methods of the page bridge object.
pub const BRIDGE_METHODS: [&str; 1] = ["send"];
/// Soonest a scripted page is ticked again after a tick (about 30 frames per second).
pub const MIN_TICK_INTERVAL: Duration = Duration::from_millis(33);
/// Most input events queued for pages before older ones are dropped.
pub const MAX_QUEUED_EVENTS: usize = 256;
/// Most bytes of one bridge message delivered to the session.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// Most bridge messages one page delivers per job.
pub const MAX_MESSAGES_PER_JOB: usize = 4;

/// How pages run in this terminal, from `[page]` configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEngineConfig {
    /// Whether page scripts may run (`[page] js`).
    pub scripts: bool,
    /// Resource bounds (`[page.limits]`).
    pub limits: bmux_html::models::ResourceLimits,
}

impl Default for PageEngineConfig {
    fn default() -> Self {
        Self {
            scripts: true,
            limits: bmux_html::models::ResourceLimits::default(),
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
        }
    }
}

/// Console output of pages: the debug log, never the terminal.
pub struct LogConsole;

impl bmux_html::ConsoleSink for LogConsole {
    fn message(&self, base: &str, message: &ConsoleMessage) {
        let text = message.text.lines().next().unwrap_or_default();
        match message.level {
            ConsoleLevel::Error | ConsoleLevel::Warn => {
                tracing::debug!(target: "bcode_tui::page", %base, level = ?message.level, "{text}");
            }
            ConsoleLevel::Info | ConsoleLevel::Debug => {
                tracing::trace!(target: "bcode_tui::page", %base, level = ?message.level, "{text}");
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
            tracing::debug!(target: "bcode_tui::page", file = %file.display(), "page storage exceeds its bound; starting empty");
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
            tracing::debug!(target: "bcode_tui::page", file = %file.display(), %error, "cannot persist page storage");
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

/// The storage file of a page in `session` under the session's page store, when its policy
/// persists storage.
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

/// The DOM key value of a key press the page should see.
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

/// One page a live job works on.
#[derive(Debug, Clone)]
pub struct LiveTarget {
    /// Unit owning the page block.
    pub unit: UnitKey,
    /// Page block contribution.
    pub contribution_id: String,
    /// Source key of the block's visual slot.
    pub source_key: String,
    /// The page.
    pub page: Arc<PageRef>,
    /// Width the block lays out at.
    pub width: u16,
    /// Events from the user's input, in order.
    pub events: Vec<InputEvent>,
    /// Whether to tick the document.
    pub tick: bool,
}

/// One live job: input and ticks for some pages.
pub struct LiveWork {
    /// Host-unique job id.
    pub id: u64,
    worker: PageLayoutWorker,
    targets: Vec<LiveTarget>,
    dark: bool,
    graphics: bool,
}

impl std::fmt::Debug for LiveWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWork")
            .field("id", &self.id)
            .field("targets", &self.targets.len())
            .finish_non_exhaustive()
    }
}

/// What a live job did for one page.
#[derive(Debug, Clone)]
pub struct LiveOutcome {
    /// The page worked on.
    pub target: LiveTarget,
    /// A new rendering, when the document changed.
    pub rendering: Option<PageRendering>,
    /// Activations of the user's input.
    pub activations: Vec<Activation>,
    /// Activations scripts requested on their own (timers, loading).
    pub background: Vec<Activation>,
    /// The document's focused node after the input.
    pub focus: Option<bmux_html::models::NodeId>,
    /// Whether input changed the focus (the host then mirrors it).
    pub focus_changed: bool,
    /// When the document next needs a tick.
    pub next_wake: Option<Instant>,
    /// A readable failure.
    pub error: Option<String>,
}

/// A finished live job.
#[derive(Debug, Clone)]
pub struct LiveCompletion {
    /// The job id.
    pub id: u64,
    /// Per page.
    pub outcomes: Vec<LiveOutcome>,
}

impl LiveWork {
    /// A job for `targets`.
    #[must_use]
    pub const fn new(
        id: u64,
        worker: PageLayoutWorker,
        targets: Vec<LiveTarget>,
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

    /// Run the job on a blocking task.
    pub async fn run(self) -> LiveCompletion {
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
    pub fn run_blocking(self) -> LiveCompletion {
        let outcomes = self
            .targets
            .into_iter()
            .map(|target| {
                let started = Instant::now();
                let outcome = self.worker.live(target, self.dark, self.graphics);
                tracing::debug!(
                    target: "bcode_tui::page",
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
    pub fn live(&self, target: LiveTarget, dark: bool, graphics: bool) -> LiveOutcome {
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
        let document = match self.document(&outcome.target.page) {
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
                &super::PageCancellation::default(),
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
        Activation::Link { href, .. } | Activation::Navigate { href } => {
            ActivationEffect::Follow(href.clone())
        }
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
        Activation::HostMessage { .. } | Activation::Toggled { .. } => ActivationEffect::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripted_pages_are_recognized() {
        assert!(has_script("<p>x</p><script>1</script>"));
        assert!(has_script("<button onclick=\"go()\">x</button>"));
        assert!(has_script("<button onClick = 'go()'>x</button>"));
        assert!(!has_script("<p>only online content</p>"));
        assert!(!has_script("<p>on=foo</p>"));
    }

    #[test]
    fn keys_map_to_dom_key_values() {
        let key = |text: &str| dom_key(bmux_keyboard::parse_key_stroke(text).expect("key"));
        assert!(matches!(key("a"), Some(InputEvent::Key { key, .. }) if key == "a"));
        assert!(matches!(key("shift+a"), Some(InputEvent::Key { key, .. }) if key == "A"));
        assert!(matches!(key("enter"), Some(InputEvent::Key { key, .. }) if key == "Enter"));
        assert!(matches!(key("left"), Some(InputEvent::Key { key, .. }) if key == "ArrowLeft"));
        assert!(key("f5").is_none());
    }

    fn page() -> PageRef {
        bcode_page::fence_page_ref(
            &bcode_page::fence::page_fences("```page id=ask\n<p>x</p>\n```\n")[0],
            &bcode_page_models::PagePolicy::default(),
        )
    }

    #[test]
    fn bridge_messages_and_forms_become_labelled_session_messages() {
        let page = page();
        let send = activation_effect(
            &page,
            &Activation::HostMessage {
                bridge: "bcode".to_owned(),
                method: "send".to_owned(),
                payload: "\"ship it\"".to_owned(),
            },
        );
        assert_eq!(
            send,
            ActivationEffect::Deliver(PageMessage {
                page_id: "ask".to_owned(),
                title: "ask".to_owned(),
                text: "[page ask sent]\nship it".to_owned(),
            })
        );
        let ActivationEffect::Deliver(form) = activation_effect(
            &page,
            &Activation::Submit {
                form: bmux_html::models::NodeId(1),
                action: None,
                method: "get".to_owned(),
                fields: vec![("choice".to_owned(), "b".to_owned())],
            },
        ) else {
            panic!("a form delivers");
        };
        assert_eq!(form.text, "[page ask form submitted]\nchoice: b");
        // Other bridges are inert; oversized payloads are bounded.
        assert_eq!(
            activation_effect(
                &page,
                &Activation::HostMessage {
                    bridge: "other".to_owned(),
                    method: "send".to_owned(),
                    payload: "1".to_owned(),
                }
            ),
            ActivationEffect::None
        );
        let big = PageMessage::send(
            &page,
            &serde_json::to_string(&"x".repeat(MAX_MESSAGE_BYTES * 2)).unwrap(),
        );
        assert!(big.text.len() < MAX_MESSAGE_BYTES + 64);
        assert!(big.text.ends_with("(truncated)"));
    }

    #[test]
    fn storage_persists_only_registered_documents_within_its_bound() {
        use bmux_html::StorageHook as _;
        let dir = tempfile::tempdir().expect("dir");
        let storage = PageStorage::new(64);
        let entries = BTreeMap::from([("k".to_owned(), "v".to_owned())]);
        storage.store("bmux-page://a/", &entries);
        assert!(storage.load("bmux-page://a/").is_empty(), "not registered");
        let file = dir.path().join("pages/storage/a.json");
        storage.register("bmux-page://a/", file);
        storage.store("bmux-page://a/", &entries);
        assert_eq!(storage.load("bmux-page://a/"), entries);
        let big = BTreeMap::from([("k".to_owned(), "v".repeat(100))]);
        storage.store("bmux-page://a/", &big);
        assert_eq!(
            storage.load("bmux-page://a/"),
            entries,
            "over the bound: kept"
        );
    }
}

// ---- host state ----------------------------------------------------------------------------

/// Host state of live pages.
#[derive(Debug, Default)]
pub struct LiveState {
    /// User input not yet handed to a job, per page block.
    queue: Vec<(UnitKey, String, InputEvent)>,
    /// The running job.
    in_flight: Option<u64>,
    next_id: u64,
    /// Started jobs not yet handed to the runtime.
    work: Vec<LiveWork>,
    /// Earliest time a visible scripted page needs a tick.
    wake: Option<Instant>,
    /// Visible scripted pages need a tick now (their wake passed, or they became visible).
    tick_due: bool,
    /// Scripted pages visible at the last schedule.
    visible: std::collections::BTreeSet<String>,
    /// Whether a rendering's page runs scripts, by render key (bounded).
    scripted: BTreeMap<String, bool>,
    /// Messages pages sent to the session, not yet delivered.
    messages: Vec<PageMessage>,
}

/// Most remembered script classifications.
const MAX_SCRIPTED_KEYS: usize = 64;

impl super::super::TranscriptV2Host {
    fn page_worker(&self) -> Option<PageLayoutWorker> {
        self.visuals.page_worker().cloned()
    }

    /// Whether `page` runs scripts here (cached per rendering).
    fn page_scripted(&mut self, page: &PageRef) -> bool {
        let Some(scripts) = self.page_worker().map(|worker| worker.config().scripts) else {
            return false;
        };
        let key = page.render_key();
        if let Some(scripted) = self.pages.live.scripted.get(&key) {
            return *scripted;
        }
        let scripted = is_live(scripts, page, None);
        if self.pages.live.scripted.len() >= MAX_SCRIPTED_KEYS {
            self.pages.live.scripted.clear();
        }
        self.pages.live.scripted.insert(key, scripted);
        scripted
    }

    /// Whether the page block reacts to input beyond links.
    pub(super) fn page_is_live(&mut self, unit: &UnitKey, contribution_id: &str) -> bool {
        let Some((page, rendering)) = self.page_parts(unit, contribution_id) else {
            return false;
        };
        self.page_scripted(&page) || is_live(false, &page, rendering.as_ref())
    }

    /// The page, width and slot source key of a page block's current visual slot.
    fn live_slot(
        &self,
        unit: &UnitKey,
        contribution_id: &str,
    ) -> Option<(Arc<PageRef>, u16, String)> {
        let layout = self.engine.layouts().current(unit)?;
        layout
            .geometry
            .visual_slots
            .iter()
            .find_map(|slot| match &slot.request {
                bcode_tui_transcript::layout::producers::markdown::VisualSlotRequest::Page {
                    page,
                    width,
                } if slot.contribution_id == contribution_id => {
                    Some((Arc::clone(page), *width, slot.request.source_key()))
                }
                _ => None,
            })
    }

    /// The viewport cell of a page block's top-left corner in the last prepared frame (it
    /// may lie above the viewport when the block is scrolled partly out of view).
    pub(super) fn page_origin(&self, unit: &UnitKey, contribution_id: &str) -> Option<(i64, i64)> {
        let frame = self.last_frame.as_ref()?;
        let visible = frame
            .viewport
            .as_ref()?
            .units
            .iter()
            .find(|visible| &visible.key == unit)?;
        let layout = self.engine.layouts().current(unit)?;
        let block = bcode_tui_transcript::layout::producers::page::block_action(contribution_id);
        layout.geometry.hit_regions.iter().find_map(|region| {
            matches!(&region.action, bcode_tui_transcript::layout::geometry::ItemAction::Activate(key) if *key == block)
                .then(|| {
                    (
                        i64::try_from(region.rect.x).unwrap_or(i64::MAX),
                        visible
                            .top
                            .saturating_add(i64::try_from(region.rect.y).unwrap_or(i64::MAX)),
                    )
                })
        })
    }

    /// Queue user input for a page block and start a job when none runs.
    pub(super) fn queue_page_input(
        &mut self,
        unit: &UnitKey,
        contribution_id: &str,
        event: InputEvent,
    ) {
        let queue = &mut self.pages.live.queue;
        if queue.len() >= MAX_QUEUED_EVENTS {
            queue.remove(0);
        }
        queue.push((unit.clone(), contribution_id.to_owned(), event));
        self.start_page_live();
    }

    /// Scripted page blocks visible in the last prepared frame.
    fn visible_scripted_pages(&mut self) -> Vec<(UnitKey, String)> {
        let Some(frame) = self.last_frame.as_ref() else {
            return Vec::new();
        };
        let Some(viewport) = frame.viewport.as_ref() else {
            return Vec::new();
        };
        let height = i64::try_from(frame.geometry.height).unwrap_or(i64::MAX);
        let layouts = self.engine.layouts();
        let mut found = Vec::new();
        for unit in &viewport.units {
            let Some(layout) = layouts
                .current(&unit.key)
                .filter(|layout| Some(&layout.key) == unit.layout.as_ref())
            else {
                continue;
            };
            for slot in &layout.geometry.visual_slots {
                let bcode_tui_transcript::layout::producers::markdown::VisualSlotRequest::Page {
                    page,
                    ..
                } = &slot.request
                else {
                    continue;
                };
                let start = unit
                    .top
                    .saturating_add(i64::try_from(slot.rect.y).unwrap_or(i64::MAX));
                let end = start.saturating_add(i64::try_from(slot.rect.height).unwrap_or(i64::MAX));
                if end <= 0 || start >= height {
                    continue;
                }
                found.push((
                    unit.key.clone(),
                    slot.contribution_id.clone(),
                    Arc::clone(page),
                ));
            }
        }
        found
            .into_iter()
            .filter(|(_, _, page)| self.page_scripted(page))
            .map(|(unit, contribution_id, _)| (unit, contribution_id))
            .collect()
    }

    /// Reconcile live pages with the last prepared frame: pages that became visible get a
    /// tick, and nothing ticks while no scripted page is visible.
    pub(in crate::transcript_v2_host) fn reconcile_live_pages(&mut self) {
        if let Some(worker) = self.page_worker() {
            worker.set_session(self.session);
        }
        let visible: std::collections::BTreeSet<String> = self
            .visible_scripted_pages()
            .into_iter()
            .map(|(_, contribution_id)| contribution_id)
            .collect();
        if visible
            .iter()
            .any(|id| !self.pages.live.visible.contains(id))
        {
            self.pages.live.tick_due = true;
        }
        if visible.is_empty() {
            // Offscreen pages are suspended.
            self.pages.live.wake = None;
            self.pages.live.tick_due = false;
        }
        self.pages.live.visible = visible;
        self.start_page_live();
    }

    /// Start a job for queued input and due ticks when none runs.
    fn start_page_live(&mut self) {
        if self.pages.live.in_flight.is_some() {
            return;
        }
        let Some(worker) = self.page_worker() else {
            self.pages.live.queue.clear();
            return;
        };
        let mut targets: Vec<LiveTarget> = Vec::new();
        let queued = std::mem::take(&mut self.pages.live.queue);
        let mut waiting = Vec::new();
        for (unit, contribution_id, event) in queued {
            if waiting.iter().any(|(waiting_unit, waiting_id, _)| {
                *waiting_unit == unit && *waiting_id == contribution_id
            }) {
                // Keep a page's input in order behind input still waiting for its layout.
                waiting.push((unit, contribution_id, event));
                continue;
            }
            if let Some(target) = targets
                .iter_mut()
                .find(|target| target.unit == unit && target.contribution_id == contribution_id)
            {
                target.events.push(event);
                continue;
            }
            let Some((page, width, source_key)) = self.live_slot(&unit, &contribution_id) else {
                // The page's layout is being replaced: the input waits for the next schedule.
                if self.engine.units().contains(&unit) {
                    waiting.push((unit, contribution_id, event));
                }
                continue;
            };
            targets.push(LiveTarget {
                unit,
                contribution_id,
                source_key,
                page,
                width,
                events: vec![event],
                tick: false,
            });
        }
        self.pages.live.queue = waiting;
        // Input goes first: ticks wait for a job without input, so typing never waits behind
        // the frames of other pages.
        if targets.is_empty() && std::mem::take(&mut self.pages.live.tick_due) {
            for (unit, contribution_id) in self.visible_scripted_pages() {
                if let Some(target) = targets
                    .iter_mut()
                    .find(|target| target.contribution_id == contribution_id)
                {
                    target.tick = true;
                    continue;
                }
                let Some((page, width, source_key)) = self.live_slot(&unit, &contribution_id)
                else {
                    continue;
                };
                targets.push(LiveTarget {
                    unit,
                    contribution_id,
                    source_key,
                    page,
                    width,
                    events: Vec::new(),
                    tick: true,
                });
            }
        }
        if targets.is_empty() {
            return;
        }
        let policy = self.visuals.policy();
        self.pages.live.next_id += 1;
        let id = self.pages.live.next_id;
        self.pages.live.in_flight = Some(id);
        self.pages.live.work.push(LiveWork::new(
            id,
            worker,
            targets,
            policy.dark,
            policy.terminal_images,
        ));
    }

    /// Started live jobs not yet handed to the runtime (at most one runs at a time).
    pub fn drain_page_live_work(&mut self) -> Vec<LiveWork> {
        std::mem::take(&mut self.pages.live.work)
    }

    /// When visible scripted pages next need a tick, unless a job is running (its completion
    /// schedules the next one).
    #[must_use]
    pub const fn page_tick_deadline(&self) -> Option<Instant> {
        if self.pages.live.in_flight.is_some() {
            return None;
        }
        self.pages.live.wake
    }

    /// The tick deadline passed: tick the visible scripted pages.
    pub fn page_tick(&mut self) {
        self.pages.live.wake = None;
        self.pages.live.tick_due = true;
        self.start_page_live();
    }

    /// Messages pages sent to the session since the last call, in order.
    pub fn take_page_messages(&mut self) -> Vec<PageMessage> {
        std::mem::take(&mut self.pages.live.messages)
    }

    /// Install a finished live job: accept new renderings of current slots, act on the
    /// user's activations, report activations scripts requested on their own, and schedule
    /// the next tick. Returns whether the transcript changed.
    pub fn complete_page_live(&mut self, completion: LiveCompletion, at: Instant) -> bool {
        if self.pages.live.in_flight != Some(completion.id) {
            return false;
        }
        self.pages.live.in_flight = None;
        let ticked = completion
            .outcomes
            .iter()
            .any(|outcome| outcome.target.tick);
        let mut wake: Option<Instant> = None;
        let mut changed = false;
        for outcome in completion.outcomes {
            let LiveOutcome {
                target,
                rendering,
                activations,
                background,
                focus,
                focus_changed,
                next_wake,
                error,
            } = outcome;
            if let Some(error) = error {
                tracing::debug!(target: "bcode_tui::page", page = %target.page.page_id, %error, "live page work failed");
            }
            let current = self
                .live_slot(&target.unit, &target.contribution_id)
                .is_some_and(|(_, _, source_key)| source_key == target.source_key);
            if !current {
                continue;
            }
            if self.pages.live.visible.contains(&target.contribution_id) {
                wake = match (wake, next_wake) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            if let Some(rendering) = rendering {
                changed |= self.visuals.accept_live_page(
                    &target.unit,
                    &target.contribution_id,
                    &target.source_key,
                    rendering,
                );
            }
            if focus_changed {
                self.mirror_page_focus(&target.unit, &target.contribution_id, focus);
            }
            let mut delivered = 0;
            for activation in &activations {
                match activation_effect(&target.page, activation) {
                    ActivationEffect::Follow(href) => self.follow_link(&href),
                    ActivationEffect::Deliver(message) if delivered < MAX_MESSAGES_PER_JOB => {
                        delivered += 1;
                        self.page_notice(format!(
                            "Page {} sent a message to the session",
                            message.title
                        ));
                        self.pages.live.messages.push(message);
                    }
                    ActivationEffect::Deliver(_) | ActivationEffect::None => {}
                }
            }
            if background.iter().any(|activation| {
                activation_effect(&target.page, activation) != ActivationEffect::None
            }) {
                self.page_notice(format!(
                    "Page {} asked to send or navigate without your input; ignored",
                    target.page.display_title()
                ));
            }
        }
        let floor = at + MIN_TICK_INTERVAL;
        let wake = wake.map(|wake| wake.max(floor));
        self.pages.live.wake = if ticked {
            wake
        } else {
            match (self.pages.live.wake, wake) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        };
        if self.pages.live.visible.is_empty() {
            self.pages.live.wake = None;
        }
        self.start_page_live();
        changed |= self.flush_render_config(at);
        changed
    }
}
