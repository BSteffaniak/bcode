//! What one frame shows, built from state before the tree borrows it.

use bcode_workflow_models::Timestamp;
use bcode_workflow_ui_models::{FeedState, RunSummary};
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, TrailingAlign, TrailingPlacement};
use bmux_tui_components::key_hint_bar::KeyHint;
use bmux_tui_components::selectable_list::SelectableListItem;
use bmux_tui_components::tab_bar::TabItem;

use crate::app::{Toast, WorkflowUi};
use crate::inspector::{self, InspectorContext, Row};
use crate::keymap::Action;
use crate::live::{Live, Phase};
use crate::state::{Area, Pane};
use crate::styles::{entry_glyph, run_glyph};

/// Responsive layout classes, by the terminal cells available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SizeClass {
    /// Too small for anything but a notice.
    Tiny,
    /// One pane at a time, switched as pages.
    Narrow,
    /// The list and inspector stacked beside the plane.
    Medium,
    /// List, plane and inspector side by side.
    Wide,
}

impl SizeClass {
    /// Narrowest width for a pane layout.
    pub const NARROW_MIN: u16 = 24;
    /// Lowest height for a pane layout.
    pub const HEIGHT_MIN: u16 = 8;
    /// Narrowest width for the stacked two-column layout.
    pub const MEDIUM_MIN: u16 = 72;
    /// Narrowest width for three columns.
    pub const WIDE_MIN: u16 = 120;

    /// The class of a `width` × `height` area.
    #[must_use]
    pub const fn of(width: u16, height: u16) -> Self {
        if width < Self::NARROW_MIN || height < Self::HEIGHT_MIN {
            Self::Tiny
        } else if width < Self::MEDIUM_MIN {
            Self::Narrow
        } else if width < Self::WIDE_MIN {
            Self::Medium
        } else {
            Self::Wide
        }
    }
}

/// Owned content of one frame.
pub struct Frame<'a> {
    /// The layout class.
    pub class: SizeClass,
    /// Area tabs.
    pub area_tabs: Vec<TabItem<'static>>,
    /// Page tabs (narrow layouts).
    pub page_tabs: Vec<TabItem<'static>>,
    /// The header badge: the feed's state, or in the editor whether changes are unsaved.
    pub badge: Line,
    /// A message under the body.
    pub status: Option<Line>,
    /// Key hints for the focus.
    pub key_hints: Vec<KeyHint<'a>>,
    /// The list's title.
    pub list_title: String,
    /// The list's rows.
    pub list_items: Vec<SelectableListItem>,
    /// What an empty list says.
    pub list_empty: String,
    /// The catalog filters.
    pub filter_line: Option<Line>,
    /// The catalog search text.
    pub query: String,
    /// The plane's title.
    pub plane_title: String,
    /// What the plane shows instead of a graph.
    pub plane_empty: Option<(String, Vec<Line>)>,
    /// Inspector tabs.
    pub inspector_tabs: Vec<TabItem<'static>>,
    /// Inspector rows.
    pub rows: Vec<Row>,
    /// Inspector rows as list items.
    pub row_items: Vec<SelectableListItem>,
    /// The form's key hint line.
    pub form_hint: Line,
}

fn feed_badge<T>(ui: &WorkflowUi, label: &str, live: &Live<T>) -> Line {
    let styles = &ui.styles;
    let (text, style) = match live.phase() {
        Phase::Loading => (format!("{label}: loading…"), styles.muted()),
        Phase::Failed(error) => (format!("{label}: unavailable ({error})"), styles.error()),
        Phase::Ready => {
            let state = live.state();
            let text = state.reason().map_or_else(
                || format!("{label}: {}", state.label()),
                |reason| format!("{label}: {} ({reason})", state.label()),
            );
            (text, styles.feed(state))
        }
    };
    let glyph = match live.state() {
        FeedState::Live => "● ",
        FeedState::Stale { .. } => "◌ ",
        FeedState::Disconnected { .. } => "✗ ",
        FeedState::Resynchronizing => "↻ ",
    };
    Line::from_spans(vec![
        Span::styled(glyph, style),
        Span::styled(text, style),
        Span::raw(" "),
    ])
}

