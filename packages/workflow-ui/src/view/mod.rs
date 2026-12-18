//! The presentation tree, composed from BMUX components.
//!
//! One frame builds a [`Frame`] (the owned rows and labels components borrow), composes the
//! tree with [`tree`], lays it out once at the area's size and paints it. The plane's place in
//! the tree is a [`Slot`]: a leaf that takes the cells it is given, which the UI then paints the
//! plane into. The resolved layout is retained, and pointer events are routed through that
//! same layout, so paint, hit regions and input share one geometry.

mod frame;
mod slots;

use bmux_tui::component::Element;
use bmux_tui::composition::{Column, Flex, Row as BoxRow, SizeBox, Surface, TextBlock};
use bmux_tui::style::Modifier;
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui_components::empty_state::EmptyStateComponent;
use bmux_tui_components::key_hint_bar::{KeyHintBarComponent, KeyHintBarPolicy};
use bmux_tui_components::panel_group::{
    PanelGroup, PanelGroupAxis, PanelGroupComponent, PanelGroupPolicy,
};
use bmux_tui_components::selectable_list::{
    SelectableListComponent, SelectableListHighlightPolicy, SelectableListPolicy,
};
use bmux_tui_components::tab_bar::{TabBarComponent, TabBarPolicy};
use bmux_tui_components::text_input_box::{TextInputBoxComponent, TextInputBoxPolicy};

pub use frame::{Frame, SizeClass};
pub use slots::{Revealed, Slot};

use crate::app::WorkflowUi;
use crate::form::FormModel;
use crate::state::{Area, ListCursor, Pane};

/// Layout id of the plane's slot.
pub const PLANE_SLOT: &str = "workflows.plane";
/// Layout id of the left list.
pub const LIST: &str = "workflows.list";
/// Layout id of the catalog search box.
pub const SEARCH: &str = "workflows.search";
/// Layout id of the inspector's tab bar.
pub const INSPECTOR_TABS: &str = "workflows.inspector.tabs";
/// Layout id of the inspector's rows.
pub const INSPECTOR_ROWS: &str = "workflows.inspector.rows";
/// Layout id of the area tab bar.
pub const AREA_TABS: &str = "workflows.areas";
/// Layout id of the page tab bar of narrow layouts.
pub const PAGE_TABS: &str = "workflows.pages";
/// Layout id prefix of form fields (`workflows.form.<index>`).
pub const FORM_FIELD: &str = "workflows.form";

const fn list_policy() -> SelectableListPolicy {
    SelectableListPolicy {
        highlight: SelectableListHighlightPolicy::new("", false),
        ..SelectableListPolicy::interactive()
    }
}

fn line_block<'a>(line: Line) -> Element<'a> {
    Element::new(SizeBox::new(TextBlock::new(Text::from_lines(vec![line]))).height(1))
}

/// A pane: a one-row title over its body.
fn pane<'a>(ui: &WorkflowUi, which: Pane, title: &str, body: Element<'a>) -> Element<'a> {
    let focused = ui.focus == which;
    let styles = &ui.styles;
    let marker = if focused { "▌" } else { " " };
    let title_style = if focused {
        styles.title().add_modifier(Modifier::BOLD)
    } else {
        styles.muted()
    };
    let title = Line::from_spans(vec![
        Span::styled(marker, styles.accent()),
        Span::styled(title.to_owned(), title_style),
    ]);
    Element::new(
        Column::new()
            .id(pane_id(which))
            .child_element(line_block(title))
            .flex(Flex::from_element(1, body)),
    )
}

/// The layout id of a pane's column.
#[must_use]
pub const fn pane_id(pane: Pane) -> &'static str {
    match pane {
        Pane::List => "workflows.pane.list",
        Pane::Plane => "workflows.pane.plane",
        Pane::Inspector => "workflows.pane.inspector",
    }
}

