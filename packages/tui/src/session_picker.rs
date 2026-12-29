//! TUI session picker state.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

// Presentation state only: never persisted to configuration or user state.
static ALL_DIRECTORIES: AtomicBool = AtomicBool::new(true);

#[cfg(test)]
pub static SCOPE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_session_elsewhere::{ElsewhereSession, ElsewhereSessionState};
use bcode_session_models::{SessionId, SessionSummary};
use bcode_session_search::continuation::SearchRun;
use bcode_session_search::{
    HydratedSessionSearchHit, SessionSearchPlanPolicy, SessionSearchRequest,
};
use bcode_session_view::catalog::{
    SessionListDetails, SessionListState, has_every_word, session_agent_label, session_import_note,
    session_location_label, session_state_words, split_origin_filter, time_ago,
};
use bcode_session_view::navigation::{SessionNavigationKey, SessionTreeRow, project_session_tree};
use bcode_session_view::project::Project;
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;
use bmux_tui::text::{TrailingAlign, TrailingPlacement};
use bmux_tui_components::selectable_list::{
    SelectableListItem as ListItem, SelectableListState as ListState,
};
use bmux_tui_components::text_input::TextInputState;

use super::filtered_list::FilteredListState;
use super::session_list_loader::{PAGES, SessionListAddition, sort_sessions};

/// Session picker mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPickerMode {
    /// Filtering/selecting sessions.
    Filter,
    /// Editing the selected session name.
    Rename,
    /// Confirming deletion of the selected session.
    DeleteConfirm,
    /// Selecting from portable canonically hydrated transcript-search results.
    TranscriptSearch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogScope {
    Directory,
    AllDirectories,
}

/// A session in another place, and the plugin that told of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Elsewhere {
    plugin_id: String,
    session: ElsewhereSession,
}

/// How the rows of the list are drawn.
#[derive(Debug, Clone, Copy)]
pub struct RowLook {
    /// Style of what matters less.
    pub muted: Style,
    /// Style of what needs the user.
    pub attention: Style,
    /// Cells of the list, of which what is told beside a long title takes a part.
    pub width: usize,
    /// The time that ages are told from, in milliseconds since the Unix epoch.
    pub now_ms: u64,
}

/// Session picker state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerApp {
    /// Every session, in the order of the list. Those in other places are also in `elsewhere`.
    sessions: Vec<SessionSummary>,
    elsewhere: BTreeMap<SessionNavigationKey, Elsewhere>,
    /// What was read of the sessions of this computer beyond their summaries.
    details: BTreeMap<SessionId, SessionListDetails>,
    /// The project the user is in.
    project: Project,
    catalog_scope: CatalogScope,
    /// How many pages of sessions the list has at most.
    pages: usize,
    has_older: bool,
    child_loaded: Vec<SessionNavigationKey>,
    child_watch_windows: Vec<bcode_session_models::SessionChildQuery>,
    child_watch_relationships:
        std::collections::BTreeMap<(SessionId, Option<SessionId>), Vec<SessionId>>,
    expanded: BTreeSet<SessionNavigationKey>,
    tree_rows: Vec<SessionTreeRow>,
    child_cursors: std::collections::BTreeMap<SessionId, Option<SessionId>>,
    filter: TextInputState,
    rename: TextInputState,
    list: FilteredListState,
    /// The session of which a copy is being made, which opens when it is ready.
    copying: Option<SessionId>,
    list_area: Option<bmux_tui::geometry::Rect>,
    status: String,
    /// Why the list is open, when the user asked for something else.
    reason: Option<String>,
    empty_message: String,
    /// How far the sessions of this computer have been read, when that is known.
    catalog_status: Option<bcode_session_models::SessionCatalogStatus>,
    /// The search whose results are shown, with everything needed to go on.
    search_run: Option<SearchRun>,
    /// One step of the search is on its way to the daemon.
    search_step_running: bool,
    search_controls: super::session_search::SessionSearchControls,
    search_preview: String,
    migration_confirmation_armed: bool,
    bulk_migration_operation_id: Option<String>,
    search_backfill_operation_id: Option<String>,
    /// Pending inbox items by the session they come from ("needs you" badges).
    waiting: std::collections::BTreeMap<SessionId, u32>,
    mode: SessionPickerMode,
}

impl SessionPickerApp {
    /// Create a picker from session summaries.
    #[must_use]
    pub fn new(sessions: Vec<SessionSummary>) -> Self {
        let list = FilteredListState::new(sessions.len());
        let mut app = Self {
            sessions,
            filter: super::text_input_flow::empty_state(),
            rename: super::text_input_flow::empty_state(),
            list,
            copying: None,
            status: "Select a session or press Ctrl-N to create one".to_owned(),
            reason: None,
            catalog_status: None,
            empty_message: "No matching sessions. Press Ctrl-N to create a new session.".to_owned(),
            list_area: None,
            elsewhere: BTreeMap::new(),
            details: BTreeMap::new(),
            project: Project::default(),
            catalog_scope: CatalogScope::AllDirectories,
            pages: PAGES,
            has_older: false,
            search_run: None,
            search_step_running: false,
            search_controls: super::session_search::SessionSearchControls::default(),
            search_preview: String::new(),
            migration_confirmation_armed: false,
            bulk_migration_operation_id: None,
            search_backfill_operation_id: None,
            waiting: std::collections::BTreeMap::new(),
            child_loaded: Vec::new(),
            child_watch_windows: Vec::new(),
            child_watch_relationships: std::collections::BTreeMap::new(),
            expanded: BTreeSet::new(),
            tree_rows: Vec::new(),
            child_cursors: std::collections::BTreeMap::new(),
            mode: SessionPickerMode::Filter,
        };
        app.sort();
        app.refresh_filter();
        app
    }

    /// Open a picker for a user who is in `project`, with this process's remembered scope.
    #[must_use]
    pub fn remembered(project: Project) -> Self {
        let mut app = Self::new(Vec::new());
        app.project = project;
        app.catalog_scope = if ALL_DIRECTORIES.load(Ordering::Relaxed) {
            CatalogScope::AllDirectories
        } else {
            CatalogScope::Directory
        };
        app.refresh_filter();
        app
    }

    /// Whether the sessions of all projects are shown.
    #[must_use]
    pub const fn all_directories(&self) -> bool {
        matches!(self.catalog_scope, CatalogScope::AllDirectories)
    }

    /// Show the sessions of all projects, or only those of the project the user is in.
    pub fn set_all_directories(&mut self, all: bool) -> bool {
        if self.all_directories() == all || self.mode != SessionPickerMode::Filter {
            return false;
        }
        self.catalog_scope = if all {
            CatalogScope::AllDirectories
        } else {
            CatalogScope::Directory
        };
        ALL_DIRECTORIES.store(all, Ordering::Relaxed);
        self.refresh_keeping_selection();
        true
    }

    /// How many pages of sessions to read at most.
    #[must_use]
    pub const fn pages(&self) -> usize {
        self.pages
    }

    /// Whether there are older sessions than the list has.
    #[must_use]
    pub const fn has_older(&self) -> bool {
        self.has_older
    }

    /// Record whether there are older sessions than the list has.
    pub const fn set_has_older(&mut self, has_older: bool) {
        self.has_older = has_older;
    }

    /// Ask for older sessions too. Returns whether there are any.
    pub fn show_older(&mut self) -> bool {
        if !std::mem::take(&mut self.has_older) {
            return false;
        }
        self.pages = self.pages.saturating_add(PAGES);
        self.set_loading_status("Loading older sessions…".to_owned());
        true
    }

    /// Return picker mode.
    #[must_use]
    pub const fn mode(&self) -> SessionPickerMode {
        self.mode
    }

    /// Return the filter input.
    #[must_use]
    pub const fn filter(&self) -> &TextInputState {
        &self.filter
    }

    /// Return the filter input mutably.
    pub const fn filter_mut(&mut self) -> &mut TextInputState {
        &mut self.filter
    }

    /// Return the rename input.
    #[must_use]
    pub const fn rename(&self) -> &TextInputState {
        &self.rename
    }

    /// Return the rename input mutably.
    pub const fn rename_mut(&mut self) -> &mut TextInputState {
        &mut self.rename
    }

    /// Return active text input mutably.
    pub const fn active_input_mut(&mut self) -> &mut TextInputState {
        match self.mode {
            SessionPickerMode::Filter
            | SessionPickerMode::DeleteConfirm
            | SessionPickerMode::TranscriptSearch => &mut self.filter,
            SessionPickerMode::Rename => &mut self.rename,
        }
    }

    /// Retain the visible list bounds used for painting and mouse dispatch.
    pub const fn set_list_area(&mut self, area: Option<bmux_tui::geometry::Rect>) {
        self.list_area = area;
    }

    /// Select only a visible painted row, including the retained scroll offset.
    pub fn select_mouse(&mut self, mouse: bmux_tui::event::MouseEvent) {
        if let Some(area) = self.list_area
            && let Some(row) = super::picker_mouse::command_palette_row_in_area(mouse, area)
        {
            let _ = self.select_visible(self.list.offset().saturating_add(row));
        }
    }

    /// Synchronize list visibility before rendering and return its render state.
    pub fn list_render_state(&mut self, viewport_height: u16) -> &mut ListState {
        self.list.render_state(viewport_height)
    }

    /// Return picker status.
    #[must_use]
    pub fn status(&self) -> &str {
        &self.status
    }

    /// Return picker status after the reason why the list is open.
    #[must_use]
    pub fn status_with_reason(&self) -> String {
        self.reason.as_ref().map_or_else(
            || self.status.clone(),
            |reason| format!("{reason} {}", self.status),
        )
    }

