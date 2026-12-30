//! The panels: going to them, moving them, and what is remembered.
mod support;

use bcode_machines_ui::{
    Focus,
    models::{Doing, Fleet, Life, RemoteCommand},
};
use bmux_tui::{
    event::{MouseButton, MouseEventKind},
    geometry::Point,
};
use support::{FakeHost, NOW, Panel, agent, fleet, machine, many, permission, talk};

const WIDE: (u16, u16) = (200, 50);

/// Two machines with an agent each. The first asks something.
fn two() -> Fleet {
    let mut machines = ["one", "two"].map(machine);
    for (machine, title) in machines.iter_mut().zip(["Fix the cart", "Write the docs"]) {
        machine.agents = vec![agent(&format!("s-{}", machine.name), title, Doing::Working)];
    }
    fleet(machines.to_vec())
}

fn row_of(panel: &mut Panel, text: &str) -> u16 {
    let screen = panel.text();
    panel
        .find(text)
        .unwrap_or_else(|| panic!("no {text:?} in\n{screen}"))
        .y
}

fn column_of(panel: &mut Panel, text: &str) -> u16 {
    let screen = panel.text();
    panel
        .find(text)
        .unwrap_or_else(|| panic!("no {text:?} in\n{screen}"))
        .x
}

fn drag(panel: &mut Panel, from: Point, to: Point) {
    panel.mouse(MouseEventKind::Down(MouseButton::Left), from);
    for step in 1..=4_i32 {
        let at = |from: u16, to: u16| {
            let way = (i32::from(to) - i32::from(from)) * step / 4;
            u16::try_from(i32::from(from) + way).unwrap()
        };
        let point = Point::new(at(from.x, to.x), at(from.y, to.y));
        panel.mouse(MouseEventKind::Drag(MouseButton::Left), point);
    }
    panel.mouse(MouseEventKind::Up(MouseButton::Left), to);
}

/// The start of the title row that names this panel, whatever else is on the screen.
fn title(panel: &mut Panel, name: &str) -> Point {
    let screen = panel.text();
    for (row, line) in panel.lines().iter().enumerate() {
        let is_title = line.contains(['┌', '╭']) || line.contains('├');
        if let Some(at) = line.find(&format!(" {name}")).filter(|_| is_title) {
            let x = bmux_tui::text_width::display_width(&line[..at]) + 1;
            return Point::new(x.try_into().unwrap(), row.try_into().unwrap());
        }
    }
    panic!("no panel {name:?} in\n{screen}");
}

#[test]
fn the_tabs_of_the_first_look_are_panels_in_one_stack() {
    let mut panel = Panel::with(two(), WIDE);
    let tabs = "Conversation │ Work │ Load │ Machine │ Costs";
    assert!(panel.text().contains(tabs), "{}", panel.text());
    // The list keeps the keys while the tabs are looked through.
    panel.keys("] ]");
    assert!(panel.text().contains("of its processors"));
    assert_eq!(panel.ui.focus(), Focus::List);
    let before = panel.ui.selected_machine().unwrap().key.clone();
    panel.keys("j");
    assert_ne!(panel.ui.selected_machine().unwrap().key, before);
    assert!(panel.text().contains("of its processors"));
}

#[test]
fn the_costs_have_a_panel() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 6");
    let text = panel.text();
    assert!(
        text.contains("Left there") && text.contains("38h left"),
        "{text}"
    );
    assert_eq!(panel.ui.focus(), Focus::Detail);
}

#[test]
fn a_tab_is_dragged_out_of_its_stack_and_moved_back_with_the_mouse() {
    let mut panel = Panel::with(two(), WIDE);
    let from = title(&mut panel, "Load");
    drag(&mut panel, from, Point::new(150, 44));
    let text = panel.text();
    assert!(
        text.contains("of its processors") && text.contains("Identifier"),
        "{text}"
    );
    assert!(!text.contains("Work │ Load"), "{text}");
    // Onto the title of the stack again.
    let from = title(&mut panel, "Load");
    let to = title(&mut panel, "Work");
    drag(&mut panel, from, to);
    let text = panel.text();
    assert!(!text.contains("Identifier"), "{text}");
    assert!(text.contains("│ Load"), "{text}");
}

