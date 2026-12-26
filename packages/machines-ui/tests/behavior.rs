//! What the panel does.
mod support;

use std::collections::{BTreeMap, BTreeSet};

use bcode_machines_ui::{
    HostError,
    models::{
        Abilities, Ability, Answer, Choice, Command, Conversation, Doing, Entry, Fleet, OwnAction,
        Parameter, QuestionAnswer, Speaker,
    },
};
use bmux_tui::{
    event::{MouseButton, MouseEventKind},
    geometry::Point,
    style::Color,
};
use support::{Panel, agent, fleet, key, machine, many, permission, question, talk};

const WIDE: (u16, u16) = (140, 40);

/// Three machines without agents.
fn three() -> Fleet {
    fleet(["one", "two", "three"].map(machine).to_vec())
}

fn asking(ask: bcode_machines_ui::models::Ask) -> Fleet {
    let mut agent = agent("a", "Fix the cart", Doing::NeedsAnswer);
    agent.asks = vec![ask];
    let mut one = machine("one");
    one.agents = vec![agent];
    fleet(vec![one])
}

fn machines_of(commands: &[Command]) -> BTreeSet<String> {
    commands
        .iter()
        .filter_map(|command| Some(command.machine()?.id.clone()))
        .collect()
}

#[test]
fn an_action_is_for_the_marked_machines() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("space j space u");
    let commands = panel.commands();
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .all(|command| matches!(command, Command::Sync { .. }))
    );
    // Marks end with the action, so that the next one is for the selected machine alone.
    panel.keys("u");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn all_shown_machines_are_marked_and_unmarked_at_once() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("*");
    assert!(panel.text().contains("3 marked"), "{}", panel.text());
    panel.keys("* u");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn a_filter_leaves_what_fits_and_marking_all_takes_only_that() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("/ t w o enter");
    let text = panel.text();
    assert!(
        text.contains("two") && !text.contains("three"),
        "the others are gone:\n{text}"
    );
    panel.keys("* u");
    assert_eq!(
        machines_of(&panel.commands()),
        BTreeSet::from(["two".to_owned()])
    );
    panel.keys("escape");
    assert!(panel.text().contains("three"));
}

#[test]
fn a_permission_is_answered_in_place() {
    for (keys, answer) in [
        ("a", Answer::Allow { remember: false }),
        ("shift+a", Answer::Allow { remember: true }),
        ("d", Answer::Deny),
    ] {
        let mut panel = Panel::with(asking(permission("p1")), WIDE);
        assert!(
            panel.text().contains("cargo publish --dry-run"),
            "what is asked is shown"
        );
        panel.keys(keys);
        let commands = panel.commands();
        let [
            Command::Answer {
                ask,
                answer: given,
                session,
            },
        ] = &commands[..]
        else {
            panic!("{commands:?}");
        };
        assert_eq!((&**ask, &*session.session), ("p1", "a"));
        assert_eq!(*given, answer);
        // It is not asked twice.
        panel.keys(keys);
        assert!(panel.commands().is_empty());
    }
}

#[test]
fn an_answer_that_did_not_arrive_is_asked_for_again() {
    let mut panel = Panel::with(asking(permission("p1")), WIDE);
    panel.keys("a");
    let given = panel.given().pop().expect("an answer");
    assert!(!panel.text().contains("cargo publish"));
    given
        .done
        .send(Err(HostError::failed("the connection ended")))
        .expect("waited for");
    panel.settle();
    let text = panel.text();
    assert!(text.contains("cargo publish"), "{text}");
    assert!(text.contains("the connection ended"), "{text}");
}

#[test]
fn questions_are_answered_one_after_the_other() {
    let mut panel = Panel::with(asking(question("q1")), WIDE);
    panel.keys("2");
    assert!(panel.commands().is_empty(), "there is another question");
    panel.click("fmt");
    panel.click("tests");
    panel.keys("enter");
    let commands = panel.commands();
    let [
        Command::Answer {
            answer: Answer::Questions { answers },
            ..
        },
    ] = &commands[..]
    else {
        panic!("{commands:?}\n{}", panel.text());
    };
    let chosen = |values: &[&str]| QuestionAnswer {
        chosen: values.iter().map(|value| (*value).to_owned()).collect(),
        text: None,
    };
    assert_eq!(*answers, [chosen(&["Postgres"]), chosen(&["fmt", "tests"])]);
}

#[test]
fn a_message_goes_to_the_agent_and_comes_back_when_it_fails() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Working)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("m");
    // Letters are text now, and no actions.
    panel.paste("quit the loop");
    panel.keys("enter");
    let given = panel.given().pop().expect("a message");
    assert!(
        matches!(&given.command, Command::Message { text, .. } if text == "quit the loop"),
        "{:?}",
        given.command
    );
    given
        .done
        .send(Err(HostError::failed("no route")))
        .expect("waited for");
    panel.settle();
    assert!(panel.text().contains("quit the loop"));
}

