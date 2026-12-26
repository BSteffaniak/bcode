//! The UI's state per area: the catalog, the runs and the editor.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use bcode_workflow_models::{CatalogEntry, Format, RunGraph, RunId, Severity, StepKey, Workflow};
use bcode_workflow_ui_models::{
    CatalogSnapshot, PersonRequest, RunList, RunSnapshot, RunSummary, SessionGlance, SignalTarget,
};
use bmux_text_edit::TextEditBuffer;
use bmux_tui_components::plane::{ConnectorFlow, PlaneEditor, PlaneEditorConfig};
use bmux_tui_components::selectable_list::SelectableListState;
use bmux_tui_components::tab_bar::TabBarState;
use bmux_tui_components::text_input::TextInputState;

use crate::form::FormModel;
use crate::graph::{GraphView, Motion};
use crate::live::Live;

/// The UI's areas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Area {
    /// The catalog, an outline preview and launching.
    Discover,
    /// The run list and a live run.
    Runs,
    /// The definition editor.
    Author,
}

impl Area {
    /// Every area, in tab order.
    pub const ALL: [Self; 3] = [Self::Discover, Self::Runs, Self::Author];

    /// The tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Discover => "Discover",
            Self::Runs => "Runs",
            Self::Author => "Author",
        }
    }

    /// Position in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Discover => 0,
            Self::Runs => 1,
            Self::Author => 2,
        }
    }
}

/// The three panes every area has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pane {
    /// The list on the left.
    List,
    /// The plane in the middle.
    Plane,
    /// The inspector on the right.
    Inspector,
}

impl Pane {
    /// Every pane, in focus order.
    pub const ALL: [Self; 3] = [Self::List, Self::Plane, Self::Inspector];

    /// The page label (narrow layouts show one pane at a time).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::List => "List",
            Self::Plane => "Graph",
            Self::Inspector => "Inspector",
        }
    }
}

/// Which catalog entries the list shows by readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadinessFilter {
    /// Every entry.
    #[default]
    All,
    /// Entries that can start.
    Runnable,
    /// Entries that cannot start (invalid, ambiguous or shadowed) or carry warnings or errors.
    Problems,
}

impl ReadinessFilter {
    /// The next filter in the cycle.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Runnable,
            Self::Runnable => Self::Problems,
            Self::Problems => Self::All,
        }
    }

    /// Whether `entry` passes.
    #[must_use]
    pub fn admits(self, entry: &CatalogEntry) -> bool {
        match self {
            Self::All => true,
            Self::Runnable => entry.readiness.is_runnable(),
            Self::Problems => {
                !entry.readiness.is_runnable()
                    || entry
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.severity != Severity::Info)
            }
        }
    }

    /// Label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Runnable => "runnable",
            Self::Problems => "problems",
        }
    }
}

/// A list's selection and whether to reveal it on the next frame.
#[derive(Debug)]
pub struct ListCursor {
    /// The list's state.
    pub state: Cell<SelectableListState>,
    /// Scroll the selection into view on the next frame.
    pub reveal: Cell<bool>,
}

impl Default for ListCursor {
    fn default() -> Self {
        Self {
            state: Cell::new(SelectableListState::new(None)),
            reveal: Cell::new(false),
        }
    }
}

impl ListCursor {
    /// The selected index.
    #[must_use]
    pub const fn selected(&self) -> Option<usize> {
        self.state.get().selected()
    }

    /// Select `index` (clamped to `len`) and reveal it.
    pub fn select(&self, index: Option<usize>, len: usize) {
        let index = index.filter(|_| len > 0).map(|i| i.min(len - 1));
        let mut state = self.state.get();
        state.set_selected(index);
        state.set_focused(index);
        self.state.set(state);
        self.reveal.set(true);
    }

    /// Move the selection by `delta` within `len` items.
    pub fn step(&self, delta: isize, len: usize) {
        let current = self.selected().unwrap_or(0);
        let next = current.saturating_add_signed(delta);
        self.select(Some(next), len);
    }
}

/// Discover's state.
#[derive(Debug, Default)]
pub struct Catalog {
    /// The followed catalog.
    pub live: Live<CatalogSnapshot>,
    /// The list cursor.
    pub cursor: ListCursor,
    /// The search text.
    pub search: RefCell<TextInputState>,
    /// The search box has focus.
    pub searching: bool,
    /// The readiness filter.
    pub readiness: ReadinessFilter,
    /// The source filter (`None` for every source).
    pub source: Option<String>,
    /// The outline preview.
    pub preview: GraphView,
    /// The entry the preview shows.
    pub previewed: Option<String>,
}

impl Catalog {
    /// A catalog state with `motion`.
    #[must_use]
    pub fn new(motion: Motion) -> Self {
        Self {
            search: RefCell::new(TextInputState::new(TextEditBuffer::from_text(""))),
            preview: GraphView::new(motion),
            ..Self::default()
        }
    }

