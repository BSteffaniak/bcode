//! The panels about a machine or an agent.
use std::{collections::BTreeMap, fmt::Write as _, time::Instant};

use bcode_machines_ui_models::{
    Ability, AgentStatus, AskKind, Life, MachineStatus, OffUntil, Reach, Speaker, Standing,
};
use bmux_tui::{
    chrome::Border,
    component::{Component, Element, LayoutId},
    composition::{Column, Flex, HitArea, Keyed, Padding, Row, SizeBox, Surface, TextBlock},
    geometry::{Insets, Point, Rect},
    style::Modifier,
    text::{Line, Span, Text, TextWrap},
};
use bmux_tui_components::{
    chart::{
        Chart, ChartAxes, ChartAxis, ChartAxisVisibility, ChartBounds, ChartClipping, ChartDataset,
        ChartPoint, ChartPolicy,
    },
    empty_state::EmptyStateComponent,
    labeled_details::{DetailItem, LabelPlacement, LabeledDetailsComponent},
    panel_layout::PanelContent,
    sparkline::{SparklineComponent, SparklinePolicy},
    tab_bar::{TabBar, TabBarComponent, TabBarKeyboardPolicy, TabBarPolicy, TabItem},
    text_input_box::{TextInputBoxComponent, TextInputBoxPolicy},
};

use super::{
    ASK, ButtonView, ByWidth, Click, Frame, beside, buttons,
    frame::{Empty, about_machine, asked_in_row, doing},
    on_pane, one_line,
    scroll::{Reading, ScrollArea},
    transcript::TranscriptArea,
    wrapped,
};
use crate::{
    app::{Focus, MachinesUi},
    form::TEXT,
    keymap::Action,
    live::Phase,
    panels::Pane,
    rows::{Target, provider_name},
    styles::{Styles, glyph},
    text,
};

/// What tells how much of a request is not shown.
const REST: &str = "machines.act.whole-request";
/// Samples that the small charts show.
const SPARK: usize = 8;

/// One number with how it was before.
#[derive(Debug)]
pub struct Vital {
    label: &'static str,
    samples: Vec<u64>,
    value: Line,
}

/// What is asked, with everything that can be answered.
#[derive(Debug, Default)]
pub struct AskView {
    title: Line,
    body: Vec<Line>,
    /// Options of a question.
    options: Vec<OptionView>,
    note: Option<Line>,
    buttons: Vec<ButtonView>,
}

/// An option of a question.
#[derive(Debug)]
pub struct OptionView {
    /// What a press on it is known by.
    id: String,
    mark: Line,
    lines: Vec<Line>,
}

/// Something that was said or done.
#[derive(Debug)]
pub struct EntryView {
    id: LayoutId,
    symbol: Line,
    lines: Vec<Line>,
    /// Whether an empty row comes before it.
    apart: bool,
}

/// One value over time.
#[derive(Debug)]
pub struct History {
    title: Line,
    points: Vec<ChartPoint>,
    top: f64,
    top_label: String,
}

/// What a panel has.
#[derive(Debug)]
pub enum Page {
    Conversation {
        entries: Vec<EntryView>,
        parts: Vec<LayoutId>,
        /// Why it is only plain text.
        because: Option<Line>,
        note: Option<Line>,
    },
    /// The conversation as Bcode draws it.
    Transcript {
        note: Option<Line>,
        now: Instant,
    },
    Lines(Vec<Line>),
    Load {
        histories: Vec<History>,
        since: String,
    },
    Facts(Vec<DetailItem>),
}

impl Default for Page {
    fn default() -> Self {
        Self::Lines(Vec::new())
    }
}

/// A panel about a machine or an agent.
#[derive(Debug, Default)]
pub struct PanelView {
    title: Line,
    note: Line,
    empty: Option<Empty>,
    heading: Vec<Line>,
    vitals: Vec<Vital>,
    operation: Option<(Line, Vec<ButtonView>)>,
    /// That something is asked, where another panel is used. A press on it goes there.
    waits: Option<(String, Line)>,
    ask: Option<AskView>,
    /// Rows for what is asked, before it scrolls.
    ask_rows: u64,
    /// It takes the place of everything below it.
    whole_ask: bool,
    /// The panels that could be here instead, where only one has room.
    tabs: Vec<TabItem<'static>>,
    /// Whether an empty row comes before what the panel is for.
    apart: bool,
    page: Page,
    /// What the user wrote that the conversation does not have yet.
    sent: Vec<SentView>,
    composer: Option<ComposerView>,
}

/// A message on its way.
#[derive(Debug)]
struct SentView {
    lines: Vec<Line>,
    /// At most so many rows of it.
    rows: u64,
    how: Line,
}

/// Where the user writes to an agent.
#[derive(Debug)]
struct ComposerView {
    id: String,
    /// What it says without a text.
    placeholder: String,
    /// Whether the keys are for this agent, so that it is the text that they change.
    used: bool,
}

/// The panels that the frame shows, and the titles of all others.
pub fn views(
    ui: &MachinesUi,
    now: Instant,
    spin: &str,
    clicks: &mut Vec<(String, Click)>,
) -> BTreeMap<Pane, PanelView> {
    let mut views: BTreeMap<_, _> = ui
        .pages
        .keys()
        .map(|pane| {
            let view = PanelView {
                title: label(ui, pane),
                ..PanelView::default()
            };
            (pane.clone(), view)
        })
        .collect();
    let Some(placed) = &ui.placed else {
        return views;
    };
    for one in &placed.panels {
        if one.key == Pane::Machines || one.shape.minimized() {
            continue;
        }
        let frame = if placed.bare { 0 } else { 2 };
        let rows = one.rect.height.saturating_sub(frame);
        let mut view = PanelView::new(ui, &one.key, rows, now, spin, clicks);
        view.apart = !placed.focus_only
            && rows >= 20
            && !(view.heading.is_empty() || view.ask.is_some() || view.whole_ask);
        if placed.focus_only && view.empty.is_none() {
            view.tabs = tabs(ui).split_off(ui.first_tab);
        }
        views.insert(one.key.clone(), view);
    }
    views
}

