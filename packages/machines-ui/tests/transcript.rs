//! The conversation as somebody else draws it, in the area that the panel gives it.
mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use bcode_machines_ui::{
    Outcome, TranscriptState,
    models::{Conversation, Doing, Entry, Fleet, Speaker},
};
use bmux_tui::{
    buffer::Buffer,
    event::{MouseButton, MouseEventKind},
    frame::Frame,
    geometry::{Point, Rect},
    paint::{LocalRect, PaintCx},
};
use support::{Drawn, FakeHost, NOW, Panel, many, talk};

/// The panel with an agent that asks something, whose conversation is drawn elsewhere.
fn panel(size: (u16, u16)) -> (Panel, Arc<Mutex<Drawn>>) {
    let drawn = Arc::<Mutex<Drawn>>::default();
    let mut host = FakeHost::new();
    host.drawn = Some(Arc::clone(&drawn));
    let mut panel = Panel::new(host, size);
    panel.show(many());
    panel.pause();
    (panel, drawn)
}

/// The panel with an agent that works, whose conversation is drawn elsewhere.
fn working() -> (Panel, Arc<Mutex<Drawn>>) {
    let (mut panel, drawn) = panel((140, 40));
    panel.show(with_agent(Doing::Working));
    panel.pause();
    (panel, drawn)
}

fn with_agent(doing: Doing) -> Fleet {
    let mut one = support::machine("one");
    one.agents = vec![support::agent("a", "Fix the cart", doing)];
    support::fleet(vec![one])
}

fn told(drawn: &Mutex<Drawn>) -> Vec<String> {
    std::mem::take(&mut drawn.lock().unwrap().told)
}

#[test]
fn it_is_drawn_into_its_area_and_no_further() {
    for size in [
        (140, 40),
        (80, 50),
        (100, 24),
        (60, 24),
        (30, 12),
        (20, 6),
        (3, 2),
        (1, 1),
    ] {
        let (mut panel, drawn) = panel(size);
        if size.0 < 100 && size.1 < 34 {
            panel.keys("enter");
        }
        let area = drawn.lock().unwrap().area;
        assert!(
            area.right() <= size.0 && area.bottom() <= size.1,
            "{area:?} in {size:?}"
        );
        let lines = panel.lines();
        for (y, line) in lines.iter().enumerate() {
            let shown = line.contains("~~");
            let within = y >= usize::from(area.y) && y < usize::from(area.bottom());
            assert!(
                !shown || within,
                "{line} is outside of {area:?} in {size:?}"
            );
        }
    }
}

#[test]
fn the_pointer_is_told_where_it_is_on_the_terminal_wherever_the_panel_begins() {
    let (mut panel, drawn) = panel((140, 40));
    let begins = (9, 4);
    let screen = Rect::new(0, 0, 160, 50);
    let mut buffer = Buffer::empty(screen);
    let mut frame = Frame::new(&mut buffer);
    let (ui, now) = (&mut panel.ui, panel.start);
    PaintCx::new(&mut frame).with_child(9, 4, LocalRect::new(0, 0, 140, 40), |cx| {
        ui.paint(cx, now);
    });
    let area = drawn.lock().unwrap().area;
    assert!(area.x > 60 && !area.is_empty());
    let local = Point::new(area.x - begins.0 + 3, area.y - begins.1 + 2);
    let press = bmux_tui::event::Event::Mouse(bmux_tui::event::MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        local,
    ));
    assert!(panel.ui.handle_event(&press, now).handled);
    let expected = format!("Down(Left) {},{}", area.x + 3, area.y + 2);
    assert_eq!(told(&drawn), [expected]);
}

#[test]
fn a_drag_goes_on_outside_until_it_is_released() {
    let (mut panel, drawn) = panel((140, 40));
    let area = drawn.lock().unwrap().area;
    let inside = Point::new(area.x + 1, area.y + 1);
    let outside = Point::new(2, 2);
    panel.mouse(MouseEventKind::Down(MouseButton::Left), inside);
    panel.mouse(MouseEventKind::Drag(MouseButton::Left), outside);
    panel.mouse(MouseEventKind::Up(MouseButton::Left), outside);
    assert_eq!(told(&drawn).len(), 3);
    panel.mouse(MouseEventKind::Move, outside);
    told(&drawn);
    panel.mouse(MouseEventKind::Move, outside);
    assert_eq!(told(&drawn), Vec::<String>::new());
}