    /// The search text.
    #[must_use]
    pub fn query(&self) -> String {
        self.search.borrow().buffer().text().to_owned()
    }

    /// The entries the filters and search admit, in catalog order.
    #[must_use]
    pub fn visible(&self) -> Vec<&CatalogEntry> {
        let query = self.query().to_lowercase();
        self.live.snapshot().map_or_default(|snapshot| {
            snapshot
                .entries()
                .iter()
                .filter(|entry| self.readiness.admits(entry))
                .filter(|entry| {
                    self.source
                        .as_ref()
                        .is_none_or(|s| &snapshot.source_of(entry) == s)
                })
                .filter(|entry| {
                    query.is_empty()
                        || entry.name.to_lowercase().contains(&query)
                        || entry
                            .description()
                            .is_some_and(|d| d.to_lowercase().contains(&query))
                })
                .collect()
        })
    }

    /// The selected entry.
    #[must_use]
    pub fn selected(&self) -> Option<&CatalogEntry> {
        let visible = self.visible();
        self.cursor
            .selected()
            .and_then(|index| visible.get(index).copied())
    }

    /// Where `entry` came from, as [`CatalogSnapshot::source_of`] names it.
    #[must_use]
    pub fn source_of(&self, entry: &CatalogEntry) -> String {
        self.live
            .snapshot()
            .map_or_else(String::new, |snapshot| snapshot.source_of(entry))
    }

    /// Every source in the catalog, sorted.
    #[must_use]
    pub fn sources(&self) -> Vec<String> {
        let mut sources: Vec<String> = self
            .live
            .snapshot()
            .map_or_default(|s| s.entries().iter().map(|e| s.source_of(e)).collect());
        sources.sort();
        sources.dedup();
        sources
    }

    /// Cycle the source filter through every source, then all.
    pub fn cycle_source(&mut self) {
        let sources = self.sources();
        self.source = self.source.as_ref().map_or_else(
            || sources.first().cloned(),
            |current| {
                sources
                    .iter()
                    .position(|s| s == current)
                    .and_then(|p| sources.get(p + 1).cloned())
            },
        );
        self.cursor.select(Some(0), self.visible().len());
    }

    /// The outline of the selected entry: the catalog's, or one projected from its definition.
    #[must_use]
    pub fn selected_outline(&self) -> Option<(String, RunGraph)> {
        let entry = self.selected()?;
        let graph = entry.outline.clone().or_else(|| {
            entry
                .workflow()
                .as_ref()
                .map(bcode_workflow_models::outline)
        })?;
        Some((entry.name.clone(), graph))
    }
}

/// One run being watched.
#[derive(Debug)]
pub struct RunView {
    /// The run.
    pub run_id: RunId,
    /// Its followed snapshot.
    pub live: Live<RunSnapshot>,
    /// Its plane.
    pub graph: GraphView,
}

/// The run list and the open run.
#[derive(Debug, Default)]
pub struct Runs {
    /// The followed run list.
    pub live: Live<RunList>,
    /// The list cursor.
    pub cursor: ListCursor,
    /// The run on the plane.
    pub open: Option<RunView>,
    /// The latest glance at the selected agent step's session.
    pub glance: Glance,
    /// The requests the selected blocked agent step's session waits on.
    pub requests: Requests,
}

/// The requests a blocked agent step's session waits on a person for, refreshed while that
/// step is selected and blocked.
#[derive(Debug, Default)]
pub struct Requests {
    /// The session asked about.
    pub session: Option<String>,
    /// The latest answer, or why there is none.
    pub latest: Option<Result<Vec<PersonRequest>, String>>,
    /// A request is on its way.
    pub in_flight: bool,
}

/// The Session tab's view of an agent step's session, refreshed while the tab shows it.
#[derive(Debug, Default)]
pub struct Glance {
    /// The session glanced at.
    pub session: Option<String>,
    /// The latest answer, or why there is none.
    pub latest: Option<Result<SessionGlance, String>>,
    /// A request is on its way.
    pub in_flight: bool,
}

impl Runs {
    /// The listed runs.
    #[must_use]
    pub fn runs(&self) -> &[RunSummary] {
        self.live
            .snapshot()
            .map_or(&[], |list| list.runs.as_slice())
    }

    /// The selected run.
    #[must_use]
    pub fn selected(&self) -> Option<&RunSummary> {
        self.cursor
            .selected()
            .and_then(|index| self.runs().get(index))
    }

    /// The open run's latest snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Option<&RunSnapshot> {
        self.open.as_ref().and_then(|open| open.live.snapshot())
    }
}

/// A definition to open in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// The definition.
    pub workflow: Workflow,
    /// Where it was read from.
    pub path: Option<PathBuf>,
    /// It is shown but not edited, as its source is not a definition file.
    pub read_only: bool,
}

impl Document {
    /// The definition of `entry`, when it has one. A script's is a projection of its source,
    /// which the editor cannot write, so it is read-only.
    #[must_use]
    pub fn of(entry: &CatalogEntry) -> Option<Self> {
        Some(Self {
            workflow: entry.workflow()?,
            path: entry.path.clone().map(PathBuf::from),
            read_only: !is_editable(entry),
        })
    }
}

