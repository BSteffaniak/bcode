//! The inbox surface: a grouped item list, a detail pane for the selected item, an answer field
//! for workflow input gates and a key-hint bar.
//!
//! Layout composes BMUX primitives: [`Layout`] splits the area, [`Table`] lays out, clips,
//! scrolls and hit-tests the list, [`TextViewComponent`] wraps and scrolls the detail,
//! [`EmptyStateComponent`] shows the empty inbox and [`KeyHintBarComponent`] the shortcuts. The
//! surface owns only presentation policy: which panes show at which size, and what they say.
//!
//! Data refreshes every [`REFRESH_INTERVAL`] and after each action. The selection follows the
//! selected item's identity across refreshes; when that item is gone the selection keeps its
//! position, clamped to the remaining items.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_inbox_plugin_models::{
    AttentionAction, AttentionGroup, AttentionItem, AttentionSource, InboxSnapshot,
};
use bcode_plugin_sdk::tui::keymap::controls::{ControlAction, ControlInput};
use bcode_plugin_sdk::tui::{
    ComponentTheme, PluginTuiAction, PluginTuiHost, PluginTuiSurface, PluginTuiTheme,
};
use bcode_session_models::SessionId;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::event::{Event, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::layout::{Constraint, Layout};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::{Modifier, Style};
use bmux_tui_components::empty_state::{EmptyStateComponent, EmptyStatePolicy};
use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::table::{
    Table, TableColumn, TableOutcome, TablePolicy, TableRow, TableState,
};
use bmux_tui_components::text_input::{
    TextInputComponent, TextInputControl, TextInputPolicy, TextInputState,
};
use bmux_tui_components::text_view::TextViewComponent;

use super::{ANSWER_SCOPE, SCOPE, action_id};
use crate::actions::{Decision, decide};
use crate::cli::{age, group_heading, origin};
use crate::collect::collect;
use crate::source::InboxSource;

/// How often the inbox re-reads the daemon while open.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// At or above this width the detail pane sits beside the list; below it, under the list.
const SIDE_BY_SIDE_MIN_WIDTH: u16 = 100;
/// At or above this width the list shows the kind, origin and age columns.
const FULL_COLUMNS_MIN_WIDTH: u16 = 60;
/// Below this body height a stacked layout shows only the list.
const STACKED_DETAIL_MIN_HEIGHT: u16 = 10;
/// Rows the answer field takes: a label and the input.
const ANSWER_HEIGHT: u16 = 2;

/// Results delivered by spawned work.
#[derive(Default)]
struct Inbound {
    snapshot: Option<Result<InboxSnapshot, String>>,
    action: Option<Result<String, String>>,
}

/// A row of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Heading(AttentionGroup),
    Item(usize),
}

/// The list as last painted: its rows, the item each row showed, and where.
struct PaintedList {
    area: Rect,
    rows: Vec<TableRow>,
    items: Vec<Option<String>>,
}

/// The answer field, open for one input gate.
struct Answer {
    item_id: String,
    input: RefCell<TextInputState>,
    error: Option<String>,
}

/// Where the last frame put each interactive region (all empty when not shown).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Regions {
    pub list: Rect,
    pub detail: Rect,
    pub answer: Rect,
    pub hints: Rect,
}

/// The `/inbox` surface.
pub struct InboxSurface {
    source: Arc<dyn InboxSource>,
    viewer: Option<SessionId>,
    inbound: Arc<Mutex<Inbound>>,
    snapshot: Option<InboxSnapshot>,
    rows: Vec<Row>,
    selected: Option<String>,
    table: TableState,
    detail_scroll: Cell<ScrollViewState>,
    answer: Option<Answer>,
    status: Option<(String, bool)>,
    fetching: bool,
    acting: bool,
    last_fetch: Option<Instant>,
    redraw: Option<Arc<dyn PluginTuiHost>>,
    shortcuts: Vec<(String, String, String)>,
    theme: ComponentTheme,
    regions: Regions,
    painted: Option<PaintedList>,
}

