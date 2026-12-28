//! The list of machines.
use std::cell::Cell;

use bmux_tui::{
    component::{
        Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutNode,
    },
    composition::{Column, Flex, HitArea},
    event::{Event, EventOutcome},
    paint::PaintCx,
    text::{Line, Span, TrailingAlign, TrailingPlacement},
};
use bmux_tui_components::{
    empty_state::EmptyStateComponent,
    panel_layout::PanelContent,
    scrollbar_layout::ScrollbarAxisLayoutMode,
    selectable_list::{
        SelectableListComponent, SelectableListHighlightPolicy, SelectableListItem,
        SelectableListPolicy, SelectableListState, SelectableListStyles,
    },
    table::{TableAlign, TableColumn, TableComponent, TablePolicy, TableRow},
    text_input_box::{TextInputBoxComponent, TextInputBoxPolicy},
};

use super::{ByWidth, Frame, LIST, TABLE, on_pane};
use crate::{
    app::{Focus, MachinesUi},
    form::TEXT,
    styles::Styles,
};

/// One row, before it is known how much of it fits.
#[derive(Debug)]
pub enum RowView {
    Group { title: Line, first: bool },
    Entry(Box<Entry>),
}

/// A machine or an agent.
#[derive(Debug)]
pub struct Entry {
    /// Mark, symbol and name.
    pub name: Line,
    /// Its state in words.
    pub state: Line,
    /// What it does now.
    pub now: Line,
    /// How long already.
    pub age: Line,
    pub branch: Line,
    /// Time until it stops.
    pub left: Line,
    /// How full its disk is, when that matters.
    pub disk: Line,
}

/// The list for panes that are at least this wide.
#[derive(Debug)]
pub struct TableView {
    pub from_width: u64,
    pub columns: Vec<TableColumn<'static>>,
    pub rows: Vec<TableRow>,
}

/// Cells of the table below which each machine gets two lines instead.
const TABLE_FROM: u64 = 66;

/// The tables, the widest first.
pub fn tables(rows: &[RowView], spaced: bool) -> Vec<TableView> {
    let has_disk = rows
        .iter()
        .any(|row| matches!(row, RowView::Entry(entry) if entry.disk.width() > 0));
    [(104, true), (TABLE_FROM, false)]
        .into_iter()
        .map(|(from_width, branch)| {
            let right = |title, width| {
                TableColumn::new(title)
                    .fixed(width)
                    .align(TableAlign::Right)
            };
            // The names of the groups have room in the narrower one too.
            let (machine, now) = if branch { (5, 7) } else { (1, 1) };
            let mut columns = vec![
                TableColumn::new("  Machine").flex(machine),
                TableColumn::new("State").fixed(10),
                TableColumn::new("Now").flex(now),
                right("For", 3),
            ];
            if branch {
                columns.push(TableColumn::new("Branch").flex(3));
            }
            columns.push(right("Left", 4));
            if has_disk {
                columns.push(right("Disk", 4));
            }
            let empty = columns.len() - 1;
            let rows = rows
                .iter()
                .map(|row| match row {
                    RowView::Group { title, first } => {
                        let mut lines = vec![title.clone()];
                        if spaced && !first {
                            lines.insert(0, Line::default());
                        }
                        let mut cells = vec![lines];
                        cells.extend((0..empty).map(|_| vec![Line::default()]));
                        TableRow::multiline(cells).disabled(true)
                    }
                    RowView::Entry(entry) => {
                        let mut cells = vec![
                            entry.name.clone(),
                            entry.state.clone(),
                            entry.now.clone(),
                            entry.age.clone(),
                        ];
                        if branch {
                            cells.push(entry.branch.clone());
                        }
                        cells.push(entry.left.clone());
                        if has_disk {
                            cells.push(entry.disk.clone());
                        }
                        TableRow::rich(cells)
                    }
                })
                .collect();
            TableView {
                from_width,
                columns,
                rows,
            }
        })
        .collect()
}

/// The same with two lines for each machine.
pub fn items(rows: &[RowView], styles: &Styles) -> Vec<SelectableListItem> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| match row {
            RowView::Group { title, .. } => {
                SelectableListItem::rich(index.to_string(), title.clone()).disabled(true)
            }
            RowView::Entry(entry) => {
                // No head of a column tells what these are.
                let mut left = entry.left.clone();
                if left.width() > 0 {
                    left.push_span(Span::styled(" left", styles.muted()));
                }
                let mut disk = entry.disk.clone();
                if disk.width() > 0 {
                    disk.spans.insert(0, Span::styled("disk ", styles.muted()));
                }
                let mut about = Vec::new();
                for part in [&entry.now, &left, &disk, &entry.branch] {
                    if part.width() > 0 {
                        about.push(Span::styled(
                            if about.is_empty() { "    " } else { " · " },
                            styles.muted(),
                        ));
                        about.extend(part.spans.iter().cloned());
                    }
                }
                let mut trailing = entry.state.spans.clone();
                if entry.age.width() > 0 {
                    trailing.push(Span::raw(" "));
                    trailing.extend(entry.age.spans.iter().cloned());
                }
                trailing.push(Span::raw(" "));
                SelectableListItem::multiline(
                    index.to_string(),
                    vec![entry.name.clone(), Line::from_spans(about)],
                )
                .trailing(
                    Line::from_spans(trailing),
                    TrailingPlacement::new(TrailingAlign::Right).keep_visible(true),
                )
            }
        })
        .collect()
}