    /// Say why the list is open, when the user asked for something else.
    pub fn set_reason(&mut self, reason: Option<String>) {
        self.reason = reason;
    }

    /// Set picker status.
    pub fn set_status(&mut self, status: String) {
        self.status = status;
    }

    /// Set both loading status and empty-list copy.
    pub fn set_loading_status(&mut self, status: String) {
        self.status.clone_from(&status);
        self.empty_message = status;
    }

    /// Set the default empty-list message for an idle picker.
    pub fn set_idle_empty_message(&mut self) {
        "No matching sessions. Press Ctrl-N to create a new session."
            .clone_into(&mut self.empty_message);
    }

    /// Replace the sessions of this computer.
    ///
    /// The selection stays at its session wherever that is now, also when the user has not moved it
    /// yet: Enter opens what was selected when the user looked.
    pub fn replace_sessions(&mut self, sessions: Vec<SessionSummary>) {
        let selected = self.selected_key();
        self.sessions = sessions;
        self.sessions.extend(
            (self.elsewhere.values())
                .filter_map(|known| elsewhere_summary(&known.plugin_id, &known.session)),
        );
        self.sort();
        // Transcript results have their own ordering, selection and preview. Catalog
        // updates only supply their canonical titles, not a replacement result list.
        if self.mode == SessionPickerMode::TranscriptSearch {
            return;
        }
        self.refresh_filter();
        if !self.select_key(selected.as_ref())
            && matches!(
                self.mode,
                SessionPickerMode::Rename | SessionPickerMode::DeleteConfirm
            )
        {
            // Never transfer an in-progress mutation to the row that happens to
            // replace a removed/filtered target in the live catalog.
            self.mode = SessionPickerMode::Filter;
            self.rename = super::text_input_flow::empty_state();
            "Selected session is no longer available; action canceled".clone_into(&mut self.status);
        }
    }

    /// The selected session, wherever it is in the list.
    fn selected_key(&self) -> Option<SessionNavigationKey> {
        let selected = self.sessions.get(self.list.selected_source_index()?)?;
        Some(SessionNavigationKey::from_summary(selected))
    }

    /// Select a session again. When it is gone, the selection stays at its place in the list.
    fn select_key(&mut self, key: Option<&SessionNavigationKey>) -> bool {
        let row = key.and_then(|key| {
            (self.list.indices().iter()).position(|index| {
                SessionNavigationKey::from_summary(&self.sessions[*index]) == *key
            })
        });
        row.is_some_and(|row| self.list.select_visible(row))
    }

    fn is_elsewhere(&self, session: &SessionSummary) -> bool {
        // Most lists have none.
        !self.elsewhere.is_empty()
            && (self.elsewhere).contains_key(&SessionNavigationKey::from_summary(session))
    }

    /// Whether `session` belongs to the project the user is in.
    fn is_here(&self, session: &SessionSummary) -> bool {
        (self.elsewhere)
            .get(&SessionNavigationKey::from_summary(session))
            .map_or_else(
                || self.project.contains(&session.working_directory),
                |known| known.session.here,
            )
    }

    fn sort(&mut self) {
        let mut sessions = std::mem::take(&mut self.sessions);
        sort_sessions(&mut sessions, |session| self.is_here(session));
        self.sessions = sessions;
    }

    /// Add what took longer to find out than the list itself.
    pub fn add(&mut self, addition: SessionListAddition) {
        match addition {
            SessionListAddition::Details(details) => {
                self.details.extend(details);
                // The words that a search finds have changed.
                if self.mode == SessionPickerMode::Filter && !self.query().is_empty() {
                    self.refresh_keeping_selection();
                }
            }
            SessionListAddition::Elsewhere {
                plugin_id,
                sessions,
            } => {
                let own = (self.sessions.iter())
                    .filter(|session| !self.is_elsewhere(session))
                    .cloned()
                    .collect();
                self.elsewhere
                    .retain(|_, known| known.plugin_id != plugin_id);
                for session in sessions {
                    if let Some(summary) = elsewhere_summary(&plugin_id, &session) {
                        let known = Elsewhere {
                            plugin_id: plugin_id.clone(),
                            session,
                        };
                        let key = SessionNavigationKey::from_summary(&summary);
                        self.elsewhere.insert(key, known);
                    }
                }
                self.replace_sessions(own);
                if let Some(status) = self.catalog_status.clone() {
                    self.set_catalog_status(&status);
                }
            }
        }
    }

    /// The arguments with which Bcode's program goes on with the selected session, when that is in
    /// another place, and the name of that place.
    #[must_use]
    pub fn selected_elsewhere(&self) -> Option<(&str, &[String])> {
        let index = self.list.selected_source_index()?;
        let known =
            (self.elsewhere).get(&SessionNavigationKey::from_summary(&self.sessions[index]))?;
        Some((&known.session.place, &known.session.open))
    }

    /// Say that something cannot be done with the selected session, because it is not here.
    fn refuse_elsewhere(&mut self, action: &str) -> bool {
        let Some((place, _)) = self.selected_elsewhere() else {
            return false;
        };
        self.status = format!("This session is on {place}. Open it to {action} it there.");
        true
    }

    /// Apply discovery status without overwriting an active search or mutation prompt.
    pub fn set_catalog_status(&mut self, status: &bcode_session_models::SessionCatalogStatus) {
        use bcode_session_models::SessionCatalogStatus;
        self.catalog_status = Some(status.clone());
        if self.mode != SessionPickerMode::Filter {
            return;
        }
        let count = match self.sessions.len() {
            1 => "1 session".to_owned(),
            count => format!("{count} sessions"),
        };
        match status {
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading => {
                self.set_loading_status(format!("{count}, looking for more…"));
            }
            SessionCatalogStatus::Loaded => {
                self.set_status(count);
                self.set_idle_empty_message();
            }
            SessionCatalogStatus::Degraded(message) | SessionCatalogStatus::Failed(message) => {
                self.set_loading_status(format!("{count}. Some may be missing: {message}"));
            }
        }
    }

    /// Enter transcript-search query mode.
    pub fn start_transcript_search(&mut self) {
        self.reset_search();
        self.mode = SessionPickerMode::TranscriptSearch;
        self.list = FilteredListState::new(0);
        "Type a transcript query, then press Enter".clone_into(&mut self.status);
    }

    fn reset_search(&mut self) {
        self.search_run = None;
        self.search_step_running = false;
        self.search_preview.clear();
    }

    /// Start a new search for `query` and return its first step for the daemon.
    ///
    /// # Errors
    ///
    /// Returns a concise error when the query or a control in it is invalid.
    pub fn begin_search(
        &mut self,
        query: &str,
    ) -> Result<(SessionSearchRequest, SessionSearchPlanPolicy), String> {
        let (request, policy) = self.search_for(query)?;
        self.start_transcript_search();
        self.search_run = Some(SearchRun::new(request.clone(), policy.clone()));
        self.search_step_running = true;
        "Searching transcripts…".clone_into(&mut self.status);
        Ok((request, policy))
    }

    fn search_for(
        &self,
        query: &str,
    ) -> Result<(SessionSearchRequest, SessionSearchPlanPolicy), String> {
        let parsed =
            super::session_search::parse_search_input(query, self.search_controls.clone())?;
        let policy = parsed.controls.depth.policy();
        Ok((parsed.controls.request(parsed.query, None), policy))
    }

    /// Whether the results shown answer `query` with the controls as they are now.
    #[must_use]
    pub fn shows_results_for(&self, query: &str) -> bool {
        self.search_run.as_ref().is_some_and(|run| {
            self.search_for(query)
                .is_ok_and(|(request, policy)| run.request() == &request && run.policy() == &policy)
        })
    }

    /// Go on with the search that is shown, whatever the input holds now.
    ///
    /// Returns the next step for the daemon, or `None` when a step is running or nothing is left.
    pub fn continue_search(&mut self) -> Option<(SessionSearchRequest, SessionSearchPlanPolicy)> {
        if self.search_step_running {
            return None;
        }
        let run = self.search_run.as_ref()?;
        let step = (run.next_request()?, run.policy().clone());
        self.search_step_running = true;
        "Searching further…".clone_into(&mut self.status);
        Some(step)
    }

    /// The step that is running, if any.
    #[must_use]
    pub fn running_search_step(&self) -> Option<(SessionSearchRequest, SessionSearchPlanPolicy)> {
        let run = self
            .search_run
            .as_ref()
            .filter(|_| self.search_step_running)?;
        Some((run.next_request()?, run.policy().clone()))
    }

    /// Add the answer to the running step. The selection stays on its result.
    ///
    /// `go_on` names the key that continues the search. An answer that no step waits for is dropped,
    /// because its search was closed or cancelled.
    pub fn record_search_step(
        &mut self,
        response: bcode_session_search::FederatedSessionSearchResponse,
        hydrated: Vec<HydratedSessionSearchHit>,
        go_on: &str,
    ) {
        if !std::mem::take(&mut self.search_step_running) {
            return;
        }
        let Some(run) = self.search_run.as_mut() else {
            return;
        };
        run.record(response, hydrated);
        self.list
            .replace_indices((0..run.hydrated_hits().len()).collect());
        self.refresh_search_preview();
        self.describe_search(go_on);
    }

    /// End the running step without an answer. The search can go on where it was.
    pub fn stop_search_step(&mut self, reason: &str, go_on: &str) {
        if !std::mem::take(&mut self.search_step_running) {
            return;
        }
        let hint = if self
            .search_run
            .as_ref()
            .is_some_and(SearchRun::can_continue)
        {
            format!(" {go_on} goes on.")
        } else {
            String::new()
        };
        self.status = format!("{reason}{hint}");
    }

