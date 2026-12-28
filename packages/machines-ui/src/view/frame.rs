//! The content of one frame, made from the state of the panel.
use std::{collections::BTreeMap, time::Instant};

use bcode_machines_ui_models::{
    Ability, AgentStatus, Ask, AskKind, Life, MachineStatus, MachineUse, OffUntil, ProviderState,
    ProviderStatus, Reach, Standing,
};
use bmux_tui::{
    geometry::Size,
    style::Modifier,
    text::{Line, Span},
};
use bmux_tui_components::{
    key_hint_bar::KeyHint, selectable_list::SelectableListItem,
    selectable_list::SelectableListStyles, spinner::Spinner, table::TableStyles,
};

use super::{
    Click,
    detail::PanelView,
    dialog::DialogView,
    list::{self, Entry, RowView, TableView},
};
use crate::{
    app::{Focus, MachinesUi, Tone},
    form::{Control, Field},
    keymap::Action,
    live::Phase,
    operation::Operation,
    panels::Pane,
    rows::{self, NEEDING, Only, Row, provider_name},
    section::Section,
    styles::glyph,
    text,
};

/// From here on a disk is shown in the list.
const FULL_DISK: u8 = 80;
/// Less time than this is shown as a warning.
const SHORT: u64 = 30 * 60;

/// A number of machines that are alike.
#[derive(Debug)]
pub struct Chip {
    pub id: String,
    pub full: Line,
    /// The same with fewer words.
    pub short: Line,
    /// Without any.
    pub compact: Line,
}

/// Why there is nothing, and what to do.
#[derive(Debug, Default)]
pub struct Empty {
    pub title: String,
    pub body: Vec<Line>,
    pub actions: Vec<Line>,
}

/// Everything that one frame shows.
pub struct Frame<'a> {
    pub size: Size,
    pub too_small: bool,
    pub title: Line,
    /// How many machines work, and how many do not.
    pub uses: Vec<Chip>,
    /// How many need somebody, by why.
    pub needing: Vec<Chip>,
    /// Whether what is shown is current.
    pub status: Line,
    pub providers: Option<Line>,
    pub list_title: Line,
    pub list_note: Line,
    /// Panels that have no room now.
    pub hidden: Option<Line>,
    pub shows_filter: bool,
    pub list_empty: Option<Empty>,
    pub tables: Vec<TableView>,
    pub items: Vec<SelectableListItem>,
    pub table_styles: TableStyles,
    pub list_styles: SelectableListStyles,
    pub panels: BTreeMap<Pane, PanelView>,
    pub dialog: Option<DialogView<'a>>,
    pub toast: Option<Line>,
    pub hints: Vec<KeyHint<'a>>,
    /// What the keys are for now.
    pub aim: Option<Line>,
    clicks: Vec<(String, Click)>,
}