impl InboxSurface {
    /// A surface reading `source`, relating items to `viewer`.
    #[must_use]
    pub fn new(source: Arc<dyn InboxSource>, viewer: Option<SessionId>) -> Self {
        Self {
            source,
            viewer,
            inbound: Arc::new(Mutex::new(Inbound::default())),
            snapshot: None,
            rows: Vec::new(),
            selected: None,
            table: TableState::new(None),
            detail_scroll: Cell::new(ScrollViewState::default()),
            answer: None,
            status: None,
            fetching: false,
            acting: false,
            last_fetch: None,
            redraw: None,
            shortcuts: Vec::new(),
            theme: ComponentTheme::terminal_default(),
            regions: Regions::default(),
            painted: None,
        }
    }

    /// Where the last frame put each interactive region.
    #[cfg(test)]
    pub(crate) const fn regions(&self) -> Regions {
        self.regions
    }

    /// The selected item.
    #[must_use]
    pub fn selected_item(&self) -> Option<&AttentionItem> {
        let id = self.selected.as_deref()?;
        self.snapshot
            .as_ref()?
            .items
            .iter()
            .find(|item| item.id == id)
    }

    /// Replace the inbox with `snapshot`, keeping the selection on the same item when it is
    /// still pending, else at the same position.
    pub fn apply_snapshot(&mut self, snapshot: InboxSnapshot) {
        let previous_position = self.selected_position();
        let mut rows = Vec::with_capacity(snapshot.items.len() + 2);
        let mut group = None;
        for (index, item) in snapshot.items.iter().enumerate() {
            if group != Some(item.group) {
                group = Some(item.group);
                rows.push(Row::Heading(item.group));
            }
            rows.push(Row::Item(index));
        }
        let still_pending = self
            .selected
            .as_deref()
            .is_some_and(|id| snapshot.items.iter().any(|item| item.id == id));
        if !still_pending {
            self.selected = previous_position
                .map(|position| position.min(snapshot.items.len().saturating_sub(1)))
                .or(Some(0))
                .and_then(|position| snapshot.items.get(position))
                .map(|item| item.id.clone());
            self.detail_scroll.set(ScrollViewState::default());
        }
        if self
            .answer
            .as_ref()
            .is_some_and(|answer| !snapshot.items.iter().any(|item| item.id == answer.item_id))
        {
            self.answer = None;
            self.say("That gate is no longer waiting", true);
        }
        self.rows = rows;
        self.snapshot = Some(snapshot);
        self.sync_table();
    }

    fn selected_position(&self) -> Option<usize> {
        let id = self.selected.as_deref()?;
        self.snapshot
            .as_ref()?
            .items
            .iter()
            .position(|item| item.id == id)
    }

    fn sync_table(&mut self) {
        let row = self
            .selected_position()
            .and_then(|index| self.rows.iter().position(|row| *row == Row::Item(index)));
        self.table.set_selected(row);
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some((text.into(), error));
    }

    fn retain(&mut self, host: &dyn PluginTuiHost) {
        if self.redraw.is_none() {
            self.redraw = host.retained_product_host();
        }
    }

    fn update_shortcuts(&mut self, host: &dyn PluginTuiHost) {
        self.shortcuts = super::keymap_actions()
            .into_iter()
            .filter(|action| action.scope == SCOPE || action.scope == ANSWER_SCOPE)
            .filter_map(|action| {
                let keys = host.keymap_keys(&action.scope, &action.id);
                (!keys.is_empty()).then(|| (action.id, keys.join("/"), action.description))
            })
            .collect();
    }

