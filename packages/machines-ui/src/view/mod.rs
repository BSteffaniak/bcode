//! What is drawn, composed from BMUX's components.
//!
//! [`Frame`] owns the content of one frame, which the components of [`tree`] borrow. The tree is
//! laid out once, and that layout is kept: what is drawn, where clicks go and what the pointer
//! does to a component all come from it.
mod conversation;
mod detail;
mod dialog;
mod frame;
mod list;
mod scroll;
mod transcript;

use std::cell::RefCell;

use std::cell::Cell;

use bmux_tui::{
    component::{
        Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutNode,
    },
    composition::{Column, Flex, HitArea, Overlay, Row, SizeBox, Surface, TextBlock},
    event::{Event, EventOutcome},
    focus::FocusScopeId,
    geometry::{Rect, Size},
    paint::PaintCx,
    text::{Line, Span, Text, TextWrap},
};
use bmux_tui_components::{
    button::{ButtonComponent, ButtonState},
    key_hint_bar::{KeyHintBarComponent, KeyHintBarPolicy},
    panel_layout::{
        ControlsShown, PanelChrome, PanelFeatures, PanelKeymap, PanelLayout, PanelLayoutComponent,
        Target,
    },
};

pub use detail::{TABS, first_tab, tab_at};
pub use frame::Frame;
pub use scroll::Place;
pub use transcript::transcript_id;

use crate::{
    app::MachinesUi, keymap::Action, panels::Pane, rows::Only, section::Section, styles::Styles,
};

/// The list as a table.
pub const TABLE: &str = "machines.table";
/// The list with two lines for each machine, where a table has no room.
pub const LIST: &str = "machines.list";
/// Whatever dialog is open.
pub const DIALOG: &str = "machines.dialog";
/// The text of what an agent asks.
pub const ASK: &str = "machines.ask";
/// Cells before the state of a machine, where it is marked.
pub const MARK_WIDTH: u16 = 2;

/// How the machines and what is about one of them share the screen, before the user moves anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arrangement {
    /// Beside each other.
    Beside,
    /// One below the other.
    Below,
    /// One at a time.
    Single,
}

impl Arrangement {
    /// Fewest columns for both beside each other.
    pub const SIDE_BY_SIDE: u16 = 100;
    /// Fewest rows for both beside each other.
    const BESIDE_ROWS: u16 = 14;
    /// Fewest columns and rows for one below the other.
    const BELOW: (u16, u16) = (56, 34);

    pub const fn of(width: u16, height: u16) -> Self {
        if width >= Self::SIDE_BY_SIDE && height >= Self::BESIDE_ROWS {
            Self::Beside
        } else if width >= Self::BELOW.0 && width < Self::SIDE_BY_SIDE && height >= Self::BELOW.1 {
            Self::Below
        } else {
            Self::Single
        }
    }
}

/// Whether there is no room for anything that could be used.
pub const fn is_too_small(size: Size) -> bool {
    size.width < 20 || size.height < 6
}

/// What a press on a part of the screen does.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Click {
    /// Show only the machines that this count is of, or all again.
    Only(Only),
    Filter,
    Composer,
    /// Go to this panel.
    Go(Pane),
    /// Write in this conversation.
    Write(Pane),
    Act(Action),
    /// Choose this option of the question.
    Option(usize),
    SendMarked,
    /// Cancel or forget this operation.
    End(u64),
    /// Go to this field of the form.
    Field(usize),
    /// Choose this option of a field, or do not any more.
    Toggle(usize, usize),
    Submit,
    Agree,
    Close,
}

/// A component that depends on the width it gets.
///
/// It takes exactly the width that is offered, so that the same component is made again from the
/// width in the layout.
pub struct ByWidth<F>(pub F);

impl<'a, F: Fn(u64) -> Element<'a>> Component for ByWidth<F> {
    fn revision(&self) -> ComponentRevision {
        ComponentRevision::default()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let width = constraints.max_width();
        (self.0)(width).layout(
            Constraints::new(
                width,
                width,
                constraints.min_height(),
                constraints.max_height(),
            ),
            cx,
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        (self.0)(layout.size.width).paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        (self.0)(layout.size.width).event(event, layout, cx)
    }
}

/// One line that ends with an ellipsis where it does not fit.
pub fn one_line<'a>(line: Line) -> Element<'a> {
    Element::new(ByWidth(move |width| {
        let line = line.truncate(usize::try_from(width).unwrap_or(usize::MAX));
        Element::new(
            SizeBox::new(TextBlock::new(Text::from_lines(vec![line])).wrap(TextWrap::None))
                .height(1),
        )
    }))
}

/// The surface of a pane, also of one that is alone and has no frame.
pub fn on_pane<'a>(ui: &MachinesUi, content: impl Component + 'a) -> Surface<'a> {
    let theme = &ui.styles.theme;
    Surface::new(content)
        .background(theme.surfaces.raised)
        .content_style(theme.text)
}