    fn describe_search(&mut self, go_on: &str) {
        let Some(run) = &self.search_run else {
            return;
        };
        let headline = run.summary().headline;
        self.status = if run.can_continue() {
            format!("{headline} {go_on} goes on.")
        } else {
            headline
        };
    }

    /// What was searched, what was left out and why, and the keys that would search more.
    ///
    /// `hint` names the key of an action. Empty until the first answer.
    #[must_use]
    pub fn search_details(&self, hint: impl Fn(&str) -> String) -> Vec<String> {
        let Some(run) = self
            .search_run
            .as_ref()
            .filter(|run| run.providers().next().is_some() || !run.failures().is_empty())
        else {
            return Vec::new();
        };
        let summary = run.summary();
        let mut details = summary.details;
        if summary.deep_search_helps {
            details.push(format!(
                "{} and Enter search tool output too.",
                hint("tui.search.deep")
            ));
        }
        if summary.backfill_helps {
            details.push(format!(
                "{} brings the search index up to date.",
                hint("tui.search.backfill")
            ));
        }
        if summary.rebuild_helps {
            details.push(
                "To repair the index, run bcode session search-rebuild in a shell.".to_owned(),
            );
        }
        details
    }

    /// Every result so far.
    fn search_results(&self) -> &[HydratedSessionSearchHit] {
        self.search_run
            .as_ref()
            .map_or(&[], SearchRun::hydrated_hits)
    }

    /// Return the selected transcript-search result.
    #[must_use]
    pub fn selected_search_result(&self) -> Option<&HydratedSessionSearchHit> {
        let index = self.list.selected_source_index()?;
        self.search_results().get(index)
    }

    /// Cycle discoverable match mode.
    pub fn cycle_search_match_mode(&mut self) {
        self.search_controls.cycle_match_mode();
        self.status = format!("Match mode: {:?}", self.search_controls.match_mode);
    }

    /// Toggle explicit ordinary/deep search intent.
    pub fn toggle_search_depth(&mut self) {
        self.search_controls.toggle_depth();
        self.search_controls
            .depth
            .explanation()
            .clone_into(&mut self.status);
    }

    /// Cycle deterministic search result ordering.
    pub fn cycle_search_sort(&mut self) {
        self.search_controls.cycle_sort();
        self.status = format!("Sort: {:?}", self.search_controls.sort);
    }

    /// Return bounded preview for the selected result.
    #[must_use]
    pub fn search_preview(&self) -> &str {
        &self.search_preview
    }

    fn refresh_search_preview(&mut self) {
        self.search_preview = self
            .selected_search_result()
            .and_then(|result| result.hit.preview.as_deref())
            .unwrap_or("No canonical preview available")
            .chars()
            .take(512)
            .collect();
    }

    /// Arm or consume the explicit two-step canonical migration confirmation.
    pub const fn confirm_canonical_migration(&mut self) -> bool {
        if self.migration_confirmation_armed {
            self.migration_confirmation_armed = false;
            true
        } else {
            self.migration_confirmation_armed = true;
            false
        }
    }

    /// Record the latest transient aggregate canonical migration identity.
    pub fn set_bulk_migration_operation_id(&mut self, operation_id: String) {
        self.bulk_migration_operation_id = Some(operation_id);
    }

    /// Take the latest transient aggregate canonical migration identity for cancellation.
    pub const fn take_bulk_migration_operation_id(&mut self) -> Option<String> {
        self.bulk_migration_operation_id.take()
    }

    /// Record the latest transient aggregate derived backfill identity.
    pub fn set_search_backfill_operation_id(&mut self, operation_id: String) {
        self.search_backfill_operation_id = Some(operation_id);
    }

    /// Take the latest transient aggregate derived backfill identity for cancellation.
    pub const fn take_search_backfill_operation_id(&mut self) -> Option<String> {
        self.search_backfill_operation_id.take()
    }

    /// Leave transcript-search results and rebuild local catalog filtering.
    pub fn close_search_results(&mut self) {
        self.reset_search();
        self.migration_confirmation_armed = false;
        self.mode = SessionPickerMode::Filter;
        self.list = FilteredListState::new(self.sessions.len());
        self.refresh_filter();
        "Transcript search closed".clone_into(&mut self.status);
    }

    /// The text of every row.
    #[cfg(test)]
    pub fn row_texts(&self) -> Vec<String> {
        let look = RowLook {
            muted: Style::new(),
            attention: Style::new(),
            width: 200,
            now_ms: 1,
        };
        (self.visible_items(&look, 0..usize::MAX).iter())
            .map(|item| {
                let mut text = item.lines[0].plain_text();
                if let Some((facts, _)) = &item.trailing {
                    text = format!("{text}  {}", facts.plain_text());
                }
                text
            })
            .collect()
    }

    /// The rows of the list. Those outside of `visible` are empty, as nobody sees them.
    #[must_use]
    pub fn visible_items(&self, look: &RowLook, visible: Range<usize>) -> Vec<ListItem> {
        if self.mode == SessionPickerMode::TranscriptSearch {
            return self
                .search_results()
                .iter()
                .enumerate()
                .map(|(position, result)| {
                    let title = self
                        .sessions
                        .iter()
                        .find(|session| session.id == result.hit.locator.session_id)
                        .map(SessionSummary::display_title);
                    let line = search_result_line(result, title, look.muted);
                    ListItem::rich(position.to_string(), line)
                })
                .collect();
        }
        if self.list.indices().is_empty() {
            let message = Span::styled(self.empty_message.clone(), look.muted);
            return vec![ListItem::rich("empty", Line::from_spans([message]))];
        }
        (self.tree_rows.iter().enumerate())
            .map(|(position, row)| {
                if visible.contains(&position) {
                    self.session_item(position, row, look)
                } else {
                    ListItem::new(position.to_string(), "")
                }
            })
            .collect()
    }