/// Whether the editor can write the definition of `entry` back to where it came from.
#[must_use]
pub fn is_editable(entry: &CatalogEntry) -> bool {
    entry.language.is_none()
        && entry.path.as_deref().is_none_or(|path| {
            Path::new(path)
                .extension()
                .and_then(|extension| extension.to_str())
                .and_then(Format::from_extension)
                .is_some()
        })
}

/// What the user asked for while the editor had unsaved changes; it waits for their answer.
#[derive(Debug)]
pub enum Leaving {
    /// Leave the UI.
    Quit,
    /// Open another definition in the editor.
    Open(Box<Document>),
}

/// The editor's state.
#[derive(Debug)]
pub struct Author {
    /// The definition being edited.
    pub workflow: Option<Workflow>,
    /// Where it was read from (and is saved to).
    pub path: Option<PathBuf>,
    /// The definition is shown but not edited.
    pub read_only: bool,
    /// Unsaved changes exist.
    pub dirty: bool,
    /// Edits so far, of every definition opened. Tells whether a finished save wrote what is
    /// shown now.
    pub edits: u64,
    /// [`Self::edits`] when the definition was opened.
    pub opened: u64,
    /// A save is running.
    pub saving: bool,
    /// The plane.
    pub graph: GraphView,
    /// Move and connect gestures.
    pub editor: PlaneEditor,
    /// The step list cursor.
    pub cursor: ListCursor,
}

impl Author {
    /// An empty editor with `motion`.
    #[must_use]
    pub fn new(motion: Motion) -> Self {
        Self {
            workflow: None,
            path: None,
            read_only: false,
            dirty: false,
            edits: 0,
            opened: 0,
            saving: false,
            graph: GraphView::new(motion),
            editor: PlaneEditor::new(PlaneEditorConfig {
                move_items: true,
                connect: true,
                flow: ConnectorFlow::LeftToRight,
                resize: None,
            }),
            cursor: ListCursor::default(),
        }
    }

    /// Replace the definition with `document`, without unsaved changes.
    pub fn open(&mut self, document: Document) {
        self.workflow = Some(document.workflow);
        self.path = document.path;
        self.read_only = document.read_only;
        self.dirty = false;
        self.edits += 1;
        self.opened = self.edits;
        self.graph.clear();
    }

    /// Note that the definition changed.
    pub const fn edited(&mut self) {
        self.dirty = true;
        self.edits += 1;
    }

    /// Note that the definition as it was after `edits` edits is stored at `path`. Later edits
    /// stay unsaved, and a definition opened since is left alone.
    pub fn saved(&mut self, edits: u64, path: PathBuf) {
        if edits < self.opened {
            return;
        }
        self.path = Some(path);
        self.dirty = self.edits != edits;
    }

    /// The top-level step keys, in definition order.
    #[must_use]
    pub fn step_keys(&self) -> Vec<String> {
        self.workflow
            .as_ref()
            .map_or_default(|w| w.steps.iter().map(|s| s.key.clone()).collect())
    }

    /// The selected top-level step's key (from the plane's selection).
    #[must_use]
    pub fn selected_step(&self) -> Option<String> {
        let key = self.graph.selection()?.key();
        let workflow = self.workflow.as_ref()?;
        workflow
            .steps
            .iter()
            .find(|step| step.key == key.as_str())
            .map(|step| step.key.clone())
    }
}

/// A form open in the inspector, and what submitting it does.
#[derive(Debug)]
pub enum Modal {
    /// Start a run of `definition` with the form's value as input.
    Launch {
        /// The catalog entry.
        definition: String,
        /// The form.
        form: FormModel,
    },
    /// Deliver the form's value to a gate.
    Signal {
        /// The gate.
        target: SignalTarget,
        /// The form.
        form: FormModel,
    },
    /// Apply the form's fields to a step.
    EditStep {
        /// The step.
        key: StepKey,
        /// The form.
        form: FormModel,
    },
}

impl Modal {
    /// The form.
    #[must_use]
    pub const fn form(&self) -> &FormModel {
        match self {
            Self::Launch { form, .. } | Self::Signal { form, .. } | Self::EditStep { form, .. } => {
                form
            }
        }
    }

    /// The form, to edit.
    pub const fn form_mut(&mut self) -> &mut FormModel {
        match self {
            Self::Launch { form, .. } | Self::Signal { form, .. } | Self::EditStep { form, .. } => {
                form
            }
        }
    }
}

/// The inspector's tab per area and its row cursor.
#[derive(Debug, Default)]
pub struct Inspector {
    /// The selected tab of each area, by [`Area::index`].
    pub tabs: [usize; 3],
    /// The tab bar's state.
    pub tab_bar: RefCell<TabBarState>,
    /// The row cursor.
    pub cursor: ListCursor,
}