/// Lines that wrap between words.
pub fn wrapped<'a>(lines: Vec<Line>) -> Element<'a> {
    Element::new(TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::Word))
}

/// Text that wraps between words, in one style.
pub fn paragraph<'a>(text: &str, style: bmux_tui::style::Style) -> Element<'a> {
    wrapped(
        text.lines()
            .map(|line| Line::from_spans(vec![Span::styled(line, style)]))
            .collect(),
    )
}

/// Lines that wrap beside a symbol and never below it.
pub fn beside<'a>(symbol: Line, lines: Vec<Line>) -> Element<'a> {
    let width = u64::try_from(symbol.width()).unwrap_or(0);
    Element::new(
        Row::new()
            .child(SizeBox::from_element(one_line(symbol)).width(width))
            .flex(Flex::from_element(1, wrapped(lines))),
    )
}

/// A button that something is done with.
#[derive(Debug)]
pub struct ButtonView {
    pub id: String,
    pub label: String,
    /// Which of the states of buttons is its.
    pub state: usize,
    /// Whether it has the keyboard.
    pub focused: bool,
    /// Whether it does nothing yet.
    pub disabled: bool,
}

pub fn button<'a>(ui: &'a MachinesUi, view: &'a ButtonView) -> Element<'a> {
    let state: &'a Cell<ButtonState> = &ui.buttons[view.state];
    let mut current = state.get();
    current.set_focused(view.focused);
    current.set_disabled(view.disabled);
    state.set(current);
    Element::new(HitArea::new(
        view.id.clone(),
        ButtonComponent::new(format!("{}.button", view.id), &view.label, state)
            .filled()
            .padding(1, 1)
            .styles(ui.styles.button),
    ))
}

/// Buttons beside each other, in as many rows as they need.
pub fn buttons<'a>(ui: &'a MachinesUi, views: &'a [ButtonView]) -> Element<'a> {
    Element::new(ByWidth(move |width| {
        let mut rows: Vec<(u64, Vec<Element<'a>>)> = Vec::new();
        for part in views.iter().map(|view| button(ui, view)) {
            let constraints = Constraints::new(0, width, 0, Some(1));
            let needed = part
                .layout(constraints, &mut LayoutCx::default())
                .size
                .width;
            match rows.last_mut() {
                Some((used, row)) if *used + 1 + needed <= width => {
                    *used += 1 + needed;
                    row.push(part);
                }
                _ => rows.push((needed, vec![part])),
            }
        }
        let rows = rows.into_iter().map(|(_, row)| {
            let row = row.into_iter().fold(Row::new().gap(1), Row::child_element);
            SizeBox::new(row).height(1)
        });
        Element::new(rows.fold(Column::new(), Column::child))
    }))
}

/// How much a count says.
#[derive(Clone, Copy)]
enum Words {
    All,
    Few,
    None,
}

/// How many machines work and how many do not, who needs somebody, and what the providers still
/// have.
fn header<'a>(frame: &'a Frame<'a>) -> Element<'a> {
    let chips = ByWidth(move |width| {
        let width = usize::try_from(width).unwrap_or(usize::MAX);
        // How many machines work is told in words for as long as there is room.
        let row = |uses: Words, needing: Words, title: bool| {
            let mut parts: Vec<(Option<&str>, Line)> = Vec::new();
            if title {
                parts.push((None, frame.title.clone()));
            }
            for (chips, words) in [(&frame.uses, uses), (&frame.needing, needing)] {
                for chip in chips {
                    let line = match words {
                        Words::All => &chip.full,
                        Words::Few => &chip.short,
                        Words::None => &chip.compact,
                    };
                    parts.push((Some(&chip.id), line.clone()));
                }
            }
            parts
        };
        let status = frame.status.width() + 1;
        let needed = |parts: &[(Option<&str>, Line)]| -> usize {
            parts.iter().map(|(_, line)| line.width() + 1).sum()
        };
        // Then the words go, the title, and what the feed says when all is well.
        let parts = [
            (Words::All, Words::All, true),
            (Words::All, Words::None, true),
            (Words::Few, Words::None, true),
            (Words::Few, Words::None, false),
            (Words::None, Words::None, false),
        ]
        .into_iter()
        .map(|(uses, needing, title)| row(uses, needing, title))
        .find(|parts| needed(parts) + status <= width)
        .unwrap_or_else(|| row(Words::None, Words::None, false));
        let shows_status = needed(&parts) + status <= width;
        let mut line = Row::new().gap(1);
        for (id, text) in parts {
            let text = TextBlock::new(Text::from_lines(vec![text])).wrap(TextWrap::None);
            line = match id {
                Some(id) => line.child(HitArea::new(id.to_owned(), text)),
                None => line.child(text),
            };
        }
        line = line.flex(Flex::new(1, TextBlock::new(Text::raw(""))));
        if shows_status {
            line = line.child(
                TextBlock::new(Text::from_lines(vec![frame.status.clone()])).wrap(TextWrap::None),
            );
        }
        Element::new(SizeBox::new(line).height(1))
    });
    let mut column = Column::new().child(chips);
    if let Some(providers) = &frame.providers {
        column = column.child_element(one_line(providers.clone()));
    }
    Element::new(column)
}

fn body<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>) -> Element<'a> {
    match ui.section {
        Section::Machines => machines(ui, frame),
    }
}

