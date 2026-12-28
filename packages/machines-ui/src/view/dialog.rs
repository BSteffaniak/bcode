//! Dialogs: the palette, the help, forms and questions.
use bcode_machines_ui_models::{Notes, Standing};
use bmux_tui::{
    component::{
        Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutId, LayoutNode,
    },
    composition::{Column, Flex, HitArea, Keyed, Row, SizeBox},
    event::{Event, EventOutcome},
    geometry::{Insets, Point, Rect, Size},
    paint::PaintCx,
    style::{Modifier, Style},
    text::{Line, Span, TrailingAlign, TrailingPlacement},
};
use bmux_tui_components::{
    modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing},
    selectable_list::SelectableListItem,
    tab_bar::{TabBarComponent, TabBarKeyboardPolicy, TabBarPolicy, TabItem},
    text_input_box::{TextInputBoxComponent, TextInputBoxPolicy},
};

use super::{
    ButtonView, ByWidth, Click, DIALOG, Frame, beside, buttons, list::list, one_line, paragraph,
    scroll::ScrollArea, wrapped,
};
use crate::{
    app::MachinesUi,
    form::{Control, Field, Spot, TEXT},
    keymap::{Action, Scope},
    modal::{Confirm, Deed, Losses, Menu, Modal, NotesView, Offer, Told},
    styles::{Styles, glyph},
};

/// Columns of a dialog where there is room.
const WIDTH: u16 = 76;
/// Rows that the palette takes at most.
const PALETTE: u16 = 24;

/// A choice of one or several.
#[derive(Debug)]
pub enum Options<'a> {
    None,
    Pick {
        tabs: Vec<TabItem<'a>>,
        /// Cells that the tabs take beside each other.
        width: u64,
        /// The chosen one, where they do not fit.
        short: Line,
        id: String,
    },
    Many(Vec<(String, Line)>),
    Places(Vec<SpotView>),
    /// What opens it, by its identifier.
    Fold(String, String),
}

/// One place that work can go to.
#[derive(Debug)]
pub struct SpotView {
    /// What stands above it, as the first of its kind.
    group: Option<Line>,
    id: String,
    mark: Line,
    label: Line,
    /// What is left there, or why it cannot be chosen.
    room: Line,
}

/// What the open dialog shows.
#[derive(Debug)]
pub struct DialogView<'a> {
    title: Line,
    content: Content<'a>,
    buttons: Vec<ButtonView>,
}

#[derive(Debug)]
enum Content<'a> {
    Palette(Vec<SelectableListItem>),
    Help(Vec<Line>),
    Form(Vec<Options<'a>>),
    /// Lines, with what stands before each of them.
    Text(Vec<(Line, Line)>),
}

impl<'a> DialogView<'a> {
    pub fn new(ui: &'a MachinesUi, spin: &str, clicks: &mut Vec<(String, Click)>) -> Option<Self> {
        let styles = &ui.styles;
        let title = |text: &str| Line::from_spans(vec![Span::raw(format!(" {text} "))]);
        let mut button = |click: Click, label: &str, state: usize, focused: bool| {
            let id = format!("machines.dialog.{click:?}");
            clicks.push((id.clone(), click));
            ButtonView {
                id,
                label: label.to_owned(),
                state,
                focused,
                disabled: false,
            }
        };
        Some(match ui.modal.as_ref()? {
            Modal::Palette(palette) => Self {
                title: match (palette.menu, ui.aim()) {
                    (Menu::Panels, _) => title("Panels"),
                    (_, aim) if aim.is_empty() => title("What to do"),
                    (Menu::Possible, aim) => title(&aim),
                    (Menu::All, aim) => title(&format!("What to do: {aim}")),
                },
                content: Content::Palette(
                    ui.offers(palette)
                        .iter()
                        .map(|offer| offer_item(ui, offer))
                        .collect(),
                ),
                buttons: Vec::new(),
            },
            Modal::Help(_) => Self {
                title: title("Keys and symbols"),
                content: Content::Help(help(ui)),
                buttons: vec![button(Click::Close, "Close", 6, true)],
            },
            Modal::Confirm(confirm) => {
                let mut agree = button(Click::Agree, &confirm.button, 5, confirm.agreed);
                agree.disabled = !confirm.is_known();
                Self {
                    title: title(&confirm.title),
                    content: Content::Text(question(ui, confirm, spin)),
                    buttons: vec![
                        button(
                            Click::Close,
                            if confirm.leaves { "Stay" } else { "Leave it" },
                            6,
                            !confirm.agreed,
                        ),
                        agree,
                    ],
                }
            }
            Modal::Notes(view) => Self {
                title: title(&view.name),
                content: Content::Text(notes(styles, view.notes.as_ref(), spin)),
                buttons: vec![button(Click::Close, "Close", 6, true)],
            },
            Modal::Told(view) => {
                let style = if view.failed {
                    styles.error()
                } else {
                    styles.text()
                };
                let lines = view.text.lines().map(|line| told("", line, style));
                Self {
                    title: title(&view.title),
                    content: Content::Text(lines.collect()),
                    buttons: vec![button(Click::Close, "Close", 6, true)],
                }
            }
            Modal::Form(form, _) => {
                let on_button = form.focus == form.fields.len();
                let buttons = vec![
                    button(Click::Submit, &form.button, 5, on_button),
                    button(Click::Close, "Leave", 6, false),
                ];
                let options = form
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(index, field)| {
                        clicks.push((field_id(index), Click::Field(index)));
                        options(styles, field, index, clicks)
                    })
                    .collect();
                Self {
                    title: title(&form.title),
                    content: Content::Form(options),
                    buttons,
                }
            }
        })
    }
}