impl<'a> Frame<'a> {
    pub fn new(ui: &'a MachinesUi, size: Size, now: Instant) -> Self {
        let styles = &ui.styles;
        let mut clicks = vec![
            ("machines.filter".to_owned(), Click::Filter),
            ("machines.composer".to_owned(), Click::Composer),
        ];
        let spin = Spinner::braille();
        let spin = spin
            .frame(now.saturating_duration_since(ui.born))
            .to_owned();
        let uses = uses(ui, &mut clicks);
        let needing = needing(ui, &mut clicks);
        let views = row_views(ui, &spin);
        let panels = super::detail::views(ui, now, &spin, &mut clicks);
        let dialog = DialogView::new(ui, &spin, &mut clicks);
        let mut table_styles = styles.table;
        let mut list_styles = styles.list;
        table_styles.header = styles.muted();
        // What is not to be selected is no less important here.
        table_styles.disabled = styles.theme.text;
        list_styles.disabled = styles.theme.text;
        if !matches!(ui.focus, Focus::List) {
            table_styles.selected = styles.theme.selected_inactive;
            list_styles.selected = styles.theme.selected_inactive;
        }
        list_styles.focused = list_styles.selected;
        let filter = ui.filter_now();
        Self {
            size,
            too_small: super::is_too_small(size),
            title: Line::from_spans(vec![Span::styled(" Machines", styles.strong())]),
            uses,
            needing,
            status: status(ui, &spin),
            providers: providers(ui).filter(|_| shows_providers(ui, size)),
            list_title: Line::from_spans(vec![
                Span::raw(" "),
                Span::raw(text::count(
                    ui.rows
                        .iter()
                        .filter(|row| matches!(row, Row::Machine { .. }))
                        .count(),
                    "machine",
                )),
                Span::raw(format!(", {} on, by ", machines_on(ui))),
                Span::raw(ui.grouping.label()),
                Span::raw(" "),
            ]),
            list_note: if ui.marked.is_empty() {
                Line::default()
            } else {
                Line::from_spans(vec![Span::styled(
                    match ui.hidden_marks() {
                        0 => format!(" {} marked ", ui.marked.len()),
                        hidden => format!(" {} marked, {hidden} not shown ", ui.marked.len()),
                    },
                    styles
                        .pane_note()
                        .patch(styles.accent())
                        .add_modifier(Modifier::BOLD),
                )])
            },
            shows_filter: ui.focus == Focus::Filter || !filter.text.is_empty(),
            list_empty: list_empty(ui, &spin),
            tables: list::tables(&views, size.height >= 24),
            items: list::items(&views, styles),
            table_styles,
            list_styles,
            hidden: hidden(ui),
            panels,
            dialog,
            toast: ui.toast.as_ref().map(|toast| {
                let (symbol, style) = match toast.tone {
                    Tone::Done => (" ✓ ", styles.accent()),
                    Tone::Note => (" · ", styles.text()),
                    Tone::Refused => (" ! ", styles.warning()),
                    Tone::Failed => (" ✗ ", styles.error()),
                };
                Line::from_spans(vec![
                    Span::styled(symbol, style),
                    Span::styled(toast.text.replace('\n', " "), style),
                ])
            }),
            hints: hints(ui),
            aim: aim(ui),
            clicks,
        }
    }

    /// What can be pressed, with those on top last.
    pub fn clicks(&self) -> impl Iterator<Item = &(String, Click)> {
        let covered = self.dialog.is_some();
        self.clicks
            .iter()
            .filter(move |(id, _)| !covered || id.starts_with("machines.dialog"))
    }
}

/// Whether a line tells what the providers still have.
pub fn shows_providers(ui: &MachinesUi, size: Size) -> bool {
    size.height >= 12 && providers(ui).is_some()
}

/// How many open panels are not shown, as the terminal is too small for all of them.
fn hidden(ui: &MachinesUi) -> Option<Line> {
    let placed = ui.placed.as_ref()?;
    let count = placed.pushed_out.len();
    let key = ui.keys.get(&Action::NextTab).map_or("", |key| key);
    (count > 0).then(|| {
        let text = format!(" {} without room: {key} ", text::count(count, "panel"));
        cell(text, ui.styles.pane_note())
    })
}

/// How many of the listed machines are on, whatever their agents do.
fn machines_on(ui: &MachinesUi) -> usize {
    ui.rows
        .iter()
        .filter_map(|row| match row {
            Row::Machine { machine, .. } => ui.fleet.machines.get(*machine),
            _ => None,
        })
        .filter(|machine| !machine.life.is_off() && machine.life != Life::Failed)
        .count()
}

/// A count of the machines that `only` leaves.
fn chip(
    ui: &MachinesUi,
    clicks: &mut Vec<(String, Click)>,
    only: Only,
    looks: Standing,
    count: usize,
    [words, few]: [&str; 2],
) -> Chip {
    let id = match only {
        Only::Standing(standing) => format!("machines.only.{standing:?}"),
        Only::Used(used) => format!("machines.used.{used:?}"),
    };
    clicks.push((id.clone(), Click::Only(only)));
    let mut style = ui.styles.standing(looks);
    if ui.only == Some(only) {
        style = style.add_modifier(Modifier::REVERSED);
    }
    let symbol = glyph(looks);
    Chip {
        id,
        full: cell(format!(" {symbol} {count} {words} "), style),
        short: cell(format!("{symbol} {count} {few}"), style),
        compact: cell(format!("{symbol} {count}"), style),
    }
}