/// The tabs of all panels that are open, for where only one of them has room.
fn tabs(ui: &MachinesUi) -> Vec<TabItem<'static>> {
    let open = ui.panels.open();
    let tabs = TAB_IDS.into_iter().zip(&open);
    tabs.map(|(id, pane)| TabItem::rich(id, label(ui, pane)))
        .collect()
}

const fn tab_policy() -> TabBarPolicy {
    let mut policy = TabBarPolicy::interactive().separator("");
    policy.keyboard = TabBarKeyboardPolicy::disabled();
    policy
}

/// The first tab to show, so that the one in front is seen as a whole.
pub fn first_tab(ui: &MachinesUi, front: usize, width: u16) -> usize {
    let tabs = tabs(ui);
    let bar = TabBar::new(&tabs).policy(tab_policy());
    let places = bar.hit_rects(Rect::new(0, 0, width, 1));
    let Some(end) = places.get(front).map(|place| place.right()) else {
        return 0;
    };
    let fits = |place: &Rect| end - place.x <= width;
    places.iter().position(fits).unwrap_or(front).min(front)
}

/// The bar with the tabs, where only one panel has room.
pub const TABS: &str = "machines.tabs";

/// Which of all open panels has its tab at `point`, with the tabs drawn in `bar`.
pub fn tab_at(ui: &MachinesUi, bar: Rect, point: Point) -> Option<usize> {
    let tabs = tabs(ui).split_off(ui.first_tab);
    let places = TabBar::new(&tabs).policy(tab_policy()).hit_rects(bar);
    let mut places = places.iter();
    let tab = places.position(|place| bar.contains(point) && place.contains(point))?;
    Some(ui.first_tab + tab)
}

impl PanelView {
    fn new(
        ui: &MachinesUi,
        pane: &Pane,
        rows: u16,
        now: Instant,
        spin: &str,
        clicks: &mut Vec<(String, Click)>,
    ) -> Self {
        let styles = &ui.styles;
        let own = matches!(pane, Pane::Own(_));
        // Whether the keys are for the agent here, or for that of another panel.
        let used = if own {
            ui.uses_own() && ui.page == *pane
        } else {
            !ui.uses_own()
        };
        // One of the panels about the selection tells how that is and what it asks.
        let bears = own || ui.bearer() == Some(pane);
        let mut view = Self {
            title: label(ui, pane),
            operation: (bears && used)
                .then(|| operation(ui, spin, clicks))
                .flatten(),
            ask_rows: (u64::from(rows + 4) / 4).max(2),
            ..Self::default()
        };
        let (machine, agent) = ui.about(pane);
        let Some(machine) = machine else {
            view.without_machine(ui, pane, bears);
            return view;
        };
        view.note = position(ui, machine, agent.filter(|_| bears));
        if bears {
            view.heading = heading(ui, machine, agent, rows >= 13);
        }
        if bears && !own && rows >= 17 {
            view.vitals = vitals(styles, machine);
        }
        if bears && used {
            view.ask = ask(ui, now, clicks);
            view.whole_ask = ui.shows_whole();
        } else if let Some(asked) = waits(machine, agent).filter(|_| bears) {
            let id = format!("machines.waits.{pane:?}");
            clicks.push((id.clone(), Click::Go(pane.clone())));
            let text = format!("? {asked}");
            view.waits = Some((id, styled(text, styles.warning())));
        }
        view.page = match pane {
            Pane::Conversation | Pane::Own(_) => {
                super::conversation::page(ui, pane, machine, agent, spin, now)
            }
            Pane::Work => Page::Lines(work(styles, machine, ui.host.now())),
            Pane::Load => load(ui, machine),
            Pane::Costs => Page::Facts(costs(ui, machine)),
            Pane::Machine | Pane::Machines => Page::Facts(facts(ui, machine, agent)),
        };
        if pane.is_conversation() && !view.whole_ask {
            view.sent = sent(ui, pane, rows, spin);
        }
        let writable = agent.is_some() && MachinesUi::can_reach(machine);
        let writes = used && ui.focus == Focus::Composer && ui.page == *pane;
        if writes || writable && pane.is_conversation() && rows >= 15 && !view.whole_ask {
            view.composer = Some(composer(ui, pane, used, clicks));
        }
        view
    }

    fn without_machine(&mut self, ui: &MachinesUi, pane: &Pane, bears: bool) {
        let muted = |text: &str| Line::from_spans(vec![Span::styled(text, ui.styles.muted())]);
        let writes = ui.focus == Focus::Composer && ui.page == *pane;
        if let Pane::Own(_) = pane {
            let mut lines = vec![muted("This agent is not there any more.")];
            if let Some(key) = ui.keys.get(&Action::Close) {
                lines.push(muted(&format!("{key} closes its panel.")));
            }
            self.page = Page::Lines(lines);
        } else if let Some(Target::New(id)) = &ui.selected
            && let Some(operation) = ui.operations.iter().find(|one| one.id == *id)
        {
            self.note = styled(format!(" {} ", operation.name), ui.styles.pane_note());
            let mut lines = Vec::new();
            if let bcode_machines_ui_models::Command::Create(new) = &operation.command
                && bears
            {
                let task = new.task.as_ref().map(|task| task.text.as_str());
                for (label, value) in [
                    ("Profile", new.profile.as_deref()),
                    ("Provider", new.provider.as_deref()),
                    ("First task", task),
                ] {
                    if let Some(value) = value {
                        lines.push(muted(label));
                        lines.extend(value.lines().map(|line| {
                            Line::from_spans(vec![Span::styled(
                                format!("  {line}"),
                                ui.styles.text(),
                            )])
                        }));
                    }
                }
            }
            if lines.is_empty() {
                lines.push(muted("Its agents and what it uses are shown once it runs."));
            }
            self.page = Page::Lines(lines);
        } else {
            self.empty = Some(Empty {
                title: "Nothing is selected".to_owned(),
                body: vec![muted("What a machine and its agent do is shown here.")],
                actions: Vec::new(),
            });
        }
        if writes {
            // What is being written stays, also when it can go nowhere.
            self.empty = None;
            self.page = Page::Lines(vec![muted(
                "This machine is gone. What you wrote is below.",
            )]);
            self.composer = Some(ComposerView {
                id: "machines.composer".to_owned(),
                placeholder: "The machine is gone".to_owned(),
                used: true,
            });
        }
    }
}