#[test]
fn a_panel_is_moved_and_resized_with_keys() {
    let mut panel = Panel::with(two(), WIDE);
    let before = column_of(&mut panel, " Conversation ");
    panel.keys("ctrl+w > ctrl+w >");
    assert!(column_of(&mut panel, " Conversation ") > before + 1);
    panel.keys("ctrl+w =");
    // To a column, as BMUX keeps the shares of the panels in cells once one was resized.
    assert!(column_of(&mut panel, " Conversation ").abs_diff(before) <= 1);
    panel.keys("ctrl+w shift+l");
    assert_eq!(column_of(&mut panel, " Conversation "), 1);
    panel.keys("ctrl+w shift+r");
    assert_eq!(column_of(&mut panel, " Conversation "), before);
}

#[test]
fn a_closed_panel_tells_how_it_comes_back() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 3 ctrl+w c");
    let text = panel.text();
    assert!(!text.contains("│ Work"), "{text}");
    assert!(text.contains("Work is closed. ^w 3 shows it"), "{text}");
    panel.keys("ctrl+w 3");
    assert!(panel.text().contains("│ Work"));
    // With the pointer it is found among what can be done with the panels.
    panel.keys("ctrl+w c");
    let at = title(&mut panel, "Conversation");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), at);
    panel.pause();
    panel.click("Show the work");
    assert!(panel.text().contains("│ Work"));
}

#[test]
fn when_everything_is_closed_the_list_stays_and_leads_back() {
    let mut panel = Panel::with(two(), WIDE);
    for pane in 2..=6 {
        panel.keys(&format!("ctrl+w {pane} ctrl+w c"));
    }
    assert_eq!(panel.ui.focus(), Focus::List);
    panel.keys("ctrl+w c");
    assert!(panel.text().contains("This panel stays open"));
    assert!(panel.followed().is_empty());
    panel.keys("enter");
    assert!(panel.text().contains("Write to the agent"));
    assert_eq!(panel.followed(), ["s-one"]);
}

#[test]
fn a_request_is_shown_before_it_is_answered_whatever_is_closed() {
    let mut asks = two();
    asks.machines[0].agents[0].asks = vec![permission("p1")];
    asks.machines[0].agents[0].doing = Doing::NeedsAnswer;
    let mut panel = Panel::with(asks, WIDE);
    // Another panel in front shows it too.
    panel.keys("ctrl+w 3");
    assert!(panel.text().contains("Permission requested: shell"));
    for pane in 2..=6 {
        panel.keys(&format!("ctrl+w {pane} ctrl+w c"));
    }
    panel.keys("a");
    assert!(panel.commands().is_empty());
    assert!(panel.text().contains("Permission requested: shell"));
    panel.pause();
    panel.keys("a");
    assert_eq!(panel.commands().len(), 1);
}

#[test]
fn escape_restores_a_maximized_panel_before_anything_else() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 4 ctrl+w z");
    assert!(!panel.text().contains("2 machines"));
    // Its tabs stay in reach.
    panel.keys("]");
    let text = panel.text();
    assert!(
        text.contains("Identifier") && !text.contains("2 machines"),
        "{text}"
    );
    panel.keys("escape");
    assert!(panel.text().contains("2 machines"));
    assert_eq!(panel.ui.focus(), Focus::Detail);
    panel.keys("escape");
    assert_eq!(panel.ui.focus(), Focus::List);
}

#[test]
fn a_minimized_panel_comes_back_when_it_is_used() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 2 ctrl+w m");
    assert!(panel.followed().is_empty(), "nobody can see it");
    assert!(!panel.text().contains("Write to the agent"));
    panel.keys("m h i");
    assert!(panel.text().contains("hi"));
    assert_eq!(panel.followed(), ["s-one"]);
}

#[test]
fn a_second_conversation_stays_beside_the_selected_one() {
    let mut panel = Panel::with(two(), WIDE);
    panel.say(talk());
    panel.keys("w j");
    let text = panel.text();
    assert!(text.contains("Fix the cart") && text.contains("Write the docs"));
    assert_eq!(text.matches("Please fix the total of the cart.").count(), 2);
    assert_eq!(panel.followed(), ["s-one", "s-two"]);
    // The keys of its panel are for its agent, and those of the list for the selected one.
    panel.keys("m h e l l o enter");
    let written = panel.commands();
    assert!(format!("{written:?}").contains("s-two"), "{written:?}");
    panel.keys("escape escape");
    let at = title(&mut panel, "Fix the cart");
    panel.click_at(at);
    assert_eq!(panel.ui.selected_agent().unwrap().id, "s-one");
    panel.keys("m h e y enter");
    let written = panel.commands();
    assert!(format!("{written:?}").contains("s-one"), "{written:?}");
    // Closing it leaves the other as it was.
    panel.keys("escape ctrl+w c");
    assert_eq!(panel.followed(), ["s-two"]);
    assert_eq!(panel.ui.selected_agent().unwrap().id, "s-two");
}