#[test]
fn progress_is_on_the_row_and_can_be_cancelled() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("u");
    let given = panel.given().pop().expect("a command");
    (given.progress)("sending your settings".to_owned());
    panel.settle();
    assert!(panel.text().contains("sending your settings"));
    panel.keys("shift+k");
    assert!(given.done.is_closed(), "the work was dropped");
    assert!(panel.text().contains("cancelled"));
}

#[test]
fn a_failure_stays_until_it_is_dismissed() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("u");
    let given = panel.given().pop().expect("a command");
    given
        .done
        .send(Err(HostError::failed("the token expired")))
        .expect("waited for");
    panel.settle();
    // On its row, also after the notice is gone.
    panel.start += std::time::Duration::from_mins(5);
    panel.settle();
    panel.ui.advance(panel.start);
    assert!(panel.text().contains("the token expired"));
    panel.keys("shift+k");
    assert!(!panel.text().contains("the token expired"));
}

#[test]
fn deleting_names_what_would_be_lost_and_needs_a_second_step() {
    let mut panel = Panel::with(fleet(vec![machine("one")]), WIDE);
    panel.keys("shift+d");
    let text = panel.text();
    assert!(text.contains("shop: 2 commits not pushed"), "{text}");
    // The safe answer has the keyboard.
    panel.keys("enter");
    assert!(panel.commands().is_empty());
    panel.keys("shift+d");
    panel.click_last("Delete 1 machine");
    assert!(matches!(&panel.commands()[..], [Command::Delete { .. }]));
}

#[test]
fn a_form_refuses_what_cannot_work_and_makes_a_machine_with_a_task() {
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("c");
    panel.paste("two");
    // The button is after the last field.
    panel.keys("shift+tab enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("there is one of this name"));
    // The field that is wrong has the keyboard.
    panel.paste("-and-a-half");
    panel.click("Task");
    panel.paste("Fix the cart");
    panel.click_last("Create");
    let commands = panel.commands();
    let [Command::Create(new)] = &commands[..] else {
        panic!("{commands:?}\n{}", panel.text());
    };
    assert_eq!(new.name, "two-and-a-half");
    assert_eq!(new.task.as_ref().unwrap().text, "Fix the cart");
    assert!(panel.text().contains("two-and-a-half"), "it has a row");
}

fn every(panel: &mut Panel) -> Vec<Vec<String>> {
    let sizes = [
        (0, 0),
        (1, 1),
        (2, 3),
        (7, 2),
        (12, 5),
        (39, 9),
        (56, 34),
        (100, 14),
        (250, 60),
        (3, 80),
    ];
    sizes
        .map(|size| {
            panel.size = size;
            panel.lines()
        })
        .to_vec()
}

#[test]
fn every_size_can_be_drawn_and_clicked() {
    for keys in ["", ":", "?", "c", "shift+d", "enter", "/"] {
        let mut panel = Panel::with(many(), WIDE);
        panel.say(talk());
        panel.keys(keys);
        for lines in every(&mut panel) {
            let height = u16::try_from(lines.len()).unwrap();
            assert_eq!(height, panel.size.1.min(height));
        }
        for size in [(1, 1), (12, 5), (39, 9)] {
            panel.size = size;
            // Wherever it is clicked, nothing outside of the screen is hit.
            for at in [(0, 0), (size.0 - 1, size.1 - 1), (200, 200)] {
                panel.click_at(Point::new(at.0, at.1));
            }
        }
    }
}

#[test]
fn what_is_selected_and_read_stays_through_resizing() {
    let mut panel = Panel::with(many(), (140, 24));
    while panel
        .ui
        .selected_machine()
        .is_none_or(|one| one.name != "docs")
    {
        panel.keys("j");
    }
    let entries = (0..60)
        .map(|number| Entry {
            at: None,
            speaker: Speaker::Agent,
            text: format!("entry-{number} {}", "and some more words ".repeat(9)),
        })
        .collect();
    panel.say(Conversation {
        entries,
        earlier: false,
    });
    assert!(panel.text().contains("entry-59"), "the end is followed");
    panel.keys("tab");
    panel.keys("pageup pageup pageup");
    let first = |panel: &mut Panel| {
        let text = panel.text();
        let at = text.find("entry-").expect("an entry");
        text[at..].split(' ').next().unwrap().to_owned()
    };
    let read = first(&mut panel);
    assert_ne!(read, "entry-59");
    panel.size = (110, 24);
    let after = first(&mut panel);
    let number = |entry: &str| entry["entry-".len()..].parse::<i32>().unwrap();
    assert!(
        (number(&read) - number(&after)).abs() <= 1,
        "{read} {after}"
    );
    assert_eq!(panel.ui.selected_machine().unwrap().name, "docs");
}

#[test]
fn rows_tabs_and_the_menu_are_reached_with_the_mouse() {
    let mut panel = Panel::with(many(), WIDE);
    panel.click("login");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "login");
    let mut tab = panel.find("Load").expect("the tab before it");
    tab.x += 8;
    panel.click_at(tab);
    assert!(panel.text().contains("Identifier"));
    let row = panel.find("docs").expect("a row");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), row);
    assert_eq!(panel.ui.selected_machine().unwrap().name, "docs");
    let text = panel.text();
    assert!(text.contains("Interrupt the agent"), "{text}");
    panel.click("Interrupt the agent");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Interrupt { .. }]),
        "{commands:?}\n{text}"
    );
    // Where the menu was, the list is again.
    assert!(!panel.text().contains("Interrupt the agent"));
}