/// What is on its way to the agent of this panel, the newest where there is little room.
fn sent(ui: &MachinesUi, pane: &Pane, rows: u16, spin: &str) -> Vec<SentView> {
    let styles = &ui.styles;
    let session = ui.session_of(pane);
    let all = (ui.sent.iter()).filter(|one| Some(&one.session) == session.as_ref());
    let all: Vec<_> = all.collect();
    let (most, rows) = if rows >= 15 { (3, 3) } else { (1, 1) };
    let shown = all.iter().skip(all.len().saturating_sub(most));
    shown
        .map(|one| SentView {
            lines: (one.text.lines())
                .map(|line| styled(line.replace(char::is_control, " "), styles.strong()))
                .collect(),
            rows,
            how: if one.arrived.is_some() {
                styled(
                    "  ✓ sent, and shown above once the agent begins with it",
                    styles.success(),
                )
            } else {
                styled(format!("  {spin} being sent"), styles.accent())
            },
        })
        .collect()
}

/// Where to write to the agent of this panel.
fn composer(
    ui: &MachinesUi,
    pane: &Pane,
    used: bool,
    clicks: &mut Vec<(String, Click)>,
) -> ComposerView {
    let what = if used && ui.writes_answer() {
        "Answer in your own words"
    } else {
        "Write to the agent"
    };
    let key = ui.keys.get(&Action::Message).filter(|_| used);
    let id = if used {
        "machines.composer".to_owned()
    } else {
        let id = format!("machines.write.{pane:?}");
        clicks.push((id.clone(), Click::Write(pane.clone())));
        id
    };
    ComposerView {
        id,
        placeholder: key.map_or_else(|| what.to_owned(), |key| format!("{what} ({key})")),
        used,
    }
}

/// Cells of an agent's title among tabs.
const TITLE: usize = 24;

/// How a panel is called on its tab, and as its title where it stands alone.
fn label(ui: &MachinesUi, pane: &Pane) -> Line {
    let (machine, agent) = ui.about(pane);
    let name = match (pane, agent) {
        (Pane::Own(_), Some(agent)) => {
            return Line::raw(agent.title.replace('\n', " ")).truncate(TITLE);
        }
        _ => pane.label(),
    };
    let mut label = vec![Span::raw(name)];
    let checkouts = machine.map_or(&[][..], |machine| &machine.checkouts);
    let only_there = checkouts.iter().filter(|one| !one.is_safe()).count();
    if *pane == Pane::Work && only_there > 0 {
        label.push(Span::styled(format!(" {only_there}"), ui.styles.warning()));
    }
    Line::from_spans(label)
}

/// What tells the tabs apart, for as many panels as there can be.
const TAB_IDS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// Which machine this is about, and which of several agents there.
fn position(ui: &MachinesUi, machine: &MachineStatus, agent: Option<&AgentStatus>) -> Line {
    let count = machine.agents.len();
    let at = agent.and_then(|agent| machine.agents.iter().position(|one| one.id == agent.id));
    let text = match at {
        Some(at) if count > 1 => format!(" {} · agent {} of {count} ", machine.name, at + 1),
        _ => format!(" {} ", machine.name),
    };
    styled(text, ui.styles.pane_note())
}

fn operation(
    ui: &MachinesUi,
    spin: &str,
    clicks: &mut Vec<(String, Click)>,
) -> Option<(Line, Vec<ButtonView>)> {
    let operation = ui.operation_here()?;
    let id = "machines.operation".to_owned();
    clicks.push((id.clone(), Click::End(operation.id)));
    let key = ui.keys.get(&Action::CancelOperation);
    let button = |label: &str| {
        vec![ButtonView {
            id,
            label: key.map_or_else(|| label.to_owned(), |key| format!("{label} {key}")),
            state: 4,
            focused: false,
            disabled: false,
        }]
    };
    let text = operation.text();
    Some(if operation.runs() {
        let spent = text::span(operation.started.elapsed().as_secs());
        (
            Line::from_spans(vec![
                Span::styled(format!("{spin} {text}"), ui.styles.accent()),
                Span::styled(format!("  {spent}"), ui.styles.muted()),
            ]),
            button("Cancel"),
        )
    } else {
        (
            Line::from_spans(vec![Span::styled(format!("✗ {text}"), ui.styles.error())]),
            button("Dismiss"),
        )
    })
}