#[test]
fn a_text_stays_with_its_conversation() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("w j m f o r - t w o escape");
    let at = title(&mut panel, "Fix the cart");
    panel.click_at(at);
    panel.keys("m f o r - o n e escape");
    let text = panel.text();
    assert!(
        text.contains("for-one") && text.contains("for-two"),
        "{text}"
    );
    panel.keys("ctrl+w 2");
    let text = panel.text();
    assert!(
        text.contains("for-one") && text.contains("for-two"),
        "{text}"
    );
}

#[test]
fn a_request_is_answered_only_in_the_panel_that_is_used() {
    let mut asks = two();
    for (machine, id) in asks.machines.iter_mut().zip(["p1", "p2"]) {
        machine.agents[0].asks = vec![permission(id)];
        machine.agents[0].doing = Doing::NeedsAnswer;
    }
    let mut panel = Panel::with(asks, WIDE);
    panel.keys("w j");
    panel.pause();
    let text = panel.text();
    assert_eq!(text.matches("Approve ").count(), 1, "{text}");
    let at = title(&mut panel, "Fix the cart");
    panel.click_at(at);
    // What is asked there could not be read before.
    panel.keys("a");
    assert!(panel.commands().is_empty());
    panel.pause();
    panel.keys("a");
    let given = format!("{:?}", panel.commands());
    assert!(
        given.contains("\"p1\"") && !given.contains("\"p2\""),
        "{given}"
    );
}

#[test]
fn no_more_conversations_are_followed_than_can_be_seen() {
    let names: Vec<_> = (0..7).map(|n| format!("m{n}")).collect();
    let mut machines: Vec<_> = names.iter().map(|name| machine(name)).collect();
    for machine in &mut machines {
        let session = format!("s-{}", machine.name);
        machine.agents = vec![agent(&session, &machine.name.clone(), Doing::Working)];
    }
    let mut panel = Panel::with(fleet(machines), (240, 120));
    for _ in 0..6 {
        panel.keys("w j");
    }
    assert!(panel.text().contains("four conversations have a panel"));
    let shown = panel.followed();
    assert!(shown.len() <= 5, "{shown:?}");
    // One is enough where only one has room.
    panel.size = (60, 24);
    panel.settle();
    assert!(panel.followed().is_empty());
    panel.keys("enter");
    assert_eq!(panel.followed().len(), 1);
    // What is maximized hides the others.
    panel.size = (240, 120);
    panel.settle();
    assert_eq!(panel.followed(), shown);
    panel.keys("ctrl+w 3 ctrl+w z");
    assert!(panel.followed().is_empty());
}

#[test]
fn a_hidden_conversation_is_there_at_once_when_it_is_shown_again() {
    let mut panel = Panel::with(two(), WIDE);
    panel.say(talk());
    *panel.host.known.lock().unwrap() = None;
    panel.keys("ctrl+w 3");
    assert!(panel.followed().is_empty());
    panel.keys("ctrl+w 2");
    assert!(panel.text().contains("Please fix the total of the cart."));
}

fn remembering(file: &std::path::Path, fleet: Fleet) -> Panel {
    let mut host = FakeHost::new();
    host.layout = Some(file.to_owned());
    let mut panel = Panel::new(host, WIDE);
    panel.show(fleet);
    panel.pause();
    panel
}

