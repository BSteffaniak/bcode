//! The model switcher: one modal for choosing a model, wherever Bcode asks for one.
//!
//! Rows are grouped by source (a native tool, a credential connection, a provider) beneath
//! the current model, favorites, and recent choices. Typing searches across every source.
//! The selected row's details, reasoning effort, and any fix it needs appear beside the list.
//!
//! The switcher owns presentation and interaction only. Hosts feed it discovery reports and
//! act on its [`Outcome`]s: applying a choice, approving a connection, opening setup, or
//! saving recent and favorite choices.

pub mod discovery;
pub mod inventory;
pub mod remember;
mod view;
pub use view::SwitcherTheme;

#[cfg(test)]
mod tests;

use bcode_config::model_choices::ModelChoices;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::LayoutNode;
use bmux_tui::event::{Event, MouseButton, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui_components::selectable_list::SelectableListState;
use bmux_tui_components::text_input::{
    EdgePolicy, TextInputControl, TextInputOutcome, TextInputPolicy, TextInputState,
};
use inventory::{Access, CurrentChoice, Entry, Fix, Inventory, Row, SourceUpdate};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

/// What the user decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing changed.
    Ignored,
    /// Presentation changed.
    Redraw,
    /// Leave without choosing.
    Close,
    /// Use this model.
    Choose(Box<Choice>),
    /// Approve these credentials, then rediscover.
    Connect(Box<bcode_provider_auth_models::external::ExternalAuthCandidate>),
    /// Open native tool setup.
    Setup,
    /// Open new conversations with this model from now on, or no longer.
    Remember(Box<Entry>),
    /// Persist changed recent or favorite choices.
    SaveChoices(ModelChoices),
}

/// A chosen model and the reasoning effort picked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The chosen row.
    pub entry: Entry,
    /// Reasoning effort picked in the switcher, when the model supports one.
    pub effort: Option<String>,
}

/// Which view of the inventory is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Grouped list with details.
    Browse,
    /// One table of every model with sortable columns.
    Compare,
}

/// A short message about the last action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Message text.
    pub text: String,
    /// Whether it reports a failure.
    pub error: bool,
}

/// Layout retained from the last paint, used for pointer routing and paging.
struct Painted {
    area: Rect,
    layout: LayoutNode,
    frame: view::Frame,
}

/// The switcher's state.
pub struct ModelSwitcher {
    inventory: Inventory,
    current: CurrentChoice,
    choices: ModelChoices,
    query: RefCell<TextInputState>,
    input_policy: TextInputPolicy,
    rows: Vec<Row>,
    active: Option<usize>,
    count: usize,
    /// The user placed the selection; until then it follows the best default as sources report.
    placed: bool,
    list: Cell<SelectableListState>,
    efforts: BTreeMap<String, String>,
    current_effort: Option<String>,
    layout: Layout,
    notice: Option<Notice>,
    /// A conversation is open; another agent opens a new one.
    in_conversation: bool,
    /// Every source was asked, so that waiting for a better default is pointless.
    settled: bool,
    painted: Option<Painted>,
    started: std::time::Instant,
    compare: view::CompareState,
    keymap: crate::keymap::BmuxKeyMap,
}

impl std::fmt::Debug for ModelSwitcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelSwitcher")
            .field("rows", &self.rows.len())
            .field("active", &self.active)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

/// What is known about models before anything is asked, read from this machine's files.
#[derive(Debug, Default)]
pub struct KnownModels {
    cache: bcode_model_catalog::inventory::InventoryCache,
    agents: Vec<bcode_model_catalog::agent_models::AgentModelList>,
}

impl KnownModels {
    /// Read the files on a thread of their own, so that a slow disk holds up no frame and no key.
    pub async fn read() -> Self {
        tokio::task::spawn_blocking(|| {
            let directory = bcode_config::default_state_dir();
            Self {
                cache: bcode_model_catalog::inventory::InventoryCache::load(&directory),
                agents: bcode_model_catalog::agent_models::load(&directory),
            }
        })
        .await
        .unwrap_or_default()
    }
}