/// What it is and how it stands.
fn heading(
    ui: &MachinesUi,
    machine: &MachineStatus,
    agent: Option<&AgentStatus>,
    whole: bool,
) -> Vec<Line> {
    let styles = &ui.styles;
    let standing = match agent {
        Some(agent) if machine.standing() < Standing::Changing => {
            if machine.standing() == Standing::Unreachable {
                Standing::Unreachable
            } else {
                Standing::of_agent(agent)
            }
        }
        _ => machine.standing(),
    };
    let mut first = vec![
        Span::styled(
            format!("{} {}", glyph(standing), standing.label()),
            styles.standing(standing).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    let mut lines = Vec::new();
    if let Some(agent) = agent {
        first.push(Span::styled(agent.title.clone(), styles.strong()));
        let mut parts = vec![agent.harness.as_deref().unwrap_or("bcode")];
        parts.extend(agent.model.as_deref());
        parts.extend(agent.branch.as_deref());
        parts.extend(agent.directory.as_deref());
        lines.push(Line::from_spans(vec![Span::styled(
            parts.join(" · "),
            styles.muted(),
        )]));
    } else if let Some(detail) = &machine.detail {
        first.push(Span::styled(detail.replace('\n', " "), styles.text()));
    }
    lines.insert(0, Line::from_spans(first));
    if let Reach::Unreachable(reason) = &machine.reach
        && machine.life == Life::Running
    {
        lines.insert(
            1,
            Line::from_spans(vec![Span::styled(
                format!("It does not answer: {}", reason.replace('\n', " ")),
                styles.error(),
            )]),
        );
    }
    if let Some(why) = &machine.needless {
        lines.push(styled(
            format!("! {}", why.replace('\n', " ")),
            styles.warning(),
        ));
    }
    if whole {
        lines.push(Line::from_spans(vec![Span::styled(
            about_machine(ui, machine),
            styles.muted(),
        )]));
    }
    lines
}

fn vitals(styles: &Styles, machine: &MachineStatus) -> Vec<Vital> {
    let Some(usage) = machine.usage else {
        return Vec::new();
    };
    let last = |value: &dyn Fn(&bcode_machines_ui_models::Sample) -> u64| -> Vec<u64> {
        machine.history.iter().map(value).collect()
    };
    let value = |percent: u32| {
        Line::from_spans(vec![Span::styled(
            format!("{percent}%"),
            if percent < 80 {
                styles.text()
            } else {
                styles.level(percent)
            },
        )])
    };
    vec![
        Vital {
            label: "load",
            samples: last(&|sample| sample.load.into()),
            value: value(usage.load),
        },
        Vital {
            label: "memory",
            samples: last(&|sample| sample.memory.into()),
            value: value(usage.memory().into()),
        },
        Vital {
            label: "disk",
            samples: last(&|sample| sample.disk.into()),
            value: value(usage.disk().into()),
        },
    ]
}

pub(super) fn styled(text: impl Into<String>, style: bmux_tui::style::Style) -> Line {
    Line::from_spans(vec![Span::styled(text, style)])
}

/// What an agent or its machine waits for, in one line.
fn waits(machine: &MachineStatus, agent: Option<&AgentStatus>) -> Option<String> {
    let agent = agent.filter(|agent| !agent.asks.is_empty());
    agent
        .map(doing)
        .or_else(|| machine.asks.first().map(asked_in_row))
}

/// What is asked, in the words and with the marks that a session has for it.
#[allow(clippy::too_many_lines)] // One arm for each kind of question.
fn ask(ui: &MachinesUi, now: Instant, clicks: &mut Vec<(String, Click)>) -> Option<AskView> {
    let ask = ui.ask()?;
    // An answer now would be for what was there before.
    let disabled = !ui.is_read(now);
    let styles = &ui.styles;
    let title = |text: String| {
        Line::from_spans(vec![Span::styled(
            text,
            styles.accent().add_modifier(Modifier::BOLD),
        )])
    };
    let waiting = ui.asks();
    let more =
        (waiting > 1).then(|| styled(format!("{} more after this", waiting - 1), styles.muted()));
    clicks.push((REST.to_owned(), Click::Act(Action::WholeRequest)));
    let mut act = |action: Action, label: &str, state: usize| {
        let id = format!("machines.act.{}", action.name());
        clicks.push((id.clone(), Click::Act(action)));
        ButtonView {
            id,
            label: ui
                .keys
                .get(&action)
                .map_or_else(|| label.to_owned(), |key| format!("{label} {key}")),
            state,
            focused: false,
            disabled: disabled && action != Action::Open,
        }
    };
    Some(match &ask.kind {
        AskKind::Permission {
            tool,
            detail,
            can_remember,
        } => {
            let buttons = if *can_remember {
                vec![
                    act(Action::Allow, "Approve once", 0),
                    act(Action::AllowAlways, "Remember allow", 1),
                    act(Action::Deny, "Deny once", 2),
                ]
            } else {
                vec![
                    act(Action::Allow, "Approve", 0),
                    act(Action::Deny, "Deny", 2),
                ]
            };
            AskView {
                title: title(format!("Permission requested: {tool}")),
                body: detail
                    .lines()
                    .map(|line| styled(line, styles.text()))
                    .collect(),
                note: more,
                buttons,
                ..AskView::default()
            }
        }
        AskKind::Other { text } => AskView {
            title: title("It waits for you".to_owned()),
            body: text
                .lines()
                .map(|line| styled(line, styles.text()))
                .collect(),
            note: more,
            buttons: vec![act(Action::Open, "Open the session", 0)],
            ..AskView::default()
        },
        AskKind::Questions { questions } => {
            let question = ui.draft.question(ask)?;
            let mut buttons = Vec::new();
            if question.several {
                clicks.push(("machines.send-marked".to_owned(), Click::SendMarked));
                buttons.push(ButtonView {
                    id: "machines.send-marked".to_owned(),
                    label: "Send ⏎".to_owned(),
                    state: 3,
                    focused: false,
                    disabled,
                });
            }
            let options = question
                .options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    let id = format!("machines.option.{index}");
                    clicks.push((id.clone(), Click::Option(index)));
                    // Only nine have a key. The others can be pressed.
                    let key = if index < 9 {
                        format!("{}. ", index + 1)
                    } else {
                        "   ".to_owned()
                    };
                    let mark = match (question.several, ui.draft.marked.contains(&index)) {
                        (true, true) => "[x] ",
                        (true, false) => "[ ] ",
                        (false, _) => "( ) ",
                    };
                    OptionView {
                        id,
                        mark: Line::from_spans(vec![
                            Span::styled(key, styles.muted()),
                            Span::styled(mark, styles.accent()),
                        ]),
                        lines: std::iter::once(styled(option.label.clone(), styles.text()))
                            .chain(option.about.iter().flat_map(|about| {
                                about.lines().map(|line| styled(line, styles.muted()))
                            }))
                            .collect(),
                    }
                })
                .collect();
            AskView {
                title: title(if questions.len() > 1 {
                    format!(
                        "Question {} of {}",
                        ui.draft.position() + 1,
                        questions.len()
                    )
                } else {
                    "Question".to_owned()
                }),
                body: question
                    .text
                    .lines()
                    .map(|line| styled(line, styles.strong()))
                    .collect(),
                options,
                note: match (question.free, question.options.is_empty()) {
                    (true, false) => Some(styled(
                        format!(
                            "or answer in your own words: {}",
                            ui.keys.get(&Action::Message).map_or("", |key| key)
                        ),
                        styles.muted(),
                    )),
                    (true, true) => Some(styled(
                        format!(
                            "answer: {}",
                            ui.keys.get(&Action::Message).map_or("", |key| key)
                        ),
                        styles.muted(),
                    )),
                    _ => more,
                },
                buttons,
            }
        }
    })
}