/// A line with what stands before it, in one style.
fn told(before: &str, text: &str, style: Style) -> (Line, Line) {
    let line = |text: &str| Line::from_spans(vec![Span::styled(text.replace('\n', " "), style)]);
    (line(before), line(text))
}

/// What is asked, with what each machine loses, or what is under way when the panel is closed.
fn question(ui: &MachinesUi, confirm: &Confirm, spin: &str) -> Vec<(Line, Line)> {
    let styles = &ui.styles;
    let mut lines = vec![told("", &confirm.text, styles.text())];
    let (looks, nothing, would) = if confirm.replaces {
        (
            "looking for what is there",
            "nothing is replaced",
            "replaced",
        )
    } else {
        ("looking for what is only there", "nothing is lost", "lost")
    };
    for item in &confirm.items {
        lines.push((Line::default(), Line::default()));
        lines.push(told("", &item.name, styles.strong()));
        match &item.losses {
            Losses::Looking => lines.push(told(&format!("  {spin} "), looks, styles.muted())),
            Losses::Known(losses) if losses.is_empty() => {
                lines.push(told("  ✓ ", nothing, styles.success()));
            }
            Losses::Known(losses) => lines.extend(
                losses
                    .iter()
                    .map(|loss| told("  ! ", loss, styles.warning())),
            ),
            Losses::Unknown(why) => lines.push(told(
                "  ! ",
                &format!("it is not known what would be {would}: {why}"),
                styles.error(),
            )),
        }
    }
    let running = ui.operations.iter().filter(|one| one.runs());
    for operation in running.filter(|_| confirm.leaves) {
        lines.push((Line::default(), Line::default()));
        lines.push(told("", &operation.name, styles.strong()));
        lines.push(told(
            &format!("  {spin} "),
            &operation.text(),
            styles.text(),
        ));
    }
    lines
}

/// What a provider knows about the past of a machine.
fn notes(styles: &Styles, notes: Option<&Result<Notes, String>>, spin: &str) -> Vec<(Line, Line)> {
    let notes = match notes {
        None => {
            return vec![told(
                &format!("{spin} "),
                "asking its provider",
                styles.muted(),
            )];
        }
        Some(Err(why)) => return vec![told("✗ ", why, styles.error())],
        Some(Ok(notes)) => notes,
    };
    let mut lines = Vec::new();
    let bold = styles.accent().add_modifier(Modifier::BOLD);
    for (head, texts) in [
        ("Used since it was created", &notes.used),
        ("Written down about it", &notes.log),
    ] {
        if texts.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push((Line::default(), Line::default()));
        }
        lines.push(told("", head, bold));
        lines.extend(texts.iter().map(|text| told("  ", text, styles.text())));
    }
    if lines.is_empty() && notes.problems.is_empty() {
        lines.push(told(
            "",
            "Its provider has nothing to tell about it.",
            styles.muted(),
        ));
    }
    let problems = notes.problems.iter();
    lines.extend(problems.map(|problem| told("✗ ", problem, styles.error())));
    lines
}