/// Keymap scope of the switcher's actions.
pub const KEYMAP_SCOPE: &str = "model_switcher";

impl ModelSwitcher {
    /// An empty switcher for `current`, with the user's saved `choices` and key bindings.
    /// Discovery fills it.
    #[must_use]
    pub fn new(
        current: CurrentChoice,
        choices: ModelChoices,
        keymap: crate::keymap::BmuxKeyMap,
    ) -> Self {
        let mut input_policy = TextInputPolicy::chat_composer();
        input_policy.keyboard.shift_enter = None;
        input_policy.viewport.max_rows = Some(1);
        input_policy.edge = EdgePolicy::disabled();
        let mut switcher = Self {
            inventory: Inventory::default(),
            current,
            choices,
            query: RefCell::new(TextInputState::new(bmux_text_edit::TextEditBuffer::new())),
            input_policy,
            rows: Vec::new(),
            active: None,
            count: 0,
            placed: false,
            list: Cell::new(SelectableListState::new(None)),
            efforts: BTreeMap::new(),
            current_effort: None,
            layout: Layout::Browse,
            notice: None,
            in_conversation: false,
            settled: false,
            painted: None,
            started: std::time::Instant::now(),
            compare: view::CompareState::default(),
            keymap,
        };
        switcher.refresh();
        switcher
    }

    /// Show what is known before anything is asked, in a picker that just opened.
    pub(crate) fn seed(&mut self, known: &KnownModels) {
        self.inventory = Inventory::local(&known.cache, known.agents.clone());
        self.refresh();
    }

    /// Every source answered, or will not. Without a selection, take the best one now.
    pub fn discovered(&mut self) {
        self.settled = true;
        if self.active.is_none() {
            self.refresh();
        }
    }

    /// Effort the conversation currently uses; preselected for the current model.
    pub fn set_current_effort(&mut self, effort: Option<String>) {
        self.current_effort = effort;
    }

    /// Apply one discovery report. It never moves a selection, whoever made it: a key may be on its
    /// way that means the row that is shown. If the report lacks that row, it stays, unavailable.
    pub fn apply(&mut self, update: SourceUpdate) {
        let selected = self.active_entry().cloned();
        let source = selected
            .as_ref()
            .and_then(|entry| self.inventory.source(&entry.source))
            .cloned();
        self.inventory.apply(update);
        if let (Some(entry), Some(source)) = (&selected, source)
            && !matches!(entry.access, Access::Connect(_) | Access::Setup { .. })
            && self.inventory.entry(&entry.key).is_none()
        {
            self.inventory.keep_vanished(entry.clone(), source);
        }
        let placed = self.placed;
        // Source replacement can shift every index referenced by the old rows.
        self.rebuild_rows(selected.map(|entry| entry.key), false);
        self.placed &= placed;
    }

    /// Show a message about the last action.
    pub fn notify(&mut self, notice: Notice) {
        self.notice = Some(notice);
    }

    /// Tell whether a conversation is open, so that a choice can say that it opens another one.
    pub const fn set_in_conversation(&mut self, open: bool) {
        self.in_conversation = open;
    }

    /// Whether a conversation is open behind the switcher.
    #[must_use]
    pub const fn is_in_conversation(&self) -> bool {
        self.in_conversation
    }

    /// Whether using `entry` leaves the open conversation for a new one: a conversation stays
    /// with the agent that it began with.
    #[must_use]
    pub fn opens_conversation(&self, entry: &Entry) -> bool {
        use bcode_model::execution::ExecutionRoute as Route;
        self.in_conversation
            && match (&self.current.route, &entry.model.route) {
                (
                    Some(Route::ManagedHarness { instance_id, .. }),
                    Route::ManagedHarness {
                        instance_id: other, ..
                    },
                ) => instance_id != other,
                (Some(Route::ManagedHarness { .. }), Route::ModelProvider { .. })
                | (_, Route::ManagedHarness { .. }) => true,
                (_, Route::ModelProvider { .. }) => false,
            }
    }

    /// Whether any source is still being checked.
    #[must_use]
    pub fn loading(&self) -> bool {
        self.inventory.loading_any()
    }