    /// Read the daemon now (unless a read is already running).
    pub fn refresh(&mut self, host: &dyn PluginTuiHost) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        // Measured from the start, so the timer the read arms always finds the next one due.
        self.last_fetch = Some(Instant::now());
        let source = Arc::clone(&self.source);
        let viewer = self.viewer;
        let inbound = Arc::clone(&self.inbound);
        let redraw = self.redraw.clone();
        host.spawn(Box::pin(async move {
            let result = collect(source.as_ref(), viewer)
                .await
                .map_err(|error| error.to_string());
            inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .snapshot = Some(result);
            if let Some(redraw) = redraw {
                redraw.request_redraw();
                // Ask for a frame when the next refresh is due; the frame starts it.
                tokio::time::sleep(REFRESH_INTERVAL).await;
                redraw.request_redraw();
            }
        }));
    }

    fn refresh_if_due(&mut self, host: &dyn PluginTuiHost) {
        if self
            .last_fetch
            .is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL)
        {
            self.refresh(host);
        }
    }

    /// Apply results delivered by spawned work. Returns whether anything changed.
    fn drain(&mut self, host: &dyn PluginTuiHost) -> bool {
        let inbound =
            std::mem::take(&mut *self.inbound.lock().unwrap_or_else(PoisonError::into_inner));
        let acted = inbound.action.is_some();
        if let Some(result) = inbound.action {
            self.acting = false;
            match result {
                Ok(message) => self.say(message, false),
                Err(message) => self.say(message, true),
            }
            self.last_fetch = None;
        }
        let fetched = inbound.snapshot.is_some();
        if let Some(result) = inbound.snapshot {
            self.fetching = false;
            match result {
                Ok(snapshot) => self.apply_snapshot(snapshot),
                Err(message) => self.say(message, true),
            }
        }
        if self.last_fetch.is_none() {
            self.refresh(host);
        }
        acted || fetched
    }

    fn act(&mut self, decision: Decision, host: &dyn PluginTuiHost) -> PluginTuiAction {
        if self.acting {
            self.say("Still working on the last action", true);
            return PluginTuiAction::Redraw;
        }
        let Some(item) = self.selected_item().cloned() else {
            return PluginTuiAction::None;
        };
        let required = match &decision {
            Decision::Approve { remember: false } => AttentionAction::Approve,
            Decision::Approve { remember: true } => AttentionAction::ApproveAndRemember,
            Decision::Deny => AttentionAction::Deny,
            Decision::Answer(_) => AttentionAction::Answer,
        };
        if !item.allows(required) {
            self.say(not_offered(&item, required), true);
            return PluginTuiAction::Redraw;
        }
        self.acting = true;
        self.say("Working…", false);
        let source = Arc::clone(&self.source);
        let inbound = Arc::clone(&self.inbound);
        let redraw = self.redraw.clone();
        host.spawn(Box::pin(async move {
            let result = decide(source.as_ref(), &item, decision)
                .await
                .map_err(|error| error.to_string());
            inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .action = Some(result);
            if let Some(redraw) = redraw {
                redraw.request_redraw();
            }
        }));
        PluginTuiAction::Redraw
    }

    fn open_answer(&mut self) -> PluginTuiAction {
        let Some(item) = self.selected_item() else {
            return PluginTuiAction::None;
        };
        if !item.allows(AttentionAction::Answer) {
            let message = not_offered(item, AttentionAction::Answer);
            self.say(message, true);
            return PluginTuiAction::Redraw;
        }
        self.answer = Some(Answer {
            item_id: item.id.clone(),
            input: RefCell::new(TextInputState::default()),
            error: None,
        });
        PluginTuiAction::Redraw
    }

    fn submit_answer(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let Some(answer) = &mut self.answer else {
            return PluginTuiAction::None;
        };
        let text = answer.input.borrow().buffer().text().to_owned();
        let schema = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.items.iter().find(|item| item.id == answer.item_id))
            .and_then(|item| match &item.source {
                AttentionSource::WorkflowGate { schema, .. } => schema.clone(),
                _ => None,
            });
        let value = match answer_value(&text, schema.as_ref()) {
            Ok(value) => value,
            Err(message) => {
                answer.error = Some(message);
                return PluginTuiAction::Redraw;
            }
        };
        let item_id = answer.item_id.clone();
        self.answer = None;
        if self.selected.as_deref() != Some(item_id.as_str()) {
            self.selected = Some(item_id);
        }
        self.act(Decision::Answer(value), host)
    }

    fn answer_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let Some(answer) = &mut self.answer else {
            return PluginTuiAction::None;
        };
        let Event::Key(stroke) = event else {
            if let Event::Paste(text) = event {
                TextInputControl::new(&TextInputPolicy::chat_composer())
                    .handle_paste(&mut answer.input.borrow_mut(), text);
                return PluginTuiAction::Redraw;
            }
            return PluginTuiAction::None;
        };
        let supported = ControlAction::TEXT
            .iter()
            .copied()
            .chain([ControlAction::Submit, ControlAction::Cancel])
            .collect::<Vec<_>>();
        match ControlInput::from_host(host, ANSWER_SCOPE, *stroke, &supported, true) {
            ControlInput::Action(ControlAction::Submit) => self.submit_answer(host),
            ControlInput::Action(ControlAction::Cancel) => {
                self.answer = None;
                PluginTuiAction::Redraw
            }
            input => {
                if let Some(stroke) = input.native_stroke() {
                    TextInputControl::new(&TextInputPolicy::chat_composer())
                        .handle_event(&mut answer.input.borrow_mut(), &Event::Key(stroke));
                    answer.error = None;
                }
                PluginTuiAction::Redraw
            }
        }
    }

    /// Move the selection `delta` items, skipping group headings.
    fn move_selection(&mut self, delta: isize) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if snapshot.items.is_empty() {
            return;
        }
        let last = snapshot.items.len() - 1;
        let next = self
            .selected_position()
            .map_or(0, |current| current.saturating_add_signed(delta).min(last));
        self.select_index(next);
    }

    fn select_index(&mut self, index: usize) {
        let Some(item) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.items.get(index))
        else {
            return;
        };
        if self.selected.as_deref() != Some(item.id.as_str()) {
            self.selected = Some(item.id.clone());
            self.detail_scroll.set(ScrollViewState::default());
        }
        self.sync_table();
        if let Some(painted) = &self.painted {
            let columns = columns(painted.area.width);
            list_table(&columns, &painted.rows, &self.theme)
                .reconcile(painted.area, &mut self.table);
        }
    }

    fn open_session(&mut self) -> PluginTuiAction {
        let Some(item) = self.selected_item() else {
            return PluginTuiAction::None;
        };
        match item.session_id {
            Some(session_id) if item.allows(AttentionAction::OpenSession) => {
                PluginTuiAction::OpenSession { session_id }
            }
            _ => {
                let message = not_offered(item, AttentionAction::OpenSession);
                self.say(message, true);
                PluginTuiAction::Redraw
            }
        }
    }

    fn open_run(&mut self) -> PluginTuiAction {
        let Some(item) = self.selected_item() else {
            return PluginTuiAction::None;
        };
        if let Some(workflow) = &item.workflow {
            return PluginTuiAction::OpenSurface {
                plugin_id: bcode_workflow_plugin_models::WORKFLOW_PLUGIN_ID.to_owned(),
                surface_id: bcode_workflow_plugin_models::SURFACE_KIND.to_owned(),
                options: serde_json::json!({
                    bcode_workflow_plugin_models::SURFACE_TARGET_OPTION: workflow.run_id,
                }),
            };
        }
        let message = not_offered(item, AttentionAction::OpenRun);
        self.say(message, true);
        PluginTuiAction::Redraw
    }

    fn scroll_detail(&self, event: &Event) -> bool {
        if self.regions.detail.is_empty() {
            return false;
        }
        let lines = self.detail_lines();
        let view = self.detail_view(&lines);
        let layout = view.layout(
            Constraints::tight(self.regions.detail.size()),
            &mut LayoutCx::new(),
        );
        view.handle_event(self.regions.detail, &layout, event)
            != bmux_tui_components::scroll_view::ScrollViewOutcome::Ignored
    }

    fn key_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> Option<PluginTuiAction> {
        let Event::Key(stroke) = event else {
            return None;
        };
        if let Some(action) = host.keymap_action(SCOPE, *stroke) {
            let suffix = action.strip_prefix("bcode.inbox.")?;
            return Some(match suffix {
                "previous" => {
                    self.move_selection(-1);
                    PluginTuiAction::Redraw
                }
                "next" => {
                    self.move_selection(1);
                    PluginTuiAction::Redraw
                }
                "first" => {
                    self.select_index(0);
                    PluginTuiAction::Redraw
                }
                "last" => {
                    let last = self
                        .snapshot
                        .as_ref()
                        .map_or(0, |snapshot| snapshot.items.len().saturating_sub(1));
                    self.select_index(last);
                    PluginTuiAction::Redraw
                }
                "approve" => self.act(Decision::Approve { remember: false }, host),
                "remember" => self.act(Decision::Approve { remember: true }, host),
                "deny" => self.act(Decision::Deny, host),
                "answer" => self.open_answer(),
                "open_session" => self.open_session(),
                "open_run" => self.open_run(),
                "refresh" => {
                    self.refresh(host);
                    self.say("Refreshing…", false);
                    PluginTuiAction::Redraw
                }
                "close" => PluginTuiAction::Close { outcome: None },
                _ => return None,
            });
        }
        let control = ControlInput::from_host(
            host,
            SCOPE,
            *stroke,
            &[ControlAction::PageUp, ControlAction::PageDown],
            false,
        );
        let native = control.native_stroke()?;
        self.scroll_detail(&Event::Key(native))
            .then_some(PluginTuiAction::Redraw)
    }

    fn mouse_event(&mut self, event: &Event) -> Option<PluginTuiAction> {
        let Event::Mouse(mouse) = event else {
            return None;
        };
        let position = mouse.position;
        if self.regions.detail.contains(position) {
            return self.scroll_detail(event).then_some(PluginTuiAction::Redraw);
        }
        if !self.regions.list.contains(position) {
            return None;
        }
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.move_selection(if mouse.kind == MouseEventKind::ScrollUp {
                -1
            } else {
                1
            });
            return Some(PluginTuiAction::Redraw);
        }
        let painted = self.painted.as_ref()?;
        let columns = columns(painted.area.width);
        let outcome = list_table(&columns, &painted.rows, &self.theme).handle_event(
            painted.area,
            &mut self.table,
            event,
        );
        match outcome {
            TableOutcome::Focused(row) | TableOutcome::Selected(row) => {
                // The row the person clicked is the row painted, even if data changed since.
                let clicked = painted.items.get(row).cloned().flatten();
                let index = clicked.and_then(|id| {
                    self.snapshot
                        .as_ref()?
                        .items
                        .iter()
                        .position(|item| item.id == id)
                });
                match index {
                    Some(index) => self.select_index(index),
                    None => self.sync_table(),
                }
                Some(PluginTuiAction::Redraw)
            }
            TableOutcome::Redraw => Some(PluginTuiAction::Redraw),
            TableOutcome::Ignored => None,
        }
    }

    // ----- presentation -----

    fn table_rows(&self, full: bool, now_ms: u64) -> Vec<TableRow> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let heading_style = Style::new().add_modifier(Modifier::BOLD);
        self.rows
            .iter()
            .map(|row| match *row {
                Row::Heading(group) => {
                    let count = snapshot
                        .items
                        .iter()
                        .filter(|item| item.group == group)
                        .count();
                    let heading = Line::from_spans(vec![Span::styled(
                        format!("{} ({count})", group_heading(snapshot, group)),
                        heading_style,
                    )]);
                    // The heading sits in the widest column so it is clipped last.
                    let cells = if full {
                        vec![Line::from(""), heading, Line::from(""), Line::from("")]
                    } else {
                        vec![heading]
                    };
                    TableRow::rich(cells).disabled(true)
                }
                Row::Item(index) => {
                    let item = &snapshot.items[index];
                    if full {
                        TableRow::rich(vec![
                            Line::from(item.kind.label()),
                            Line::from(item.summary.as_str()),
                            Line::from(from_label(item)),
                            Line::from(
                                item.since_ms
                                    .map(|since| age(now_ms, since))
                                    .unwrap_or_default(),
                            ),
                        ])
                    } else {
                        TableRow::rich(vec![Line::from_spans(vec![
                            Span::styled(
                                format!("{} ", short_kind(item)),
                                Style::new().add_modifier(Modifier::DIM),
                            ),
                            Span::raw(item.summary.clone()),
                        ])])
                    }
                }
            })
            .collect()
    }

    fn detail_lines(&self) -> Vec<Line> {
        let Some(item) = self.selected_item() else {
            return Vec::new();
        };
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut lines = vec![
            Line::from_spans(vec![Span::styled(item.summary.clone(), bold)]),
            Line::from(format!("{} · {}", item.kind.label(), item.id)),
        ];
        let origin = origin(item);
        if !origin.is_empty() {
            lines.push(Line::from(format!("From {origin}")));
        }
        lines.push(Line::from(""));
        lines.extend(item.detail.lines().map(|line| Line::from(line.to_owned())));
        lines
    }

    fn detail_view<'a>(&'a self, lines: &'a [Line]) -> TextViewComponent<'a, 'a> {
        TextViewComponent::new("inbox.detail", lines, &self.detail_scroll)
            .styles(self.theme.text_view_styles())
            .empty("Select an item to see its details")
    }

    fn hints(&self) -> Vec<(String, String)> {
        let item = self.selected_item();
        let applies = |suffix: &str| -> bool {
            let action = match suffix {
                "approve" => AttentionAction::Approve,
                "remember" => AttentionAction::ApproveAndRemember,
                "deny" => AttentionAction::Deny,
                "answer" => AttentionAction::Answer,
                "open_session" => AttentionAction::OpenSession,
                "open_run" => AttentionAction::OpenRun,
                _ => return true,
            };
            item.is_some_and(|item| item.allows(action))
        };
        if self.answer.is_some() {
            return self
                .shortcuts
                .iter()
                .filter(|(id, ..)| {
                    id == &ControlAction::Submit.id() || id == &ControlAction::Cancel.id()
                })
                .filter(|(id, ..)| {
                    // Answer-scope entries only.
                    super::keymap_actions()
                        .iter()
                        .any(|action| &action.id == id && action.scope == ANSWER_SCOPE)
                })
                .map(|(_, keys, description)| (keys.clone(), description.clone()))
                .collect();
        }
        let order = [
            "approve",
            "remember",
            "deny",
            "answer",
            "open_session",
            "open_run",
            "next",
            "refresh",
            "close",
        ];
        order
            .iter()
            .filter(|suffix| applies(suffix))
            .filter_map(|suffix| {
                let id = action_id(suffix);
                self.shortcuts
                    .iter()
                    .find(|(action, ..)| *action == id)
                    .map(|(_, keys, description)| (keys.clone(), description.clone()))
            })
            .collect()
    }

    fn header(&self) -> Line {
        let mut spans = vec![Span::styled(
            "Inbox",
            Style::new().add_modifier(Modifier::BOLD),
        )];
        match &self.snapshot {
            None => spans.push(Span::raw(" · loading…")),
            Some(snapshot) => {
                let counts = snapshot.counts();
                let mut text = format!(" · {} waiting", counts.total);
                if snapshot.viewer_session_id.is_some() {
                    let _ = write!(text, ", {} related to this session", counts.mine);
                }
                spans.push(Span::raw(text));
            }
        }
        if let Some((status, error)) = &self.status {
            let style = if *error {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new().add_modifier(Modifier::DIM)
            };
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(status.clone(), style));
        }
        Line::from_spans(spans)
    }

    fn paint(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.regions = Regions::default();
        self.painted = None;
        if area.is_empty() {
            return;
        }
        let answering = self.answer.is_some();
        let [header, body, answer, hints] = {
            let parts = Layout::vertical()
                .constraints([
                    Constraint::Length(1),
                    Constraint::Fill,
                    Constraint::Length(if answering { ANSWER_HEIGHT } else { 0 }),
                    Constraint::Length(1),
                ])
                .split(area);
            [parts[0], parts[1], parts[2], parts[3]]
        };
        frame.write_line_with_fallback_style(
            LocalRect::terminal(header),
            &self.header(),
            Style::new(),
        );
        self.paint_body(body, frame);
        if answering && !answer.is_empty() {
            self.paint_answer(answer, frame);
            self.regions.answer = answer;
        }
        if !hints.is_empty() {
            let owned = self.hints();
            let hints_list = owned
                .iter()
                .map(|(keys, description)| KeyHint::new(keys.as_str(), description.as_str()))
                .collect::<Vec<_>>();
            let bar = KeyHintBarComponent::new("inbox.hints", &hints_list)
                .styles(self.theme.key_hint_bar_styles());
            frame.paint_component(&bar, hints);
            self.regions.hints = hints;
        }
    }

    fn paint_body(&mut self, body: Rect, frame: &mut PaintCx<'_, '_>) {
        if body.is_empty() {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            let empty = EmptyStateComponent::new("inbox.loading", "Reading what is waiting…")
                .policy(EmptyStatePolicy::centered())
                .styles(self.theme.empty_state_styles());
            frame.paint_component(&empty, body);
            return;
        };
        if snapshot.items.is_empty() {
            let mut lines = vec![Line::from(
                "Permission requests, questions and workflow gates show up here.",
            )];
            lines.extend(
                snapshot
                    .diagnostics
                    .iter()
                    .map(|diagnostic| Line::from(format!("Note: {diagnostic}"))),
            );
            let empty = EmptyStateComponent::new("inbox.empty", "Nothing is waiting on you")
                .body(&lines)
                .policy(EmptyStatePolicy::centered())
                .styles(self.theme.empty_state_styles());
            frame.paint_component(&empty, body);
            return;
        }
        let side_by_side = body.width >= SIDE_BY_SIDE_MIN_WIDTH;
        let (list, detail) = if side_by_side {
            let parts = Layout::horizontal()
                .constraints([Constraint::Percentage(55), Constraint::Fill])
                .split(body);
            (parts[0], parts[1])
        } else if body.height >= STACKED_DETAIL_MIN_HEIGHT {
            let parts = Layout::vertical()
                .constraints([Constraint::Percentage(50), Constraint::Fill])
                .split(body);
            (parts[0], parts[1])
        } else {
            (body, Rect::new(body.x, body.y, 0, 0))
        };
        // Detail gets a one-cell gutter from the list on the side where they meet.
        let detail = if side_by_side {
            Layout::horizontal()
                .constraints([Constraint::Length(1), Constraint::Fill])
                .split(detail)[1]
        } else {
            Layout::vertical()
                .constraints([Constraint::Length(1), Constraint::Fill])
                .split(detail)[1]
        };
        self.paint_list(list, frame);
        if !detail.is_empty() {
            let lines = self.detail_lines();
            frame.paint_component(&self.detail_view(&lines), detail);
            self.regions.detail = detail;
        }
    }

    fn paint_list(&mut self, list: Rect, frame: &mut PaintCx<'_, '_>) {
        if list.is_empty() {
            return;
        }
        let full = list.width >= FULL_COLUMNS_MIN_WIDTH;
        let columns = columns(list.width);
        let rows = self.table_rows(full, now_ms());
        let items = self
            .rows
            .iter()
            .map(|row| match *row {
                Row::Heading(_) => None,
                Row::Item(index) => self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.items.get(index))
                    .map(|item| item.id.clone()),
            })
            .collect();
        self.sync_table();
        let table = list_table(&columns, &rows, &self.theme);
        table.reconcile(list, &mut self.table);
        table.paint(list, &self.table, frame);
        self.regions.list = list;
        self.painted = Some(PaintedList {
            area: list,
            rows,
            items,
        });
    }

    fn paint_answer(&self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        let Some(answer) = &self.answer else {
            return;
        };
        let parts = Layout::vertical()
            .constraints([Constraint::Length(1), Constraint::Fill])
            .split(area);
        let label = answer.error.as_deref().map_or_else(
            || Line::from(format!("Answer {}:", answer.item_id)),
            |error| {
                Line::from_spans(vec![Span::styled(
                    error.to_owned(),
                    Style::new().add_modifier(Modifier::BOLD),
                )])
            },
        );
        frame.write_line_with_fallback_style(LocalRect::terminal(parts[0]), &label, Style::new());
        let policy = TextInputPolicy::chat_composer();
        let input = TextInputComponent::new("inbox.answer", &answer.input, &policy)
            .focused(true)
            .placeholder(
                "type the answer, enter to send, esc to cancel",
                Style::new().add_modifier(Modifier::DIM),
            );
        frame.paint_component(&input, parts[1]);
    }
}