const fn hint_label(action: Action) -> &'static str {
    match action {
        Action::Quit => "quit",
        Action::NextPane => "pane",
        Action::Open => "open",
        Action::Search => "search",
        Action::FilterReadiness => "filter",
        Action::Fold => "fold",
        Action::Inspect => "inspect",
        Action::Overview => "fit",
        Action::Lineage => "lineage",
        Action::Activate => "run",
        Action::TabNext => "tab",
        Action::Launch => "run…",
        Action::Edit | Action::EditStep => "edit",
        Action::Approve => "approve",
        Action::OpenInbox => "inbox",
        Action::Deny => "deny",
        Action::AbortRun => "abort run",
        Action::AddStep => "add",
        Action::RemoveStep => "remove",
        Action::Save => "save",
        Action::Submit => "submit",
        Action::Cancel => "cancel",
        Action::NextField => "next field",
        Action::Discard => "discard them; any other key keeps them",
        _ => "",
    }
}

fn hinted(ui: &WorkflowUi) -> Vec<Action> {
    if ui.leaving.is_some() {
        return vec![Action::Discard];
    }
    if ui.modal.is_some() || ui.catalog.searching {
        return vec![Action::Submit, Action::Cancel, Action::NextField];
    }
    let mut actions = match ui.focus {
        Pane::List => vec![Action::Open, Action::Search, Action::FilterReadiness],
        Pane::Plane => vec![
            Action::Inspect,
            Action::Fold,
            Action::Overview,
            Action::Lineage,
        ],
        Pane::Inspector => vec![Action::Activate, Action::TabNext],
    };
    if ui.area != Area::Discover {
        actions.retain(|a| !matches!(a, Action::Search | Action::FilterReadiness));
    }
    actions.extend(match ui.area {
        Area::Discover => vec![Action::Launch, Action::Edit],
        Area::Runs => {
            let blocked = ui
                .runs
                .open
                .as_ref()
                .and_then(|open| open.live.snapshot())
                .is_some_and(|snapshot| snapshot.summary.blocked_on_person > 0);
            let mut actions = vec![Action::Approve, Action::Deny];
            if blocked {
                actions.push(Action::OpenInbox);
            }
            actions.push(Action::AbortRun);
            actions
        }
        Area::Author if ui.author.read_only => Vec::new(),
        Area::Author => vec![
            Action::AddStep,
            Action::RemoveStep,
            Action::EditStep,
            Action::Save,
        ],
    });
    actions.extend([Action::NextPane, Action::Quit]);
    actions
}

/// The question whether to leave the edited definition, while it waits for its answer.
fn leaving_question(ui: &WorkflowUi) -> Option<Toast> {
    ui.leaving.as_ref()?;
    let name = ui
        .author
        .workflow
        .as_ref()
        .map_or("The definition", |workflow| workflow.name.as_str());
    let state = if ui.author.dirty {
        "has unsaved changes"
    } else {
        "is saved now"
    };
    Some(Toast {
        text: format!("{name} {state}"),
        error: ui.author.dirty,
    })
}