/// How many machines work, how many are on without that, and how many are off.
fn uses(ui: &MachinesUi, clicks: &mut Vec<(String, Click)>) -> Vec<Chip> {
    let counts = rows::uses(&ui.fleet).into_iter();
    let chips = counts.map(|(used, count)| {
        let (looks, few) = match used {
            MachineUse::Works => (Standing::Working, "working"),
            MachineUse::WithoutWork => (Standing::Idle, "no work"),
            MachineUse::Off => (Standing::Stopped, "off"),
            MachineUse::Unknown => (Standing::Unknown, "not known"),
        };
        chip(
            ui,
            clicks,
            Only::Used(used),
            looks,
            count,
            [used.label(), few],
        )
    });
    chips.collect()
}

/// How many machines need somebody, by why.
fn needing(ui: &MachinesUi, clicks: &mut Vec<(String, Click)>) -> Vec<Chip> {
    let counts = rows::needing(&ui.fleet).into_iter();
    let chips = counts.map(|(standing, count)| {
        let words = [standing.label(); 2];
        chip(ui, clicks, Only::Standing(standing), standing, count, words)
    });
    chips.collect()
}

fn status(ui: &MachinesUi, spin: &str) -> Line {
    let styles = &ui.styles;
    let (text, style) = match ui.live.phase() {
        Phase::Loading => {
            let does = ui.live.state().waits_for().map_or("looking", |_| "waiting");
            (format!("{spin} {does}"), styles.muted())
        }
        Phase::Failed(_) => ("✗ offline".to_owned(), styles.error()),
        Phase::Ready => {
            let age = ui.host.now().saturating_sub(ui.fleet.observed_at);
            match ui.live.state().reason() {
                Some(_) => (
                    format!("! offline, as of {} ago", text::span(age)),
                    styles.error(),
                ),
                None if age >= 90 => (format!("as of {} ago", text::span(age)), styles.muted()),
                None => ("● live".to_owned(), styles.success()),
            }
        }
    };
    Line::from_spans(vec![Span::styled(text, style), Span::raw(" ")])
}

/// What each provider still has, and which cannot be used.
fn providers(ui: &MachinesUi) -> Option<Line> {
    let styles = &ui.styles;
    let mut spans = Vec::new();
    for provider in &ui.fleet.providers {
        let count = ui
            .fleet
            .machines
            .iter()
            .filter(|machine| machine.key.provider == provider.id)
            .count();
        let (about, style) = match &provider.state {
            // Nobody has to use every provider.
            ProviderState::NotSetUp(_) if count == 0 => continue,
            ProviderState::NotSetUp(reason) | ProviderState::Failing(reason) => {
                (format!("✗ {}", reason.replace('\n', " ")), styles.error())
            }
            ProviderState::Ready => match &provider.allowance {
                Some(allowance) => (
                    text::allowance(allowance),
                    if allowance.lasts.is_some_and(|hours| hours < 2.0) {
                        styles.warning()
                    } else {
                        styles.muted()
                    },
                ),
                None if count == 0 => ("ready".to_owned(), styles.muted()),
                None => (text::count(count, "machine"), styles.muted()),
            },
        };
        spans.push(Span::styled(
            if spans.is_empty() { " " } else { "  │  " },
            styles.muted(),
        ));
        spans.push(Span::styled(format!("{} ", provider.name), styles.text()));
        spans.push(Span::styled(about, style));
    }
    (!spans.is_empty()).then(|| Line::from_spans(spans))
}