#[test]
fn the_panels_are_as_they_were_left() {
    let directory = tempfile::tempdir().expect("directory");
    let file = directory.path().join("state/panels.toml");
    let mut panel = remembering(&file, two());
    panel.keys("w j ctrl+w 4 ctrl+w shift+h ctrl+w 5 ctrl+w c ctrl+w 1");
    let left = panel.text();
    let followed = panel.followed();
    drop(panel);
    let mut again = remembering(&file, two());
    again.keys("j");
    let text = again.text();
    let titles = |text: &str| -> Vec<String> {
        let lines = text.lines().filter(|line| line.contains('┌'));
        lines.map(str::to_owned).collect()
    };
    assert_eq!(titles(&text), titles(&left), "{left}\n{text}");
    assert_eq!(again.followed(), followed);
    // One key, and it stays that way.
    again.keys("ctrl+w shift+r");
    let first = remembering(&directory.path().join("other.toml"), two()).text();
    again.keys("k");
    again.pause();
    assert_eq!(titles(&again.text()), titles(&first));
    assert!(!file.exists());
    assert_eq!(titles(&remembering(&file, two()).text()), titles(&first));
}

#[test]
fn a_file_that_cannot_be_read_changes_nothing() {
    let directory = tempfile::tempdir().expect("directory");
    let file = directory.path().join("panels.toml");
    let first = remembering(&file, two()).text();
    for damaged in ["version = 1\nlayout = 3\n", "nonsense", ""] {
        std::fs::write(&file, damaged).unwrap();
        assert_eq!(remembering(&file, two()).text(), first, "{damaged}");
    }
    // What a newer version wrote is still there for it.
    let newer = "version = 99\npanels = \"round\"\n";
    std::fs::write(&file, newer).unwrap();
    let mut panel = remembering(&file, two());
    assert_eq!(panel.text(), first);
    panel.keys("ctrl+w 3 ctrl+w c");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), newer);
}

#[test]
fn a_remembered_conversation_goes_with_its_agent() {
    let directory = tempfile::tempdir().expect("directory");
    let file = directory.path().join("panels.toml");
    remembering(&file, two()).keys("w");
    // While its machine does not answer, nobody knows.
    let mut silent = two();
    silent.machines[0].agents.clear();
    silent.machines[0].reach = bcode_machines_ui::models::Reach::Unreachable("no route".to_owned());
    let mut panel = remembering(&file, silent.clone());
    assert!(panel.text().contains("Conversation │ Work"));
    silent.machines.remove(0);
    panel.show(silent);
    panel.keys("j");
    let again = remembering(&file, two());
    assert_eq!(again.followed(), ["s-one"], "its panel is gone");
}

#[test]
fn a_conversation_that_is_read_stays_when_its_agent_goes() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("w j");
    let mut rest = two();
    rest.machines.remove(0);
    panel.show(rest);
    let text = panel.text();
    assert!(text.contains("not there any more"), "{text}");
    assert!(text.contains("^w c closes its panel"), "{text}");
    assert_eq!(panel.followed(), ["s-one", "s-two"]);
}

#[test]
fn every_size_is_usable_with_every_arrangement() {
    let arrangements = [
        "",
        "w j w",
        "w ctrl+w 4 ctrl+w shift+h ctrl+w 5 ctrl+w shift+k",
        "ctrl+w 2 ctrl+w z",
        "ctrl+w 1 ctrl+w m",
        "ctrl+w 2 ctrl+w m ctrl+w 1",
    ];
    for keys in arrangements {
        let mut panel = Panel::with(many(), WIDE);
        panel.say(talk());
        panel.keys(keys);
        for size in [
            (40, 20),
            (80, 24),
            (56, 34),
            (100, 14),
            (24, 8),
            (20, 6),
            (1, 1),
            (300, 90),
        ] {
            panel.size = size;
            panel.settle();
            for line in panel.lines() {
                assert!(bmux_tui::text_width::display_width(&line) <= size.0.into());
            }
            for place in [(0, 0), (size.0 / 2, size.1 / 2), (size.0 - 1, size.1 - 1)] {
                panel.mouse(MouseEventKind::ScrollDown, Point::new(place.0, place.1));
            }
            panel.keys("ctrl+w 2");
            if size.0 >= 40 {
                let text = panel.text();
                assert!(
                    [
                        "Write to the agent",
                        "your own words",
                        "I corrected it",
                        "Permission requested"
                    ]
                    .iter()
                    .any(|part| text.contains(part)),
                    "{keys} {size:?}\n{text}"
                );
                panel.keys("ctrl+w 1");
                let text = panel.text();
                // Another machine than the one whose panels were shown.
                assert_eq!(panel.ui.focus(), Focus::List);
                assert!(text.contains("? tests"), "{keys} {size:?}\n{text}");
            }
        }
    }
}