fn offer_item(ui: &MachinesUi, offer: &Offer) -> SelectableListItem {
    let styles = &ui.styles;
    let key = match &offer.deed {
        Deed::Usual(action) => ui.keys.get(action).map_or("", |key| key),
        Deed::Own(_) | Deed::Account(..) => "",
    };
    let (ink, bound) = if offer.refusal.is_some() {
        (styles.muted(), styles.muted())
    } else {
        let bold = styles.accent().add_modifier(Modifier::BOLD);
        (styles.text(), bold)
    };
    let mut title = vec![Span::styled(format!(" {}", offer.title), ink)];
    if let Some(refusal) = &offer.refusal {
        // What does not fit of the reason is cut, and never the action or its key.
        title.push(Span::styled(
            format!("  {}", refusal.replace('\n', " ")),
            ink.add_modifier(Modifier::ITALIC),
        ));
    }
    SelectableListItem::rich(offer.id.clone(), Line::from_spans(title)).trailing(
        Line::from_spans(vec![Span::styled(format!("{key} "), bound)]),
        TrailingPlacement::new(TrailingAlign::Right).keep_visible(true),
    )
}

fn field_id(index: usize) -> String {
    format!("machines.dialog.field.{index}")
}

fn option_id(field: usize, option: usize) -> String {
    format!("machines.dialog.option.{field}.{option}")
}

fn spot_view(styles: &Styles, spot: &Spot, id: String, first: bool, chosen: bool) -> SpotView {
    let line = |text: &str, style| Line::from_spans(vec![Span::styled(text.to_owned(), style)]);
    let ink = match (&spot.refusal, chosen) {
        (Some(_), _) => styles.muted(),
        (None, true) => styles.accent().add_modifier(Modifier::BOLD),
        (None, false) => styles.text(),
    };
    let room = spot.refusal.as_ref().or(spot.room.as_ref());
    SpotView {
        group: first.then(|| line(spot.group, styles.muted())),
        id,
        mark: line(if chosen { "› " } else { "  " }, ink),
        label: line(&spot.label, ink),
        room: line(room.map_or("", |room| room), styles.muted()),
    }
}

/// A place in one line, or with what is left there below it where that does not fit beside it.
fn spot_element(spot: &SpotView) -> Element<'_> {
    Element::new(ByWidth(move |width| {
        let cells = |line: &Line| u64::try_from(line.width()).unwrap_or(u64::MAX);
        let (mark, label, room) = (&spot.mark, &spot.label, &spot.room);
        if room.width() == 0 {
            return beside(mark.clone(), vec![label.clone()]);
        }
        let needed = [cells(mark), cells(label), cells(room), 2];
        if needed.into_iter().fold(0, u64::saturating_add) <= width {
            return Element::new(
                Row::new()
                    .child(SizeBox::from_element(one_line(mark.clone())).width(cells(mark)))
                    .flex(Flex::from_element(1, one_line(label.clone())))
                    .child(SizeBox::from_element(one_line(room.clone())).width(cells(room))),
            );
        }
        let indented = Line::from_spans(vec![Span::raw("    ")]);
        Element::new(
            Column::new()
                .child_element(beside(mark.clone(), vec![label.clone()]))
                .child_element(beside(indented, vec![room.clone()])),
        )
    }))
}

