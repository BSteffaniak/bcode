use super::*;
use bcode_session_models::outcome_ledger::LedgerItem;

fn item(id: &str, state: OutcomeState, reason: Option<&str>) -> LedgerItem {
    LedgerItem {
        id: id.into(),
        text: format!("deliver {id}"),
        state,
        reason: reason.map(Into::into),
        evidence: Vec::new(),
        children: Vec::new(),
        order: 0,
    }
}

fn ledger(items: Vec<LedgerItem>) -> OutcomeLedger {
    OutcomeLedger {
        items,
        ..OutcomeLedger::new()
    }
}

fn note(verdict: Verdict) -> String {
    match verdict {
        Verdict::Continue(note) => note,
        other => panic!("expected a continuation, got {other:?}"),
    }
}

#[test]
fn a_session_without_open_items_ends_its_turn() {
    let mut hold = TurnHold::default();
    assert_eq!(hold.judge(None), Verdict::Finished);
    let done = ledger(vec![item("a", OutcomeState::Delivered, None)]);
    assert_eq!(hold.judge(Some(&done)), Verdict::Finished);
}

#[test]
fn open_items_continue_the_turn_until_it_stops_progressing() {
    let mut hold = TurnHold::default();
    let open = ledger(vec![
        item("a", OutcomeState::InProgress, None),
        item("b", OutcomeState::NotStarted, None),
    ]);
    for _ in 0..MAX_STALLED_STOPS {
        let note = note(hold.judge(Some(&open)));
        assert!(note.contains("a (in_progress): deliver a"), "{note}");
        assert!(note.contains("b (not_started): deliver b"), "{note}");
    }
    let Verdict::Paused(text) = hold.judge(Some(&open)) else {
        panic!("a turn that only stops again pauses");
    };
    assert!(text.contains("deliver b"), "{text}");
}

#[test]
fn closing_an_item_or_new_reports_renew_the_turn_but_rewording_does_not() {
    let mut hold = TurnHold::default();
    let both = ledger(vec![
        item("a", OutcomeState::InProgress, None),
        item("b", OutcomeState::NotStarted, None),
    ]);
    let one = ledger(vec![
        item("a", OutcomeState::Delivered, None),
        item("b", OutcomeState::NotStarted, None),
    ]);
    let moved = ledger(vec![
        item("a", OutcomeState::Delivered, None),
        item("b", OutcomeState::InProgress, None),
    ]);
    for _ in 0..MAX_STALLED_STOPS {
        note(hold.judge(Some(&both)));
    }
    // Closing `a` allows a full set of stops again; moving `b` between open states does not.
    note(hold.judge(Some(&one)));
    note(hold.judge(Some(&moved)));
    note(hold.judge(Some(&moved)));
    hold.progressed();
    for _ in 0..MAX_STALLED_STOPS {
        note(hold.judge(Some(&moved)));
    }
    assert!(matches!(hold.judge(Some(&moved)), Verdict::Paused(_)));
}

#[test]
fn a_blocked_reason_is_challenged_once() {
    let mut hold = TurnHold::default();
    let blocked = ledger(vec![item(
        "a",
        OutcomeState::Blocked,
        Some("the build fails upstream"),
    )]);
    let note = note(hold.judge(Some(&blocked)));
    assert!(note.contains("the build fails upstream"), "{note}");
    assert_eq!(hold.judge(Some(&blocked)), Verdict::Finished);
}

#[test]
fn one_turn_continues_a_bounded_number_of_times() {
    let mut hold = TurnHold::default();
    let open = ledger(vec![item("a", OutcomeState::InProgress, None)]);
    let mut continued = 0;
    while let Verdict::Continue(_) = hold.judge(Some(&open)) {
        hold.progressed();
        continued += 1;
    }
    assert_eq!(continued, MAX_CONTINUATIONS);
}

#[test]
fn work_beside_an_unanswered_question_is_mentioned_once() {
    let mut hold = TurnHold::default();
    assert_eq!(hold.beside_question(None), None);
    let done = ledger(vec![item("a", OutcomeState::Delivered, None)]);
    assert_eq!(hold.beside_question(Some(&done)), None);
    let open = ledger(vec![item("b", OutcomeState::InProgress, None)]);
    let note = hold.beside_question(Some(&open)).expect("open work");
    assert!(note.contains("- b: deliver b"), "{note}");
    assert_eq!(hold.beside_question(Some(&open)), None);
}

#[test]
fn an_unanswered_question_holds_the_turn_but_is_not_running_work() {
    let live = Live {
        questions: 1,
        ..Live::default()
    };
    assert!(live.reports());
    assert!(!live.running());
    assert_eq!(live.describe(), "1 answer");
}

#[test]
fn a_larger_job_finished_in_this_turn_is_checked_once() {
    let done = |ids: &[&str]| {
        ledger(
            ids.iter()
                .map(|id| item(id, OutcomeState::Delivered, None))
                .collect(),
        )
    };
    let three = done(&["a", "b", "c"]);

    let mut hold = TurnHold::after(Some(&done(&["a"])));
    assert!(note(hold.judge(Some(&three))).contains("did not do the work"));
    assert_eq!(hold.judge(Some(&three)), Verdict::Finished);

    // Later turns of the session do not check the same job again.
    assert_eq!(
        TurnHold::after(Some(&three)).judge(Some(&three)),
        Verdict::Finished
    );
    // Small jobs end directly.
    assert_eq!(
        TurnHold::default().judge(Some(&done(&["a", "b"]))),
        Verdict::Finished
    );
}