    fn session_item(&self, position: usize, row: &SessionTreeRow, look: &RowLook) -> ListItem {
        let session = &self.sessions[row.source_index];
        let key = SessionNavigationKey::from_summary(session);
        let marker = if self.expanded.contains(&key) {
            "▾"
        } else {
            "▸"
        };
        let context = if row.detached { "? " } else { "" };
        // Fixed presentation cap, not a semantic tree-depth limit.
        let depth = if row.depth > 4 {
            format!("[{}] ", row.depth)
        } else {
            "  ".repeat(row.depth)
        };
        let mut title = vec![Span::styled(
            format!("{depth}{marker} {context}"),
            look.muted,
        )];
        if let Some(count) = self.waiting.get(&session.id) {
            title.push(Span::styled(waiting_badge(*count), look.attention));
        }
        if let Some(origin) = &session.origin {
            title.push(Span::styled(format!("[{}] ", origin.label()), look.muted));
        }
        title.push(Span::styled(
            session.display_title().to_owned(),
            Style::new().add_modifier(Modifier::BOLD),
        ));

        let facts = self.facts(session, &key);
        // What matters most comes first, as the end gives way in a narrow terminal.
        let mut spans: Vec<Span> = Vec::new();
        let waits = session_state_words(Some(SessionListState::Waiting));
        for (text, style) in [
            (
                facts.state.to_owned(),
                if facts.state == waits {
                    look.attention
                } else {
                    look.muted
                },
            ),
            (time_ago(look.now_ms, session.updated_at_ms), look.muted),
            (facts.place(look.now_ms), look.muted),
            (facts.agent, look.muted),
            (facts.model, look.muted),
            (facts.project, look.muted),
        ] {
            if text.is_empty() {
                continue;
            }
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", look.muted));
            }
            spans.push(Span::styled(text, style));
        }
        let facts = Line::from_spans(spans);
        // A long title leaves them more than half of the row, and a short one all that it can.
        let title = Line::from_spans(title);
        let free = look.width.saturating_sub(title.width().saturating_add(2));
        let facts = facts.truncate(free.max(look.width * 3 / 5));
        ListItem::rich(position.to_string(), title).trailing(
            facts,
            TrailingPlacement::new(TrailingAlign::Right)
                .keep_visible(true)
                .gap(2),
        )
    }

    /// What a row says of a session beside its title. What is not known is empty.
    fn facts(&self, session: &SessionSummary, key: &SessionNavigationKey) -> Facts {
        if let Some(known) = self.elsewhere.get(key).map(|known| &known.session) {
            let state = match known.state {
                ElsewhereSessionState::Waits => Some(Some(SessionListState::Waiting)),
                ElsewhereSessionState::Works => Some(Some(SessionListState::Running)),
                ElsewhereSessionState::Idle => Some(None),
                ElsewhereSessionState::Unknown => None,
            };
            return Facts {
                state: state.map_or("", session_state_words),
                agent: session_agent_label(known.agent.as_deref()),
                model: known.model.clone().unwrap_or_default(),
                project: (known.project.clone())
                    .unwrap_or_else(|| directory_name(&session.working_directory)),
                places: vec![format!("on {}", known.place)],
                seen_at_ms: Some(known.seen_at_ms),
            };
        }
        let details = self.details.get(&session.id);
        let places = [
            session_import_note(session),
            session_location_label(session),
        ];
        Facts {
            state: details
                .and_then(|details| details.state)
                .unwrap_or_default(),
            agent: details.map_or_else(String::new, |details| details.agent.clone()),
            model: (details.and_then(|details| details.model.clone())).unwrap_or_default(),
            project: directory_name(&session.working_directory),
            places: places.into_iter().flatten().collect(),
            seen_at_ms: None,
        }
    }

    /// The text that sessions are searched for.
    fn query(&self) -> &str {
        self.filter.buffer().text().trim()
    }

    fn matches(&self, session: &SessionSummary, origin: Option<&str>, words: &str) -> bool {
        if let Some(app_id) = origin
            && !bcode_session_models::SessionOriginFilter::app(app_id)
                .matches(session.origin.as_ref())
        {
            return false;
        }
        if words.is_empty() {
            return true;
        }
        let facts = self.facts(session, &SessionNavigationKey::from_summary(session));
        let id = session.id.to_string();
        let directory = session.working_directory.to_string_lossy();
        let shown_directory = display_from_current_dir(&session.working_directory).to_string();
        let mut texts = vec![
            session.display_title(),
            &id,
            &directory,
            &shown_directory,
            facts.state,
            &facts.agent,
            &facts.model,
            &facts.project,
        ];
        texts.extend(facts.places.iter().map(String::as_str));
        if let Some(origin) = &session.origin {
            texts.extend([origin.app_id.as_str(), origin.label()]);
        }
        if let Some(import) = &session.import {
            texts.push(&import.source_id);
        }
        if let Some(location) = &session.location {
            texts.push(&location.location_id);
        }
        has_every_word(words, texts)
    }

    /// Replace the pending inbox items by session; returns whether they changed.
    pub fn set_waiting(&mut self, waiting: std::collections::BTreeMap<SessionId, u32>) -> bool {
        if self.waiting == waiting {
            return false;
        }
        self.waiting = waiting;
        true
    }

    /// Return selected session id.
    #[must_use]
    pub fn selected_session_id(&self) -> Option<SessionId> {
        let index = self.list.selected_source_index()?;
        Some(self.sessions[index].id)
    }

    /// Return selected import metadata.
    #[must_use]
    pub fn selected_import(&self) -> Option<&bcode_session_models::SessionImportSummary> {
        let index = self.list.selected_source_index()?;
        self.sessions[index].import.as_ref()
    }

    /// Return selected session name.
    #[must_use]
    pub fn selected_session_name(&self) -> Option<&str> {
        let index = self.list.selected_source_index()?;
        self.sessions[index].name.as_deref()
    }

    /// Select a visible row by zero-based index.
    pub fn select_visible(&mut self, row: usize) -> bool {
        let selected = self.list.select_visible(row);
        if selected && self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
        selected
    }

    /// Enter rename mode for the selected session.
    pub fn start_rename(&mut self) -> bool {
        if self.refuse_elsewhere("rename") {
            return false;
        }
        let Some(name) = self.selected_session_name() else {
            "No session selected to rename".clone_into(&mut self.status);
            return false;
        };
        self.rename = super::text_input_flow::state_with_text(name, true);
        self.mode = SessionPickerMode::Rename;
        "Confirm saves the new name; Cancel returns to the session list"
            .clone_into(&mut self.status);
        true
    }

    /// Exit rename mode without saving.
    pub fn cancel_rename(&mut self) {
        self.mode = SessionPickerMode::Filter;
        "Rename canceled".clone_into(&mut self.status);
    }

    /// The selected session, when a copy of it can be made here. Otherwise the status tells why not.
    pub fn start_copy(&mut self) -> Option<SessionId> {
        if self.copying.is_some() {
            "The copy is being made and opens when it is ready".clone_into(&mut self.status);
            return None;
        }
        if self.refuse_elsewhere("copy") {
            return None;
        }
        if (self.selected_import()).is_some_and(|import| import.imported_at_ms == 0) {
            "Press Enter: this session opens as a copy anyway".clone_into(&mut self.status);
            return None;
        }
        let selected = self.selected_session_id();
        self.copying = selected;
        if selected.is_some() {
            "Making a copy…"
        } else {
            "No session selected to copy"
        }
        .clone_into(&mut self.status);
        selected
    }

    /// Record that the copy could not be made, so that another can be tried.
    pub const fn end_copy(&mut self) {
        self.copying = None;
    }

    /// Enter delete confirmation mode for the selected session.
    pub fn start_delete_confirmation(&mut self) -> bool {
        if self.refuse_elsewhere("delete") {
            return false;
        }
        if self.selected_session_id().is_none() {
            "No session selected to delete".clone_into(&mut self.status);
            return false;
        }
        self.mode = SessionPickerMode::DeleteConfirm;
        "Delete selected session? y/N".clone_into(&mut self.status);
        true
    }

    /// Exit delete confirmation mode without deleting.
    pub fn cancel_delete(&mut self) {
        self.mode = SessionPickerMode::Filter;
        "Delete canceled".clone_into(&mut self.status);
    }

    /// Return to filter mode after a mutation.
    pub fn finish_mutation(&mut self, status: String) {
        self.mode = SessionPickerMode::Filter;
        self.status = status;
    }

    /// Toggle selected loaded branch; the caller fetches a bounded child page when opening.
    pub fn toggle_selected_branch(&mut self) -> Option<SessionId> {
        let index = self.list.selected_source_index()?;
        let key = SessionNavigationKey::from_summary(&self.sessions[index]);
        let opening = if self.expanded.remove(&key) {
            false
        } else {
            self.expanded.insert(key);
            true
        };
        // Those that a session in another place began are all known already.
        let is_here = !self.is_elsewhere(&self.sessions[index]);
        let id = self.sessions[index].id;
        self.refresh_filter();
        (opening && is_here).then_some(id)
    }

    /// Continue the selected branch's bounded candidate window.
    #[must_use]
    pub fn next_child_page(&self) -> Option<(SessionId, SessionId)> {
        let parent_id = self.selected_session_id()?;
        self.child_cursors
            .get(&parent_id)
            .copied()
            .flatten()
            .map(|after| (parent_id, after))
    }

    /// Select a known parent without opening a session or stealing chat focus.
    pub fn select_parent(&mut self) {
        let Some(index) = self.list.selected_source_index() else {
            return;
        };
        let Some(parent) = SessionNavigationKey::parent(&self.sessions[index]) else {
            return;
        };
        if let Some(row) =
            self.list.indices().iter().position(|index| {
                SessionNavigationKey::from_summary(&self.sessions[*index]) == parent
            })
        {
            self.select_visible(row);
        } else {
            self.set_status("Parent not loaded in this location".to_owned());
        }
    }

    /// Remember the explicit loaded query, never a delivery's moving continuation.
    pub(crate) fn retain_child_watch_window(
        &mut self,
        parent_id: SessionId,
        after: Option<SessionId>,
    ) {
        let query = bcode_session_models::SessionChildQuery {
            parent_id,
            after,
            limit: 64,
        };
        if !self.child_watch_windows.contains(&query) {
            self.child_watch_windows.insert(0, query);
            self.child_watch_windows.truncate(4);
            self.child_watch_relationships.retain(|(parent, after), _| {
                self.child_watch_windows
                    .iter()
                    .any(|query| query.parent_id == *parent && query.after == *after)
            });
        }
    }

    /// The loaded windows of children, of which changes are followed.
    #[must_use]
    pub(crate) fn child_watch_windows(&self) -> Vec<bcode_session_models::SessionChildQuery> {
        self.child_watch_windows.clone()
    }

    /// Full replacement of one loaded query, not a new page request.
    pub(crate) fn apply_watched_children(
        &mut self,
        query: &bcode_session_models::SessionChildQuery,
        page: bcode_session_models::SessionChildPage,
    ) {
        let key = (query.parent_id, query.after);
        if page.complete && page.issues.is_empty() {
            let ids: Vec<_> = page.children.iter().map(|child| child.id).collect();
            if let Some(previous) = self.child_watch_relationships.insert(key, ids.clone()) {
                let removed: Vec<_> = previous
                    .into_iter()
                    .filter(|id| {
                        !ids.contains(id)
                            && !self
                                .child_watch_relationships
                                .values()
                                .any(|window| window.contains(id))
                    })
                    .collect();
                self.sessions
                    .retain(|summary| !removed.contains(&summary.id));
                self.child_loaded
                    .retain(|loaded| !removed.contains(&loaded.session_id));
            }
        }
        self.apply_children(query.parent_id, page);
    }

    /// Merge one explicitly requested child page without changing the selected identity.
    pub fn apply_children(
        &mut self,
        parent_id: SessionId,
        page: bcode_session_models::SessionChildPage,
    ) {
        self.child_cursors.insert(parent_id, page.next_after);
        let selected = self.selected_session_id();
        for child in page.children {
            let key = SessionNavigationKey::from_summary(&child);
            self.child_loaded.retain(|loaded| loaded != &key);
            self.child_loaded.push(key.clone());
            if let Some(index) = self
                .sessions
                .iter()
                .position(|summary| SessionNavigationKey::from_summary(summary) == key)
            {
                self.sessions[index] = child;
            } else {
                self.sessions.push(child);
            }
        }
        while self.child_loaded.len() > 256 {
            let evicted = self.child_loaded.remove(0);
            if Some(evicted.session_id) == selected {
                self.child_loaded.push(evicted);
                continue;
            }
            if let Some(index) = self
                .sessions
                .iter()
                .position(|summary| SessionNavigationKey::from_summary(summary) == evicted)
            {
                let summary = self.sessions.remove(index);
                if let Some(parent) = summary.parent_id {
                    self.child_cursors.remove(&parent);
                }
            }
            self.expanded.remove(&evicted);
            self.child_cursors.remove(&evicted.session_id);
        }
        self.refresh_filter();
        if let Some(row) = self
            .list
            .indices()
            .iter()
            .position(|index| Some(self.sessions[*index].id) == selected)
        {
            self.list.select_visible(row);
        }
        let coverage = if !page.complete {
            "degraded/incomplete"
        } else if page.next_after.is_some() {
            "partial; Alt-N loads more"
        } else {
            "complete"
        };
        self.set_status(format!(
            "Children of {parent_id}: {coverage} {}",
            page.issues.join("; ")
        ));
    }

    /// Show what matches now, and stay at the selected session while it is among it.
    fn refresh_keeping_selection(&mut self) {
        let selected = self.selected_key();
        self.refresh_filter();
        self.select_key(selected.as_ref());
    }

    /// Recompute filtered sessions after filter edits.
    pub fn refresh_filter(&mut self) {
        let (origin, words) = split_origin_filter(self.query());
        let all = self.all_directories();
        let matches = (!all || origin.is_some() || !words.is_empty()).then(|| {
            self.sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| all || self.is_here(session))
                .filter(|(_, session)| self.matches(session, origin.as_deref(), &words))
                .map(|(index, _)| index)
                .collect::<BTreeSet<_>>()
        });
        let is_search = origin.is_some() || !words.is_empty();
        self.tree_rows = if is_search || all {
            project_session_tree(
                &self.sessions,
                &self.expanded,
                matches.as_ref(),
                self.sessions.len(),
            )
            .rows
        } else {
            // One project without a search is an ordinary tree of fewer sessions.
            let here: Vec<_> = matches.into_iter().flatten().collect();
            let sessions: Vec<_> = (here.iter())
                .map(|index| self.sessions[*index].clone())
                .collect();
            project_session_tree(&sessions, &self.expanded, None, sessions.len())
                .rows
                .into_iter()
                .map(|row| SessionTreeRow {
                    source_index: here[row.source_index],
                    ..row
                })
                .collect()
        };
        self.list
            .replace_indices(self.tree_rows.iter().map(|row| row.source_index).collect());
    }

    /// Move selection down.
    pub fn select_next(&mut self) {
        self.list.select_next();
        if self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
    }

    /// Move selection up.
    pub fn select_previous(&mut self) {
        self.list.select_previous();
        if self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
    }
}