fn list_empty(ui: &MachinesUi, spin: &str) -> Option<Empty> {
    let styles = &ui.styles;
    if !ui.rows.is_empty() {
        return None;
    }
    let muted = |text: &str| Line::from_spans(vec![Span::styled(text, styles.muted())]);
    let key = |action: Action, what: &str| {
        Line::from_spans(vec![
            Span::styled(
                ui.keys.get(&action).cloned().unwrap_or_default(),
                styles.accent().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {what}"), styles.text()),
        ])
    };
    Some(match ui.live.phase() {
        Phase::Loading => {
            let waits_for = ui.live.state().waits_for();
            let does = waits_for.map_or_else(
                || "Looking for your machines".to_owned(),
                |what| format!("Waiting for {what}"),
            );
            let body = waits_for.map_or_else(Vec::new, |_| {
                vec![
                    muted("It starts by itself when it does not run."),
                    muted("A new version takes longer the first time."),
                ]
            });
            Empty {
                title: format!("{spin} {does}"),
                body,
                ..Empty::default()
            }
        }
        Phase::Failed(error) => Empty {
            title: "Bcode cannot be reached".to_owned(),
            body: error.lines().map(muted).collect(),
            actions: vec![key(Action::Refresh, "try again")],
        },
        Phase::Ready if !ui.fleet.machines.is_empty() => Empty {
            title: "No machine is like that".to_owned(),
            body: Vec::new(),
            actions: vec![key(Action::Back, "show all")],
        },
        Phase::Ready => {
            let creates = ui.refusal(Action::Create).is_none();
            if creates {
                return Some(Empty {
                    title: "No machines yet".to_owned(),
                    body: vec![
                        muted("A machine runs agents somewhere else"),
                        muted("and goes on when this computer is off."),
                        Line::default(),
                    ],
                    actions: vec![
                        key(Action::Create, "create the first one"),
                        key(Action::Help, "keys and symbols"),
                    ],
                });
            }
            let mut actions = Vec::new();
            let signs_in = |one: &ProviderStatus| {
                one.state != ProviderState::Ready
                    && one.abilities.refusal(Ability::SignIn).is_none()
            };
            if ui.fleet.providers.iter().any(signs_in) {
                actions.push(key(Action::Palette, "sign in, and everything else"));
            }
            actions.push(key(Action::Refresh, "look again"));
            let mut body = vec![muted("Set up one of these to begin:"), Line::default()];
            for provider in &ui.fleet.providers {
                if let ProviderState::NotSetUp(how) | ProviderState::Failing(how) = &provider.state
                {
                    body.push(Line::from_spans(vec![
                        Span::styled(provider.name.clone(), styles.strong()),
                        Span::styled(format!("  {}", how.replace('\n', " ")), styles.muted()),
                    ]));
                }
            }
            body.push(Line::default());
            body.push(muted("Or use a computer you already have:"));
            body.push(Line::from_spans(vec![Span::styled(
                "bcode machine add user@host",
                styles.accent(),
            )]));
            Empty {
                title: "No provider is ready".to_owned(),
                body,
                actions,
            }
        }
    })
}

fn row_views(ui: &MachinesUi, spin: &str) -> Vec<RowView> {
    let styles = &ui.styles;
    ui.rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            Some(match row {
                Row::Group { label, count } => {
                    let style = if label == NEEDING {
                        styles.warning()
                    } else {
                        styles.accent()
                    }
                    .add_modifier(Modifier::BOLD);
                    RowView::Group {
                        title: Line::from_spans(vec![
                            Span::styled(format!(" {label}"), style),
                            Span::styled(format!(" {count}"), styles.muted()),
                        ]),
                        first: index == 0,
                    }
                }
                Row::New { operation } => {
                    let operation = ui.operations.iter().find(|one| one.id == *operation)?;
                    RowView::Entry(Box::new(new_entry(ui, operation, spin)))
                }
                Row::Machine { machine } => {
                    let machine = ui.fleet.machines.get(*machine)?;
                    RowView::Entry(Box::new(machine_entry(ui, machine, spin)))
                }
                Row::Agent { machine, agent } => {
                    let agent = ui.fleet.machines.get(*machine)?.agents.get(*agent)?;
                    RowView::Entry(Box::new(agent_entry(ui, agent)))
                }
                Row::Older { count, .. } => RowView::Entry(Box::new(older_entry(ui, *count))),
            })
        })
        .collect()
}

fn cell(text: impl Into<String>, style: bmux_tui::style::Style) -> Line {
    Line::from_spans(vec![Span::styled(text, style)])
}

/// What an operation does on its row.
fn operation_line(ui: &MachinesUi, operation: &Operation, spin: &str) -> Line {
    let text = operation.text().replace('\n', " ");
    if operation.runs() {
        cell(format!("{spin} {text}"), ui.styles.accent())
    } else {
        cell(format!("✗ {text}"), ui.styles.error())
    }
}