/// What was said as plain text, or why there is nothing.
pub(super) fn conversation(
    ui: &MachinesUi,
    pane: &Pane,
    machine: &MachineStatus,
    agent: Option<&AgentStatus>,
    spin: &str,
) -> Page {
    let styles = &ui.styles;
    let talk = ui.talks.of(ui.session_of(pane).as_ref());
    let note = |text: &str| Page::Lines(vec![styled(text, styles.muted())]);
    if agent.is_none() {
        return if machine.life == Life::Running {
            Page::Lines(vec![
                styled("No agent works here yet.", styles.text()),
                Line::from_spans(vec![
                    Span::styled(
                        ui.keys.get(&Action::Task).cloned().unwrap_or_default(),
                        styles.accent().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  give it a task", styles.muted()),
                ]),
            ])
        } else {
            note("Its conversations can be read again once it runs.")
        };
    }
    let Some(conversation) = talk.snapshot() else {
        return match talk.phase() {
            Phase::Failed(error) => Page::Lines(vec![styled(error, styles.error())]),
            _ if talk.state().reason().is_some() => Page::Lines(vec![styled(
                format!(
                    "It cannot be read: {}",
                    talk.state().reason().unwrap_or_default()
                ),
                styles.error(),
            )]),
            _ if !MachinesUi::can_reach(machine) => note("It cannot be read now."),
            _ => note(&format!("{spin} reading")),
        };
    };
    if conversation.entries.is_empty() {
        return note("Nothing was said yet.");
    }
    let mut same = BTreeMap::<(Option<u64>, u8), usize>::new();
    let mut before = None;
    let entries: Vec<_> = conversation
        .entries
        .iter()
        .map(|entry| {
            let (symbol, kind, look, words) = match entry.speaker {
                Speaker::Person => ("› ", 0, styles.accent(), styles.strong()),
                Speaker::Agent => ("● ", 1, styles.muted(), styles.text()),
                Speaker::Tool => ("▸ ", 2, styles.muted(), styles.muted()),
                Speaker::Problem => ("✗ ", 3, styles.error(), styles.error()),
            };
            // Entries of the same second are told apart by their order.
            let nth = same.entry((entry.at, kind)).or_default();
            *nth += 1;
            let tool = entry.speaker == Speaker::Tool;
            let apart = before.is_some() && !(tool && before == Some(Speaker::Tool));
            before = Some(entry.speaker);
            EntryView {
                id: LayoutId::new(format!(
                    "machines.entry.{}.{kind}.{nth}",
                    entry.at.unwrap_or_default()
                )),
                symbol: styled(symbol, look.add_modifier(Modifier::BOLD)),
                lines: entry.text.lines().map(|line| styled(line, words)).collect(),
                apart,
            }
        })
        .collect();
    let stale = talk
        .state()
        .reason()
        .map(|reason| styled(format!("! not followed now: {reason}"), styles.error()));
    let because = (ui.talks.plain_because(pane))
        .map(|why| styled(format!("Plain text: {why}"), styles.muted()));
    let earlier = conversation.earlier.then(|| {
        styled(
            format!(
                "Earlier: {} opens the whole session",
                ui.keys.get(&Action::Open).map_or("", |key| key)
            ),
            styles.muted(),
        )
    });
    Page::Conversation {
        parts: entries.iter().map(|entry| entry.id.clone()).collect(),
        entries,
        because,
        note: stale.or(earlier),
    }
}

fn work(styles: &Styles, machine: &MachineStatus, now: u64) -> Vec<Line> {
    let mut lines = commands(styles, machine, now);
    if machine.checkouts.is_empty() && !lines.is_empty() && machine.life != Life::Running {
        return lines;
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    lines.extend(checkouts(styles, machine));
    lines
}

/// The commands that this computer runs there, and what can be done about them.
fn commands(styles: &Styles, machine: &MachineStatus, now: u64) -> Vec<Line> {
    let mut lines = Vec::new();
    for command in &machine.commands {
        lines.push(styled(&*command.line, styles.strong()));
        let since = text::span(now.saturating_sub(command.since));
        let mut about = format!("{}  {} for {since}", command.id, command.state);
        if let Some(session) = &command.session {
            let _ = write!(about, ", by session {session}");
        }
        if let Some(detail) = &command.detail {
            let _ = write!(about, ", {detail}");
        }
        lines.push(styled(about, styles.muted()));
    }
    if let Some(first) = machine.commands.first() {
        let id = &first.id;
        let does =
            format!("`bcode machine runs read {id}` shows what it printed, `end {id}` ends it");
        lines.push(styled(does, styles.muted()));
    }
    lines
}

fn checkouts(styles: &Styles, machine: &MachineStatus) -> Vec<Line> {
    if machine.checkouts.is_empty() {
        return vec![styled(
            match (&machine.reach, machine.life) {
                (Reach::Reached, _) if machine.checkouts_unknown => {
                    "Not known, as it could not tell in time."
                }
                (Reach::Reached, _) => "No Git checkouts in its home directory.",
                (_, Life::Running) => "Not known, as it does not answer.",
                _ => "Not known while it is off.",
            },
            styles.muted(),
        )];
    }
    let mut lines = Vec::new();
    for checkout in &machine.checkouts {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let mut first = vec![Span::styled(checkout.path.clone(), styles.strong())];
        if let Some(branch) = &checkout.branch {
            first.push(Span::styled(format!("  {branch}"), styles.accent()));
        }
        if let Some(number) = checkout.pull_request {
            first.push(Span::styled(format!("  PR #{number}"), styles.muted()));
        }
        lines.push(Line::from_spans(first));
        let parts: Vec<_> = [
            (checkout.changed, "changed file", " not committed"),
            (checkout.unpushed, "commit", " not pushed"),
            (checkout.stashes, "stash", ""),
        ]
        .into_iter()
        .filter(|(count, ..)| *count > 0)
        .map(|(count, what, rest)| {
            let what = match (count, what) {
                (1, what) => what.to_owned(),
                (_, "stash") => "stashes".to_owned(),
                (_, what) => format!("{what}s"),
            };
            format!("{count} {what}{rest}")
        })
        .chain(
            (checkout.unread).then(|| "perhaps more, as Git could not tell all of it".to_owned()),
        )
        .collect();
        lines.push(if parts.is_empty() {
            styled("✓ all of it is also elsewhere", styles.success())
        } else {
            styled(
                format!("! only here: {}", parts.join(", ")),
                styles.warning(),
            )
        });
    }
    if machine.checkouts_unknown {
        lines.push(Line::default());
        lines.push(styled(
            "There may be others that it could not look at.",
            styles.muted(),
        ));
    }
    lines
}

fn load(ui: &MachinesUi, machine: &MachineStatus) -> Page {
    let styles = &ui.styles;
    let (Some(usage), Some(first), Some(last)) = (
        machine.usage,
        machine.history.first(),
        machine.history.last(),
    ) else {
        return Page::Lines(vec![styled(
            if machine.life == Life::Running {
                "Nothing is known yet."
            } else {
                "It uses nothing while it is off."
            },
            styles.muted(),
        )]);
    };
    let history =
        |label: &str, now: String, value: &dyn Fn(&bcode_machines_ui_models::Sample) -> u32| {
            let points: Vec<_> = machine
                .history
                .iter()
                .map(|sample| {
                    let at = u32::try_from(sample.at.saturating_sub(first.at)).unwrap_or(u32::MAX);
                    ChartPoint::new(at.into(), value(sample).into())
                })
                .collect();
            let most = machine.history.iter().map(value).max().unwrap_or(0);
            let top = most.max(100).next_multiple_of(100);
            History {
                title: Line::from_spans(vec![
                    Span::styled(format!("{label}  "), styles.strong()),
                    Span::styled(now, styles.muted()),
                ]),
                points,
                top: top.into(),
                top_label: format!("{top}%"),
            }
        };
    let of = |used, total, percent: u8| {
        format!(
            "{percent}%, {} of {}",
            text::bytes(used),
            text::bytes(total)
        )
    };
    Page::Load {
        histories: vec![
            history(
                "Load",
                format!("{}% of its processors", usage.load),
                &|one| one.load,
            ),
            history(
                "Memory",
                of(usage.memory_used, usage.memory_total, usage.memory()),
                &|one| one.memory.into(),
            ),
            history(
                "Disk",
                of(usage.disk_used, usage.disk_total, usage.disk()),
                &|one| one.disk.into(),
            ),
        ],
        since: format!("{} ago", text::span(last.at.saturating_sub(first.at))),
    }
}

fn facts(ui: &MachinesUi, machine: &MachineStatus, agent: Option<&AgentStatus>) -> Vec<DetailItem> {
    let mut items = Vec::new();
    let mut add = |label: &str, value: Option<String>| {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            items.push(DetailItem::new(label, value));
        }
    };
    let left_alone =
        (machine.left_alone.as_ref()).map(|why| format!("running, and left alone: {why}"));
    let life = match machine.life {
        Life::Starting => "starting",
        Life::Running if let Some(left_alone) = &left_alone => left_alone,
        Life::Running if machine.left_alone_since.is_some() => {
            "running, and left alone so that it can fall asleep"
        }
        Life::Running => "running",
        Life::Stopping => "stopping",
        Life::Asleep => "asleep, and wakes when it is used",
        Life::Stopped if machine.off_until == Some(OffUntil::Used) => {
            "stopped as nobody used it, and starts when you use it"
        }
        Life::Stopped => "stopped, its disk is kept",
        Life::Failed => "failed",
    };
    add("State", Some(life.to_owned()));
    add("Provider says", machine.detail.clone());
    add("Still there", machine.needless.clone());
    add(
        "Provider",
        Some(provider_name(&ui.fleet, machine).to_owned()),
    );
    add("Identifier", Some(machine.key.id.clone()));
    add("Size", machine.size.clone());
    add("Profile", machine.profile.clone());
    add("Layers", Some(machine.layers.join(", ")));
    add("Repository", machine.repository.clone());
    add("Project", machine.project.clone());
    add(
        "Stops in",
        machine
            .stops_at
            .filter(|_| machine.life == Life::Running)
            .map(|at| text::long_span(at.saturating_sub(ui.host.now()))),
    );
    add(
        "Disk is kept for",
        machine
            .kept_until
            .filter(|_| machine.life.is_off())
            .map(|at| text::long_span(at.saturating_sub(ui.host.now()))),
    );
    if let Some(provider) = ui.fleet.provider(&machine.key.provider) {
        for (ability, limit) in &provider.abilities.limits {
            let of_a_machine = matches!(
                ability,
                Ability::Extend
                    | Ability::Stop
                    | Ability::Start
                    | Ability::Kept
                    | Ability::Recover
                    | Ability::Snapshots
            );
            if of_a_machine {
                add("Limit", Some(limit.clone()));
            }
        }
        for (ability, what) in [
            (Ability::Extend, "Cannot be extended"),
            (Ability::Stop, "Cannot be stopped"),
            (Ability::Start, "Cannot be started"),
        ] {
            add(what, provider.abilities.refusal(ability).map(str::to_owned));
        }
    }
    if let Some(agent) = agent {
        add("Session", Some(agent.id.clone()));
        add("Directory", agent.directory.clone());
    }
    items
}

/// What is left at the provider of a machine, and what goes on costing something.
fn costs(ui: &MachinesUi, machine: &MachineStatus) -> Vec<DetailItem> {
    let mut items = Vec::new();
    let mut add = |label: &str, value: Option<String>| {
        if let Some(value) = value {
            items.push(DetailItem::new(label, value));
        }
    };
    let now = ui.host.now();
    let left = ui
        .fleet
        .provider(&machine.key.provider)
        .and_then(|provider| provider.allowance.as_ref());
    add(
        "Provider",
        Some(provider_name(&ui.fleet, machine).to_owned()),
    );
    let known = left.map(text::allowance);
    add(
        "Left there",
        known.or_else(|| Some("it does not tell".to_owned())),
    );
    add("Used now", left.and_then(text::rate));
    add(
        "Filled up in",
        left.and_then(|left| left.renews_at)
            .map(|at| text::long_span(at.saturating_sub(now))),
    );
    add("Size", machine.size.clone());
    add(
        "Stops in",
        machine
            .stops_at
            .filter(|_| machine.life == Life::Running)
            .map(|at| text::long_span(at.saturating_sub(now))),
    );
    add(
        "Disk is kept for",
        machine
            .kept_until
            .filter(|_| machine.life.is_off())
            .map(|at| text::long_span(at.saturating_sub(now))),
    );
    if ui.refusal(Action::Notes).is_none()
        && let Some(key) = ui.keys.get(&Action::Notes)
    {
        add("Used so far", Some(format!("{key} asks its provider")));
    }
    items
}

pub fn pane<'a>(ui: &'a MachinesUi, frame: &'a Frame<'a>, pane: &Pane) -> PanelContent<'a> {
    let Some(view) = frame.panels.get(pane) else {
        return PanelContent::new(pane.label(), Column::new());
    };
    let padded = |line: &Line| {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(line.spans.iter().cloned());
        spans.push(Span::raw(" "));
        Line::from_spans(spans)
    };
    let title = padded(&view.title);
    let styles = &ui.styles;
    if let Some(empty) = &view.empty {
        return PanelContent::new(
            title,
            on_pane(
                ui,
                EmptyStateComponent::new(format!("machines.nothing.{pane:?}"), &empty.title)
                    .body(&empty.body)
                    .styles(styles.empty),
            ),
        );
    }
    let mut column = Column::new();
    for line in &view.heading {
        column = column.child_element(one_line(line.clone()));
    }
    if !view.vitals.is_empty() {
        column = column.child_element(vitals_strip(ui, &view.vitals));
    }
    if let Some((line, button)) = &view.operation {
        column = column.child(
            Column::new()
                .child(SizeBox::from_element(wrapped(vec![line.clone()])).max_height(4))
                .child_element(buttons(ui, button)),
        );
    }
    if let Some((id, line)) = &view.waits {
        column = column.child(HitArea::from_element(id.clone(), one_line(line.clone())));
    }
    match &view.ask {
        Some(ask) if view.whole_ask => {
            column = column.flex(Flex::from_element(1, ask_card(ui, ask, None)));
        }
        Some(ask) => column = column.child_element(ask_card(ui, ask, Some(view.ask_rows))),
        None => {}
    }
    if !view.tabs.is_empty() && !view.whole_ask {
        column = column.child(
            SizeBox::new(
                TabBarComponent::new(TABS, &view.tabs, &ui.tabs)
                    .policy(tab_policy())
                    .styles(styles.tabs),
            )
            .height(1),
        );
    }
    if view.apart {
        column = column.child(SizeBox::new(Column::new()).height(1));
    }
    if !view.whole_ask {
        column = column.flex(Flex::from_element(1, page_view(ui, pane, &view.page)));
    }
    for one in &view.sent {
        let symbol = styled("› ", styles.accent().add_modifier(Modifier::BOLD));
        let text = SizeBox::from_element(beside(symbol, one.lines.clone())).max_height(one.rows);
        column = (column.child(text)).child_element(one_line(one.how.clone()));
    }
    if let Some(composer) = &view.composer {
        let other = ui.pages.get(pane).filter(|_| !composer.used);
        let text = other.map_or(&ui.composer, |other| &other.text);
        column = column.child(HitArea::new(
            composer.id.clone(),
            TextInputBoxComponent::new(format!("{}.box", composer.id), TEXT, text)
                .placeholder(&composer.placeholder)
                .policy(
                    TextInputBoxPolicy::field()
                        .focused(composer.used && ui.focus == Focus::Composer && ui.modal.is_none())
                        .rows(1, Some(6)),
                )
                .chrome(styles.theme.chrome)
                .styles(styles.input),
        ));
    }
    PanelContent::new(
        title,
        on_pane(ui, Padding::new(Insets::new(0, 0, 0, 1), column)),
    )
    .right_title(view.note.clone())
    // The names of the panels behind it matter more than the buttons, which keys and a menu do too.
    .min_title_width(u16::MAX)
}