fn search_result_line(
    result: &bcode_session_search::HydratedSessionSearchHit,
    canonical_title: Option<&str>,
    muted: Style,
) -> Line {
    let preview = result.hit.preview.as_deref().unwrap_or("<no preview>");
    let timestamp = result
        .event
        .as_deref()
        .map_or_default(|event| format!(" @{}", event.timestamp_ms));
    let degraded = (result.outcome != bcode_session_search::SearchHitHydrationOutcome::Hydrated)
        .then_some(format!(" [{:?}]", result.outcome))
        .unwrap_or_default();
    let title = canonical_title.unwrap_or("<canonical title unavailable>");
    Line::from_spans(vec![
        Span::styled(
            format!(
                "{title}  {} #{} {:?}{timestamp}",
                result.hit.locator.session_id, result.hit.locator.sequence, result.hit.content_kind
            ),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!(
                "{} rank {}{degraded}",
                result.hit.provider_id, result.hit.provider_rank
            ),
            muted,
        ),
        Span::raw("  "),
        Span::raw(preview),
        Span::raw(if result.hit.preview_truncated {
            " [truncated]"
        } else {
            ""
        }),
    ])
}

/// The "needs you" badge of a session with `count` pending inbox items.
fn waiting_badge(count: u32) -> String {
    if count == 1 {
        "! needs you  ".to_owned()
    } else {
        format!("! {count} need you  ")
    }
}

/// What a row says of a session beside its title.
struct Facts {
    state: &'static str,
    agent: String,
    model: String,
    project: String,
    /// Where it is or comes from, when that is not simply here.
    places: Vec<String>,
    /// When it was last seen, for one that is not looked at now.
    seen_at_ms: Option<u64>,
}

impl Facts {
    fn place(&self, now_ms: u64) -> String {
        let place = self.places.join(" ");
        match self.seen_at_ms {
            Some(seen) => format!("{place}, seen {}", time_ago(now_ms, seen)),
            None => place,
        }
    }
}