#[test]
fn on_a_small_terminal_every_panel_has_a_tab() {
    let mut panel = Panel::with(two(), (80, 24));
    panel.keys("w");
    let text = panel.text();
    assert!(text.contains("stays in a panel of its own"), "{text}");
    panel.keys("enter");
    assert!(panel.text().contains(" Work "));
    // The one in front is seen, though not all of them have room.
    panel.size = (40, 20);
    panel.keys("[");
    assert!(panel.text().contains(" Costs"), "{}", panel.text());
    panel.click(" Costs");
    assert!(panel.text().contains("Left there"), "{}", panel.text());
    panel.size = (80, 24);
    panel.settle();
    panel.click(" Work ");
    assert!(panel.text().contains("Git checkouts") || panel.text().contains("only here"));
    // Arranging needs more than one panel on the screen, and says so.
    panel.keys("ctrl+w shift+l");
    assert!(panel.text().contains("only one panel has room here"));
    panel.keys("tab");
    assert_eq!(panel.ui.focus(), Focus::List);
}

#[test]
fn the_rest_of_an_unknown_key_sequence_reaches_nobody() {
    let mut panel = Panel::with(two(), WIDE);
    let response = panel.keys("ctrl+w x");
    assert!(response.handled);
    assert!(!panel.ui.has_dialog());
    let line = row_of(&mut panel, "2 machines");
    assert_eq!(line, 2);
}

/// Leave the panel of the first agent and choose the second one, on a terminal of this size.
fn chosen_after_own(size: (u16, u16)) -> Panel {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("w tab tab");
    let at = title(&mut panel, "Fix the cart");
    panel.click_at(at);
    assert_eq!(panel.ui.selected_agent().unwrap().id, "s-one");
    panel.size = size;
    panel.settle();
    panel.keys("ctrl+w 1 j");
    assert_eq!(panel.ui.focus(), Focus::List);
    panel
}

/// That the keys, a text and what is done are for the second agent and its machine.
fn is_about_the_second(panel: &mut Panel, way: &str) {
    let agent = panel.ui.selected_agent().unwrap().id.clone();
    assert_eq!(agent, "s-two", "{way}\n{}", panel.text());
    assert_eq!(panel.ui.selected_machine().unwrap().name, "two", "{way}");
    panel.commands();
    panel.keys("m h i enter");
    let given = format!("{:?}", panel.commands());
    assert!(
        given.contains("s-two") && !given.contains("s-one"),
        "{way}: {given}"
    );
    panel.keys("escape shift+d");
    let text = panel.text();
    assert!(text.contains("Delete two"), "{way}\n{text}");
}

#[test]
fn whatever_comes_from_the_list_is_about_what_is_selected_there() {
    for size in [(80, 24), (100, 30), WIDE] {
        for way in [
            "",
            "enter",
            "right",
            "tab",
            "shift+tab",
            "]",
            "[",
            "ctrl+w w",
            "ctrl+w 2",
            "/ enter",
            "/ escape enter",
            "enter escape enter",
            "ctrl+w 3",
            "enter ]",
        ] {
            let mut panel = chosen_after_own(size);
            panel.keys(way);
            is_about_the_second(&mut panel, &format!("{way:?} at {size:?}"));
        }
        // A second click.
        let mut panel = chosen_after_own(size);
        panel.keys("k");
        for _ in 0..2 {
            let row = panel.lines().iter().position(|line| line.contains("● two"));
            panel.click_at(Point::new(6, row.unwrap().try_into().unwrap()));
        }
        is_about_the_second(&mut panel, &format!("two clicks at {size:?}"));
    }
}

#[test]
fn after_a_start_enter_is_about_what_is_selected() {
    for size in [(80, 24), WIDE] {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("panels.toml");
        // The conversation of one agent is in front of the others.
        let mut panel = remembering(&file, two());
        panel.keys("w ctrl+w 2 ctrl+w c ctrl+w 3 ctrl+w c ctrl+w 4 ctrl+w c ctrl+w 1");
        drop(panel);
        for keys in ["j enter", "j tab"] {
            let mut again = remembering(&file, two());
            again.size = size;
            again.settle();
            again.keys(keys);
            is_about_the_second(&mut again, &format!("{keys} at {size:?}"));
        }
    }
}