fn vitals_strip<'a>(ui: &'a MachinesUi, vitals: &'a [Vital]) -> Element<'a> {
    Element::new(ByWidth(move |width| {
        let styles = &ui.styles;
        let charts = width >= 52;
        let plain = |line: Line| TextBlock::new(Text::from_lines(vec![line])).wrap(TextWrap::None);
        let mut row = Row::new().gap(1);
        for vital in vitals {
            row = row.child(plain(styled(vital.label, styles.muted())));
            if charts && vital.samples.len() > 1 {
                let window = vital.samples.len().min(SPARK);
                row = row.child(
                    SizeBox::new(
                        SparklineComponent::new(
                            format!("machines.vital.{}", vital.label),
                            &vital.samples,
                        )
                        .policy(
                            SparklinePolicy::compact()
                                .max(Some(100))
                                .window(Some(SPARK))
                                .background(false),
                        )
                        .styles(styles.sparkline),
                    )
                    .width(u64::try_from(window).unwrap_or(0))
                    .height(1),
                );
            }
            let mut value = vital.value.clone();
            value.push_span(Span::raw(" "));
            row = row.child(plain(value));
        }
        Element::new(SizeBox::new(row).height(1))
    }))
}

/// What is asked, in so many rows or in all there are.
fn ask_card<'a>(ui: &'a MachinesUi, ask: &'a AskView, rows: Option<u64>) -> Element<'a> {
    let styles = &ui.styles;
    let mut text = Column::new().child_element(wrapped(ask.body.clone()));
    for option in &ask.options {
        text = text.child(HitArea::from_element(
            option.id.clone(),
            beside(option.mark.clone(), option.lines.clone()),
        ));
    }
    let area = ScrollArea::new(
        ASK,
        &ui.ask_scroll,
        styles.theme.scrollbar_styles(),
        Element::new(text),
    )
    .rest(&ui.ask_extent, move |rest| request_rest(ui, rest));
    let mut column = Column::new().child_element(one_line(ask.title.clone()));
    column = match rows {
        None => column.flex(Flex::new(1, area)),
        Some(rows) => {
            let options = u64::try_from(ask.options.len()).unwrap_or(0).min(9);
            column.child(SizeBox::new(area).max_height(rows.max(options + 1)))
        }
    };
    if let Some(note) = &ask.note {
        column = column.child_element(one_line(note.clone()));
    }
    if !ask.buttons.is_empty() {
        column = column.child_element(buttons(ui, &ask.buttons));
    }
    Element::new(
        Surface::new(column)
            .border(Border::rounded().style(styles.accent()))
            .padding(Insets::new(0, 0, 0, 1)),
    )
}