pub fn pane<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>) -> PanelContent<'a> {
    let mut column = Column::new();
    if frame.shows_filter {
        column = column.child(HitArea::new(
            "machines.filter",
            TextInputBoxComponent::new("machines.filter.box", TEXT, &ui.filter)
                .placeholder("name, task, branch, provider, state…")
                .single_line(true)
                .policy(
                    TextInputBoxPolicy::field()
                        .focused(ui.focus == Focus::Filter && ui.modal.is_none())
                        .rows(1, Some(1)),
                )
                .chrome(ui.styles.theme.chrome)
                .styles(ui.styles.input),
        ));
    }
    let content: Element<'a> = match &frame.list_empty {
        Some(empty) => Element::new(
            EmptyStateComponent::new("machines.empty", &empty.title)
                .body(&empty.body)
                .actions(&empty.actions)
                .styles(ui.styles.empty),
        ),
        None => Element::new(ByWidth(move |width| rows(ui, frame, width))),
    };
    column = column.flex(Flex::from_element(1, content));
    let mut content = PanelContent::new(frame.list_title.clone(), on_pane(ui, column))
        .tab(crate::panels::Pane::Machines.label())
        .right_title(frame.list_note.clone());
    if let Some(hidden) = &frame.hidden {
        content = content.footer(hidden.clone());
    }
    content
}

fn rows<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>, width: u64) -> Element<'a> {
    let reveal = ui.reveal.get();
    let Some(table) = frame.tables.iter().find(|table| table.from_width <= width) else {
        return list(LIST, &frame.items, &ui.list, frame.list_styles, reveal);
    };
    let rows = table.rows.iter().map(TableRow::height).sum::<u64>() + 1;
    Element::new(Fitting::new(rows, |scrollbar| {
        TableComponent::new(TABLE, &table.columns, &table.rows, &ui.table)
            .policy(TablePolicy {
                // Only when it moved, so that the wheel can scroll away from it.
                auto_scroll_selected: reveal,
                cell_separator: "  ",
                vertical_scrollbar: scrollbar,
                ..TablePolicy::interactive()
            })
            .focus_style(bmux_tui::style::Style::new())
            .styles(frame.table_styles)
    }))
}

/// A list without anything before its rows. `reveal` brings the selected one into view.
pub fn list<'a>(
    id: &'static str,
    items: &'a [SelectableListItem],
    state: &'a Cell<SelectableListState>,
    styles: SelectableListStyles,
    reveal: bool,
) -> Element<'a> {
    let rows = items.iter().map(SelectableListItem::height).sum();
    Element::new(Fitting::new(rows, |scrollbar| {
        Revealed(
            SelectableListComponent::new(id, items, state)
                .policy(
                    SelectableListPolicy {
                        highlight: SelectableListHighlightPolicy::new("", false),
                        ..SelectableListPolicy::interactive()
                    }
                    .scrollbar(scrollbar),
                )
                .styles(styles),
            reveal,
        )
    }))
}

/// Something that gives a column to its scrollbar only when it does not fit.
struct Fitting<C> {
    whole: C,
    scrolled: C,
    rows: u64,
}

impl<C> Fitting<C> {
    fn new(rows: u64, make: impl Fn(ScrollbarAxisLayoutMode) -> C) -> Self {
        Self {
            whole: make(ScrollbarAxisLayoutMode::Hidden),
            scrolled: make(ScrollbarAxisLayoutMode::Gutter),
            rows,
        }
    }

    const fn at(&self, height: u64) -> &C {
        if self.rows > height {
            &self.scrolled
        } else {
            &self.whole
        }
    }
}

impl<C: Component> Component for Fitting<C> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.at(constraints.max_height().unwrap_or(u64::MAX))
            .layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.at(layout.size.height).paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.at(layout.size.height).event(event, layout, cx)
    }
}

/// A list that brings its selected row into view when that moved.
struct Revealed<'a, 'state>(SelectableListComponent<'a, 'state>, bool);

impl Component for Revealed<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if self.1 {
            self.0.reveal_focus(layout);
        }
        self.0.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.0.event(event, layout, cx)
    }
}