impl<'a> Frame<'a> {
    /// Build the frame for `ui` at `width` × `height`.
    #[must_use]
    pub fn new(ui: &'a WorkflowUi, width: u16, height: u16) -> Self {
        let class = SizeClass::of(width, height);
        let styles = &ui.styles;
        let now = ui.host.now();
        let area_tabs = Area::ALL
            .iter()
            .map(|area| TabItem::new(area.label(), area.label()))
            .collect();
        let page_tabs = Pane::ALL
            .iter()
            .map(|pane| TabItem::new(pane.label(), pane.label()))
            .collect();
        let badge = match ui.area {
            Area::Discover => feed_badge(ui, "catalog", &ui.catalog.live),
            Area::Runs => ui.runs.open.as_ref().map_or_else(
                || feed_badge(ui, "runs", &ui.runs.live),
                |open| feed_badge(ui, "run", &open.live),
            ),
            Area::Author => Line::from_spans(vec![Span::styled(
                if ui.author.read_only {
                    "read-only "
                } else if ui.author.dirty {
                    "● unsaved changes "
                } else {
                    ""
                },
                styles.accent(),
            )]),
        };
        let question = leaving_question(ui);
        let status = question.as_ref().or(ui.toast.as_ref()).map(|toast| {
            let style = if toast.error {
                styles.error()
            } else {
                styles.muted()
            };
            Line::from_spans(vec![Span::styled(toast.text.clone(), style)])
        });
        let key_hints = hinted(ui)
            .into_iter()
            .filter_map(|action| {
                let key = ui.hint_keys.get(&action)?;
                let label = if action == Action::Discard && !ui.author.dirty {
                    "leave; any other key stays"
                } else {
                    hint_label(action)
                };
                Some(KeyHint::new(key.as_str(), label))
            })
            .collect();
        let (list_title, list_items, list_empty) = list_content(ui, now);
        let filter_line = (ui.area == Area::Discover).then(|| {
            Line::from_spans(vec![Span::styled(
                format!(
                    "{} · {}",
                    ui.catalog.readiness.label(),
                    ui.catalog.source.as_deref().unwrap_or("every source")
                ),
                styles.muted(),
            )])
        });
        let (plane_title, plane_empty) = plane_content(ui);
        let (inspector_tabs, rows, row_items) = inspector_content(ui, now);
        let form_hint = Line::from_spans(vec![Span::styled(
            [Action::Submit, Action::Cancel, Action::NextField]
                .iter()
                .filter_map(|a| {
                    ui.hint_keys
                        .get(a)
                        .map(|key| format!("{key} {}", hint_label(*a)))
                })
                .collect::<Vec<_>>()
                .join(" · "),
            styles.muted(),
        )]);
        Self {
            class,
            area_tabs,
            page_tabs,
            badge,
            status,
            key_hints,
            list_title,
            list_items,
            list_empty,
            filter_line,
            query: ui.catalog.query(),
            plane_title,
            plane_empty,
            inspector_tabs,
            rows,
            row_items,
            form_hint,
        }
    }
}

/// The left list's title, rows and empty text for the area shown.
fn list_content(ui: &WorkflowUi, now: Timestamp) -> (String, Vec<SelectableListItem>, String) {
    let styles = &ui.styles;
    let trailing = TrailingPlacement::new(TrailingAlign::Right);
    match ui.area {
        Area::Discover => {
            let items = ui
                .catalog
                .visible()
                .into_iter()
                .enumerate()
                .map(|(index, entry)| {
                    SelectableListItem::rich(
                        index.to_string(),
                        Line::from_spans(vec![
                            Span::styled(format!("{} ", entry_glyph(entry)), styles.entry(entry)),
                            Span::styled(entry.name.clone(), styles.text()),
                        ]),
                    )
                    .trailing(
                        Line::from_spans(vec![Span::styled(
                            ui.catalog.source_of(entry),
                            styles.muted(),
                        )]),
                        trailing,
                    )
                })
                .collect();
            let empty = match ui.catalog.live.phase() {
                Phase::Loading => "Loading the catalog…".to_owned(),
                Phase::Failed(error) => format!("The catalog is unavailable: {error}"),
                Phase::Ready => "No workflow matches.".to_owned(),
            };
            ("Workflows".to_owned(), items, empty)
        }
        Area::Runs => {
            let items = ui
                .runs
                .runs()
                .iter()
                .enumerate()
                .map(|(index, run)| run_item(ui, index, run, now))
                .collect();
            let empty = match ui.runs.live.phase() {
                Phase::Loading => "Loading runs…".to_owned(),
                Phase::Failed(error) => format!("Runs are unavailable: {error}"),
                Phase::Ready => "No runs yet. Start one from Discover.".to_owned(),
            };
            ("Runs".to_owned(), items, empty)
        }
        Area::Author => {
            let workflow = ui.author.workflow.as_ref();
            let items = workflow.map_or_default(|w| {
                w.steps
                    .iter()
                    .enumerate()
                    .map(|(index, step)| {
                        SelectableListItem::rich(
                            index.to_string(),
                            Line::from_spans(vec![Span::styled(step.key.clone(), styles.text())]),
                        )
                        .trailing(
                            Line::from_spans(vec![Span::styled(step.kind.name(), styles.muted())]),
                            trailing,
                        )
                    })
                    .collect()
            });
            let title = workflow.map_or_else(|| "Steps".to_owned(), |w| w.name.clone());
            (title, items, "No steps.".to_owned())
        }
    }
}

