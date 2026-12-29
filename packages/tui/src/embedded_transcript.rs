//! The chat's transcript for a session of another computer, lent to plugins
//! ([`bcode_plugin_sdk::tui::transcript`]).
//!
//! It is the same [`TranscriptV2Host`] that the chat screen has, driven by whoever shows it
//! instead of the root program. Theme, keys, configuration and plugin visuals come from a chat
//! application without a session, prepared the way the chat screen prepares its own. So a session
//! looks and behaves here as the user has set up sessions to look and behave.
//!
//! The content is not trusted ([`TranscriptV2Host::foreign`]). Beyond that, images are not loaded
//! and pages get no reader of libraries.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use bcode_client::ClientError;
use bcode_ipc::Event as BcodeEvent;
use bcode_plugin_sdk::tui::transcript::{
    ForeignTranscript, TranscriptLender, TranscriptRequest, TranscriptUpdate,
};
use bcode_tui_transcript::navigation::{InputSource, NavIntent};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::selection::SelectionScene;
use tokio::task::AbortHandle;

use crate::app::BmuxApp;
use crate::chat_loop::TuiRuntimeSettings;
use crate::effects::{TuiEffect, TuiEffectResult};
use crate::history_flow::SessionStreamUpdate;
use crate::keymap::{BmuxAction, BmuxScope};
use crate::render::TuiTheme;
use crate::runtime::PresentationCacheScope;
use crate::transcript_v2_host::TranscriptV2Host;
use crate::transcript_v2_host::input::{PointerInput, TranscriptInputOutcome};
use crate::transcript_v2_host::pages::live::{LiveCompletion, PageEngineConfig};
use crate::transcript_v2_host::paint::TranscriptPaintStyle;
use crate::transcript_v2_host::visuals::{VisualCompletion, VisualPolicy, VisualWorkers};

/// Lend transcripts to the plugins of this process, which are `plugins` where they draw visuals.
pub fn install(plugins: Vec<bcode_plugin::StaticBundledPlugin>) {
    bcode_plugin_sdk::tui::transcript::install(Arc::new(Lender { plugins }));
}

struct Lender {
    plugins: Vec<bcode_plugin::StaticBundledPlugin>,
}

impl TranscriptLender for Lender {
    fn open(&self, request: TranscriptRequest) -> Box<dyn ForeignTranscript> {
        let plugins = self.plugins.clone();
        Box::new(EmbeddedTranscript::new(request, move || {
            crate::runtime::sessionless_chat(&plugins)
        }))
    }
}

/// What the transcript is presented with.
pub struct Presentation {
    /// A chat without a session.
    pub app: BmuxApp,
    /// Its keys and how it takes the pointer.
    pub settings: TuiRuntimeSettings,
}

/// What a task brought.
enum Done {
    Presentation(Box<Presentation>),
    History(Box<TuiEffectResult>),
    Visual(Box<VisualCompletion>),
    Page(Box<LiveCompletion>),
    /// Loaded plugins rendered tool cards.
    Cards,
}

struct EmbeddedTranscript {
    request: TranscriptRequest,
    host: TranscriptV2Host,
    /// Nothing until it is loaded.
    presentation: Option<Box<Presentation>>,
    done: (mpsc::Sender<Done>, mpsc::Receiver<Done>),
    /// Work under way by what it is about, where newer work ends older.
    tasks: BTreeMap<String, AbortHandle>,
    /// What could be selected in the last frame.
    scene: SelectionScene,
    /// Whether what happens arrives now.
    is_followed: bool,
    /// The last step of what moves, and when the next is due.
    step: usize,
    next_step: Option<Instant>,
    /// How many answers for tool cards were taken up, while newer ones are waited for.
    cards: Option<u64>,
    clear_selection_at: Option<Instant>,
    notice: Option<String>,
    clipboard: fn(&str) -> Result<(), String>,
    /// Keeps the loaded plugins for the transcript that is opened after this one.
    _presentations: PresentationCacheScope,
}