impl PluginTuiSurface for InboxSurface {
    fn id(&self) -> &'static str {
        "bcode.inbox"
    }

    fn title(&self) -> &'static str {
        "Inbox"
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        self.retain(host);
        self.update_shortcuts(host);
    }

    fn preferred_height(&mut self, _width: u16) -> u16 {
        u16::MAX
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_with_theme(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        self.theme = theme
            .and_then(PluginTuiTheme::component_theme)
            .unwrap_or_else(ComponentTheme::terminal_default);
        if let Some(theme) = theme {
            frame.fill(LocalRect::terminal(area), " ", theme.canvas);
        }
        self.paint(area, frame);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.retain(host);
        self.update_shortcuts(host);
        self.drain(host);
        self.refresh_if_due(host);
        self.render_with_theme(area, frame, theme);
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.retain(host);
        self.update_shortcuts(host);
        self.drain(host);
        if self.answer.is_some() {
            return self.answer_event(event, host);
        }
        if let Some(action) = self.key_event(event, host) {
            return action;
        }
        self.mouse_event(event).unwrap_or(PluginTuiAction::None)
    }

    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.retain(host);
        let changed = self.drain(host);
        self.refresh_if_due(host);
        if changed {
            PluginTuiAction::Redraw
        } else {
            PluginTuiAction::None
        }
    }

    fn has_pending_effects(&self) -> bool {
        false
    }
}