/// The inspector's tabs and rows for the area shown.
fn inspector_content(
    ui: &WorkflowUi,
    now: Timestamp,
) -> (Vec<TabItem<'static>>, Vec<Row>, Vec<SelectableListItem>) {
    let styles = &ui.styles;
    let tab = ui.inspector.tabs[ui.area.index()];
    let inspector_tabs = inspector::tabs(ui.area)
        .iter()
        .map(|label| TabItem::new(label, label))
        .collect();
    let rows = inspector::rows(&InspectorContext {
        area: ui.area,
        tab,
        styles,
        catalog: &ui.catalog,
        runs: &ui.runs,
        author: &ui.author,
        now,
    });
    let row_items = rows
        .iter()
        .enumerate()
        .map(|(index, row)| SelectableListItem::rich(index.to_string(), row.line.clone()))
        .collect();
    (inspector_tabs, rows, row_items)
}

fn run_item(ui: &WorkflowUi, index: usize, run: &RunSummary, now: Timestamp) -> SelectableListItem {
    let styles = &ui.styles;
    let mut spans = vec![
        Span::styled(
            format!("{} ", run_glyph(run.status)),
            styles.run_status(run.status),
        ),
        Span::styled(run.definition.name.clone(), styles.text()),
    ];
    if run.open_gates > 0 {
        spans.push(Span::styled(
            format!(" ◐{}", run.open_gates),
            styles.warning(),
        ));
    }
    if run.blocked_on_person > 0 {
        spans.push(Span::styled(
            format!(" ⚠{}", run.blocked_on_person),
            styles.warning(),
        ));
    }
    SelectableListItem::rich(index.to_string(), Line::from_spans(spans)).trailing(
        Line::from_spans(vec![Span::styled(
            inspector::age(now.since(run.created_at)),
            styles.muted(),
        )]),
        TrailingPlacement::new(TrailingAlign::Right),
    )
}

fn empty(title: &str, body: &[&str], style: Style) -> (String, Vec<Line>) {
    (
        title.to_owned(),
        body.iter()
            .map(|line| Line::from_spans(vec![Span::styled((*line).to_owned(), style)]))
            .collect(),
    )
}

fn plane_content(ui: &WorkflowUi) -> (String, Option<(String, Vec<Line>)>) {
    let muted = ui.styles.muted();
    let has_nodes = |graph: &crate::graph::GraphView| {
        graph.plane().is_some_and(|plane| !plane.placed.is_empty())
    };
    match ui.area {
        Area::Discover => {
            let title = ui
                .catalog
                .previewed
                .clone()
                .map_or_else(|| "Outline".to_owned(), |name| format!("Outline · {name}"));
            let content = match ui.catalog.live.phase() {
                Phase::Loading => Some(empty("Loading the catalog…", &[], muted)),
                Phase::Failed(error) => Some(empty("The catalog is unavailable", &[error], muted)),
                Phase::Ready if ui.catalog.selected().is_none() => {
                    Some(empty("Select a workflow", &[], muted))
                }
                Phase::Ready if !has_nodes(&ui.catalog.preview) => {
                    Some(empty("No steps to outline", &[], muted))
                }
                Phase::Ready => None,
            };
            (title, content)
        }
        Area::Runs => ui.runs.open.as_ref().map_or_else(
            || ("Run".to_owned(), Some(empty("Select a run", &[], muted))),
            |open| {
                let title = format!("Run {}", open.run_id);
                let content = match open.live.phase() {
                    Phase::Loading => Some(empty("Loading the run…", &[], muted)),
                    Phase::Failed(error) => Some(empty("Cannot follow this run", &[error], muted)),
                    Phase::Ready if !has_nodes(&open.graph) => Some(empty(
                        "No tasks yet",
                        &["The run has not planned any step."],
                        muted,
                    )),
                    Phase::Ready => None,
                };
                (title, content)
            },
        ),
        Area::Author => {
            let content = match &ui.author.workflow {
                None => Some(empty(
                    "Nothing to edit",
                    &["Edit a workflow from Discover."],
                    muted,
                )),
                Some(workflow) if workflow.steps.is_empty() => {
                    Some(empty("No steps yet", &["Add one to start."], muted))
                }
                Some(_) if !has_nodes(&ui.author.graph) => Some(empty("No steps yet", &[], muted)),
                Some(_) => None,
            };
            ("Editor".to_owned(), content)
        }
    }
}