#[test]
fn keys_scroll_it_and_are_its_own_only_while_the_user_is_inside_of_it() {
    let (mut panel, drawn) = panel((140, 40));
    panel.keys("j pagedown");
    assert_eq!(told(&drawn), Vec::<String>::new(), "the list has the keys");
    let (mut panel, drawn) = self::panel((140, 40));
    panel.keys("tab");
    // What is asked is scrolled first, as far as there is more of it.
    panel.keys("down pagedown up end");
    assert_eq!(told(&drawn), ["scroll 1", "scroll 33", "scroll -1", "end"]);
    // The panel has no use for this key, and the conversation may.
    panel.keys("ctrl+up");
    assert_eq!(told(&drawn), ["Up"]);
    // Answering goes on as before.
    panel.keys("a");
    assert_eq!(panel.commands().len(), 1);
    told(&drawn);
    drawn.lock().unwrap().has_focus = true;
    panel.keys("d j");
    assert_eq!(told(&drawn), ["Char('d')", "Char('j')"]);
    assert_eq!(panel.commands().len(), 0);
}

#[test]
fn plain_text_takes_its_place_with_a_line_that_says_why() {
    let (mut panel, drawn) = panel((100, 40));
    assert!(panel.text().contains("drawn 1"));
    assert_eq!(panel.followed(), Vec::<String>::new(), "it is not needed");
    drawn.lock().unwrap().state = Some(TranscriptState::Unable("its Bcode is too old".to_owned()));
    panel.settle();
    panel.say(talk());
    let text = panel.text();
    assert!(!text.contains("drawn 1"), "{text}");
    assert!(text.contains("Plain text: its Bcode is too old"), "{text}");
    assert!(
        text.contains("One test expected the old rounding."),
        "{text}"
    );
    // Once it can be drawn, plain text is read no more.
    drawn.lock().unwrap().state = None;
    panel.settle();
    let text = panel.text();
    assert!(
        text.contains("drawn 1") && !text.contains("Plain text"),
        "{text}"
    );
    assert_eq!(panel.followed(), Vec::<String>::new());
}

#[test]
fn why_it_is_not_followed_is_told_above_what_is_known() {
    let (mut panel, drawn) = panel((100, 40));
    drawn.lock().unwrap().state = Some(TranscriptState::Waiting("the connection ended".to_owned()));
    let text = panel.text();
    assert!(
        text.contains("! not followed now: the connection ended"),
        "{text}"
    );
    assert!(text.contains("drawn 1"), "{text}");
    drawn.lock().unwrap().notice = Some("Copied".to_owned());
    panel.settle();
    assert!(panel.text().contains("Copied"));
}

#[test]
fn two_panels_draw_two_conversations_and_only_what_can_be_seen_is_followed() {
    let drawn = Arc::<Mutex<Drawn>>::default();
    let mut host = FakeHost::new();
    host.drawn = Some(Arc::clone(&drawn));
    let mut panel = Panel::new(host, (200, 60));
    panel.show(many());
    panel.pause();
    let followed = || drawn.lock().unwrap().followed.len();
    assert_eq!(followed(), 1);
    // The same session in two panels has two sizes and two places, so each draws it for itself.
    panel.keys("w");
    panel.settle();
    assert_eq!(followed(), 2);
    let areas = drawn.lock().unwrap().areas.clone();
    let (Some(first), Some(second)) = (areas.get(&1), areas.get(&2)) else {
        panic!("{areas:?}");
    };
    assert!(first.intersection(*second).is_empty(), "{areas:?}");
    let sessions = drawn.lock().unwrap().opened.clone();
    assert_eq!(sessions[0], sessions[1]);
    // The pointer reaches the one that it is over, and a press goes there.
    let clear = || {
        told(&drawn);
        drawn.lock().unwrap().heard_by.clear();
    };
    clear();
    for (number, area) in [(2, second), (1, first)] {
        let at = Point::new(area.x + 2, area.y + 1);
        panel.mouse(MouseEventKind::Down(MouseButton::Left), at);
        panel.mouse(MouseEventKind::Up(MouseButton::Left), at);
        panel.keys("ctrl+up");
        assert_eq!(drawn.lock().unwrap().heard_by, [number; 3]);
        clear();
    }
    // Both hear it when the pointer goes over from one to the other.
    panel.mouse(MouseEventKind::Move, Point::new(second.x + 2, second.y + 1));
    assert_eq!(drawn.lock().unwrap().heard_by, [1, 2]);
    // One that is hidden rests, and is the same when it is there again.
    panel.keys("ctrl+w 3 ctrl+w z");
    assert_eq!(followed(), 0);
    panel.keys("ctrl+w z ctrl+w 2");
    assert_eq!(followed(), 2);
    assert_eq!(drawn.lock().unwrap().opened.len(), 2);
}