/// How much of a request is below what is shown, and how to see it.
fn request_rest(ui: &MachinesUi, rest: u64) -> Element<'_> {
    let styles = &ui.styles;
    let lines = if rest == 1 { "line" } else { "lines" };
    let mut spans = vec![if rest == 0 {
        Span::styled("▴ this is the end", styles.muted())
    } else {
        let style = styles.warning().add_modifier(Modifier::BOLD);
        Span::styled(format!("▾ {rest} more {lines}"), style)
    }];
    if let Some(key) = ui.keys.get(&Action::WholeRequest) {
        let what = if ui.shows_whole() {
            "shows less"
        } else {
            "shows all"
        };
        spans.push(Span::styled(format!("   {key} {what}"), styles.muted()));
    }
    Element::new(HitArea::from_element(
        REST,
        one_line(Line::from_spans(spans)),
    ))
}

/// A line that stays above what fills the rest.
fn above<'a>(line: Option<&Line>, rest: impl Component + 'a) -> Element<'a> {
    match line {
        None => Element::new(rest),
        Some(line) => Element::new(
            Column::new()
                .child_element(one_line(line.clone()))
                .flex(Flex::new(1, rest)),
        ),
    }
}

fn page_view<'a>(ui: &'a MachinesUi, pane: &Pane, content: &'a Page) -> Element<'a> {
    let styles = &ui.styles;
    let Some(read) = ui.pages.get(pane) else {
        return Element::new(Column::new());
    };
    let scroll = |child: Element<'a>| {
        ScrollArea::new(
            format!("machines.page.{pane:?}"),
            &read.scroll,
            styles.theme.scrollbar_styles(),
            child,
        )
    };
    match content {
        Page::Lines(lines) => Element::new(scroll(wrapped(lines.clone()))),
        Page::Facts(items) => Element::new(scroll(Element::new(
            LabeledDetailsComponent::new(format!("machines.facts.{pane:?}"), items)
                .label_placement(LabelPlacement::Beside)
                .item_spacing(false)
                .styles(styles.details),
        ))),
        Page::Conversation {
            entries,
            parts,
            because,
            note,
        } => {
            let mut column = Column::new();
            if let Some(note) = note {
                column = column.child_element(one_line(note.clone()));
            }
            for entry in entries {
                if entry.apart {
                    column = column.child(SizeBox::new(Column::new()).height(1));
                }
                column = column.child(Keyed::new(
                    entry.id.clone(),
                    beside(entry.symbol.clone(), entry.lines.clone()),
                ));
            }
            let text = scroll(Element::new(column)).reading(Reading {
                place: &read.place,
                parts,
            });
            above(because.as_ref(), text)
        }
        Page::Transcript { note, now } => above(
            note.as_ref(),
            TranscriptArea {
                pane: pane.clone(),
                transcript: ui.talks.transcript(pane),
                now: *now,
            },
        ),
        Page::Load { histories, since } => Element::new(scroll(Element::new(ByWidth(move |_| {
            let mut column = Column::new();
            for history in histories {
                column = column
                    .child_element(one_line(history.title.clone()))
                    .child(SizeBox::new(Plot { ui, history, since }).height(6));
            }
            Element::new(column)
        })))),
    }
}