#[test]
fn a_narrow_list_shows_the_details_with_a_second_click() {
    let mut panel = Panel::with(many(), (44, 24));
    panel.click("login");
    assert_eq!(panel.ui.selected_machine().unwrap().name, "login");
    assert!(panel.text().contains("cart"), "the list is still there");
    panel.click("login");
    assert!(panel.text().contains("Conversation"), "{}", panel.text());
}

#[test]
fn a_dialog_covers_what_is_under_it() {
    let mut panel = Panel::with(many(), WIDE);
    let row = panel.find("login").expect("a row");
    let before = panel.ui.selected_machine().unwrap().name.clone();
    panel.keys("?");
    panel.click_at(row);
    assert_eq!(panel.ui.selected_machine().unwrap().name, before);
}

#[test]
fn sessions_and_shells_are_opened_by_the_host() {
    let mut one = machine("one");
    one.agents = vec![agent("a", "Fix the cart", Doing::Finished)];
    let mut panel = Panel::with(fleet(vec![one]), WIDE);
    panel.keys("o");
    panel.keys("s");
    assert_eq!(*panel.host.opened.lock().unwrap(), ["a", "one"]);
}

/// A provider that can do little by itself, and one thing that no other can.
fn special() -> Fleet {
    let mut fleet = three();
    let provider = &mut fleet.providers[0];
    provider.abilities = Abilities {
        missing: BTreeMap::from([(
            Ability::Stop,
            "its machines keep nothing once they are off".to_owned(),
        )]),
        limits: BTreeMap::from([(
            Ability::Extend,
            "a machine runs for six hours at most".to_owned(),
        )]),
        longest_hours: Some(6.0),
        sizes: vec![Choice::plain("small"), Choice::plain("large")],
        places: Vec::new(),
        actions: vec![
            OwnAction {
                id: "defrost".to_owned(),
                title: "Defrost".to_owned(),
                about: "Warms the disk up.".to_owned(),
                of_machine: true,
                ..OwnAction::default()
            },
            OwnAction {
                id: "wipe".to_owned(),
                title: "Wipe the cache".to_owned(),
                about: "Everything in the cache is deleted.".to_owned(),
                destructive: true,
                of_machine: true,
                parameters: vec![Parameter {
                    id: "depth".to_owned(),
                    title: "Depth".to_owned(),
                    required: true,
                    ..Parameter::default()
                }],
            },
            OwnAction {
                id: "sign-in".to_owned(),
                title: "Sign in".to_owned(),
                ..OwnAction::default()
            },
        ],
    };
    fleet
}

#[test]
fn what_a_provider_cannot_do_is_refused_with_its_reason() {
    let mut panel = Panel::with(special(), WIDE);
    panel.keys("x");
    assert!(panel.commands().is_empty());
    let why = "its machines keep nothing once they are off";
    assert!(panel.text().contains(why), "{}", panel.text());
    panel.keys("e");
    let text = panel.text();
    assert!(
        text.contains("a machine runs for six hours at most"),
        "{text}"
    );
    panel.keys("ctrl+a");
    panel.keys("end backspace backspace 9 enter");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("at most 6"), "{}", panel.text());
    panel.keys("backspace 5 enter");
    let commands = panel.commands();
    assert!(
        matches!(&commands[..], [Command::Extend { hours, .. }] if (*hours - 5.0).abs() < 0.01),
        "{commands:?}"
    );
}