impl EmbeddedTranscript {
    fn new(
        request: TranscriptRequest,
        load: impl FnOnce() -> Presentation + Send + 'static,
    ) -> Self {
        let mut transcript = Self {
            request,
            host: TranscriptV2Host::foreign(),
            presentation: None,
            done: mpsc::channel(),
            tasks: BTreeMap::new(),
            scene: SelectionScene::new(),
            is_followed: true,
            step: 0,
            next_step: None,
            cards: None,
            clear_selection_at: None,
            notice: None,
            clipboard: |text| {
                crate::markdown_activation::copy_text(text).map_err(|error| error.to_string())
            },
            _presentations: PresentationCacheScope::enter(),
        };
        transcript.run("presentation", async move {
            let loaded = tokio::task::spawn_blocking(load).await.ok()?;
            Some(Done::Presentation(Box::new(loaded)))
        });
        transcript
    }

    /// Do this beside the frames, in place of what is under way of the same name.
    fn run(
        &mut self,
        name: impl Into<String>,
        work: impl Future<Output = Option<Done>> + Send + 'static,
    ) {
        let (done, wake) = (self.done.0.clone(), Arc::clone(&self.request.wake));
        let task = self.request.runtime.spawn(async move {
            if let Some(result) = work.await
                && done.send(result).is_ok()
            {
                wake();
            }
        });
        if let Some(before) = self.tasks.insert(name.into(), task.abort_handle()) {
            before.abort();
        }
    }

    fn take_in(&mut self, done: Done, now: Instant) {
        match done {
            Done::Presentation(presentation) => self.presentation = Some(presentation),
            Done::History(result) => {
                self.host.apply_effect_result(*result, now);
            }
            Done::Visual(completion) => {
                self.host.complete_markdown_visual(*completion, now);
            }
            Done::Page(completion) => {
                self.host.complete_page_live(*completion, now);
            }
            // The transcript asks for them with every change.
            Done::Cards => {}
        }
    }

    /// Whether something in the session runs, which is drawn as moving.
    fn is_active(&self) -> bool {
        if !self.is_followed {
            return false;
        }
        let view = self.host.engine().session_view().snapshot();
        view.runtime.active_turn_id.is_some() || !view.active_invocations.is_empty()
    }

    /// End of every change: bring what is presented up to date, and start the work that this asks
    /// for. The chat's root program does the same for its transcript.
    fn settle(&mut self, now: Instant) {
        let Some(presentation) = &mut self.presentation else {
            return;
        };
        let answers = presentation
            .app
            .plugin_presentation()
            .and_then(crate::plugin_tui::PluginTuiPresentation::visual_answers);
        let cards = answers.as_ref().map(|answers| *answers.borrow());
        let (app, host) = (&mut presentation.app, &mut self.host);
        host.sync_session(Some(self.request.session_id), now);
        host.sync_streaming_policy(app.streaming_presentation_policy(), now);
        let _ = host.sync_render_inputs(app, now);
        host.set_markdown_activate_label(&app.shortcut_hint("chat", "tui.markdown.activate"));
        let told = [
            host.take_notice().map(|notice| notice.text(app)),
            host.take_markdown_notice().map(|notice| notice.text(app)),
            host.take_page_notice(),
        ];
        if let Some(told) = told.into_iter().flatten().next_back() {
            self.notice = Some(told);
        }
        let engine = PageEngineConfig::of(app.page_config());
        host.set_visual_workers(|| VisualWorkers {
            images: None,
            pages: crate::transcript_v2_host::pages::builtin_worker()
                .map(|worker| worker.with_config(engine)),
        });
        let policy = VisualPolicy {
            terminal_images: false,
            network_images: false,
            dark: true,
            page_interval_ms: app.streaming_presentation_policy().page_interval_ms,
        };
        let _ = host.schedule_markdown_visuals(policy, now);
        let interval = app.motion_policy().activity_frame_interval();
        let history = host.drain_effects();
        let visuals = host.drain_visual_work();
        let pages = host.drain_page_live_work();
        self.next_step = self
            .is_active()
            .then(|| self.next_step.unwrap_or(now + interval));
        if let Some(mut answers) = answers
            && self.cards != cards
        {
            self.cards = cards;
            self.run("cards", async move {
                answers.wait_for(|count| Some(*count) != cards).await.ok()?;
                Some(Done::Cards)
            });
        }
        for effect in history {
            let TuiEffect::LoadTranscriptV2History { load } = effect else {
                continue;
            };
            let source = Arc::clone(&self.request.source);
            self.run(format!("history.{:?}", load.lane()), async move {
                let read = |query| {
                    let page = source.history(query);
                    async move { page.await.map_err(ClientError::Protocol) }
                };
                let result = crate::transcript_v2_host::effects::load_history(load, read).await;
                let result = TuiEffectResult::TranscriptV2HistoryLoaded { load, result };
                Some(Done::History(Box::new(result)))
            });
        }
        for work in visuals {
            self.run(format!("visual.{}", work.lane().name()), async move {
                Some(Done::Visual(Box::new(work.run().await)))
            });
        }
        for work in pages {
            self.run("page", async move {
                Some(Done::Page(Box::new(work.run().await)))
            });
        }
    }