/// The part of the screen that the panels have: all but the header above them, and a message and
/// the keys below.
pub fn body_area(ui: &MachinesUi, size: Size) -> Rect {
    let above = 1 + u16::from(frame::shows_providers(ui, size));
    let below = 1 + u16::from(ui.toast.is_some());
    Rect::new(
        0,
        above,
        size.width,
        size.height.saturating_sub(above + below),
    )
}

/// The panels, where the user put them.
fn machines<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>) -> Element<'a> {
    Element::new(panels(ui, frame, &ui.panels.layout))
}

/// The panels as this `layout` has them.
pub fn panels<'a>(
    ui: &'a MachinesUi,
    frame: &'a Frame<'a>,
    layout: &'a RefCell<PanelLayout<Pane>>,
) -> PanelLayoutComponent<'a, Pane> {
    let stacked = ui.panels.stacked();
    PanelLayoutComponent::new("machines.panels", layout)
        .features(PanelFeatures::all().controls(ControlsShown::FocusedOrHovered))
        .chrome(PanelChrome::from(ui.styles.theme))
        // The panel's own keymap runs the commands, so that users can change their keys.
        .keymap(PanelKeymap::empty())
        .contents(|pane| match pane {
            Pane::Machines => list::pane(ui, frame),
            pane => detail::pane(ui, frame, pane),
        })
        // An exchange with a tab would put the machines behind it.
        .can_drop(move |pane, target| match target {
            Target::Swap(other) => {
                let machines = *pane == Pane::Machines || *other == Pane::Machines;
                !(machines && (stacked.contains(pane) || stacked.contains(other)))
            }
            _ => true,
        })
}

/// Everything on the screen.
pub fn tree<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>) -> Element<'a> {
    let Styles { theme, hints, .. } = &ui.styles;
    let surface = |child: Element<'a>| {
        Element::new(
            Surface::from_element(child)
                .background(theme.canvas)
                .content_style(theme.text),
        )
    };
    if frame.too_small {
        return surface(paragraph("Make the terminal larger", ui.styles.muted()));
    }
    let mut screen = Column::new()
        .child_element(header(frame))
        .flex(Flex::from_element(1, body(ui, frame)));
    if let Some(toast) = &frame.toast {
        screen = screen.child_element(one_line(toast.clone()));
    }
    screen = screen.child(ByWidth(move |width| {
        let bar = KeyHintBarComponent::new("machines.hints", &frame.hints)
            .policy(KeyHintBarPolicy::compact())
            .styles(*hints);
        let mut row = Row::new();
        if let Some(aim) = &frame.aim {
            // The keys keep most of the line.
            let needed = u64::try_from(aim.width()).unwrap_or(u64::MAX);
            row = row
                .child(SizeBox::from_element(one_line(aim.clone())).width(needed.min(width / 3)))
                .child(
                    TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                        Span::styled(" │ ", ui.styles.muted()),
                    ])]))
                    .wrap(TextWrap::None),
                );
        }
        Element::new(SizeBox::new(row.flex(Flex::new(1, bar))).height(1))
    }));
    let screen = surface(Element::new(screen));
    match dialog::dialog(ui, frame, frame.size) {
        Some(dialog) => {
            Element::new(Overlay::from_element(screen, dialog).modal(FocusScopeId::new(DIALOG)))
        }
        None => screen,
    }
}