#[test]
fn the_next_one_that_waits_is_the_one_that_is_answered() {
    let mut asks = two();
    asks.machines[1].agents[0].asks = vec![permission("p2")];
    asks.machines[1].agents[0].doing = Doing::NeedsAnswer;
    let mut panel = Panel::with(fleet(asks.machines), WIDE);
    // Those that need somebody come first.
    while panel.ui.selected_agent().unwrap().id != "s-one" {
        panel.keys("j");
    }
    panel.keys("w");
    let at = title(&mut panel, "Fix the cart");
    panel.click_at(at);
    panel.keys("n");
    assert_eq!(panel.ui.selected_agent().unwrap().id, "s-two");
    panel.pause();
    panel.keys("a");
    let given = format!("{:?}", panel.commands());
    assert!(given.contains("s-two"), "{given}");
}

#[test]
fn from_the_list_the_next_panel_is_one_that_is_there() {
    for size in [WIDE, (80, 24)] {
        for hide in ["m", "c"] {
            let mut panel = Panel::with(two(), WIDE);
            // The first agent has a panel of its own, and everything else but the list goes.
            panel.keys("w");
            for pane in 2..=6 {
                panel.keys(&format!("ctrl+w {pane} ctrl+w {hide}"));
            }
            panel.keys("ctrl+w 1 j");
            assert_eq!(panel.ui.selected_agent().unwrap().id, "s-two");
            assert_eq!(panel.followed(), ["s-one"], "{hide}\n{}", panel.text());
            panel.size = size;
            panel.settle();
            for keys in ["tab", "shift+tab"] {
                panel.keys(keys);
                let text = panel.text();
                assert_eq!(panel.ui.focus(), Focus::Detail, "{hide} {keys}\n{text}");
                assert_eq!(panel.ui.selected_agent().unwrap().id, "s-one", "{text}");
                assert_eq!(panel.followed(), ["s-one"], "nothing came back\n{text}");
                panel.keys(keys);
                assert_eq!(panel.ui.focus(), Focus::List);
                assert_eq!(panel.ui.selected_agent().unwrap().id, "s-two");
            }
        }
    }
}

#[test]
fn a_tab_is_put_beside_the_others_with_keys() {
    for (key, beside) in [("h", true), ("j", false), ("k", false), ("l", true)] {
        let mut panel = Panel::with(two(), WIDE);
        panel.keys(&format!("ctrl+w 4 ctrl+w shift+{key}"));
        let text = panel.text();
        assert!(text.contains("of its processors"), "{key}\n{text}");
        assert!(text.contains("2 machines"), "{key}\n{text}");
        let load = title(&mut panel, "Load");
        let rest = title(&mut panel, "Conversation");
        assert_eq!(load.y == rest.y, beside, "{key}\n{text}");
        let before = (load.x, load.y) < (rest.x, rest.y) && (load.y < rest.y || beside);
        assert_eq!(before, matches!(key, "h" | "k"), "{key}\n{text}");
        // The keys stay with it, so that it can be moved on.
        panel.keys(&format!("ctrl+w shift+{key}"));
        assert!(panel.text().contains("of its processors"));
    }
}

/// Move this panel both ways after each other, then the list, and look at every tab.
fn moves_leave_the_list_in_sight(pane: usize) {
    let ways = ["h", "j", "k", "l"].map(|key| format!("ctrl+w shift+{key}"));
    for first in &ways {
        for second in &ways {
            let mut panel = Panel::with(two(), (140, 40));
            panel.keys(&format!("ctrl+w {pane} {first} {second} ctrl+w 1 {first}"));
            for other in 2..=6 {
                panel.keys(&format!("ctrl+w {other}"));
                let text = panel.text();
                assert!(
                    text.contains("2 machines"),
                    "{pane} {first} {second}\n{text}"
                );
            }
        }
    }
}

#[test]
fn no_move_of_the_list_hides_it_behind_a_tab() {
    moves_leave_the_list_in_sight(1);
}

#[test]
fn no_move_of_the_conversation_hides_the_list() {
    moves_leave_the_list_in_sight(2);
}

#[test]
fn no_move_of_another_tab_hides_the_list() {
    moves_leave_the_list_in_sight(4);
}