    fn copy(&mut self, text: &str) -> bool {
        let copied = (self.clipboard)(text);
        self.notice = Some(match &copied {
            Ok(()) => "Copied".to_owned(),
            Err(error) => format!("Could not copy: {error}"),
        });
        copied.is_ok()
    }

    fn copy_selection(&mut self, now: Instant) {
        let text = self.host.selected_text().filter(|text| !text.is_empty());
        let Some(text) = text else {
            return;
        };
        if self.copy(&text)
            && let Some(presentation) = &self.presentation
            && presentation.settings.selection().clear_after_copy
        {
            let delay = presentation.settings.selection().clear_delay_ms;
            self.clear_selection_at = Some(now + Duration::from_millis(delay));
        }
    }

    // `app` is only borrowed; the lint takes it for a value that is dropped late.
    #[allow(clippy::significant_drop_tightening)]
    fn paint_at(&mut self, region: Rect, cx: &mut PaintCx<'_, '_>, now: Instant) {
        let Some(presentation) = &self.presentation else {
            let line = Line::from_spans(vec![Span::raw("Reading the conversation…")]);
            cx.write_line(LocalRect::terminal(region), &line);
            return;
        };
        let app = &presentation.app;
        let theme = TuiTheme::for_app(app);
        let jump_key = crate::transcript_v2_host::focus::jump_to_latest_label(
            presentation.settings.keymap().registry(),
        );
        let style = TranscriptPaintStyle {
            background: app.presented_theme().canvas,
            text: theme.text,
            muted: theme.muted,
            info: theme.info,
            accent: theme.focused,
            focus: theme.selection,
            selection: theme.selection,
            jump_key: &jump_key,
            glow_window: app.motion_policy().latest_bar_window(),
        };
        self.host.sync_geometry(region, now);
        self.host.paint(region, cx, &style, now);
        if self.host.inspector_open() {
            let components = app.presented_theme().component_theme();
            self.host.paint_inspector(cx, &theme, &components);
        }
        // Another transcript may be drawn beside this one, with the same names in its scene.
        self.scene = SelectionScene::new().merge_regions(cx.selection(), &[region]);
        self.host.commit();
        // Work for what is visible now begins with the frame that shows it.
        self.settle(now);
    }
}

impl Drop for EmbeddedTranscript {
    fn drop(&mut self) {
        for task in self.tasks.values() {
            task.abort();
        }
    }
}

impl ForeignTranscript for EmbeddedTranscript {
    fn set_followed(&mut self, followed: bool) {
        self.is_followed = followed;
        if !followed {
            self.next_step = None;
        }
    }

    fn update(&mut self, updates: Vec<TranscriptUpdate>, now: Instant) {
        if self.presentation.is_none() {
            // The newest events are read once there is something to draw them with.
            return;
        }
        for update in updates {
            let event = match update {
                TranscriptUpdate::Recorded(event) => BcodeEvent::Session(*event),
                TranscriptUpdate::Live(event) => BcodeEvent::SessionLive(*event),
                TranscriptUpdate::Gap => {
                    self.host.resynchronize(now);
                    continue;
                }
            };
            let update = SessionStreamUpdate::Event(Box::new(event));
            self.host.ingest_stream_update(&update, false, now);
        }
        self.settle(now);
    }

    fn poll(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while let Ok(done) = self.done.1.try_recv() {
            self.take_in(done, now);
            changed = true;
        }
        if self.next_deadline().is_some_and(|at| at <= now) {
            changed = true;
            self.host.advance(now);
            self.host.advance_presentation(now);
            if self.host.page_tick_deadline().is_some_and(|at| at <= now) {
                self.host.page_tick();
            }
            if self.clear_selection_at.is_some_and(|at| at <= now) {
                self.clear_selection_at = None;
                self.host.clear_selection();
            }
            if self.next_step.is_some_and(|at| at <= now) {
                self.next_step = None;
                self.step = self.step.wrapping_add(1);
                if let Some(presentation) = &self.presentation {
                    let step = presentation.app.motion_policy().spinner_step(self.step);
                    self.host.sync_activity(step);
                }
            }
        }
        if changed {
            self.settle(now);
        }
        self.host.is_invalidated()
    }