/// The chart of one value. It keeps what the chart of a component borrows.
struct Plot<'a> {
    ui: &'a MachinesUi,
    history: &'a History,
    since: &'a str,
}

impl Plot<'_> {
    fn with<R>(&self, draw: impl FnOnce(&Chart<'_>) -> R) -> R {
        let styles = self.ui.styles.chart;
        let last = self.history.points.last().map_or(1.0, |point| point.x);
        let datasets = [ChartDataset::line("", &self.history.points).marker("•")];
        let (x, y) = ([self.since, "now"], ["0%", &*self.history.top_label]);
        draw(
            &Chart::new(
                &datasets,
                ChartBounds::new(0.0, last.max(1.0), 0.0, self.history.top),
            )
            .axes(
                ChartAxes::empty()
                    .x(ChartAxis::empty().labels(&x))
                    .y(ChartAxis::empty().labels(&y)),
            )
            .policy(
                ChartPolicy::compact()
                    .axes(ChartAxisVisibility::Visible)
                    .clipping(ChartClipping::Clamp),
            )
            .styles(styles),
        )
    }
}

impl bmux_tui::component::Component for Plot<'_> {
    fn revision(&self) -> bmux_tui::component::ComponentRevision {
        self.with(|chart| chart.revision())
    }

    fn layout(
        &self,
        constraints: bmux_tui::component::Constraints,
        cx: &mut bmux_tui::component::LayoutCx,
    ) -> bmux_tui::component::LayoutNode {
        self.with(|chart| chart.layout(constraints, cx))
    }

    fn paint(
        &self,
        layout: &bmux_tui::component::LayoutNode,
        cx: &mut bmux_tui::paint::PaintCx<'_, '_>,
    ) {
        self.with(|chart| {
            bmux_tui::component::Component::paint(chart, layout, cx);
        });
    }
}