fn new_entry(ui: &MachinesUi, operation: &Operation, spin: &str) -> Entry {
    let styles = &ui.styles;
    let standing = if operation.runs() {
        Standing::Changing
    } else {
        Standing::Failed
    };
    Entry {
        name: Line::from_spans(vec![
            Span::raw("  "),
            Span::styled(format!("{} ", glyph(standing)), styles.standing(standing)),
            Span::styled(operation.name.clone(), styles.strong()),
        ]),
        state: cell(
            if operation.runs() { "new" } else { "failed" },
            styles.standing(standing),
        ),
        now: operation_line(ui, operation, spin),
        age: cell(
            text::span(operation.started.elapsed().as_secs()),
            styles.muted(),
        ),
        branch: Line::default(),
        left: Line::default(),
        disk: Line::default(),
    }
}

/// Letters of what an agent asks that its row can have at most. Requests may be long.
const ROW: usize = 300;

/// What is asked, as far as a row has it.
pub fn asked_in_row(ask: &Ask) -> String {
    let start = |text: &str| -> String { text.chars().take(ROW).collect() };
    let text = match &ask.kind {
        AskKind::Permission { tool, detail, .. } => format!("{tool}: {}", start(detail)),
        AskKind::Questions { questions } => questions
            .first()
            .map_or_else(String::new, |question| start(&question.text)),
        AskKind::Other { text } => start(text),
    };
    text.replace('\n', " ")
}

/// What an agent does, or what it waits for.
pub fn doing(agent: &AgentStatus) -> String {
    agent
        .activity
        .clone()
        .or_else(|| agent.asks.first().map(asked_in_row))
        .unwrap_or_else(|| agent.title.clone())
        .replace('\n', " ")
}

fn age(ui: &MachinesUi, since: Option<u64>) -> Line {
    since.map_or_else(Line::default, |since| {
        cell(
            text::span(ui.host.now().saturating_sub(since)),
            ui.styles.muted(),
        )
    })
}

fn agent_entry(ui: &MachinesUi, agent: &AgentStatus) -> Entry {
    let styles = &ui.styles;
    let standing = Standing::of_agent(agent);
    Entry {
        name: Line::from_spans(vec![
            Span::raw("    "),
            Span::styled(format!("{} ", glyph(standing)), styles.standing(standing)),
            Span::styled(agent.title.clone(), styles.text()),
        ]),
        state: cell(standing.label(), styles.standing(standing)),
        now: cell(
            // Its title is already beside it.
            if agent.activity.is_some() || !agent.asks.is_empty() {
                doing(agent)
            } else {
                String::new()
            },
            styles.text(),
        ),
        age: age(ui, agent.since),
        branch: cell(agent.branch.clone().unwrap_or_default(), styles.muted()),
        left: Line::default(),
        disk: Line::default(),
    }
}

/// The row of the agents that are history.
fn older_entry(ui: &MachinesUi, count: usize) -> Entry {
    let style = ui.styles.muted();
    Entry {
        name: cell(format!("    ▸ {count} older"), style),
        state: Line::default(),
        now: Line::default(),
        age: Line::default(),
        branch: Line::default(),
        left: Line::default(),
        disk: Line::default(),
    }
}

/// What a machine does now: its one agent, or how many there are that are not history, or how it is
/// itself.
fn machine_now(ui: &MachinesUi, machine: &MachineStatus, agent: Option<&AgentStatus>) -> Line {
    let styles = &ui.styles;
    if let Reach::Unreachable(reason) = &machine.reach
        && machine.life == Life::Running
    {
        return cell(reason.replace('\n', " "), styles.error());
    }
    if let Some(why) = &machine.left_alone
        && machine.reach == Reach::Unasked
    {
        return cell(why.replace('\n', " "), styles.muted());
    }
    // What an agent asks holds it up, and comes first.
    if let Some(ask) = machine.asks.first()
        && agent.is_none_or(|agent| agent.asks.is_empty())
    {
        return cell(asked_in_row(ask), styles.text());
    }
    if let Some(agent) = agent {
        return cell(doing(agent), styles.text());
    }
    let present = machine.present_agents().count();
    if present > 1 && machine.standing() < Standing::Changing {
        return cell(text::count(present, "agent"), styles.muted());
    }
    if let Some(detail) = &machine.detail {
        return cell(detail.replace('\n', " "), styles.muted());
    }
    let words = match (machine.life, &machine.reach) {
        (Life::Running, Reach::Unasked) => "asking it…",
        (Life::Running, _) => "ready for a task",
        (Life::Starting, _) => "starts",
        (Life::Stopping, _) => "stops",
        (Life::Asleep, _) => "wakes when it is used",
        (Life::Stopped, _) if machine.off_until == Some(OffUntil::Used) => {
            "nobody used it, starts when it is used"
        }
        (Life::Stopped, _) => "off, its disk is kept",
        (Life::Failed, _) => "",
    };
    cell(words, styles.muted())
}