fn options<'a>(
    styles: &Styles,
    field: &'a Field,
    index: usize,
    clicks: &mut Vec<(String, Click)>,
) -> Options<'a> {
    let id = |option: usize| option_id(index, option);
    match &field.control {
        Control::Text { .. } => Options::None,
        Control::Fold(open) => {
            if !field.hidden {
                clicks.push((id(0), Click::Toggle(index, 0)));
            }
            let mark = if open.get() { "▾" } else { "▸" };
            Options::Fold(id(0), format!("{mark} {}", field.label))
        }
        Control::Places { spots, chosen, .. } => {
            let mut views = Vec::new();
            for (at, spot) in spots.iter().enumerate() {
                clicks.push((id(at), Click::Toggle(index, at)));
                let first = at == 0 || spots[at - 1].group != spot.group;
                let is_chosen = chosen.get() == Some(at);
                views.push(spot_view(styles, spot, id(at), first, is_chosen));
            }
            Options::Places(views)
        }
        Control::Pick { options, state } => {
            let tabs: Vec<_> = options
                .iter()
                .map(|option| TabItem::new(&option.value, &option.label))
                .collect();
            let width = tabs.iter().map(|tab| tab.label.width() + 3).sum::<usize>();
            let at = state.borrow().selected().unwrap_or(0);
            clicks.push((id(0), Click::Toggle(index, 0)));
            Options::Pick {
                tabs,
                width: u64::try_from(width).unwrap_or(u64::MAX),
                short: Line::from_spans(vec![
                    Span::styled("‹ ", styles.accent()),
                    Span::styled(
                        options.get(at).map_or("", |option| &option.label),
                        styles.strong(),
                    ),
                    Span::styled(" ›", styles.accent()),
                    Span::styled(format!("  {} of {}", at + 1, options.len()), styles.muted()),
                ]),
                id: id(0),
            }
        }
        Control::Many {
            options,
            chosen,
            cursor,
        } => Options::Many(
            options
                .iter()
                .enumerate()
                .map(|(option, choice)| {
                    clicks.push((id(option), Click::Toggle(index, option)));
                    let here = cursor.borrow().selected() == Some(option);
                    let mut label = styles.text();
                    if here {
                        label = label.add_modifier(Modifier::BOLD);
                    }
                    let mut spans = vec![
                        Span::styled(if here { "› " } else { "  " }, styles.accent()),
                        Span::styled(
                            if chosen.borrow().contains(&option) {
                                "☑ "
                            } else {
                                "☐ "
                            },
                            styles.accent(),
                        ),
                        Span::styled(choice.label.clone(), label),
                    ];
                    if let Some(about) = &choice.about {
                        spans.push(Span::styled(format!("  {about}"), styles.muted()));
                    }
                    (id(option), Line::from_spans(spans))
                })
                .collect(),
        ),
    }
}

/// Every action with all its keys, and what the symbols mean.
fn help(ui: &MachinesUi) -> Vec<Line> {
    let styles = &ui.styles;
    let mut lines = Vec::new();
    let head = |text: &str| {
        Line::from_spans(vec![Span::styled(
            text,
            styles.accent().add_modifier(Modifier::BOLD),
        )])
    };
    // One column for all keys, as wide as the widest of them.
    let width = ui
        .keys
        .values()
        .map(|key| bmux_tui::text_width::display_width(key))
        .max()
        .unwrap_or(0);
    let line = |symbol: &str, style, about: &str| {
        let gap = width + 2 - bmux_tui::text_width::display_width(symbol).min(width);
        Line::from_spans(vec![
            Span::raw("  "),
            Span::styled(symbol, style),
            Span::raw(" ".repeat(gap)),
            Span::styled(about, styles.text()),
        ])
    };
    let key = styles.strong();
    for scope in Scope::ALL {
        lines.push(head(scope.title()));
        for action in Action::ALL.iter().filter(|one| one.scope() == scope) {
            if let Some(bound) = ui.keys.get(action) {
                lines.push(line(bound, key, action.description()));
            }
        }
        if scope == Scope::Answer {
            lines.push(line("1…9", key, "Choose an option of a question"));
        }
        lines.push(Line::default());
    }
    lines.push(head("Symbols"));
    for standing in Standing::ALL {
        lines.push(line(
            glyph(standing),
            styles.standing(standing),
            match standing {
                Standing::NeedsAnswer => "needs you: an agent asks something",
                Standing::Failed => "failed: a turn or the machine",
                Standing::Unreachable => "no contact: it runs, but does not answer",
                Standing::Limited => "limited: the use of its model is",
                Standing::Silent => "silent: it should work, but nothing comes",
                Standing::Unknown => "unknown: the machine cannot tell",
                Standing::Interrupted => "ended: somebody interrupted it",
                Standing::Finished => "finished: its turn is over",
                Standing::Working => "working",
                Standing::Changing => "changing: starts or stops",
                Standing::Idle => "idle: no agent has something to do",
                Standing::Asleep => "asleep: it wakes when it is used",
                Standing::Stopped => "stopped: its disk is kept",
            },
        ));
    }
    lines
}