#[test]
fn a_message_is_shown_at_once_until_the_conversation_has_it() {
    for size in [(140, 40), (80, 30), (60, 24)] {
        let drawn = Arc::<Mutex<Drawn>>::default();
        // The same was said before.
        let again = (3, "go on".to_owned());
        drawn.lock().unwrap().said = [again].into();
        let mut host = FakeHost::new();
        host.drawn = Some(Arc::clone(&drawn));
        let mut panel = Panel::new(host, size);
        panel.show(with_agent(Doing::Working));
        panel.pause();
        panel.keys("m");
        panel.paste("go on");
        panel.keys("enter");
        let given = panel.given().pop().expect("a message");
        let text = panel.text();
        assert!(
            text.contains("› go on") && text.contains("being sent"),
            "{text}"
        );

        given.done.send(Ok(Outcome::default())).expect("waited for");
        panel.settle();
        let text = panel.text();
        assert!(
            text.contains("› go on") && text.contains("✓ sent"),
            "{text}"
        );

        drawn.lock().unwrap().said.insert(9, "go on".to_owned());
        panel.settle();
        let text = panel.text();
        assert!(
            !text.contains("› go on") && !text.contains("✓ sent"),
            "{text}"
        );
    }
}

#[test]
fn the_same_text_from_before_is_not_the_message_when_the_conversation_is_loaded_late() {
    let (mut panel, drawn) = working();
    panel.keys("m");
    panel.paste("go on");
    panel.keys("enter");
    // Only now it is known that this was said an hour ago.
    let tell = |place, at| {
        let mut drawn = drawn.lock().unwrap();
        drawn.said = [(place, "go on".to_owned())].into();
        drawn.said_at = Some(at);
    };
    tell(3, NOW - 3600);
    panel.settle();
    assert!(panel.text().contains("being sent"), "{}", panel.text());
    tell(9, NOW - 5);
    panel.settle();
    assert!(!panel.text().contains("being sent"), "{}", panel.text());
}

#[test]
fn a_message_that_arrived_is_shown_for_as_long_as_the_agent_may_not_have_begun_with_it() {
    let (mut panel, _drawn) = working();
    panel.keys("m");
    panel.paste("then run the tests");
    panel.keys("enter");
    let given = panel.given().pop().expect("a message");
    given.done.send(Ok(Outcome::default())).expect("waited for");
    panel.settle();
    let is_shown = |panel: &mut Panel, seconds| {
        panel.start += Duration::from_secs(seconds);
        panel.settle();
        panel.text().contains("✓ sent")
    };
    for doing in [Doing::Working, Doing::NeedsAnswer, Doing::Limited] {
        panel.show(with_agent(doing));
        assert!(is_shown(&mut panel, 600), "{doing:?}");
    }
    // Its conversation has it soon after that, unless it cannot tell.
    panel.show(with_agent(Doing::Finished));
    assert!(is_shown(&mut panel, 30));
    assert!(!is_shown(&mut panel, 40));
}

#[test]
fn a_message_is_told_from_one_before_when_the_conversation_becomes_plain_text_or_a_transcript() {
    let plain = |at: &[u64]| Conversation {
        entries: (at.iter())
            .map(|at| Entry {
                at: Some(*at),
                speaker: Speaker::Person,
                text: "go on".to_owned(),
            })
            .collect(),
        earlier: false,
    };
    // The same was said an hour ago, and what is sent now is said in a few seconds.
    let (before, after) = (NOW - 3600, NOW + 5);
    for begins_plain in [false, true] {
        let (mut panel, drawn) = working();
        let show = |panel: &mut Panel, is_plain: bool, is_there: bool| {
            let mut told = drawn.lock().unwrap();
            told.state = is_plain.then(|| TranscriptState::Unable("too old".to_owned()));
            told.said = [(3, "go on".to_owned())].into();
            told.said_at = Some(before);
            if is_there {
                told.said.insert(9, "go on".to_owned());
                told.said_at = Some(after);
            }
            drop(told);
            panel.settle();
            let all = [before, after];
            panel.say(plain(if is_there { &all } else { &all[..1] }));
        };
        show(&mut panel, begins_plain, false);
        panel.keys("m");
        panel.paste("go on");
        panel.keys("enter");
        assert!(panel.text().contains("being sent"));
        show(&mut panel, !begins_plain, false);
        assert!(panel.text().contains("being sent"), "{}", panel.text());
        show(&mut panel, !begins_plain, true);
        assert!(!panel.text().contains("being sent"), "{}", panel.text());
    }
}