#[test]
fn sizes_are_offered_where_they_are_declared() {
    let mut panel = Panel::with(special(), WIDE);
    panel.keys("c");
    let text = panel.text();
    assert!(text.contains("Size") && text.contains("large"), "{text}");
    assert!(!text.contains("Place"), "{text}");
    let mut panel = Panel::with(three(), WIDE);
    panel.keys("c");
    assert!(!panel.text().contains("Size"));
}

#[test]
fn an_action_of_a_provider_is_shown_and_done_without_knowing_it() {
    let own = |action: &str, on: Option<&str>, arguments: &[(&str, &str)]| Command::Own {
        provider: "boat".to_owned(),
        machine: on.map(|name| key("boat", name)),
        action: action.to_owned(),
        arguments: arguments
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    };
    let mut panel = Panel::with(special(), WIDE);
    let selected = panel.ui.selected_machine().unwrap().name.clone();
    panel.keys(": d e f r enter");
    assert_eq!(panel.commands(), [own("defrost", Some(&selected), &[])]);
    // One that may lose something is asked for, with what is only there.
    panel.keys(": w i p e enter");
    panel.keys("7 enter");
    assert!(panel.commands().is_empty());
    let text = panel.text();
    assert!(
        text.contains("Everything in the cache is deleted"),
        "{text}"
    );
    assert!(text.contains("shop: 2 commits not pushed"), "{text}");
    panel.keys("tab enter");
    assert_eq!(
        panel.commands(),
        [own("wipe", Some(&selected), &[("depth", "7")])]
    );
    // One about the provider needs no machine.
    let mut none = special();
    none.machines.clear();
    let mut panel = Panel::with(none, WIDE);
    panel.keys(": s i g n enter");
    assert_eq!(panel.commands(), [own("sign-in", None, &[])]);
}

fn colors(theme: &bcode_machines_ui::ComponentTheme) -> Vec<Option<Color>> {
    let surfaces = theme.surfaces;
    let states = theme.state_surfaces;
    [
        theme.canvas,
        surfaces.normal,
        surfaces.raised,
        surfaces.overlay,
        surfaces.scrim.unwrap_or_default(),
        theme.text,
        theme.accent,
        theme.title,
        theme.focused,
        theme.hover,
        theme.selected,
        theme.selected_inactive,
        theme.disabled,
        theme.muted,
        theme.link,
        theme.info,
        theme.success,
        theme.warning,
        theme.error,
        states.info,
        states.success,
        states.warning,
        states.error,
        theme.border,
        theme.border_focused,
    ]
    .iter()
    .flat_map(|style| [style.fg, style.bg])
    .chain([None, Some(Color::Default)])
    .collect()
}

/// Themes that differ in every color.
fn themes() -> Vec<bcode_machines_ui::ComponentTheme> {
    use bcode_tui_theme::{
        appearance::{AppearanceSources, ThemePreferences},
        components::component_styles,
    };
    let nowhere = std::path::PathBuf::from("/nowhere");
    [
        "bcode-dark",
        "bcode-light",
        "dracula",
        "solarized",
        "gruvbox",
    ]
    .map(|name| {
        let resolution = AppearanceSources {
            configured: ThemePreferences {
                name: name.to_owned(),
                ..ThemePreferences::default()
            },
            user_config_dir: nowhere.clone(),
            project_root: nowhere.clone(),
            ..AppearanceSources::default()
        }
        .resolve(bmux_tui::capabilities::TerminalBackground::Unknown);
        let theme = resolution.resolved.expect("a bundled theme");
        let accent = theme.color("accent").unwrap_or_default();
        component_styles(Some(&theme), accent).component
    })
    .to_vec()
}

#[test]
fn every_color_is_of_the_theme_also_when_that_changes() {
    let themes = themes();
    let mut panel = Panel::with(many(), WIDE);
    panel.say(talk());
    for keys in ["", "] ] ", ":", "escape ?", "escape c", "escape shift+d"] {
        panel.keys(keys);
        for theme in &themes {
            {
                let mut current = panel.host.theme.lock().unwrap();
                *current = (*theme, current.1 + 1);
            }
            let (buffer, _) =
                bcode_machines_ui::run::render_buffer(&mut panel.ui, WIDE.0, WIDE.1, panel.start);
            let known = colors(theme);
            let mut seen = BTreeSet::new();
            for y in 0..WIDE.1 {
                for x in 0..WIDE.0 {
                    let style = buffer.get(Point::new(x, y)).expect("a cell").style;
                    for color in [style.fg, style.bg] {
                        assert!(
                            known.contains(&color),
                            "{color:?} at {x},{y} after {keys:?} is not of the theme"
                        );
                        seen.insert(format!("{color:?}"));
                    }
                }
            }
            assert!(seen.len() > 3, "{seen:?}");
        }
    }
}
