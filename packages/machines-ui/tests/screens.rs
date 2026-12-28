//! What the panel looks like, as text.
mod support;

use bcode_machines_ui::{
    FeedEvent, FeedState,
    models::{Choice, Doing, Fleet, MachineStatus, ProviderState},
};
use bmux_tui::event::{MouseButton, MouseEventKind};
use support::{FakeHost, Panel, agent, fleet, machine, many, permission, talk};

fn screen(panel: &mut Panel) -> String {
    let (width, _) = panel.size;
    let lines = panel.lines();
    for line in &lines {
        assert!(
            bmux_tui::text_width::display_width(line) <= usize::from(width),
            "wider than {width}: {line}"
        );
    }
    // The bar shows where the screen ends.
    lines
        .into_iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
}

fn cart(size: (u16, u16)) -> Panel {
    let mut panel = Panel::with(many(), size);
    panel.say(talk());
    panel
}

#[test]
fn many_machines_at_every_width() {
    for (width, height) in [
        (200, 50),
        (140, 40),
        (100, 30),
        (80, 50),
        (80, 24),
        (60, 24),
        (40, 20),
    ] {
        insta::assert_snapshot!(
            format!("many_{width}x{height}"),
            screen(&mut cart((width, height)))
        );
    }
}

#[test]
fn details_alone_where_there_is_no_room_beside_the_list() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut panel = cart((width, height));
        panel.keys("enter");
        insta::assert_snapshot!(format!("details_{width}x{height}"), screen(&mut panel));
    }
}

#[test]
fn every_tab() {
    let mut panel = cart((140, 36));
    panel.keys("j");
    while panel
        .ui
        .selected_machine()
        .is_none_or(|one| one.name != "search")
    {
        panel.keys("j");
    }
    for tab in ["work", "load", "machine"] {
        panel.keys("]");
        insta::assert_snapshot!(format!("tab_{tab}"), screen(&mut panel));
    }
}

#[test]
fn panels_beside_each_other() {
    let mut panel = cart((180, 44));
    // A conversation of its own, the next agent below it, and the load beside the list.
    panel.keys("w j ctrl+w 4 ctrl+w shift+h ctrl+w 1");
    insta::assert_snapshot!("beside_180x44", screen(&mut panel));
    panel.keys("ctrl+w 2 ctrl+w z");
    insta::assert_snapshot!("maximized_180x44", screen(&mut panel));
    panel.keys("escape ctrl+w shift+r");
    let title = panel.find(" Work ").expect("title");
    panel.mouse(MouseEventKind::Down(MouseButton::Right), title);
    panel.settle();
    insta::assert_snapshot!("panels_180x44", screen(&mut panel));
    let mut small = cart((40, 20));
    small.keys("w enter [");
    insta::assert_snapshot!("last_tab_40x20", screen(&mut small));
}

#[test]
fn nothing_yet() {
    insta::assert_snapshot!(
        "none",
        screen(&mut Panel::with(fleet(Vec::new()), (100, 24)))
    );
    let mut nowhere = fleet(Vec::new());
    for provider in &mut nowhere.providers {
        if !provider.existing {
            provider.state = ProviderState::NotSetUp("run `boat login`".to_owned());
            provider.allowance = None;
        }
    }
    insta::assert_snapshot!("no_provider", screen(&mut Panel::with(nowhere, (100, 24))));
}

#[test]
fn loading_and_offline() {
    insta::assert_snapshot!(
        "loading",
        screen(&mut Panel::new(FakeHost::new(), (100, 16)))
    );
    let mut waits = Panel::new(FakeHost::new(), (100, 16));
    let what = "Bcode's daemon".to_owned();
    waits.publish(FeedEvent::State(FeedState::Waiting { what }));
    insta::assert_snapshot!("waiting", screen(&mut waits));
    let mut host = FakeHost::new();
    host.offline = true;
    insta::assert_snapshot!("offline", screen(&mut Panel::new(host, (100, 16))));
    let mut stale = cart((100, 30));
    stale.go_offline();
    insta::assert_snapshot!("stale", screen(&mut stale));
}