/// The value an answer field sends: plain text for gates that want a string (or say nothing),
/// else the text parsed as JSON. Invalid JSON is refused rather than sent as text.
pub fn answer_value(
    text: &str,
    schema: Option<&serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let wants_string = schema.is_none_or(|schema| {
        schema.get("type").and_then(serde_json::Value::as_str) == Some("string")
    });
    if wants_string {
        return Ok(serde_json::Value::String(text.to_owned()));
    }
    serde_json::from_str(text).map_err(|error| {
        format!(
            "This gate wants JSON matching its schema ({error}); see the details, or press the \
             open-run key to answer with the workflow's form"
        )
    })
}

fn not_offered(item: &AttentionItem, action: AttentionAction) -> String {
    match (action, &item.source) {
        (
            AttentionAction::Approve | AttentionAction::Deny | AttentionAction::Answer,
            AttentionSource::Question { .. },
        ) => "Questions are answered in their session: open it".to_owned(),
        (AttentionAction::ApproveAndRemember, AttentionSource::Permission { .. }) => {
            "This request's policy offers nothing to remember".to_owned()
        }
        (AttentionAction::Answer, _) => "Only workflow input gates take an answer".to_owned(),
        (AttentionAction::OpenSession, _) => "This item has no session to open".to_owned(),
        (AttentionAction::OpenRun, _) => "This item is not part of a workflow run".to_owned(),
        (_, AttentionSource::WorkflowGate { .. }) => {
            "This gate asks for a value: answer it instead".to_owned()
        }
        _ => format!("{} does not apply to this item", action.as_str()),
    }
}