fn directory_name(directory: &std::path::Path) -> String {
    directory.file_name().map_or_else(
        || directory.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The row of a session in another place. That place is its location, so that it is told apart from
/// a session with the same identity here.
fn elsewhere_summary(plugin_id: &str, session: &ElsewhereSession) -> Option<SessionSummary> {
    Some(SessionSummary {
        parent_id: (session.parent_id.as_ref()).and_then(|parent| parent.parse().ok()),
        id: session.session_id.parse().ok()?,
        name: session.title.clone(),
        explicit_name: None,
        derived_title: None,
        automatic_title: None,
        automatic_title_source_sequence: None,
        title_source: bcode_session_models::SessionTitleSource::default(),
        client_count: 0,
        created_at_ms: session.last_activity_ms,
        updated_at_ms: session.last_activity_ms,
        working_directory: session.directory.clone().unwrap_or_default().into(),
        import: None,
        execution: None,
        location: Some(bcode_session_models::SessionLocationSummary {
            location_id: format!("{plugin_id}/{}", session.place_id),
            profile: Some(session.place.clone()),
            primary: false,
            ambiguous: false,
        }),
        origin: None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn pushed_picker_window_replaces_loaded_children_and_outlives_a_narrower_list() {
        let mut parent = summary("parent", "/tmp");
        parent.parent_id = None;
        let mut child = summary("child", "/tmp");
        child.parent_id = Some(parent.id);
        let mut picker = super::SessionPickerApp::new(vec![parent.clone()]);
        let query = bcode_session_models::SessionChildQuery {
            parent_id: parent.id,
            after: None,
            limit: 64,
        };
        picker.retain_child_watch_window(parent.id, None);
        picker.apply_watched_children(
            &query,
            bcode_session_models::SessionChildPage {
                children: vec![child.clone()],
                next_after: None,
                complete: true,
                issues: vec![],
            },
        );
        assert!(picker.sessions.iter().any(|summary| summary.id == child.id));
        picker.apply_watched_children(
            &query,
            bcode_session_models::SessionChildPage {
                children: vec![],
                next_after: None,
                complete: true,
                issues: vec![],
            },
        );
        assert!(!picker.sessions.iter().any(|summary| summary.id == child.id));
        assert_eq!(picker.child_watch_windows(), [query]);
        let _scope_guard = super::SCOPE_TEST_LOCK.lock().unwrap();
        picker.catalog_scope = super::CatalogScope::Directory;
        assert!(picker.set_all_directories(true));
        assert_eq!(picker.child_watch_windows().len(), 1);
    }
    use super::*;

    fn summary(title: &str, working_directory: &str) -> SessionSummary {
        SessionSummary {
            origin: None,
            id: SessionId::new(),
            parent_id: None,
            name: Some(title.to_owned()),
            explicit_name: None,
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: bcode_session_models::SessionTitleSource::Explicit,
            client_count: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
            working_directory: working_directory.into(),
            import: None,
            execution: None,
            location: None,
        }
    }

    #[test]
    fn sessions_with_pending_inbox_items_carry_a_needs_you_badge() {
        use super::SessionPickerApp;
        use std::collections::BTreeMap;
        let waiting = summary("blocked", "/tmp");
        let other = summary("quiet", "/tmp");
        let mut picker = SessionPickerApp::new(vec![waiting.clone(), other]);
        let text = SessionPickerApp::row_texts;
        assert!(text(&picker).iter().all(|row| !row.contains("need")));
        assert!(picker.set_waiting(BTreeMap::from([(waiting.id, 1)])));
        assert!(
            !picker.set_waiting(BTreeMap::from([(waiting.id, 1)])),
            "unchanged"
        );
        let rows = text(&picker);
        let blocked = rows.iter().find(|row| row.contains("blocked")).unwrap();
        assert!(blocked.contains("! needs you  blocked"), "{blocked}");
        let quiet = rows.iter().find(|row| row.contains("quiet")).unwrap();
        assert!(!quiet.contains("need"), "{quiet}");
        assert!(picker.set_waiting(BTreeMap::from([(waiting.id, 3)])));
        assert!(
            text(&picker)
                .iter()
                .any(|row| row.contains("! 3 need you  blocked"))
        );
    }

    fn session_matches(session: &SessionSummary, query: &str) -> bool {
        let app = SessionPickerApp::new(vec![session.clone()]);
        let (origin, words) = split_origin_filter(query);
        app.matches(session, origin.as_deref(), &words)
    }

    fn located_summary(
        title: &str,
        profile: Option<&str>,
        primary: bool,
        ambiguous: bool,
    ) -> SessionSummary {
        let mut session = summary(title, "/tmp/workspace");
        session.location = Some(bcode_session_models::SessionLocationSummary {
            location_id: "abcd1234".to_owned(),
            profile: profile.map(str::to_owned),
            primary,
            ambiguous,
        });
        session
    }

    /// A list for a user who is in the project at `/work/web`.
    fn list_in_web(sessions: Vec<SessionSummary>) -> SessionPickerApp {
        let mut app = SessionPickerApp::new(Vec::new());
        app.project = Project::of(std::path::Path::new("/work/web"));
        app.replace_sessions(sessions);
        app
    }

    fn at(title: &str, directory: &str, updated_at_ms: u64) -> SessionSummary {
        SessionSummary {
            updated_at_ms,
            ..summary(title, directory)
        }
    }

    fn search(app: &mut SessionPickerApp, words: &str) -> Vec<String> {
        *app.filter_mut() = super::super::text_input_flow::state_with_text(words, false);
        app.refresh_filter();
        app.list
            .indices()
            .iter()
            .map(|index| app.sessions[*index].display_title().to_owned())
            .collect()
    }

    fn details_of(
        session: &SessionSummary,
        agent: &str,
        model: &str,
        state: Option<SessionListState>,
    ) -> SessionListAddition {
        SessionListAddition::Details(BTreeMap::from([(
            session.id,
            SessionListDetails {
                agent: agent.to_owned(),
                model: Some(model.to_owned()),
                state: Some(session_state_words(state)),
            },
        )]))
    }

    fn on_machine(
        id: SessionId,
        title: &str,
        here: bool,
        last_activity_ms: u64,
    ) -> ElsewhereSession {
        ElsewhereSession {
            place_id: "cloud/big".to_owned(),
            place: "big".to_owned(),
            session_id: id.to_string(),
            parent_id: None,
            title: Some(title.to_owned()),
            agent: None,
            model: Some("Large 5".to_owned()),
            directory: Some("/srv/web".to_owned()),
            project: Some("web".to_owned()),
            here,
            state: ElsewhereSessionState::Waits,
            last_activity_ms,
            seen_at_ms: 1,
            open: vec!["open".to_owned(), id.to_string()],
        }
    }

    fn told(sessions: Vec<ElsewhereSession>) -> SessionListAddition {
        SessionListAddition::Elsewhere {
            plugin_id: "example.places".to_owned(),
            sessions,
        }
    }

    #[test]
    fn the_project_the_user_is_in_comes_first_and_then_the_newest() {
        let mut app = list_in_web(vec![
            at("other new", "/work/api", 9),
            at("here old", "/work/web", 1),
            at("other old", "/work/api", 2),
            at("here new", "/work/web", 3),
        ]);
        app.add(told(vec![
            on_machine(SessionId::new(), "machine here", true, 2),
            on_machine(SessionId::new(), "machine other", false, 5),
        ]));
        assert_eq!(
            search(&mut app, ""),
            [
                "here new",
                "machine here",
                "here old",
                "other new",
                "machine other",
                "other old"
            ]
        );
    }

    #[test]
    fn a_search_finds_every_word_that_a_row_shows() {
        let login = at("Fix login", "/work/web", 2);
        let mut app = list_in_web(vec![login.clone(), at("Write docs", "/work/api", 1)]);
        assert_eq!(search(&mut app, "claude"), [] as [&str; 0]);
        // What arrives while the user already searches is found too.
        app.add(details_of(
            &login,
            "Claude Code",
            "Sonnet 5",
            Some(SessionListState::Waiting),
        ));
        assert_eq!(app.selected_session_id(), Some(login.id));
        app.add(told(vec![on_machine(SessionId::new(), "Tune", true, 1)]));
        for (words, found) in [
            ("claude", vec!["Fix login"]),
            ("SONNET login", vec!["Fix login"]),
            ("waits", vec!["Fix login", "Tune"]),
            ("api", vec!["Write docs"]),
            ("big large", vec!["Tune"]),
            ("sonnet docs", vec![]),
        ] {
            assert_eq!(search(&mut app, words), found, "{words}");
        }
    }

    #[test]
    fn a_row_tells_agent_model_project_state_and_age() {
        let session = at("Fix login", "/work/web", 1);
        let mut app = list_in_web(vec![session.clone()]);
        let row = app.row_texts().remove(0);
        assert!(row.contains("now · web"), "nothing is guessed: {row}");
        app.add(details_of(
            &session,
            "Codex",
            "Example 5",
            Some(SessionListState::Running),
        ));
        assert_eq!(
            app.row_texts(),
            ["▸ Fix login  works · now · Codex · Example 5 · web"]
        );
    }

    #[test]
    fn a_session_of_another_program_says_where_it_is_from() {
        let mut session = at("Fix login", "/work/web", 1);
        let mut import = bcode_session_models::SessionImportSummary {
            content_digest: None,
            source_id: "example".to_owned(),
            source_display_name: "Example Agent".to_owned(),
            external_session_id: "external".to_owned(),
            imported_at_ms: 0,
        };
        session.import = Some(import.clone());
        let mut app = list_in_web(vec![session.clone()]);
        assert!(app.row_texts()[0].contains("from Example Agent, opens as a copy"));
        assert_eq!(app.start_copy(), None, "{}", app.status());
        import.imported_at_ms = 5;
        session.import = Some(import);
        app.replace_sessions(vec![session.clone()]);
        assert!(!app.row_texts()[0].contains("opens as a copy"));
        assert_eq!(app.start_copy(), Some(session.id));
        // The same key again would make a second copy.
        assert_eq!(app.start_copy(), None);
        assert!(app.status().contains("being made"), "{}", app.status());
        app.end_copy();
        assert_eq!(app.start_copy(), Some(session.id));
    }

    #[test]
    fn enter_opens_the_session_that_was_shown_when_a_newer_one_arrives_from_a_machine() {
        let shown = at("shown", "/work/web", 1);
        let mut app = list_in_web(vec![shown.clone()]);
        app.add(told(vec![on_machine(SessionId::new(), "there", true, 9)]));
        assert!(app.row_texts()[0].contains("there"), "the newest is first");
        assert_eq!(app.selected_session_id(), Some(shown.id));
        assert!(app.selected_elsewhere().is_none());
        // What a session does arrives later too, and may change what a search finds.
        let _ = crate::text_input_flow::handle_paste(app.filter_mut(), "e");
        app.refresh_filter();
        let selected = app.selected_session_id();
        app.add(SessionListAddition::Details(BTreeMap::from([(
            shown.id,
            SessionListDetails {
                agent: "Example".to_owned(),
                ..SessionListDetails::default()
            },
        )])));
        assert_eq!(app.list.indices().len(), 2);
        assert_eq!(app.selected_session_id(), selected);
    }

    #[test]
    fn a_session_on_a_machine_is_opened_there_and_only_there() {
        let id = SessionId::new();
        // The same session may be here as well, such as after it was moved.
        let mut app = list_in_web(vec![SessionSummary {
            id,
            ..at("here", "/work/web", 1)
        }]);
        assert!(app.selected_elsewhere().is_none());
        app.set_catalog_status(&bcode_session_models::SessionCatalogStatus::Loaded);
        app.add(told(vec![on_machine(id, "there", true, 9)]));
        assert_eq!(app.list.indices().len(), 2);
        assert_eq!(app.status(), "2 sessions");
        let row = app.row_texts().remove(0);
        assert!(
            row.contains("there  waits for you · now · on big, seen now"),
            "{row}"
        );
        app.select_visible(0);
        let (place, open) = app.selected_elsewhere().expect("on a machine");
        assert_eq!(
            (place, open),
            ("big", &["open".to_owned(), id.to_string()][..])
        );
        assert!(!app.start_rename());
        assert!(!app.start_delete_confirmation());
        assert!(app.start_copy().is_none());
        assert_eq!(app.mode(), SessionPickerMode::Filter);
        assert!(app.status().contains("on big"), "{}", app.status());
        // The list of this computer changes without losing it, and the plugin may take it back.
        app.replace_sessions(Vec::new());
        assert_eq!(app.list.indices().len(), 1);
        app.add(told(Vec::new()));
        assert_eq!(app.list.indices().len(), 0);
    }

    #[test]
    fn a_session_elsewhere_without_a_usable_identity_is_left_out() {
        let mut app = list_in_web(Vec::new());
        app.add(told(vec![ElsewhereSession {
            session_id: "not an identity".to_owned(),
            ..on_machine(SessionId::new(), "odd", true, 1)
        }]));
        assert_eq!(app.list.indices().len(), 0);
    }

    #[test]
    fn details_leave_the_selection_and_a_rename_alone() {
        let (first, second) = (at("first", "/work/web", 2), at("second", "/work/web", 1));
        let mut app = list_in_web(vec![first.clone(), second.clone()]);
        app.select_next();
        assert!(app.start_rename());
        app.add(details_of(&first, "Codex", "Example", None));
        app.add(told(vec![on_machine(SessionId::new(), "there", true, 9)]));
        assert_eq!(app.mode(), SessionPickerMode::Rename);
        assert_eq!(app.selected_session_id(), Some(second.id));
    }

    #[test]
    fn older_sessions_are_asked_for_once_at_a_time() {
        let mut app = list_in_web(Vec::new());
        let pages = app.pages();
        assert!(!app.show_older(), "there are none");
        app.set_has_older(true);
        assert!(app.show_older());
        assert!(app.pages() > pages);
        assert!(!app.show_older(), "they are on their way");
    }

    #[test]
    fn a_narrower_list_keeps_the_search_and_is_remembered_on_reopen() {
        let _scope_guard = SCOPE_TEST_LOCK.lock().unwrap();
        let mut app = list_in_web(vec![
            at("東京 👩‍💻", "/work/web", 1),
            at("東京 other", "/work/api", 2),
        ]);
        assert_eq!(search(&mut app, "東京").len(), 2);
        assert!(app.set_all_directories(false));
        assert_eq!(app.filter().buffer().text(), "東京");
        assert_eq!(app.list.indices().len(), 1);
        assert_eq!(search(&mut app, ""), ["東京 👩‍💻"]);
        assert!(!SessionPickerApp::remembered(Project::default()).all_directories());
        assert!(!app.set_all_directories(false));
        assert!(app.set_all_directories(true));
        assert_eq!(app.list.indices().len(), 2);
    }

    #[test]
    fn a_child_without_its_parent_in_the_list_is_shown() {
        let mut child = summary("child", "/tmp/B");
        child.parent_id = Some(SessionId::new());
        let mut app = SessionPickerApp::new(Vec::new());
        app.replace_sessions(vec![child.clone()]);
        app.refresh_filter();
        assert_eq!(app.selected_session_id(), Some(child.id));
        assert_eq!(app.list.indices().len(), 1);
    }

    #[test]
    fn the_selection_never_moves_by_itself() {
        for scope in [CatalogScope::Directory, CatalogScope::AllDirectories] {
            let oldest = summary("oldest", "/tmp/workspace");
            let newer = summary("newer", "/tmp/workspace");
            let newest = summary("newest", "/tmp/workspace");
            let mut app = SessionPickerApp::new(Vec::new());
            app.catalog_scope = scope;
            app.project = Project::of(std::path::Path::new("/tmp/workspace"));
            app.replace_sessions(vec![oldest.clone()]);
            app.replace_sessions(vec![newer.clone(), oldest.clone()]);
            assert_eq!(app.selected_session_id(), Some(oldest.id));
            app.replace_sessions(vec![newest.clone(), newer.clone(), oldest.clone()]);
            assert_eq!(app.selected_session_id(), Some(oldest.id));
            app.select_previous();
            app.replace_sessions(vec![oldest, newest, newer.clone()]);
            assert_eq!(app.selected_session_id(), Some(newer.id));
        }
    }

    #[test]
    fn catalog_loading_preserves_mouse_and_upward_navigation() {
        for mouse in [false, true] {
            let first = summary("first", "/tmp/workspace");
            let incoming = summary("incoming", "/tmp/workspace");
            let mut app = SessionPickerApp::new(vec![first.clone()]);
            if mouse {
                assert!(app.select_visible(0));
            } else {
                app.select_previous();
            }
            app.replace_sessions(vec![incoming, first.clone()]);
            assert_eq!(app.selected_session_id(), Some(first.id));
        }
    }

    #[test]
    fn catalog_reordering_preserves_selection_and_all_results_remain_reachable() {
        let first = summary("first", "/tmp/workspace");
        let selected = summary("selected", "/tmp/workspace");
        let mut app = SessionPickerApp::new(vec![first.clone(), selected.clone()]);
        app.select_next();
        let mut sessions = (0..300)
            .map(|index| summary(&format!("later {index}"), "/tmp/workspace"))
            .collect::<Vec<_>>();
        sessions.insert(17, selected.clone());
        sessions.push(first);
        app.replace_sessions(sessions);
        assert_eq!(app.selected_session_id(), Some(selected.id));
        assert_eq!(app.list.indices().len(), 302);
        // Every row remains reachable after a progressive catalog replacement,
        // including rows beyond the storage page size.
        app.select_visible(0);
        for index in 0..302 {
            assert_eq!(app.selected_session_id(), Some(app.sessions[index].id));
            app.select_next();
        }
        app.replace_sessions(vec![]);
        assert_eq!(app.selected_session_id(), None);
    }

    #[test]
    fn removed_catalog_target_cancels_mutation_instead_of_retargeting() {
        for rename in [false, true] {
            let selected = summary("selected", "/tmp/workspace");
            let survivor = summary("survivor", "/tmp/workspace");
            let mut app = SessionPickerApp::new(vec![selected.clone(), survivor.clone()]);
            assert!(if rename {
                app.start_rename()
            } else {
                app.start_delete_confirmation()
            });
            app.replace_sessions(vec![survivor.clone(), selected.clone()]);
            assert_eq!(app.selected_session_id(), Some(selected.id));
            assert_eq!(
                app.mode(),
                if rename {
                    SessionPickerMode::Rename
                } else {
                    SessionPickerMode::DeleteConfirm
                }
            );
            app.replace_sessions(vec![survivor.clone()]);
            assert_eq!(app.mode(), SessionPickerMode::Filter);
            assert_eq!(app.selected_session_id(), Some(survivor.id));
            assert!(app.status().contains("action canceled"));
            assert_eq!(app.rename().buffer().text(), "");
        }
    }

    #[test]
    fn catalog_status_preserves_loading_errors_and_mutation_prompts() {
        use bcode_session_models::SessionCatalogStatus;
        let mut app = SessionPickerApp::new(vec![summary("selected", "/tmp/workspace")]);
        app.set_catalog_status(&SessionCatalogStatus::Loading);
        assert!(
            app.status().contains("looking for more"),
            "{}",
            app.status()
        );
        app.set_catalog_status(&SessionCatalogStatus::Degraded("offline source".to_owned()));
        assert!(app.status().contains("offline source"));
        assert!(app.empty_message.contains("offline source"));
        app.set_catalog_status(&SessionCatalogStatus::Loaded);
        assert_eq!(app.status(), "1 session");
        app.start_rename();
        let status = app.status().to_owned();
        app.set_catalog_status(&SessionCatalogStatus::Loading);
        assert_eq!(app.status(), status);
    }

    #[test]
    fn primary_location_is_not_labeled_but_foreign_locations_are() {
        assert_eq!(
            super::session_location_label(&located_summary("a", None, true, false)),
            None,
            "the common single-location case must not be labeled"
        );
        assert_eq!(
            super::session_location_label(&located_summary("b", Some("big"), false, false)),
            Some("(big)".to_owned())
        );
        assert_eq!(
            super::session_location_label(&located_summary("c", None, false, false)),
            Some("(abcd1234)".to_owned()),
            "an unnamed foreign location falls back to its opaque identity"
        );
        assert_eq!(
            super::session_location_label(&summary("d", "/tmp/workspace")),
            None
        );
    }

    #[test]
    fn ambiguous_locations_are_always_labeled_even_when_primary() {
        let label = super::session_location_label(&located_summary("a", None, true, true))
            .expect("ambiguity must always be surfaced");
        assert!(label.contains("ambiguous"), "{label}");
        assert!(label.contains("maintenance"), "{label}");
    }

    #[test]
    fn app_sessions_carry_an_origin_chip_and_filter_by_origin() {
        let mut app_session = summary("query plan", "/tmp/workspace");
        app_session.origin =
            Some(bcode_session_models::SessionOrigin::new("bdata").with_display_name("bdata app"));
        let native = summary("query plan", "/tmp/workspace");

        let text = SessionPickerApp::new(vec![app_session.clone()])
            .row_texts()
            .remove(0);
        assert!(text.contains("[bdata app] query plan"), "{text}");

        assert!(session_matches(&app_session, "origin:bdata"));
        assert!(session_matches(&app_session, "origin:bdata query"));
        assert!(!session_matches(&app_session, "origin:bdata other"));
        assert!(!session_matches(&native, "origin:bdata"));
        assert!(session_matches(&app_session, "bdata app"));

        let query =
            bcode_session_view::catalog::catalog_query_from_filter("origin:BData  query plan");
        assert_eq!(query.text.as_deref(), Some("query plan"));
        assert_eq!(
            query.origin,
            Some(bcode_session_models::SessionOriginFilter::app("bdata"))
        );
        assert_eq!(
            bcode_session_view::catalog::catalog_query_from_filter("origin: x").origin,
            None
        );
    }

    #[test]
    fn session_filter_matches_location_profile_and_identity() {
        let session = located_summary("unrelated title", Some("bigdrive"), false, false);

        assert!(session_matches(&session, "bigdrive"));
        assert!(session_matches(&session, "abcd1234"));
        assert!(!session_matches(&session, "nomatch"));
    }

    fn sample_search_result(
        outcome: bcode_session_search::SearchHitHydrationOutcome,
    ) -> bcode_session_search::HydratedSessionSearchHit {
        let session_id = SessionId::new();
        bcode_session_search::HydratedSessionSearchHit {
            hit: bcode_session_search::SessionSearchHit {
                locator: bcode_session_search::SessionSearchLocator {
                    session_id,
                    sequence: 7,
                    record_id: Some("result".to_owned()),
                },
                content_kind: bcode_session_search::SearchContentKind::AssistantMessage,
                matched_field: bcode_session_search::SearchField::Text,
                provider_id: "provider".to_owned(),
                provider_rank: 1,
                provider_score: None,
                preview: Some("bounded preview".to_owned()),
                preview_truncated: false,
            },
            outcome,
            event: (outcome == bcode_session_search::SearchHitHydrationOutcome::Hydrated).then(
                || {
                    Box::new(bcode_session_models::SessionEvent {
                        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
                        sequence: 7,
                        timestamp_ms: 99,
                        session_id,
                        provenance: None,
                        kind: bcode_session_models::SessionEventKind::AssistantMessage {
                            text: "canonical".to_owned(),
                        },
                    })
                },
            ),
            message: None,
        }
    }

    fn response(
        hits: Vec<bcode_session_search::SessionSearchHit>,
        query_complete: bool,
        coverage_complete: bool,
    ) -> bcode_session_search::FederatedSessionSearchResponse {
        bcode_session_search::FederatedSessionSearchResponse {
            hits,
            query_complete,
            coverage_complete,
            providers: vec![bcode_session_search::FederatedProviderReport {
                provider_id: "provider".to_owned(),
                outcome: bcode_session_search::ProviderSearchOutcome::Complete,
                elapsed_ms: 1,
                query_complete,
                coverage_complete,
                next_cursor: None,
                searched_content: vec![bcode_session_search::SearchContentKind::AssistantMessage],
                excluded_content: Vec::new(),
                indexed_sessions: None,
                progress: None,
                omissions: Vec::new(),
            }],
            failures: Vec::new(),
            excluded_content: Vec::new(),
        }
    }

    use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::geometry::Point;

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent::new(kind, Point::new(x, y))
    }

    #[test]
    fn transcript_search_mouse_row_selects_result_and_refreshes_preview() {
        let mut app = SessionPickerApp::new(Vec::new());
        let first = sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let mut second =
            sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        second.hit.provider_rank = 2;
        second.hit.preview = Some("second preview".to_owned());
        let step = response(vec![first.hit.clone(), second.hit.clone()], true, true);
        app.begin_search("needle").expect("search");
        app.record_search_step(step, vec![first, second], "alt+n");
        let row = super::super::picker_mouse::picker_row_from_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            4,
            6,
        ))
        .expect("second visible row");

        assert!(app.select_visible(row));
        assert_eq!(
            app.selected_search_result()
                .map(|result| result.hit.provider_rank),
            Some(2)
        );
        assert!(app.search_preview().contains("second preview"));
        let selected = app.selected_search_result().cloned();
        let preview = app.search_preview().to_owned();
        app.replace_sessions(vec![summary("unrelated metadata", "/tmp/workspace")]);
        assert_eq!(app.selected_search_result(), selected.as_ref());
        assert_eq!(app.search_preview(), preview);
    }

    #[test]
    fn transcript_search_mode_accepts_query_before_results_exist() {
        let mut app = SessionPickerApp::new(Vec::new());
        app.start_transcript_search();

        assert_eq!(app.mode(), SessionPickerMode::TranscriptSearch);
        assert!(app.selected_search_result().is_none());
        assert!(app.status().contains("press Enter"));
    }

    #[test]
    fn transcript_results_preserve_all_rows_coverage_and_selection() {
        let mut app = SessionPickerApp::new(Vec::new());
        let first = sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let mut canonical = summary("Canonical title", "/workspace");
        canonical.id = first.hit.locator.session_id;
        app.replace_sessions(vec![canonical]);
        let mut second =
            sample_search_result(bcode_session_search::SearchHitHydrationOutcome::SessionMissing);
        second.hit.provider_rank = 2;
        let step = response(vec![first.hit.clone(), second.hit.clone()], false, false);
        app.begin_search("needle").expect("search");
        app.record_search_step(step, vec![first.clone(), second], "alt+n");

        assert_eq!(app.mode(), SessionPickerMode::TranscriptSearch);
        let items = app.row_texts();
        assert_eq!(items.len(), 2);
        let first_text = &items[0];
        assert!(first_text.contains("Canonical title"));
        assert!(first_text.contains("@99"));
        assert!(app.status().contains("Not everything was searched"));
        assert_eq!(app.selected_search_result(), Some(&first));
        app.select_next();
        assert_eq!(
            app.selected_search_result()
                .map(|result| result.hit.provider_rank),
            Some(2)
        );
        app.close_search_results();
        assert_eq!(app.mode(), SessionPickerMode::Filter);
    }

    #[test]
    fn a_search_that_is_not_complete_never_says_that_there_is_no_match() {
        let cases = [
            (response(Vec::new(), true, true), "No match. All indexed"),
            (response(Vec::new(), false, false), "not everything"),
            (response(Vec::new(), true, false), "not everything"),
            (
                bcode_session_search::FederatedSessionSearchResponse {
                    failures: vec![bcode_session_search::SessionSearchProviderFailure {
                        plugin_id: "broken".to_owned(),
                        error: bcode_session_search::SessionSearchServiceError {
                            code: bcode_session_search::SearchErrorCode::ProviderUnavailable,
                            message: "unavailable".to_owned(),
                            retryable: true,
                        },
                        stage: bcode_session_search::SessionSearchProviderStage::Execution,
                        elapsed_ms: 0,
                        content: Vec::new(),
                    }],
                    ..response(Vec::new(), true, true)
                },
                "not everything",
            ),
            (
                bcode_session_search::FederatedSessionSearchResponse {
                    providers: Vec::new(),
                    ..response(Vec::new(), false, false)
                },
                "Nothing was searched.",
            ),
        ];
        for (response, expected) in cases {
            let mut app = SessionPickerApp::new(Vec::new());
            app.begin_search("needle").expect("search");
            assert_eq!(app.status(), "Searching transcripts…");
            app.record_search_step(response, Vec::new(), "alt+n");
            assert!(app.status().contains(expected), "{}", app.status());
        }
    }

    fn deep_step(
        index: &bcode_compressed_session_search_plugin::testing::SearchIndex,
        request: &SessionSearchRequest,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> (
        bcode_session_search::FederatedSessionSearchResponse,
        Vec<HydratedSessionSearchHit>,
    ) {
        let response = index.step(request, cancellation).expect("step");
        let hydrated = response
            .hits
            .iter()
            .map(|hit| HydratedSessionSearchHit {
                hit: hit.clone(),
                ..sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated)
            })
            .collect();
        (response, hydrated)
    }

    #[test]
    fn the_oldest_output_of_a_long_history_is_found_by_going_on() {
        use bcode_compressed_session_search_plugin::testing::{PARTS_PER_STEP, SearchIndex};
        let storage = tempfile::tempdir().expect("storage");
        let mut index = SearchIndex::new(storage.path());
        index
            .append_long_history("needle", PARTS_PER_STEP * 2 + 1)
            .expect("index");
        let none = bcode_plugin_sdk::ServiceCancellation::default();
        let mut app = SessionPickerApp::new(Vec::new());

        let (request, _) = app.begin_search("deep:on needle").expect("search");
        let (response, hydrated) = deep_step(&index, &request, &none);
        app.record_search_step(response, hydrated, "alt+n");
        assert_eq!(
            app.status(),
            "No match yet. 128 of 257 parts read. alt+n goes on."
        );
        assert!(app.selected_search_result().is_none());

        // The user stops the second step. What it would have read is not lost.
        app.continue_search().expect("second step");
        assert!(app.continue_search().is_none(), "one step at a time");
        assert!(app.running_search_step().is_some());
        app.stop_search_step("Search stopped.", "alt+n");
        assert_eq!(app.status(), "Search stopped. alt+n goes on.");
        let late = deep_step(&index, &request, &none);
        app.record_search_step(late.0, late.1, "alt+n");
        assert_eq!(app.status(), "Search stopped. alt+n goes on.");

        // New output appears before the search goes on.
        index.append(&["another needle"]).expect("append");
        let mut steps = 1;
        while let Some((request, _)) = app.continue_search() {
            let (response, hydrated) = deep_step(&index, &request, &none);
            app.record_search_step(response, hydrated, "alt+n");
            steps += 1;
            assert!(steps < 10, "the search does not come to its end");
        }
        let sequences = app
            .search_results()
            .iter()
            .map(|result| result.hit.locator.sequence)
            .collect::<BTreeSet<_>>();
        assert_eq!(sequences, BTreeSet::from([1, 258]));
        assert!(app.status().starts_with("2 matches."), "{}", app.status());
        assert!(app.selected_search_result().is_some());
    }

    #[test]
    fn going_on_keeps_the_selection_and_the_query_of_the_results() {
        let mut app = SessionPickerApp::new(Vec::new());
        let first = sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let second =
            sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let third = sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let mut step = response(vec![first.hit.clone(), second.hit.clone()], false, false);
        step.providers[0].next_cursor = Some(bcode_session_search::SearchCursor {
            provider_id: "provider".to_owned(),
            query_fingerprint: "query".to_owned(),
            value: "next".to_owned(),
        });
        let (request, _) = app.begin_search("needle").expect("search");
        app.record_search_step(step, vec![first, second.clone()], "alt+n");
        app.select_next();
        assert!(app.shows_results_for("needle"));
        assert!(!app.shows_results_for("needle in other text"));

        let (next, _) = app.continue_search().expect("next step");
        assert_eq!(next.query, request.query);
        app.record_search_step(
            response(vec![third.hit.clone()], true, true),
            vec![third],
            "alt+n",
        );
        assert_eq!(app.search_results().len(), 3);
        assert_eq!(app.selected_search_result(), Some(&second));

        app.toggle_search_depth();
        assert!(!app.shows_results_for("needle"));
        app.close_search_results();
        assert!(app.continue_search().is_none());
    }

    #[test]
    fn dedicated_search_state_controls_request_preview_and_human_status() {
        let mut app = SessionPickerApp::new(vec![summary("one", "/one")]);
        app.start_transcript_search();
        app.cycle_search_match_mode();
        app.toggle_search_depth();
        app.cycle_search_sort();
        let (request, policy) = app.begin_search("needle").expect("search request");
        assert!(matches!(
            request.query,
            bcode_session_search::SessionSearchQuery::Text {
                mode: bcode_session_search::TextMatchMode::Phrase,
                ..
            }
        ));
        assert_eq!(
            request.sort,
            bcode_session_search::SessionSearchSort::NewestFirst
        );
        assert_eq!(
            policy.execution_class,
            bcode_session_search::SessionSearchExecutionClass::Deep
        );

        let hit = sample_search_result(bcode_session_search::SearchHitHydrationOutcome::Hydrated);
        let step = response(vec![hit.hit.clone()], true, true);
        app.record_search_step(step, vec![hit], "alt+n");
        assert_eq!(
            app.status(),
            "1 match. All indexed content in scope was searched."
        );
        assert_ne!(app.search_preview(), "");
    }

    #[test]
    fn maintenance_controls_require_confirmation_and_retain_cancellable_operations() {
        let mut app = SessionPickerApp::new(Vec::new());
        assert!(!app.confirm_canonical_migration());
        assert!(app.confirm_canonical_migration());
        assert!(!app.confirm_canonical_migration());

        app.set_bulk_migration_operation_id("migration-1".to_owned());
        app.set_search_backfill_operation_id("backfill-1".to_owned());
        assert_eq!(
            app.take_bulk_migration_operation_id().as_deref(),
            Some("migration-1")
        );
        assert!(app.take_bulk_migration_operation_id().is_none());
        assert_eq!(
            app.take_search_backfill_operation_id().as_deref(),
            Some("backfill-1")
        );
    }

    #[test]
    fn filter_matches_only_portable_summary_metadata() {
        let mut session = summary("Visible title", "/workspace/project");
        session.import = Some(bcode_session_models::SessionImportSummary {
            content_digest: None,
            source_id: "opencode".to_owned(),
            source_display_name: "OpenCode".to_owned(),
            external_session_id: "external".to_owned(),
            imported_at_ms: 1,
        });
        assert!(session_matches(&session, "visible"));
        assert!(session_matches(&session, &session.id.to_string()));
        assert!(session_matches(&session, "workspace/project"));
        assert!(session_matches(&session, "opencode"));
        assert!(!session_matches(&session, "parent title"));
        assert!(!session_matches(&session, "transcript-only-term"));
        assert!(!session_matches(&session, "external"));
    }
}