#[test]
fn one_that_does_not_answer() {
    let fleet = Fleet {
        machines: many()
            .machines
            .into_iter()
            .filter(|one| one.name == "far")
            .collect(),
        ..many()
    };
    insta::assert_snapshot!("unreachable", screen(&mut Panel::with(fleet, (120, 20))));
}

#[test]
fn long_and_wide_names() {
    let named = |name: &str, title: &str, branch: &str| {
        let mut agent = agent("a", title, Doing::NeedsAnswer);
        agent.branch = Some(branch.to_owned());
        agent.asks = vec![permission("p")];
        MachineStatus {
            agents: vec![agent],
            ..machine(name)
        }
    };
    let fleet = fleet(vec![
        named(
            "a-machine-with-a-name-that-nobody-can-remember-or-type",
            "An agent with a title that goes on and on and then a little further",
            "feature/a-branch-that-was-named-after-its-whole-description",
        ),
        named(
            "買い物かごの機械",
            "合計を直してください。税込みの金額です",
            "修正/合計",
        ),
        named("👩‍🚀-e\u{301}clair", "Büro 🚀 aufräumen", "🌈"),
    ]);
    for (width, height) in [(160, 24), (100, 24), (44, 20)] {
        insta::assert_snapshot!(
            format!("names_{width}x{height}"),
            screen(&mut Panel::with(fleet.clone(), (width, height)))
        );
    }
}

#[test]
fn dialogs() {
    for (name, keys) in [
        ("palette", ":"),
        ("help", "?"),
        ("create", "c"),
        ("task", "t"),
        ("apply", "l"),
        ("delete", "shift+d"),
        ("stop", "x"),
        ("notes", "shift+l"),
        ("files", "f"),
        ("credentials", "shift+t"),
    ] {
        for (width, height) in [(120, 40), (50, 20)] {
            let mut panel = cart((width, height));
            panel.keys(keys);
            panel.settle();
            insta::assert_snapshot!(format!("{name}_{width}x{height}"), screen(&mut panel));
        }
    }
}

#[test]
fn questions_with_options() {
    let mut panel = cart((120, 36));
    panel.keys("n");
    panel.pause();
    insta::assert_snapshot!("question", screen(&mut panel));
    panel.keys("1");
    panel.pause();
    panel.keys("1 3");
    insta::assert_snapshot!("question_several", screen(&mut panel));
}

/// The sizes that boat.dev and GitHub declare, where both can be used.
fn with_real_sizes() -> Fleet {
    let mut fleet = many();
    let choice = |(value, about): (&str, &str)| Choice::plain(value).about(about);
    fleet.providers[0].abilities.sizes = [
        ("default", "4 processors, 8 GB"),
        ("small", "2 processors, 4 GB, at half the rate"),
        (
            "large",
            "8 processors, 16 GB, at twice the rate, on larger plans",
        ),
        (
            "xlarge",
            "16 processors, 32 GB, at 5.6 times the rate, on the largest plans",
        ),
    ]
    .map(choice)
    .to_vec();
    fleet.providers[1].state = ProviderState::Ready;
    fleet.providers[1].abilities.sizes = [
        ("ubuntu-24.04", "Linux, the usual one"),
        ("ubuntu-24.04-arm", "Linux on ARM"),
        ("macos-15", "macOS on Apple silicon"),
    ]
    .map(choice)
    .to_vec();
    fleet
}

#[test]
fn starting_work_where_there_is_much_to_choose_from() {
    for (width, height) in [(80, 24), (40, 20)] {
        for (name, keys) in [
            ("none", "c"),
            ("machine", "t"),
            ("place", "c tab down down down"),
            ("more", "t tab tab"),
        ] {
            let mut panel = Panel::with(with_real_sizes(), (width, height));
            panel.keys(keys);
            insta::assert_snapshot!(format!("work_{name}_{width}x{height}"), screen(&mut panel));
        }
    }
}