fn machine_entry(ui: &MachinesUi, machine: &MachineStatus, spin: &str) -> Entry {
    let styles = &ui.styles;
    let standing = machine.standing();
    let several = machine.present_agents().count() > 1 && standing < Standing::Changing;
    let agent = machine
        .leading_agent()
        .filter(|_| standing < Standing::Changing);
    let operation = ui
        .operations
        .iter()
        .rev()
        .find(|operation| operation.is_about(machine));
    let now = operation.map_or_else(
        || machine_now(ui, machine, agent.filter(|_| !several)),
        |operation| operation_line(ui, operation, spin),
    );
    let mark = if ui.marked.contains(&machine.key) {
        "◆ "
    } else {
        "  "
    };
    let left = machine
        .stops_at
        .filter(|_| matches!(machine.life, Life::Running | Life::Starting))
        .map(|at| at.saturating_sub(ui.host.now()));
    let disk = machine
        .usage
        .map(|usage| usage.disk())
        .filter(|disk| *disk >= FULL_DISK);
    let branch = agent
        .filter(|_| !several)
        .and_then(|agent| agent.branch.clone())
        .unwrap_or_default();
    Entry {
        name: Line::from_spans(vec![
            Span::styled(mark, styles.accent().add_modifier(Modifier::BOLD)),
            Span::styled(format!("{} ", glyph(standing)), styles.standing(standing)),
            Span::styled(machine.name.clone(), styles.strong()),
        ]),
        state: cell(standing.label(), styles.standing(standing)),
        now,
        age: if several {
            Line::default()
        } else {
            age(ui, agent.and_then(|agent| agent.since))
        },
        branch: cell(branch, styles.muted()),
        left: left.map_or_else(Line::default, |left| {
            cell(
                text::span(left),
                if left < SHORT {
                    styles.warning()
                } else {
                    styles.muted()
                },
            )
        }),
        disk: disk.map_or_else(Line::default, |disk| {
            cell(format!("{disk}%"), styles.level(disk.into()))
        }),
    }
}

/// Which machines the keys are for, while they are for any.
fn aim(ui: &MachinesUi) -> Option<Line> {
    let plain = ui.modal.is_none() && matches!(ui.focus, Focus::List | Focus::Detail);
    let aim = Some(ui.aim()).filter(|aim| plain && !aim.is_empty())?;
    let style = if ui.marked.is_empty() {
        ui.styles.muted()
    } else {
        ui.styles.accent().add_modifier(Modifier::BOLD)
    };
    Some(cell(format!(" for {aim}"), style))
}