    fn next_deadline(&self) -> Option<Instant> {
        [
            self.host.next_deadline(),
            self.host.presentation_deadline(),
            self.host.page_tick_deadline(),
            self.clear_selection_at,
            self.next_step,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn paint(&mut self, cx: &mut PaintCx<'_, '_>, now: Instant) {
        // The transcript keeps terminal coordinates, as its selection and its hits do.
        let (region, area) = (cx.clip(), cx.area());
        if region.is_empty() {
            return;
        }
        let left = area.x - i32::from(region.x);
        let top = area.y - i64::from(region.y);
        cx.with_child(left, top, LocalRect::terminal(region), |cx| {
            self.paint_at(region, cx, now);
        });
    }

    fn event(&mut self, event: &Event, now: Instant) -> EventOutcome {
        let Some(presentation) = &self.presentation else {
            return EventOutcome::Ignored;
        };
        let settings = &presentation.settings;
        let keymap = settings.keymap();
        let outcome = match event {
            Event::Key(stroke) => {
                let selected = self.host.engine().selection().is_some();
                match keymap.action_for_key(BmuxScope::Chat, *stroke) {
                    Some(BmuxAction::TranscriptCopySelection) if selected => {
                        self.copy_selection(now);
                        return EventOutcome::Redraw;
                    }
                    Some(BmuxAction::TranscriptClearSelection) if selected => {
                        self.host.clear_selection();
                        return EventOutcome::Redraw;
                    }
                    _ => {}
                }
                self.host.release_focus_for_event(keymap, event);
                match self.host.handle_tools_key(keymap, *stroke, now) {
                    Some(true) => TranscriptInputOutcome::Redraw,
                    Some(false) => TranscriptInputOutcome::Consumed,
                    None => self.host.handle_key(keymap, *stroke, now),
                }
            }
            Event::Paste(text) if self.host.page_paste(text) => TranscriptInputOutcome::Consumed,
            Event::Mouse(mouse) => {
                let top_hit = self
                    .host
                    .inspector_covers(mouse.position)
                    .then_some(crate::inspector::INSPECTOR_HIT_ID);
                let input = PointerInput {
                    wheel_rows: settings.mouse_scroll_rows(),
                    top_hit,
                    scene: Some(&self.scene),
                    autoscroll: settings.selection_autoscroll(),
                };
                self.host.handle_pointer(*mouse, input, now)
            }
            _ => TranscriptInputOutcome::Ignored,
        };
        let copies = settings.selection().auto_copy_on_mouse_release;
        let events = self.host.take_selection_events();
        if events.started {
            self.clear_selection_at = None;
        }
        if events.completed && copies {
            self.copy_selection(now);
        }
        if let Some(text) = self.host.take_markdown_copy() {
            self.copy(&text);
        }
        self.settle(now);
        match outcome {
            TranscriptInputOutcome::Ignored => EventOutcome::Ignored,
            _ if self.host.is_invalidated() || self.notice.is_some() => EventOutcome::Redraw,
            _ => EventOutcome::Handled,
        }
    }

    fn has_focus(&self) -> bool {
        self.host.transcript_focus_active()
            || self.host.page_focused()
            || self.host.inspector_open()
            || self.host.engine().selection().is_some()
    }

    fn is_empty(&self) -> bool {
        self.host.engine().window().event_count == 0
    }

    fn scroll(&mut self, rows: i64, now: Instant) {
        let source = InputSource::Key;
        self.host
            .navigate(NavIntent::ScrollBy { rows, source }, now);
        self.settle(now);
    }

    fn scroll_to_start(&mut self, now: Instant) {
        self.host.navigate(NavIntent::JumpToSessionStart, now);
        self.settle(now);
    }

    fn scroll_to_end(&mut self, now: Instant) {
        self.host.navigate(NavIntent::JumpToLatest, now);
        self.settle(now);
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }
}

#[cfg(test)]
#[path = "embedded_transcript_tests.rs"]
// A transcript lives as long as its test.
#[allow(clippy::significant_drop_tightening)]
mod tests;