fn list<'a>(ui: &'a WorkflowUi, frame: &'a Frame, cursor: &'a ListCursor) -> Element<'a> {
    let component = SelectableListComponent::new(LIST, &frame.list_items, &cursor.state)
        .policy(list_policy())
        .styles(ui.styles.list);
    let reveal = cursor.reveal.replace(false);
    Element::new(Revealed(component, reveal))
}

fn list_pane<'a>(ui: &'a WorkflowUi, frame: &'a Frame) -> Element<'a> {
    let mut column = Column::new();
    if ui.area == Area::Discover && (ui.catalog.searching || !frame.query.is_empty()) {
        column = column.child(
            TextInputBoxComponent::new(SEARCH, FormModel::policy(), &ui.catalog.search)
                .placeholder("search")
                .policy(
                    TextInputBoxPolicy::field()
                        .focused(ui.catalog.searching)
                        .rows(1, Some(1)),
                )
                .styles(ui.styles.input),
        );
    }
    if let Some(filter) = &frame.filter_line {
        column = column.child_element(line_block(filter.clone()));
    }
    let cursor = match ui.area {
        Area::Discover => &ui.catalog.cursor,
        Area::Runs => &ui.runs.cursor,
        Area::Author => &ui.author.cursor,
    };
    let body: Element<'a> = if frame.list_items.is_empty() {
        Element::new(
            EmptyStateComponent::new(format!("{LIST}.empty"), &frame.list_empty)
                .styles(ui.styles.empty),
        )
    } else {
        list(ui, frame, cursor)
    };
    column = column.flex(Flex::from_element(1, body));
    pane(ui, Pane::List, &frame.list_title, Element::new(column))
}

fn plane_pane<'a>(ui: &'a WorkflowUi, frame: &'a Frame) -> Element<'a> {
    let body: Element<'a> = match &frame.plane_empty {
        Some((title, body)) => Element::new(
            EmptyStateComponent::new(format!("{PLANE_SLOT}.empty"), title)
                .body(body)
                .styles(ui.styles.empty),
        ),
        None => Element::new(Slot(PLANE_SLOT)),
    };
    pane(ui, Pane::Plane, &frame.plane_title, body)
}

fn form_view<'a>(ui: &'a WorkflowUi, frame: &'a Frame, form: &'a FormModel) -> Element<'a> {
    let mut column = Column::new();
    let focused = form.state.focused();
    for (index, field) in form.fields.iter().enumerate() {
        let mut input = TextInputBoxComponent::new(
            format!("{FORM_FIELD}.{index}"),
            FormModel::policy(),
            &field.input,
        )
        .label(&field.label)
        .required(field.required)
        .help(&field.help)
        .policy(
            TextInputBoxPolicy::labeled_field()
                .focused(focused == Some(index))
                .rows(1, Some(4)),
        )
        .styles(ui.styles.input);
        if let Some(error) = &field.error {
            input = input.error(error);
        }
        column = column.child(input);
    }
    if let Some(error) = &form.error {
        column = column.child(
            TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                Span::styled(error.clone(), ui.styles.error()),
            ])]))
            .wrap(TextWrap::Word),
        );
    }
    column = column.child_element(line_block(frame.form_hint.clone()));
    Element::new(column)
}

fn inspector_pane<'a>(ui: &'a WorkflowUi, frame: &'a Frame) -> Element<'a> {
    if let Some(modal) = &ui.modal {
        let form = modal.form();
        return pane(ui, Pane::Inspector, &form.title, form_view(ui, frame, form));
    }
    let tabs = TabBarComponent::new(INSPECTOR_TABS, &frame.inspector_tabs, &ui.inspector.tab_bar)
        .policy(TabBarPolicy::interactive())
        .styles(ui.styles.tabs);
    let rows =
        SelectableListComponent::new(INSPECTOR_ROWS, &frame.row_items, &ui.inspector.cursor.state)
            .policy(list_policy())
            .styles(ui.styles.list);
    let reveal = ui.inspector.cursor.reveal.replace(false);
    let body = Column::new()
        .child(SizeBox::new(tabs).height(1))
        .flex(Flex::new(1, Revealed(rows, reveal)));
    pane(ui, Pane::Inspector, "Inspector", Element::new(body))
}