/// The keys that matter most now.
fn hints(ui: &MachinesUi) -> Vec<KeyHint<'_>> {
    use crate::modal::{Modal, Purpose};
    let wanted: &[(Action, &'static str)] = match (&ui.modal, ui.focus) {
        (Some(Modal::Help(_) | Modal::Notes(_) | Modal::Told(_)), _) => {
            &[(Action::Cancel, "close")]
        }
        (Some(Modal::Form(form, _)), _) if form.purpose == Purpose::Work => &[
            (
                Action::Submit,
                if form.focused().is_some_and(Field::is_closed) {
                    "unfold"
                } else {
                    "start"
                },
            ),
            (Action::NextField, "next field"),
            (Action::Cancel, "leave"),
        ],
        (Some(Modal::Form(..)), _) => &[
            (Action::Submit, "confirm"),
            (Action::NextField, "next field"),
            (Action::Cancel, "leave"),
        ],
        (Some(Modal::Confirm(_)), _) => &[
            (Action::NextField, "choose"),
            (Action::Submit, "confirm"),
            (Action::Cancel, "leave"),
        ],
        (Some(Modal::Palette(_)), _) => &[(Action::Submit, "run"), (Action::Cancel, "leave")],
        (None, Focus::Composer) => &[(Action::Submit, "send"), (Action::Cancel, "leave")],
        (None, Focus::Filter) => &[(Action::Submit, "keep"), (Action::Cancel, "clear")],
        (None, Focus::List | Focus::Detail) => match ui.section {
            Section::Machines => &[
                (Action::Allow, "allow"),
                (Action::Deny, "deny"),
                (Action::Back, "back"),
                (Action::Details, "conversation"),
                (Action::Message, "write"),
                (Action::Open, "open"),
                (Action::BackFromSearch, "back from there"),
                (Action::Task, "task"),
                (Action::Create, "create"),
                (Action::NextPane, "next panel"),
                (Action::Interrupt, "interrupt"),
                (Action::Start, "start"),
                (Action::Extend, "extend"),
                (Action::Mark, "mark"),
                (Action::Filter, "filter"),
                (Action::Quit, "quit"),
            ],
        },
    };
    let mut hints = Vec::new();
    let plain = ui.modal.is_none() && matches!(ui.focus, Focus::List | Focus::Detail);
    if plain {
        // These two lead to everything else, so they are never cut off.
        for (action, label) in [(Action::Palette, "all actions"), (Action::Help, "help")] {
            if let Some(key) = ui.keys.get(&action) {
                hints.push(KeyHint::new(key, label));
            }
        }
        // The key that all those for the panels begin with.
        if !ui.was_single()
            && let Some((first, _)) =
                (ui.keys.get(&Action::Maximize)).and_then(|key| key.split_once(' '))
        {
            hints.push(KeyHint::new(first, "arrange panels"));
        }
    }
    let single = ui.was_single();
    let maximized = (ui.placed.as_ref()).is_some_and(|placed| placed.maximized.is_some());
    for (action, label) in wanted {
        let applies = match action {
            Action::Back => {
                maximized || ui.focus == Focus::Detail && single || !ui.marked.is_empty()
            }
            Action::Details => ui.focus == Focus::List && single,
            Action::NextPane => !single,
            _ => true,
        };
        if applies
            && (!plain || ui.refusal(*action).is_none())
            && let Some(key) = ui.keys.get(action)
        {
            hints.push(KeyHint::new(key, label));
        }
    }
    if let Some(Modal::Form(form, _)) = &ui.modal {
        match form.focused().map(|field| &field.control) {
            Some(Control::Text { rows: 2.., .. }) => {
                hints.push(KeyHint::new("shift+⏎", "new line"));
            }
            Some(Control::Places { .. }) => hints.push(KeyHint::new("↑↓", "choose")),
            _ => {}
        }
    }
    hints
}

/// A short line about a machine, below its name.
pub fn about_machine(ui: &MachinesUi, machine: &MachineStatus) -> String {
    let mut parts = Vec::new();
    if ui.was_single() {
        // No title tells it there.
        parts.push(machine.name.clone());
    }
    parts.push(provider_name(&ui.fleet, machine).to_owned());
    parts.extend(machine.profile.clone());
    parts.extend(machine.size.clone());
    if let Some(at) = machine.stops_at.filter(|_| machine.life == Life::Running) {
        let left = at.saturating_sub(ui.host.now());
        parts.push(format!("stops in {}", text::long_span(left)));
    }
    if let Some(since) = machine.left_alone_since {
        let ago = ui.host.now().saturating_sub(since);
        parts.push(format!("seen {} ago", text::long_span(ago)));
    }
    if let Some(until) = machine.kept_until.filter(|_| machine.life.is_off()) {
        let left = until.saturating_sub(ui.host.now());
        parts.push(format!("its disk is kept for {}", text::long_span(left)));
    }
    parts.join(" · ")
}