/// List columns: kind, summary, origin and age when wide enough, else the summary alone.
fn columns(width: u16) -> Vec<TableColumn<'static>> {
    if width >= FULL_COLUMNS_MIN_WIDTH {
        vec![
            TableColumn::new("Kind").fixed(13),
            TableColumn::new("Waiting on").flex(3),
            TableColumn::new("From").flex(1),
            TableColumn::new("Age").fixed(6),
        ]
    } else {
        vec![TableColumn::new("Waiting on").flex(1)]
    }
}

fn list_table<'a>(
    columns: &'a [TableColumn<'a>],
    rows: &'a [TableRow],
    theme: &ComponentTheme,
) -> Table<'a> {
    Table::new(columns, rows)
        .policy(TablePolicy::interactive())
        .styles(theme.table_styles())
}

const fn short_kind(item: &AttentionItem) -> &'static str {
    match item.kind {
        bcode_inbox_plugin_models::AttentionKind::Permission => "perm",
        bcode_inbox_plugin_models::AttentionKind::Question => "ask",
        bcode_inbox_plugin_models::AttentionKind::WorkflowGate => "gate",
    }
}

fn from_label(item: &AttentionItem) -> String {
    item.session_name
        .clone()
        .or_else(|| {
            item.workflow
                .as_ref()
                .and_then(|workflow| workflow.definition.clone())
        })
        .or_else(|| item.session_id.map(short_session))
        .unwrap_or_default()
}

/// A session id shortened for the list; the detail pane shows it in full.
fn short_session(id: SessionId) -> String {
    let id = id.to_string();
    format!("session {}", id.split('-').next().unwrap_or(&id))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
#[path = "surface_tests.rs"]
mod tests;