const fn panel_group(axis: PanelGroupAxis, ui: &WorkflowUi) -> PanelGroup {
    PanelGroup::new(axis)
        // Pressing a panel focuses it (and still reaches what is under the pointer).
        .policy(PanelGroupPolicy::interactive())
        .styles(ui.styles.dividers)
}

fn body<'a>(ui: &'a WorkflowUi, frame: &'a Frame) -> Element<'a> {
    match frame.class {
        SizeClass::Wide => Element::new(
            PanelGroupComponent::new(
                "workflows.panels.wide",
                panel_group(PanelGroupAxis::Horizontal, ui),
                &ui.panels.wide,
            )
            .child(list_pane(ui, frame))
            .child(plane_pane(ui, frame))
            .child(inspector_pane(ui, frame)),
        ),
        SizeClass::Medium => Element::new(
            PanelGroupComponent::new(
                "workflows.panels.medium",
                panel_group(PanelGroupAxis::Horizontal, ui),
                &ui.panels.medium,
            )
            .child(
                PanelGroupComponent::new(
                    "workflows.panels.side",
                    panel_group(PanelGroupAxis::Vertical, ui),
                    &ui.panels.side,
                )
                .child(list_pane(ui, frame))
                .child(inspector_pane(ui, frame)),
            )
            .child(plane_pane(ui, frame)),
        ),
        SizeClass::Narrow => {
            let page: Element<'a> = match ui.focus {
                Pane::List => list_pane(ui, frame),
                Pane::Plane => plane_pane(ui, frame),
                Pane::Inspector => inspector_pane(ui, frame),
            };
            let pages = TabBarComponent::new(PAGE_TABS, &frame.page_tabs, &ui.page_tabs)
                .policy(TabBarPolicy::interactive())
                .styles(ui.styles.tabs);
            Element::new(
                Column::new()
                    .child(SizeBox::new(pages).height(1))
                    .flex(Flex::from_element(1, page)),
            )
        }
        SizeClass::Tiny => Element::new(TextBlock::new(Text::raw("")).wrap(TextWrap::Word)),
    }
}

/// The whole frame's tree.
#[must_use]
pub fn tree<'a>(ui: &'a WorkflowUi, frame: &'a Frame) -> Element<'a> {
    let styles = &ui.styles;
    if frame.class == SizeClass::Tiny {
        return Element::new(
            Surface::new(
                TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                    Span::styled("Workflows needs a larger terminal.", styles.muted()),
                ])]))
                .wrap(TextWrap::Word),
            )
            .background(styles.theme.canvas)
            .content_style(styles.text()),
        );
    }
    let areas = TabBarComponent::new(AREA_TABS, &frame.area_tabs, &ui.area_tabs)
        .policy(TabBarPolicy::interactive())
        .styles(styles.tabs);
    let header = BoxRow::new()
        .flex(Flex::new(1, areas))
        .child(TextBlock::new(Text::from_lines(vec![frame.badge.clone()])));
    let mut screen = Column::new()
        .child(SizeBox::new(header).height(1))
        .flex(Flex::from_element(1, body(ui, frame)));
    if let Some(status) = &frame.status {
        screen = screen.child_element(line_block(status.clone()));
    }
    screen = screen.child(
        SizeBox::new(
            KeyHintBarComponent::new("workflows.hints", &frame.key_hints)
                .policy(KeyHintBarPolicy::compact())
                .styles(styles.hints),
        )
        .height(1),
    );
    Element::new(
        Surface::new(screen)
            .background(styles.theme.canvas)
            .content_style(styles.text()),
    )
}