/// The open dialog, as high as it needs to be.
pub fn dialog<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>, size: Size) -> Option<Element<'a>> {
    let view = frame.dialog.as_ref()?;
    let modal = ui.modal.as_ref()?;
    // The overlay centers it, and hides only what is behind the frame itself.
    let width = WIDTH.min(size.width.saturating_sub(2));
    let room = size.height.saturating_sub(2);
    let highest = match &view.content {
        Content::Palette(_) => PALETTE.min(room),
        _ => room,
    };
    let shell = |height: u16| {
        let exact = Size::new(width, height);
        ModalFrame::new(
            ModalSizing::new(exact, exact, Insets::default()),
            ui.styles.modal,
        )
        .title(view.title.clone())
        .chrome(ui.styles.theme.chrome)
        .padding(Insets::new(0, 1, 0, 2))
    };
    let probe = shell(room);
    let parent = Rect::new(0, 0, width, room);
    let (outer, inner) = (probe.panel_area(parent), probe.content_area(parent));
    let natural = body(ui, view, modal)
        .layout(
            Constraints::for_width(inner.width.into()),
            &mut LayoutCx::default(),
        )
        .size
        .height;
    let height = u16::try_from(natural)
        .unwrap_or(u16::MAX)
        .saturating_add(outer.height.saturating_sub(inner.height))
        .min(highest);
    let frame = ModalFrameComponent::new(DIALOG, shell(height), body(ui, view, modal));
    Some(Element::new(
        SizeBox::new(InPlace(frame))
            .width(width.into())
            .height(height.into()),
    ))
}

/// A frame that gets the pointer in its own coordinates. By itself it clips its content as if it
/// began in the corner of the screen, and what is right of that or below could not be pressed.
struct InPlace<'a>(ModalFrameComponent<'a>);

impl Component for InPlace<'_> {
    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let mut event = event.clone();
        if let Event::Mouse(mouse) = &mut event {
            let (x, y) = cx.local_point(mouse.position);
            let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
                return EventOutcome::Ignored;
            };
            mouse.position = Point::new(x, y);
        }
        self.0.event(&event, layout, &mut EventCx::new(layout))
    }
}

fn body<'a>(ui: &'a MachinesUi, view: &'a DialogView<'a>, modal: &'a Modal) -> Element<'a> {
    let styles = &ui.styles;
    let bar = styles.overlay.scrollbar_styles();
    let mut column = Column::new();
    column = match (&view.content, modal) {
        (Content::Palette(items), Modal::Palette(palette)) => {
            let content: Element<'a> = if items.is_empty() {
                paragraph("Nothing is called that", styles.muted())
            } else {
                list(
                    "machines.dialog.offers",
                    items,
                    &palette.list,
                    styles.overlay.selectable_list_styles(),
                    palette.reveal.get(),
                )
            };
            column
                .child(
                    TextInputBoxComponent::new("machines.dialog.query", TEXT, &palette.query)
                        .placeholder("type to find an action")
                        .single_line(true)
                        .policy(TextInputBoxPolicy::field().focused(true).rows(1, Some(1)))
                        .chrome(styles.overlay.chrome)
                        .styles(styles.overlay.text_input_box_styles()),
                )
                .flex(Flex::from_element(1, content))
        }
        (Content::Help(lines), Modal::Help(scroll)) => column.flex(Flex::new(
            1,
            ScrollArea::new("machines.dialog.help", scroll, bar, wrapped(lines.clone())),
        )),
        (
            Content::Text(lines),
            Modal::Confirm(Confirm { scroll, .. })
            | Modal::Notes(NotesView { scroll, .. })
            | Modal::Told(Told { scroll, .. }),
        ) => {
            let text = lines.iter().fold(Column::new(), |text, (before, line)| {
                text.child_element(beside(before.clone(), vec![line.clone()]))
            });
            column.flex(Flex::new(
                1,
                ScrollArea::new("machines.dialog.text", scroll, bar, Element::new(text)),
            ))
        }
        (Content::Form(options), Modal::Form(form, scroll)) => {
            let place = form.fields.iter();
            let mut place = place.filter(|field| matches!(field.control, Control::Places { .. }));
            if let Some(place) = place.next() {
                // Below the title, which names it, and wherever the fields are scrolled to.
                column = column.child_element(paragraph(&place.help, styles.muted()));
            }
            let mut fields = Column::new();
            for (index, (field, options)) in form.fields.iter().zip(options).enumerate() {
                if field.hidden {
                    continue;
                }
                fields = fields.child(HitArea::from_element(
                    field_id(index),
                    field_view(ui, field, options, form.focus == index),
                ));
            }
            let focused = form.focused().map(|field| match &field.control {
                // The whole list may be higher than the dialog.
                Control::Places { chosen, .. } if chosen.get().is_some_and(|at| at > 0) => {
                    option_id(form.focus, chosen.get().unwrap_or(0))
                }
                _ => field_id(form.focus),
            });
            let focused = focused.map(LayoutId::new);
            column.flex(Flex::new(
                1,
                ScrollArea::new("machines.dialog.fields", scroll, bar, Element::new(fields))
                    .reveal(focused),
            ))
        }
        _ => column,
    };
    if !view.buttons.is_empty() {
        column = column
            .child(SizeBox::new(Column::new()).height(1))
            .child_element(buttons(ui, &view.buttons));
    }
    Element::new(column)
}