#[test]
fn no_drop_hides_the_list_behind_a_tab() {
    for from in ["Load", "2 machines"] {
        for (x, y) in [(50, 2), (50, 20), (150, 2), (150, 20), (150, 45), (5, 20)] {
            let mut panel = Panel::with(two(), WIDE);
            let at = title(&mut panel, from);
            drag(&mut panel, at, Point::new(x, y));
            for other in 2..=6 {
                panel.keys(&format!("ctrl+w {other}"));
                let text = panel.text();
                assert!(text.contains("2 machines"), "{from} to {x} {y}\n{text}");
            }
        }
    }
}

#[test]
fn a_digit_never_rearranges_the_panels() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 4 ctrl+w shift+j");
    let arranged = panel.text();
    panel.keys("0");
    assert_eq!(panel.text(), arranged);
}

#[test]
fn a_right_click_on_a_tab_is_about_that_tab() {
    let mut panel = Panel::with(two(), WIDE);
    let at = title(&mut panel, "Load");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), at);
    panel.pause();
    panel.click("Close the panel");
    assert!(panel.text().contains("Load is closed"), "{}", panel.text());
    // The same with the bar of a small terminal.
    let mut panel = Panel::with(two(), (80, 24));
    panel.keys("enter");
    let at = panel.find(" Work ").expect("a tab");
    let at = Point::new(at.x + 1, at.y);
    panel.mouse(MouseEventKind::Down(MouseButton::Right), at);
    panel.pause();
    panel.click("Close the panel");
    assert!(panel.text().contains("Work is closed"), "{}", panel.text());
    // A button in the title is not pressed by it.
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 4");
    let at = panel.find(" × ").expect("a button");
    panel.mouse(
        MouseEventKind::Down(MouseButton::Right),
        Point::new(at.x + 1, at.y),
    );
    panel.pause();
    panel.keys("escape");
    assert!(panel.text().contains("of its processors"));
}

#[test]
fn the_next_panel_is_reached_from_a_maximized_one() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w z");
    assert!(!panel.text().contains("Conversation │"));
    panel.keys("tab");
    let text = panel.text();
    assert!(
        text.contains("Write to the agent") && !text.contains("2 machines"),
        "{text}"
    );
    panel.keys("tab");
    assert!(panel.text().contains("2 machines"));
    assert!(!panel.text().contains("Write to the agent"));
    panel.keys("escape");
    let text = panel.text();
    assert!(text.contains("2 machines") && text.contains("Write to the agent"));
}

#[test]
fn the_keys_go_on_where_something_can_be_seen_when_a_panel_is_minimized() {
    let mut panel = Panel::with(two(), WIDE);
    panel.keys("ctrl+w 2 ctrl+w m");
    assert_eq!(panel.ui.focus(), Focus::List);
    panel.keys("ctrl+w 2 ctrl+w 1 ctrl+w m");
    assert_eq!(panel.ui.focus(), Focus::Detail);
    assert!(panel.text().contains("Write to the agent"));
    panel.keys("tab");
    assert_eq!(panel.ui.focus(), Focus::List);
    assert!(panel.text().contains("2 machines"));
}

#[test]
fn the_first_look_names_every_panel_and_the_key_for_them() {
    let mut panel = Panel::with(two(), (100, 30));
    for keys in ["", "ctrl+w 2", "ctrl+w 6"] {
        panel.keys(keys);
        let text = panel.text();
        let names = "Conversation │ Work │ Load │ Machine │ Costs";
        assert!(text.contains(names), "{text}");
        assert!(text.contains("^w arrange panels"), "{text}");
    }
}

#[test]
fn commands_on_a_machine_are_among_its_work_also_while_it_is_off() {
    let mut one = machine("one");
    one.commands = vec![RemoteCommand {
        id: "3f9a21c0".to_owned(),
        line: "cargo test --workspace".to_owned(),
        state: "waiting".to_owned(),
        since: NOW - 240,
        session: Some("1a2b3c4d".to_owned()),
        detail: Some("one is off".to_owned()),
    }];
    let mut off = one.clone();
    off.life = Life::Stopped;
    for (one, others) in [(one, true), (off, false)] {
        let mut panel = Panel::with(fleet(vec![one]), WIDE);
        panel.click("Work");
        let text = panel.text();
        assert!(text.contains("cargo test --workspace"), "{text}");
        assert!(text.contains("3f9a21c0  waiting for 4m"), "{text}");
        assert!(text.contains("bcode machine runs read 3f9a21c0"), "{text}");
        assert_eq!(text.contains("Git checkouts"), others, "{text}");
    }
}
