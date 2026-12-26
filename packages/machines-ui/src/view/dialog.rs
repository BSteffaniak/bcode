//! Dialogs: the palette, the help, forms and questions.
use bcode_machines_ui_models::Standing;
use bmux_tui::{
    component::{Constraints, Element, LayoutCx, LayoutId},
    composition::{Column, Flex, HitArea, Keyed, Row, SizeBox},
    geometry::{Insets, Rect, Size},
    style::Modifier,
    text::{Line, Span, TrailingAlign, TrailingPlacement},
};
use bmux_tui_components::{
    modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing},
    selectable_list::SelectableListItem,
    tab_bar::{TabBarComponent, TabBarKeyboardPolicy, TabBarPolicy, TabItem},
    text_input_box::{TextInputBoxComponent, TextInputBoxPolicy},
};

use super::{
    ButtonView, ByWidth, Click, Frame, buttons, list::list, one_line, paragraph,
    scroll::ScrollArea, wrapped,
};
use crate::{
    app::MachinesUi,
    form::{Control, Field, TEXT},
    keymap::{Action, Scope},
    modal::{Deed, Losses, Modal, Offer},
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
    Confirm(Vec<Line>),
}

impl<'a> DialogView<'a> {
    pub fn new(
        ui: &'a MachinesUi,
        size: Size,
        spin: &str,
        clicks: &mut Vec<(String, Click)>,
    ) -> Option<Self> {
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
            }
        };
        Some(match ui.modal.as_ref()? {
            Modal::Palette(palette) => Self {
                title: match ui.selected_machine() {
                    Some(machine) if palette.possible_only => title(&machine.name),
                    _ => title("What to do"),
                },
                content: Content::Palette(
                    ui.offers(palette)
                        .iter()
                        .map(|offer| offer_item(ui, offer, size))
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
                let mut lines = vec![Line::from_spans(vec![Span::styled(
                    confirm.text.clone(),
                    styles.text(),
                )])];
                for item in &confirm.items {
                    lines.push(Line::default());
                    lines.push(Line::from_spans(vec![Span::styled(
                        item.name.clone(),
                        styles.strong(),
                    )]));
                    let line =
                        |text: String, style| Line::from_spans(vec![Span::styled(text, style)]);
                    match &item.losses {
                        Losses::Looking => lines.push(line(
                            format!("  {spin} looking for what is only there"),
                            styles.muted(),
                        )),
                        Losses::Known(losses) if losses.is_empty() => {
                            lines.push(line("  ✓ nothing is lost".to_owned(), styles.success()));
                        }
                        Losses::Known(losses) => lines.extend(
                            losses
                                .iter()
                                .map(|loss| line(format!("  ! {loss}"), styles.warning())),
                        ),
                        Losses::Unknown(why) => lines.push(line(
                            format!("  ! it is not known what would be lost: {why}"),
                            styles.error(),
                        )),
                    }
                }
                Self {
                    title: title(&confirm.title),
                    content: Content::Confirm(lines),
                    buttons: vec![
                        button(Click::Close, "Leave it", 6, !confirm.agreed),
                        button(Click::Agree, &confirm.button, 5, confirm.agreed),
                    ],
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

fn offer_item(ui: &MachinesUi, offer: &Offer, size: Size) -> SelectableListItem {
    let styles = &ui.styles;
    let key = match &offer.deed {
        Deed::Usual(action) => ui.keys.get(action).map_or("", |key| key),
        Deed::Own(_) => "",
    };
    let (ink, trailing) = offer.refusal.as_ref().map_or_else(
        || {
            let bold = styles.accent().add_modifier(Modifier::BOLD);
            (styles.text(), Span::styled(format!("{key} "), bold))
        },
        |refusal| {
            let muted = styles.muted();
            (muted, Span::styled(format!("{refusal}  {key} "), muted))
        },
    );
    let title = Span::styled(format!(" {}", offer.title), ink);
    SelectableListItem::rich(offer.id.clone(), Line::from_spans(vec![title])).trailing(
        Line::from_spans(vec![trailing]),
        // A key matters more than the end of the words.
        TrailingPlacement::new(TrailingAlign::Right)
            .keep_visible(offer.refusal.is_none() || size.width >= 60),
    )
}

fn field_id(index: usize) -> String {
    format!("machines.dialog.field.{index}")
}

fn options<'a>(
    styles: &Styles,
    field: &'a Field,
    index: usize,
    clicks: &mut Vec<(String, Click)>,
) -> Options<'a> {
    let id = |option: usize| format!("machines.dialog.option.{index}.{option}");
    match &field.control {
        Control::Text { .. } => Options::None,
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
    let margin = Insets::new(1, 1, 1, 1);
    let highest = match &view.content {
        Content::Palette(_) => PALETTE,
        _ => size.height,
    };
    let shell = |height: u16| {
        ModalFrame::new(
            ModalSizing::new(
                Size::new(WIDTH.min(size.width), height),
                Size::new(WIDTH, height),
                margin,
            ),
            ui.styles.modal,
        )
        .title(view.title.clone())
        .chrome(ui.styles.theme.chrome)
        .padding(Insets::new(0, 1, 0, 2))
    };
    let probe = shell(size.height);
    let parent = Rect::new(0, 0, size.width, size.height);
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
    Some(Element::new(ModalFrameComponent::new(
        "machines.dialog",
        shell(height),
        body(ui, view, modal),
    )))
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
        (Content::Confirm(lines), Modal::Confirm(confirm)) => column.flex(Flex::new(
            1,
            ScrollArea::new(
                "machines.dialog.losses",
                &confirm.scroll,
                bar,
                wrapped(lines.clone()),
            ),
        )),
        (Content::Form(options), Modal::Form(form, scroll)) => {
            let mut fields = Column::new();
            for (index, (field, options)) in form.fields.iter().zip(options).enumerate() {
                fields = fields.child(HitArea::from_element(
                    field_id(index),
                    field_view(ui, field, options, form.focus == index),
                ));
            }
            let focused =
                (form.focus < form.fields.len()).then(|| LayoutId::new(field_id(form.focus)));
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
            view = view.help(&field.help);
        }
        return Element::new(view);
    }
    let label = Line::from_spans(vec![
        Span::styled(if focused { "› " } else { "  " }, styles.accent()),
        Span::styled(
            field.label.clone(),
            if focused {
                styles.accent().add_modifier(Modifier::BOLD)
            } else {
                styles.strong()
            },
        ),
    ]);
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
    let mut column = Column::new().child_element(one_line(label)).child(
        Row::new()
            .child(SizeBox::new(Column::new()).width(2))
            .flex(Flex::from_element(1, content)),
    );
    if let Some(error) = &field.error {
        column = column.child_element(paragraph(&format!("  ✗ {error}"), styles.error()));
    } else if !field.help.is_empty() {
        column = column.child_element(paragraph(&format!("  {}", field.help), styles.muted()));
    }
    Element::new(Keyed::new(format!("field.{}", field.id), column))
}
