//! TUI session picker state.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

// Presentation state only: never persisted to configuration or user state.
static ALL_DIRECTORIES: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub static SCOPE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_session_models::{SessionId, SessionSummary};
use bcode_session_search::continuation::SearchRun;
use bcode_session_search::{
    HydratedSessionSearchHit, SessionSearchPlanPolicy, SessionSearchRequest,
};
use bcode_session_view::navigation::{SessionNavigationKey, SessionTreeRow, project_session_tree};
use bmux_tui::prelude::Line as ListItem;
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::style::Modifier;
use bmux_tui_components::selectable_list::SelectableListState as ListState;
use bmux_tui_components::text_input::TextInputState;

use super::filtered_list::FilteredListState;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogSelection {
    FollowTop,
    PreserveIdentity,
}

/// Session picker state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerApp {
    sessions: Vec<SessionSummary>,
    catalog_scope: CatalogScope,
    catalog_cursor: Option<bcode_session_models::SessionCatalogCursor>,
    catalog_next_cursor: Option<bcode_session_models::SessionCatalogCursor>,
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
    // Automatic discovery follows the first row until explicit session navigation.
    catalog_selection: CatalogSelection,
    list_area: Option<bmux_tui::geometry::Rect>,
    status: String,
    empty_message: String,
    last_import: Option<(SessionSummary, Vec<bcode_ipc::SessionImportWarning>)>,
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
        Self {
            sessions,
            filter: super::text_input_flow::empty_state(),
            rename: super::text_input_flow::empty_state(),
            list,
            catalog_selection: CatalogSelection::FollowTop,
            status: "Select a session or press Ctrl-N to create one".to_owned(),
            empty_message: "No matching sessions. Press Ctrl-N to create a new session.".to_owned(),
            last_import: None,
            list_area: None,
            catalog_cursor: None,
            catalog_next_cursor: None,
            catalog_scope: CatalogScope::Directory,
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
        }
    }

    /// Open a picker with this process's remembered discovery scope.
    #[must_use]
    pub fn remembered(sessions: Vec<SessionSummary>) -> Self {
        let mut app = Self::new(sessions);
        app.catalog_scope = if ALL_DIRECTORIES.load(Ordering::Relaxed) {
            CatalogScope::AllDirectories
        } else {
            CatalogScope::Directory
        };
        app.refresh_filter();
        app
    }

    /// Whether discovery includes all working directories.
    #[must_use]
    pub const fn all_directories(&self) -> bool {
        matches!(self.catalog_scope, CatalogScope::AllDirectories)
    }

    /// Change discovery scope without losing the query or retaining stale rows.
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
        self.restart_catalog();
        self.sessions.clear();
        self.child_loaded.clear();
        self.child_watch_windows.clear();
        self.child_watch_relationships.clear();
        self.expanded.clear();
        self.tree_rows.clear();
        self.child_cursors.clear();
        self.refresh_filter();
        self.set_loading_status("Loading sessions…".to_owned());
        true
    }

    /// Whether the current candidate window has a continuation, even when empty.
    #[must_use]
    pub const fn has_catalog_continuation(&self) -> bool {
        self.catalog_next_cursor.is_some()
    }

    /// Current bounded catalog page cursor.
    #[must_use]
    pub const fn catalog_cursor(&self) -> Option<&bcode_session_models::SessionCatalogCursor> {
        self.catalog_cursor.as_ref()
    }

    /// Apply continuation, including for an empty filtered page.
    pub fn set_catalog_next_cursor(
        &mut self,
        cursor: Option<bcode_session_models::SessionCatalogCursor>,
    ) {
        self.catalog_next_cursor = cursor;
    }

    /// Advance to the next bounded page, discarding resident rows.
    pub fn next_catalog_page(&mut self) -> bool {
        let Some(cursor) = self.catalog_next_cursor.take() else {
            return false;
        };
        self.catalog_cursor = Some(cursor);
        self.replace_sessions(Vec::new());
        self.set_loading_status("Loading next page…".to_owned());
        true
    }

    /// Restart discovery after a query or catalog revision change.
    pub fn restart_catalog(&mut self) {
        self.catalog_cursor = None;
        self.catalog_next_cursor = None;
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

    /// Record the most recent successful external import for the warning panel.
    pub fn set_last_import(
        &mut self,
        import: Option<(SessionSummary, Vec<bcode_ipc::SessionImportWarning>)>,
    ) {
        self.last_import = import;
    }

    /// Return the most recent successful external import, if any.
    #[must_use]
    pub const fn last_import(
        &self,
    ) -> Option<&(SessionSummary, Vec<bcode_ipc::SessionImportWarning>)> {
        self.last_import.as_ref()
    }

    /// Replace metadata, following the first row until the user navigates or starts an action.
    pub fn replace_sessions(&mut self, sessions: Vec<SessionSummary>) {
        let preserve_selection = self.catalog_selection == CatalogSelection::PreserveIdentity
            || matches!(
                self.mode,
                SessionPickerMode::Rename | SessionPickerMode::DeleteConfirm
            );
        let selected = self
            .list
            .selected_source_index()
            .and_then(|index| self.sessions.get(index))
            .map(|session| {
                (
                    session.id,
                    session
                        .location
                        .as_ref()
                        .map(|location| location.location_id.clone()),
                )
            });
        self.sessions = sessions;
        // Transcript results have their own ordering, selection and preview. Catalog
        // updates only supply their canonical titles, not a replacement result list.
        if self.mode == SessionPickerMode::TranscriptSearch {
            return;
        }
        self.refresh_filter();
        if !preserve_selection {
            self.list.select_visible(0);
            return;
        }
        let selected_row = selected.and_then(|selected| {
            self.list.indices().iter().position(|index| {
                let session = &self.sessions[*index];
                session.id == selected.0
                    && session
                        .location
                        .as_ref()
                        .map(|location| location.location_id.as_str())
                        == selected.1.as_deref()
            })
        });
        if let Some(row) = selected_row {
            self.list.select_visible(row);
        } else if matches!(
            self.mode,
            SessionPickerMode::Rename | SessionPickerMode::DeleteConfirm
        ) {
            // Never transfer an in-progress mutation to the row that happens to
            // replace a removed/filtered target in the live catalog.
            self.mode = SessionPickerMode::Filter;
            self.rename = super::text_input_flow::empty_state();
            "Selected session is no longer available; action canceled".clone_into(&mut self.status);
        }
    }

    /// Apply discovery status without overwriting an active search or mutation prompt.
    pub fn set_catalog_status(&mut self, status: &bcode_session_models::SessionCatalogStatus) {
        use bcode_session_models::SessionCatalogStatus;
        if self.mode != SessionPickerMode::Filter {
            return;
        }
        let count = self.sessions.len();
        match status {
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading => {
                self.set_loading_status(format!("{count} sessions; discovering more…"));
            }
            SessionCatalogStatus::Loaded => {
                self.set_status(format!("{count} sessions"));
                self.set_idle_empty_message();
            }
            SessionCatalogStatus::Degraded(message) | SessionCatalogStatus::Failed(message) => {
                self.set_loading_status(format!(
                    "{count} sessions; catalog unavailable: {message}"
                ));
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

    /// Return visible list items.
    #[must_use]
    pub fn list_items(&self, muted: Style, attention: Style) -> Vec<ListItem> {
        if self.mode == SessionPickerMode::TranscriptSearch {
            return self
                .search_results()
                .iter()
                .map(|result| {
                    let title = self
                        .sessions
                        .iter()
                        .find(|session| session.id == result.hit.locator.session_id)
                        .map(SessionSummary::display_title);
                    search_result_item(result, title, muted)
                })
                .collect();
        }
        if self.list.indices().is_empty() {
            return vec![empty_item(&self.empty_message, muted)];
        }
        self.list
            .indices()
            .iter()
            .map(|index| {
                let mut item = session_item(&self.sessions[*index], muted);
                if let Some(count) = self.waiting.get(&self.sessions[*index].id) {
                    item.spans
                        .insert(0, Span::styled(waiting_badge(*count), attention));
                }
                if let Some(row) = self.tree_rows.iter().find(|row| row.source_index == *index) {
                    // Fixed presentation cap, not a semantic tree-depth limit. BMUX clips the
                    // combined prefix/content line together for narrow viewports.
                    let marker = if self
                        .expanded
                        .contains(&SessionNavigationKey::from_summary(&self.sessions[*index]))
                    {
                        "▾"
                    } else {
                        "▸"
                    };
                    let context = if row.detached { "? " } else { "" };
                    let depth = if row.depth > 4 {
                        format!("[{}] ", row.depth)
                    } else {
                        "  ".repeat(row.depth)
                    };
                    item.spans
                        .insert(0, Span::styled(format!("{depth}{marker} {context}"), muted));
                }
                item
            })
            .collect()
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
        if selected && self.mode != SessionPickerMode::TranscriptSearch {
            self.catalog_selection = CatalogSelection::PreserveIdentity;
        }
        if selected && self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
        selected
    }

    /// Enter rename mode for the selected session.
    pub fn start_rename(&mut self) -> bool {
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

    /// Enter delete confirmation mode for the selected session.
    pub fn start_delete_confirmation(&mut self) -> bool {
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
        let id = self.sessions[index].id;
        self.refresh_filter();
        opening.then_some(id)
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

    /// Bounded local loaded windows; aggregate catalogs do not invent relationship scope.
    #[must_use]
    pub(crate) fn child_watch_windows(&self) -> Vec<bcode_session_models::SessionChildQuery> {
        if self.all_directories() {
            Vec::new()
        } else {
            self.child_watch_windows.clone()
        }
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

    /// Recompute filtered sessions after filter edits.
    pub fn refresh_filter(&mut self) {
        if self.all_directories() {
            // Catalog candidate windows are flat: child rows must remain reachable
            // even when their parent is outside this page.
            self.tree_rows.clear();
            self.list
                .replace_indices((0..self.sessions.len()).collect());
            return;
        }
        let query = self.filter.buffer().text().trim().to_ascii_lowercase();
        let matches = (!self.all_directories() && !query.is_empty()).then(|| {
            self.sessions
                .iter()
                .enumerate()
                .filter_map(|(index, session)| session_matches(session, &query).then_some(index))
                .collect::<BTreeSet<_>>()
        });
        let tree = project_session_tree(
            &self.sessions,
            &self.expanded,
            matches.as_ref(),
            self.sessions.len(),
        );
        let filtered_indices = tree.rows.iter().map(|row| row.source_index).collect();
        self.tree_rows = tree.rows;
        self.list.replace_indices(filtered_indices);
    }

    /// Move selection down.
    pub fn select_next(&mut self) {
        if self.mode != SessionPickerMode::TranscriptSearch && !self.list.indices().is_empty() {
            self.catalog_selection = CatalogSelection::PreserveIdentity;
        }
        self.list.select_next();
        if self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
    }

    /// Move selection up.
    pub fn select_previous(&mut self) {
        if self.mode != SessionPickerMode::TranscriptSearch && !self.list.indices().is_empty() {
            self.catalog_selection = CatalogSelection::PreserveIdentity;
        }
        self.list.select_previous();
        if self.mode == SessionPickerMode::TranscriptSearch {
            self.refresh_search_preview();
        }
    }
}

fn search_result_item(
    result: &bcode_session_search::HydratedSessionSearchHit,
    canonical_title: Option<&str>,
    muted: Style,
) -> ListItem {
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

/// Filter prefix that selects sessions by the application that created them.
const ORIGIN_FILTER_PREFIX: &str = "origin:";

/// Split picker filter text into an origin filter (`origin:<app id>`) and free text.
///
/// The remaining words are the catalog text query. An `origin:` token without a value is
/// ignored rather than matching nothing.
#[must_use]
pub fn catalog_query_from_filter(filter: &str) -> bcode_session_models::SessionCatalogQuery {
    let (origin, text) = split_origin_filter(filter);
    bcode_session_models::SessionCatalogQuery {
        text: Some(text),
        origin: origin.map(bcode_session_models::SessionOriginFilter::app),
    }
}

fn split_origin_filter(filter: &str) -> (Option<String>, String) {
    let mut origin = None;
    let mut words = Vec::new();
    for word in filter.split_whitespace() {
        match word.strip_prefix(ORIGIN_FILTER_PREFIX) {
            Some(app_id) if !app_id.is_empty() => origin = Some(app_id.to_ascii_lowercase()),
            Some(_) => {}
            None => words.push(word),
        }
    }
    (origin, words.join(" "))
}

/// The "needs you" badge of a session with `count` pending inbox items.
fn waiting_badge(count: u32) -> String {
    if count == 1 {
        "! needs you  ".to_owned()
    } else {
        format!("! {count} need you  ")
    }
}

fn session_item(session: &SessionSummary, muted: Style) -> ListItem {
    let name = session.display_title();
    let display_name = session.import.as_ref().map_or_else(
        || name.to_owned(),
        |import| {
            if import.imported_at_ms == 0 {
                format!("[{} import] {name}", import.source_id)
            } else {
                format!("[{}] {name}", import.source_id)
            }
        },
    );
    let display_name = match &session.origin {
        Some(origin) => format!("[{}] {display_name}", origin.label()),
        None => display_name,
    };
    let id = session.id.to_string();
    let cwd = display_from_current_dir(&session.working_directory).to_string();
    let mut spans = vec![
        Span::styled(display_name, Style::new().add_modifier(Modifier::BOLD)),
        Span::raw("  ·  "),
        Span::styled(cwd, muted),
    ];
    if let Some(label) = session_location_label(session) {
        spans.push(Span::raw("  ·  "));
        spans.push(Span::styled(label, muted));
    }
    spans.push(Span::raw("  ·  "));
    spans.push(Span::styled(format!("#{}", &id[..8]), muted));
    Line::from_spans(spans)
}

/// Render the owning state location for a session, when aggregated discovery spans more
/// than one location.
///
/// The primary location is not labeled, because labeling every row would be noise in the
/// common single-location case. Ambiguity is always labeled: a session claimed by more than
/// one location cannot be opened until explicit maintenance resolves the conflict, so the
/// picker must say so rather than silently offering one claim.
fn session_location_label(session: &SessionSummary) -> Option<String> {
    let location = session.location.as_ref()?;
    if location.ambiguous {
        return Some("(ambiguous location — needs maintenance)".to_owned());
    }
    if location.primary {
        return None;
    }
    Some(format!(
        "({})",
        location
            .profile
            .clone()
            .unwrap_or_else(|| location.location_id.clone())
    ))
}

fn session_matches(session: &SessionSummary, query: &str) -> bool {
    let (origin, text) = split_origin_filter(query);
    if let Some(app_id) = origin
        && !bcode_session_models::SessionOriginFilter::app(app_id).matches(session.origin.as_ref())
    {
        return false;
    }
    session_text_matches(session, &text)
}

fn session_text_matches(session: &SessionSummary, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    session.display_title().to_ascii_lowercase().contains(query)
        || session.origin.as_ref().is_some_and(|origin| {
            origin.app_id.contains(query) || origin.label().to_ascii_lowercase().contains(query)
        })
        || session.id.to_string().contains(query)
        || session.import.as_ref().is_some_and(|import| {
            import.source_id.to_ascii_lowercase().contains(query)
                || import
                    .source_display_name
                    .to_ascii_lowercase()
                    .contains(query)
        })
        || display_from_current_dir(&session.working_directory)
            .to_string()
            .to_ascii_lowercase()
            .contains(query)
        || session.location.as_ref().is_some_and(|location| {
            location
                .profile
                .as_ref()
                .is_some_and(|profile| profile.to_ascii_lowercase().contains(query))
                || location.location_id.to_ascii_lowercase().contains(query)
        })
}

fn empty_item(message: &str, muted: Style) -> ListItem {
    Line::from_spans(vec![Span::styled(message.to_owned(), muted)])
}

#[cfg(test)]
mod tests {
    #[test]
    fn pushed_picker_window_replaces_loaded_children_and_scope_toggle_discards_watch() {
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
        assert!(picker.set_all_directories(true));
        assert_eq!(
            picker.child_watch_windows(),
            [] as [bcode_session_models::SessionChildQuery; 0]
        );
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
        use super::{SessionPickerApp, Style};
        use std::collections::BTreeMap;
        let waiting = summary("blocked", "/tmp");
        let other = summary("quiet", "/tmp");
        let mut picker = SessionPickerApp::new(vec![waiting.clone(), other]);
        let text = |picker: &SessionPickerApp| {
            picker
                .list_items(Style::new(), Style::new())
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        assert!(text(&picker).iter().all(|row| !row.contains("need")));
        assert!(picker.set_waiting(BTreeMap::from([(waiting.id, 1)])));
        assert!(
            !picker.set_waiting(BTreeMap::from([(waiting.id, 1)])),
            "unchanged"
        );
        let rows = text(&picker);
        let blocked = rows.iter().find(|row| row.contains("blocked")).unwrap();
        assert!(blocked.starts_with("! needs you"), "{blocked}");
        let quiet = rows.iter().find(|row| row.contains("quiet")).unwrap();
        assert!(!quiet.contains("need"), "{quiet}");
        assert!(picker.set_waiting(BTreeMap::from([(waiting.id, 3)])));
        assert!(
            text(&picker)
                .iter()
                .any(|row| row.starts_with("! 3 need you"))
        );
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

    #[test]
    fn scope_toggle_retains_query_clears_rows_and_is_remembered_on_reopen() {
        let _scope_guard = SCOPE_TEST_LOCK.lock().unwrap();
        let mut app = SessionPickerApp::new(vec![summary("東京 👩‍💻", "/tmp/B")]);
        app.filter = super::super::text_input_flow::state_with_text("東京 query".to_owned(), false);
        let initial = app.all_directories();
        assert!(app.set_all_directories(!initial));
        assert_eq!(app.filter().buffer().text(), "東京 query");
        assert_eq!(
            app.sessions,
            [] as [bcode_session_models::SessionSummary; 0]
        );
        assert_eq!(
            SessionPickerApp::remembered(Vec::new()).all_directories(),
            !initial
        );
        assert!(!app.set_all_directories(!initial));
        app.set_all_directories(initial);
    }

    #[test]
    fn global_page_retains_backend_matches_and_children_without_resident_parents() {
        let mut child = summary("child", "/tmp/B");
        child.parent_id = Some(SessionId::new());
        let mut app = SessionPickerApp::new(Vec::new());
        app.catalog_scope = CatalogScope::AllDirectories;
        app.filter = super::super::text_input_flow::state_with_text("backend-only match", false);
        app.replace_sessions(vec![child.clone()]);
        assert_eq!(app.selected_session_id(), Some(child.id));
        assert_eq!(app.list.indices().len(), 1);
    }

    #[test]
    fn empty_page_continuation_is_navigable_and_restart_discards_cursor() {
        let mut app = SessionPickerApp::new(Vec::new());
        let cursor = bcode_session_models::SessionCatalogCursor {
            scope: bcode_session_models::SessionDiscoveryScope::AllWorkingDirectories,
            query: bcode_session_models::SessionCatalogQuery::default(),
            revision: 7,
            location_index: 0,
            after: None,
        };
        app.set_catalog_next_cursor(Some(cursor.clone()));
        assert!(app.has_catalog_continuation());
        assert!(app.next_catalog_page());
        assert_eq!(app.catalog_cursor(), Some(&cursor));
        assert!(!app.next_catalog_page());
        app.restart_catalog();
        assert!(app.catalog_cursor().is_none());
        assert!(!app.has_catalog_continuation());
    }

    #[test]
    fn catalog_loading_follows_top_until_manual_navigation() {
        for scope in [CatalogScope::Directory, CatalogScope::AllDirectories] {
            let oldest = summary("oldest", "/tmp/workspace");
            let newer = summary("newer", "/tmp/workspace");
            let newest = summary("newest", "/tmp/workspace");
            let mut app = SessionPickerApp::new(Vec::new());
            app.catalog_scope = scope;
            app.replace_sessions(vec![oldest.clone()]);
            app.replace_sessions(vec![newer.clone(), oldest.clone()]);
            assert_eq!(app.selected_session_id(), Some(newer.id));
            app.replace_sessions(vec![newest.clone(), newer.clone(), oldest.clone()]);
            assert_eq!(app.selected_session_id(), Some(newest.id));
            app.select_next();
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
        assert!(app.status().contains("discovering"));
        app.set_catalog_status(&SessionCatalogStatus::Degraded("offline source".to_owned()));
        assert!(app.status().contains("offline source"));
        assert!(app.empty_message.contains("offline source"));
        app.set_catalog_status(&SessionCatalogStatus::Loaded);
        assert_eq!(app.status(), "1 sessions");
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

        let text = super::session_item(&app_session, Style::new())
            .spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(text.starts_with("[bdata app] query plan"), "{text}");

        assert!(super::session_matches(&app_session, "origin:bdata"));
        assert!(super::session_matches(&app_session, "origin:bdata query"));
        assert!(!super::session_matches(&app_session, "origin:bdata other"));
        assert!(!super::session_matches(&native, "origin:bdata"));
        assert!(super::session_matches(&app_session, "bdata app"));

        let query = super::catalog_query_from_filter("origin:BData  query plan");
        assert_eq!(query.text.as_deref(), Some("query plan"));
        assert_eq!(
            query.origin,
            Some(bcode_session_models::SessionOriginFilter::app("bdata"))
        );
        assert_eq!(super::catalog_query_from_filter("origin: x").origin, None);
    }

    #[test]
    fn session_filter_matches_location_profile_and_identity() {
        let session = located_summary("unrelated title", Some("bigdrive"), false, false);

        assert!(super::session_matches(&session, "bigdrive"));
        assert!(super::session_matches(&session, "abcd1234"));
        assert!(!super::session_matches(&session, "nomatch"));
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
        let items = app.list_items(Style::new(), Style::new());
        assert_eq!(items.len(), 2);
        let first_text = items[0]
            .spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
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