/// The places below each other. What the chosen one means is above all fields.
fn places<'a>(
    styles: &Styles,
    field: &'a Field,
    label: Line,
    spots: &'a [SpotView],
) -> Element<'a> {
    let mut column = Column::new().child_element(one_line(label));
    if let Some(error) = &field.error {
        column = column.child_element(paragraph(&format!("✗ {error}"), styles.error()));
    }
    for spot in spots {
        if let Some(group) = &spot.group {
            column = column.child_element(one_line(group.clone()));
        }
        column = column.child(HitArea::from_element(spot.id.clone(), spot_element(spot)));
    }
    Element::new(Keyed::new(format!("field.{}", field.id), column))
}

fn field_view<'a>(
    ui: &'a MachinesUi,
    field: &'a Field,
    options: &'a Options<'a>,
    focused: bool,
) -> Element<'a> {
    let styles = &ui.styles;
    if let Control::Text { input, rows } = &field.control {
        let mut view =
            TextInputBoxComponent::new(format!("machines.dialog.{}", field.id), TEXT, input)
                .label(&field.label)
                .required(field.required)
                .placeholder(&field.help)
                .single_line(*rows == 1)
                .policy(
                    TextInputBoxPolicy::labeled_field()
                        .focused(focused)
                        .rows(1, Some(*rows)),
                )
                .chrome(styles.overlay.chrome)
                .styles(styles.overlay.text_input_box_styles())
                .field_styles(styles.overlay.form_field_styles());
        // The placeholder says it until something is typed.
        if let Some(error) = &field.error {
            view = view.error(error);
        } else if !field.help.is_empty() && !input.borrow().buffer().text().is_empty() {
            // Beside the component, whose help has one line and would cut it.
            return Element::new(
                Column::new()
                    .child(view)
                    .child_element(paragraph(&field.help, styles.muted())),
            );
        }
        return Element::new(view);
    }
    let label = Line::from_spans(vec![Span::styled(
        field.label.clone(),
        if focused {
            styles.accent().add_modifier(Modifier::BOLD)
        } else {
            styles.strong()
        },
    )]);
    if let Options::Fold(id, label) = options {
        let ink = if focused {
            styles.accent().add_modifier(Modifier::BOLD)
        } else {
            styles.strong()
        };
        let label = Line::from_spans(vec![Span::styled(label.clone(), ink)]);
        let column = Column::new()
            .child_element(one_line(label))
            .child_element(paragraph(&field.help, styles.muted()));
        return Element::new(HitArea::new(id.clone(), column));
    }
    if let Options::Places(spots) = options {
        return places(styles, field, label, spots);
    }
    let content: Element<'a> = match (options, &field.control) {
        (
            Options::Pick {
                tabs,
                width,
                short,
                id,
            },
            Control::Pick { state, .. },
        ) => Element::new(ByWidth(move |room| {
            if *width > room {
                return Element::new(HitArea::from_element(id.clone(), one_line(short.clone())));
            }
            Element::new(
                SizeBox::new(
                    TabBarComponent::new(format!("{id}.tabs"), tabs, state)
                        .policy(TabBarPolicy {
                            keyboard: TabBarKeyboardPolicy::disabled(),
                            ..TabBarPolicy::interactive()
                        })
                        .styles(styles.overlay.tab_bar_styles()),
                )
                .height(1),
            )
        })),
        (Options::Many(lines), _) => {
            let mut column = Column::new();
            for (id, line) in lines {
                column = column.child(HitArea::from_element(id.clone(), one_line(line.clone())));
            }
            Element::new(column)
        }
        _ => Element::new(Column::new()),
    };
    let mut column = Column::new()
        .child_element(one_line(label))
        .child_element(content);
    if let Some(error) = &field.error {
        column = column.child_element(paragraph(&format!("✗ {error}"), styles.error()));
    } else if let Some(about) = field.about() {
        column = column.child_element(paragraph(about, styles.muted()));
    }
    Element::new(Keyed::new(format!("field.{}", field.id), column))
}