    /// The model the conversation currently uses.
    #[must_use]
    pub const fn current(&self) -> &CurrentChoice {
        &self.current
    }

    /// The saved recent and favorite choices.
    #[must_use]
    pub const fn choices(&self) -> &ModelChoices {
        &self.choices
    }

    /// The inventory discovered so far.
    #[must_use]
    pub const fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    /// The entry under the selection, if any.
    #[must_use]
    pub fn active_entry(&self) -> Option<&Entry> {
        let Row::Choice { entry, .. } = self.rows.get(self.active?)? else {
            return None;
        };
        self.inventory.entries().get(*entry)
    }

    fn active_id(&self) -> Option<&str> {
        match self.rows.get(self.active?)? {
            Row::Choice { id, .. } => Some(id),
            Row::Heading { .. } => None,
        }
    }

    fn query_text(&self) -> String {
        self.query.borrow().buffer().text().to_owned()
    }

    fn selected_key(&self) -> Option<String> {
        self.active_entry()
            .filter(|_| self.placed)
            .map(|entry| entry.key.clone())
    }

    fn refresh(&mut self) {
        self.rebuild_rows(self.selected_key(), true);
    }

    /// Keep the row of `previous_key`, or its route when filtering hides the section. Otherwise
    /// select the best row; what was searched for counts as wanted only if `asked` just now.
    fn rebuild_rows(&mut self, previous_key: Option<String>, asked: bool) {
        self.painted = None;
        let previous_id = self.active_id().map(str::to_owned);
        let query = self.query_text();
        self.rows = self.inventory.rows(
            &query,
            &self.current,
            &self.choices.favorites,
            &self.choices.recent,
        );
        if self.layout == Layout::Compare {
            view::order_models(self);
            self.count = self.rows.len();
        } else {
            // Source sections contain each match exactly once, unlike shortcuts.
            self.count = self
                .rows
                .iter()
                .filter(|row| matches!(row, Row::Choice { id, .. } if id.starts_with("source/")))
                .count();
        }
        let choices = || {
            self.rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| match row {
                    Row::Choice {
                        id, entry, current, ..
                    } => Some((index, id, &self.inventory.entries()[*entry], *current)),
                    Row::Heading { .. } => None,
                })
        };
        let retained = previous_key.and_then(|key| {
            choices()
                .find(|(_, id, _, _)| Some(id.as_str()) == previous_id.as_deref())
                .or_else(|| choices().find(|(_, _, entry, _)| entry.key == key))
        });
        self.placed = retained.is_some();
        let searched = !query.trim().is_empty();
        let preferred = self.current.model_id.is_some() || self.current.account_reference.is_some();
        // In a conversation only its own model is selected without the user: another one, even
        // more so of another agent, would be started by an Enter meant for something else.
        let any = if searched {
            asked || !self.in_conversation
        } else {
            !self.in_conversation && (self.settled || !preferred)
        };
        // As long as a better row may come, a row is no default unless a tool itself listed it or
        // its access was checked, and a row that cannot be used is none at all: a selection stays.
        let settled = self.settled || self.layout == Layout::Compare;
        let sure = |entry: &Entry| {
            settled
                || searched
                || entry.readiness == inventory::Readiness::Confirmed
                || matches!(
                    entry.model.route,
                    bcode_model::execution::ExecutionRoute::ManagedHarness { .. }
                )
        };
        self.active = retained
            .or_else(|| {
                (self.layout == Layout::Browse && !searched)
                    .then(|| choices().find(|(_, _, _, current)| *current))
                    .flatten()
            })
            .or_else(|| {
                // Without a current model, a named account comes before the other sources.
                choices().find(|(_, _, entry, _)| {
                    !self.in_conversation
                        && entry.readiness.selectable()
                        && matches!(&entry.access, Access::Account { account_reference }
                            if self.current.account_reference.as_ref() == Some(account_reference))
                })
            })
            .or_else(|| {
                choices()
                    .find(|(_, _, entry, _)| any && entry.readiness.selectable() && sure(entry))
            })
            .or_else(|| {
                // Something that can be fixed, such as a sign-in, is worth finding by its name.
                choices().find(|(_, _, entry, _)| {
                    any && (settled
                        || searched
                            && !matches!(entry.readiness, inventory::Readiness::Unavailable(_)))
                })
            })
            .map(|(index, ..)| index);
    }

    fn resort(&mut self) {
        let key = self.active_entry().map(|entry| entry.key.clone());
        self.rebuild_rows(key, true);
    }

    fn toggle_layout(&mut self) -> Outcome {
        let key = self.active_entry().map(|entry| entry.key.clone());
        self.layout = match self.layout {
            Layout::Browse => Layout::Compare,
            Layout::Compare => Layout::Browse,
        };
        self.rebuild_rows(key, true);
        Outcome::Redraw
    }

    fn move_selection(&mut self, key: KeyCode) -> Outcome {
        let page = self
            .painted
            .as_ref()
            .and_then(|painted| view::list_rows(&painted.layout))
            .unwrap_or(10)
            .max(1);
        let choice = |index: &usize| matches!(self.rows[*index], Row::Choice { .. });
        let distance = match key {
            KeyCode::PageUp | KeyCode::PageDown => page,
            _ => 1,
        };
        let next = match (key, self.active) {
            (KeyCode::Up | KeyCode::PageUp, Some(current)) => {
                (0..current).rev().filter(choice).take(distance).last()
            }
            (KeyCode::Down | KeyCode::PageDown, Some(current)) => (current + 1..self.rows.len())
                .filter(choice)
                .take(distance)
                .last(),
            // With nothing selected yet, begin at the end from which the user comes.
            (KeyCode::Down | KeyCode::PageDown, None) | (KeyCode::Home, _) => {
                (0..self.rows.len()).find(choice)
            }
            (KeyCode::Up | KeyCode::PageUp, None) | (KeyCode::End, _) => {
                (0..self.rows.len()).rfind(choice)
            }
            _ => return Outcome::Ignored,
        };
        if next.is_none() && self.active.is_none() {
            return Outcome::Ignored;
        }
        self.active = next.or(self.active);
        self.placed = true;
        Outcome::Redraw
    }

    /// Effort values of `entry`'s model, in order, with the one picked for it.
    fn efforts_of(&self, entry: &Entry) -> Option<(Vec<String>, String)> {
        // Native tools choose their own effort; Bcode sets it only for its provider routes.
        if matches!(
            entry.model.route,
            bcode_model::execution::ExecutionRoute::ManagedHarness { .. }
        ) {
            return None;
        }
        let reasoning = entry.model.model.reasoning.as_ref()?;
        let values = bcode_model::ordered_reasoning_effort_values(&reasoning.effort_values);
        if values.is_empty() {
            return None;
        }
        let current = self.current.route.is_some()
            && self.rows.iter().any(|row| {
                matches!(row, Row::Choice { entry: index, current: true, .. }
                if self.inventory.entries()[*index].key == entry.key)
            });
        let picked = self
            .efforts
            .get(&entry.key)
            .cloned()
            .or_else(|| current.then(|| self.current_effort.clone()).flatten())
            .or_else(|| reasoning.default_effort.clone())
            .filter(|value| values.contains(value))
            .unwrap_or_else(|| values[values.len() / 2].clone());
        Some((values, picked))
    }

    fn step_effort(&mut self, forward: bool) -> Outcome {
        let Some(entry) = self.active_entry().cloned() else {
            return Outcome::Ignored;
        };
        let Some((values, picked)) = self.efforts_of(&entry) else {
            return Outcome::Ignored;
        };
        let index = values
            .iter()
            .position(|value| *value == picked)
            .unwrap_or(0);
        let next = if forward {
            (index + 1).min(values.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.placed = true;
        self.efforts.insert(entry.key, values[next].clone());
        Outcome::Redraw
    }

    /// Set the effort of the selected model, as a click on its effort chip does.
    fn pick_effort(&mut self, value: &str) -> Outcome {
        let Some(entry) = self.active_entry().cloned() else {
            return Outcome::Ignored;
        };
        if self
            .efforts_of(&entry)
            .is_some_and(|(values, _)| values.iter().any(|known| known == value))
        {
            self.placed = true;
            self.efforts.insert(entry.key, value.to_owned());
            return Outcome::Redraw;
        }
        Outcome::Ignored
    }

    /// Act on the selected row: use it, or start the fix it needs.
    fn activate(&mut self) -> Outcome {
        let Some(entry) = self.active_entry().cloned() else {
            if self
                .rows
                .iter()
                .all(|row| matches!(row, Row::Heading { .. }))
            {
                return Outcome::Ignored;
            }
            self.notify(Notice {
                text: "Select a model first".into(),
                error: false,
            });
            return Outcome::Redraw;
        };
        match (&entry.access, &entry.readiness) {
            (Access::Connect(candidate), _) => Outcome::Connect(candidate.clone()),
            (Access::Setup { .. }, _)
            | (
                _,
                inventory::Readiness::Action {
                    fix: Fix::Setup, ..
                },
            ) => Outcome::Setup,
            (
                Access::Connection {
                    binding_id,
                    application,
                    target,
                },
                inventory::Readiness::Action {
                    fix: Fix::Reapprove,
                    ..
                },
            ) => Outcome::Connect(Box::new(
                bcode_provider_auth_models::external::ExternalAuthCandidate {
                    binding_id: binding_id.clone(),
                    target: target.clone(),
                    application: application.clone(),
                    available: true,
                },
            )),
            (_, inventory::Readiness::Unavailable(reason)) => {
                self.notify(Notice {
                    text: reason.clone(),
                    error: true,
                });
                Outcome::Redraw
            }
            _ => {
                let effort = self.efforts_of(&entry).map(|(_, picked)| picked);
                Outcome::Choose(Box::new(Choice { entry, effort }))
            }
        }
    }

    /// Record a choice as recent; returns the choices to persist.
    pub fn record_choice(&mut self, key: &str) -> ModelChoices {
        self.choices.record_recent(key);
        self.choices.clone()
    }

    fn toggle_favorite(&mut self) -> Outcome {
        let Some(entry) = self.active_entry() else {
            return Outcome::Ignored;
        };
        if matches!(entry.access, Access::Connect(_) | Access::Setup { .. }) {
            return Outcome::Ignored;
        }
        let key = entry.key.clone();
        let favorite = self.choices.toggle_favorite(&key);
        self.placed = true;
        self.notify(Notice {
            text: if favorite {
                "Added to favorites".into()
            } else {
                "Removed from favorites".into()
            },
            error: false,
        });
        self.refresh();
        Outcome::SaveChoices(self.choices.clone())
    }

    /// Whether `entry` can be what new conversations open with.
    const fn can_remember(entry: &Entry) -> bool {
        matches!(entry.access, Access::Direct) && entry.readiness.selectable()
    }

    fn remember(&mut self) -> Outcome {
        let Some(entry) = self
            .active_entry()
            .filter(|entry| Self::can_remember(entry))
            .cloned()
        else {
            return Outcome::Ignored;
        };
        self.placed = true;
        Outcome::Remember(Box::new(entry))
    }

    /// Keys bound to `action`, for hints.
    fn hint(&self, action: &str) -> String {
        self.keymap.hint(KEYMAP_SCOPE, action)
    }

    /// Handle a key: a bound switcher action, or an edit of the search.
    pub fn key(&mut self, stroke: KeyStroke) -> Outcome {
        let action = self
            .keymap
            .action(KEYMAP_SCOPE, stroke)
            .map(ToOwned::to_owned);
        match action.as_deref() {
            Some("tui.control.cancel") => {
                if self.query_text().is_empty() {
                    return Outcome::Close;
                }
                self.query
                    .replace(TextInputState::new(bmux_text_edit::TextEditBuffer::new()));
                self.notice = None;
                self.refresh();
                return Outcome::Redraw;
            }
            Some("tui.control.submit") => return self.activate(),
            Some("tui.model.compare") => return self.toggle_layout(),
            Some("tui.model.setup") => return Outcome::Setup,
            Some("tui.control.left") => return self.step_effort(false),
            Some("tui.control.right") => return self.step_effort(true),
            Some("tui.model.favorite") => return self.toggle_favorite(),
            Some("tui.model.remember") => return self.remember(),
            Some("tui.model.sort") if self.layout == Layout::Compare => {
                self.compare.cycle(false);
                self.resort();
                return Outcome::Redraw;
            }
            Some("tui.model.reverseSort") if self.layout == Layout::Compare => {
                self.compare.cycle(true);
                self.resort();
                return Outcome::Redraw;
            }
            Some("tui.control.up") => return self.move_selection(KeyCode::Up),
            Some("tui.control.down") => return self.move_selection(KeyCode::Down),
            Some("tui.control.page_up") => return self.move_selection(KeyCode::PageUp),
            Some("tui.control.page_down") => return self.move_selection(KeyCode::PageDown),
            Some("tui.control.home") => return self.move_selection(KeyCode::Home),
            Some("tui.control.end") => return self.move_selection(KeyCode::End),
            _ => {}
        }
        let before = self.query_text();
        let outcome = TextInputControl::new(&self.input_policy)
            .handle_key(&mut self.query.borrow_mut(), stroke);
        if self.query_text() != before {
            self.notice = None;
            self.refresh();
            return Outcome::Redraw;
        }
        match outcome {
            TextInputOutcome::Ignored => Outcome::Ignored,
            _ => Outcome::Redraw,
        }
    }

    /// Insert the first line of pasted text into the search.
    pub fn paste(&mut self, text: &str) -> Outcome {
        let single_line = text.lines().next().unwrap_or_default();
        TextInputControl::new(&self.input_policy)
            .handle_paste(&mut self.query.borrow_mut(), single_line);
        self.notice = None;
        self.refresh();
        Outcome::Redraw
    }

    /// Route a pointer event through the layout last painted.
    pub fn mouse(&mut self, event: &Event, theme: &view::SwitcherTheme) -> Outcome {
        let Some(painted) = self.painted.as_ref() else {
            return Outcome::Ignored;
        };
        let Event::Mouse(mouse) = event else {
            return Outcome::Ignored;
        };
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            match view::target_at(self, &painted.layout, painted.area, mouse.position) {
                Some(view::Target::Effort(value)) => return self.pick_effort(&value),
                Some(view::Target::Action(action)) => {
                    return match action {
                        view::Action::Use => self.activate(),
                        view::Action::Favorite => self.toggle_favorite(),
                        view::Action::Setup => Outcome::Setup,
                        view::Action::Compare => self.toggle_layout(),
                        view::Action::Close => Outcome::Close,
                    };
                }
                Some(view::Target::SortColumn(column)) => {
                    self.compare.sort_by(column);
                    self.resort();
                    return Outcome::Redraw;
                }
                Some(view::Target::Outside) => return Outcome::Close,
                None => {}
            }
        }
        let routed = view::route_list_event(self, theme, painted, event);
        if let Some(index) = routed.pressed {
            // A press selects a row; a press on the row already selected uses it.
            if self.active == Some(index) {
                return self.activate();
            }
            self.active = Some(index);
            self.placed = true;
            return Outcome::Redraw;
        }
        if routed.handled {
            Outcome::Redraw
        } else {
            Outcome::Ignored
        }
    }

    /// Paint over `area`, keeping the layout for pointer routing.
    pub fn paint(
        &mut self,
        theme: &view::SwitcherTheme,
        area: Rect,
        cx: &mut bmux_tui::paint::PaintCx<'_, '_>,
    ) {
        if area.width == 0 || area.height == 0 {
            self.painted = None;
            return;
        }
        self.painted = Some(view::paint(self, theme, area, cx));
    }

    /// When the next animation frame is due, while a source is still loading.
    #[must_use]
    pub fn next_frame(&self) -> Option<std::time::Duration> {
        self.loading()
            .then(|| view::spinner_interval(self.started.elapsed()))
    }
}
