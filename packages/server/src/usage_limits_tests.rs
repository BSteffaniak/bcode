//! Waits for a usage limit with a simulated clock: every time is passed in.

use super::*;
use bcode_harness_models::{HarnessAuthCustody, HarnessCompleteness, HarnessTerminalDisposition};

/// 2026-01-01 00:00 UTC, in milliseconds.
const T0: u64 = 1_767_225_600_000;

fn sign_in(profile: &str) -> HarnessAuthBinding {
    HarnessAuthBinding {
        provider_id: "fake".into(),
        profile: profile.into(),
        credential_namespace: "/fake".into(),
        custody: HarnessAuthCustody::NativeManaged,
    }
}

fn page(session: SessionId, kinds: Vec<HarnessObservationKind>) -> Vec<HarnessObservation> {
    kinds
        .into_iter()
        .map(|kind| HarnessObservation {
            observation_id: "o".into(),
            session_id: session.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind,
        })
        .collect()
}

fn ended() -> HarnessObservationKind {
    HarnessObservationKind::NativeTurnTerminal {
        native_turn_id: "t".into(),
        disposition: HarnessTerminalDisposition::Failed,
    }
}

fn limit(resets_at_ms: Option<u64>) -> HarnessObservationKind {
    HarnessUsageLimit {
        resets_at_ms,
        window: Some("five_hour".into()),
    }
    .observation()
}

/// The turn of `session` ends because of a limit.
fn hit(limits: &UsageLimits, session: SessionId, reset: Option<u64>, now: u64) {
    let observations = page(session, vec![limit(reset), ended()]);
    limits.observed(session, &sign_in("a"), &observations, None, now);
}

/// The sessions to go on with at `now`.
fn due(limits: &UsageLimits, now: u64) -> Vec<SessionId> {
    limits.due(now).into_iter().map(|due| due.session).collect()
}

/// The message to go on reaches the agent at `now`.
fn goes_on(limits: &UsageLimits, session: SessionId, now: u64) {
    let [due] = &limits.due(now)[..] else {
        panic!("one session is due")
    };
    assert_eq!(due.session, session);
    limits.turn_begins(session, &due.claim, now).unwrap();
    limits.continued(session, &due.claim, &Continued::Delivered, now);
}

/// The user sends something.
fn writes(limits: &UsageLimits, session: SessionId, now: u64) -> Option<Interrupted> {
    limits.turn_begins(session, "of-the-user", now).unwrap()
}

/// Somebody lets a session go on that the limit stopped, with a message of their own.
fn asked(
    limits: &UsageLimits,
    session: SessionId,
    id: &str,
    now: u64,
) -> Result<Option<Interrupted>, ClaimGone> {
    limits.turn_begins(session, &format!("{ASKED_ID}{id}"), now)
}

fn waiting_limits(root: &Path) -> UsageLimits {
    let limits = UsageLimits::default();
    limits.configure(Some(root.to_owned()), true, true);
    limits
}

fn continues_at(limits: &UsageLimits, session: SessionId) -> u64 {
    limits
        .waiting(session)
        .and_then(|wait| wait.continues_at_ms)
        .expect("the session waits and goes on by itself")
}

#[test]
fn a_session_goes_on_once_after_its_reset() {
    let root = tempfile::tempdir().unwrap();
    let limits = waiting_limits(root.path());
    let session = SessionId::new();
    let reset = T0 + 2 * HOUR;
    hit(&limits, session, Some(reset), T0);

    let wait = limits.waiting(session).unwrap();
    assert_eq!(wait.resets_at_ms, Some(reset));
    assert_eq!(wait.window.as_deref(), Some("five_hour"));
    let at = continues_at(&limits, session);
    assert!((reset + MARGIN..reset + MARGIN + SPREAD).contains(&at));
    assert_eq!(limits.pending(), 1);

    assert_eq!(due(&limits, at - 1), []);
    let given = limits.due(at);
    assert_eq!(given[0].session, session);
    assert_eq!(due(&limits, at + HOUR), []);
    // Until the agent has the message it still waits, and the daemon must not stop.
    assert_eq!(limits.pending(), 1);
    assert!(limits.waiting(session).is_some());
    limits
        .turn_begins(session, &given[0].claim, at)
        .unwrap()
        .unwrap();
    limits.continued(session, &given[0].claim, &Continued::Delivered, at);
    assert_eq!(limits.pending(), 0);
    assert_eq!(limits.waiting(session), None);

    limits.observed(
        session,
        &sign_in("a"),
        &page(session, vec![ended()]),
        None,
        at + 1,
    );
    assert_eq!(
        std::fs::read_dir(root.path().join(DIRECTORY))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn an_unknown_reset_and_a_limit_that_lasts_are_tried_again_later_each_time() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    let mut now = T0;
    let mut waits = Vec::new();
    for _ in 0..7 {
        hit(&limits, session, None, now);
        let at = continues_at(&limits, session);
        waits.push(at - now - spread(session));
        goes_on(&limits, session, at);
        now = at + MINUTE;
    }
    assert_eq!(waits[..5], GROWING);
    assert_eq!(waits[5..], [HOUR, HOUR]);

    // The harness still names a reset that has passed: no better than an unknown one.
    hit(&limits, session, Some(now - HOUR), now);
    assert!(continues_at(&limits, session) >= now + HOUR);
    // A turn that ends otherwise ends the count.
    writes(&limits, session, now).unwrap();
    limits.observed(
        session,
        &sign_in("a"),
        &page(session, vec![ended()]),
        None,
        now,
    );
    hit(&limits, session, None, now);
    assert_eq!(
        continues_at(&limits, session),
        now + GROWING[0] + spread(session)
    );
}

#[test]
fn many_sessions_of_one_sign_in_do_not_start_together() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let reset = T0 + HOUR;
    let sessions = (0..20).map(|_| SessionId::new()).collect::<BTreeSet<_>>();
    for session in &sessions {
        hit(&limits, *session, Some(reset), T0);
    }
    let other = SessionId::new();
    let observations = page(other, vec![limit(Some(reset))]);
    limits.observed(other, &sign_in("b"), &observations, None, T0);

    let mut starts = Vec::new();
    for second in 0..HOUR / SECOND {
        let now = reset + second * SECOND;
        starts.extend(due(&limits, now).into_iter().map(|session| (now, session)));
    }
    let own = starts
        .iter()
        .filter(|(_, session)| sessions.contains(session))
        .map(|(now, _)| *now)
        .collect::<Vec<_>>();
    assert_eq!(own.len(), sessions.len());
    assert!(own.windows(2).all(|pair| pair[1] - pair[0] >= GAP));
    // Another sign-in does not wait for them.
    let at = starts
        .iter()
        .find(|(_, session)| *session == other)
        .unwrap()
        .0;
    assert!(at <= reset + MARGIN + SPREAD + SECOND);
}

#[test]
fn a_wait_survives_the_daemon_and_is_taken_over_once() {
    let root = tempfile::tempdir().unwrap();
    let first = waiting_limits(root.path());
    let (waits, tries) = (SessionId::new(), SessionId::new());
    hit(&first, waits, Some(T0 + HOUR), T0);
    hit(&first, tries, Some(T0 + HOUR), T0);
    writes(&first, tries, T0).unwrap();
    let at = continues_at(&first, waits);

    // While the first daemon lives, a second one only shows its waits.
    let second = waiting_limits(root.path());
    second.adopt(T0 + MINUTE);
    assert_eq!(continues_at(&second, waits), at);
    assert_eq!(second.all_waiting().len(), 1);
    assert_eq!(second.pending(), 0);
    assert_eq!(due(&second, T0 + 9 * HOUR), []);

    drop(first);
    second.adopt(T0 + 9 * HOUR);
    assert_eq!(continues_at(&second, waits), at);
    // The turn that ran when the daemon ended is not begun again.
    assert_eq!(second.waiting(tries), None);
    assert_eq!(due(&second, T0 + 9 * HOUR), [waits]);

    // The daemon ends before it is known whether the message arrived: it is not given again.
    drop(second);
    let third = waiting_limits(root.path());
    third.adopt(T0 + 10 * HOUR);
    assert_eq!(third.pending(), 0);
}

#[test]
fn the_user_goes_on_earlier_or_cancels() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    let reset = T0 + 3 * HOUR;
    hit(&limits, session, Some(reset), T0);
    assert_eq!(limits.next_start(session, T0 + MINUTE), Some(T0 + MINUTE));
    asked(&limits, session, "1", T0 + MINUTE).unwrap().unwrap();
    assert_eq!(limits.next_start(session, T0 + MINUTE), None);
    // Too early: it waits for the reset as before, not longer.
    hit(&limits, session, Some(reset), T0 + 2 * MINUTE);
    assert!(continues_at(&limits, session) < reset + MARGIN + SPREAD);

    // An own message goes on too. One that is refused changes nothing.
    let before = writes(&limits, session, T0 + 3 * MINUTE).unwrap();
    assert_eq!(limits.waiting(session), None);
    limits.turn_refused(session, before, T0 + 3 * MINUTE);
    assert!(limits.waiting(session).is_some());

    assert!(limits.cancel(session));
    assert!(!limits.cancel(session));
    assert_eq!(due(&limits, reset + HOUR), []);
    assert_eq!(limits.pending(), 0);
}

#[test]
fn with_the_setting_off_the_wait_is_only_shown() {
    let limits = UsageLimits::default();
    limits.configure(None, false, true);
    let session = SessionId::new();
    hit(&limits, session, Some(T0 + HOUR), T0);
    let wait = limits.waiting(session).unwrap();
    assert_eq!(
        (wait.resets_at_ms, wait.continues_at_ms),
        (Some(T0 + HOUR), None)
    );
    assert_eq!(limits.pending(), 0);
    assert_eq!(due(&limits, T0 + HOUR - 1), []);
    assert!(limits.waiting(session).is_some());
    assert_eq!(due(&limits, T0 + HOUR), []);
    assert_eq!(limits.waiting(session), None);
}

#[test]
fn nobody_is_told_to_go_on_twice_or_after_a_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let limits = waiting_limits(root.path());
    let other = waiting_limits(root.path());
    let [twice, cancelled, unknown, elsewhere] = [0; 4].map(|_| SessionId::new());
    for session in [twice, cancelled, elsewhere] {
        hit(&limits, session, Some(T0 + HOUR), T0);
    }
    other.adopt(T0);
    // Two commands learned about it at the same time.
    let before = asked(&limits, twice, "1", T0).unwrap().unwrap();
    assert!(asked(&limits, twice, "2", T0).is_err());
    // An agent that refused the first message still has to go on.
    limits.turn_refused(twice, before, T0);
    asked(&limits, twice, "3", T0).unwrap().unwrap();
    limits.observed(
        twice,
        &sign_in("a"),
        &page(twice, vec![ended()]),
        None,
        T0 + MINUTE,
    );
    assert!(asked(&limits, twice, "4", T0 + MINUTE).is_err());

    assert!(limits.cancel(cancelled));
    assert!(asked(&limits, cancelled, "5", T0).is_err());
    assert!(asked(&limits, unknown, "6", T0).is_err());
    // An own message is taken all the same.
    assert!(writes(&limits, cancelled, T0).is_some());

    // The daemon that a message goes through need not be the one that keeps the wait.
    asked(&other, elsewhere, "7", T0).unwrap().unwrap();
    assert!(asked(&other, elsewhere, "8", T0).is_err());
    assert_eq!(other.next_start(elsewhere, T0), None);

    // While the daemon itself gives one, there is no need for another.
    let session = SessionId::new();
    hit(&limits, session, Some(T0 + MINUTE), T0);
    let at = continues_at(&limits, session).max(T0 + HOUR / 2);
    assert_eq!(due(&limits, at), [session]);
    assert_eq!(limits.next_start(session, at), None);
    assert!(asked(&limits, session, "9", at).is_err());
}

#[test]
fn sessions_of_one_sign_in_that_are_told_to_go_on_do_not_start_together() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let sessions = [0; 8].map(|_| SessionId::new());
    let reset = T0 + HOUR;
    for session in sessions {
        hit(&limits, session, Some(reset), T0);
    }
    let other = SessionId::new();
    let observations = page(other, vec![limit(Some(reset))]);
    limits.observed(other, &sign_in("b"), &observations, None, T0);
    // One goes on by itself meanwhile, and the others keep apart from it too.
    let first = sessions
        .into_iter()
        .min_by_key(|session| continues_at(&limits, *session))
        .unwrap();
    let now = continues_at(&limits, first);
    assert!(due(&limits, now).contains(&first));
    let told = || {
        (sessions.iter())
            .filter_map(|session| limits.next_start(*session, now))
            .collect::<Vec<_>>()
    };
    let starts = told();
    let expected = (1..8).map(|place| now + place * GAP).collect::<Vec<_>>();
    assert_eq!(starts, expected);
    // Whoever asks again does not push the others back.
    assert_eq!(told(), expected);
    // None goes on by itself between them.
    let last = now + 7 * GAP;
    assert!((now..last + GAP).step_by(1000).all(|now| {
        let due = due(&limits, now);
        due.iter().all(|session| *session == other)
    }));
    assert_eq!(due(&limits, last + GAP).len(), 1);

    // After a clock was set back nobody waits for the times before.
    let session = SessionId::new();
    hit(&limits, session, Some(T0), T0 - 9 * HOUR);
    assert_eq!(
        limits.next_start(session, T0 - 9 * HOUR),
        Some(T0 - 9 * HOUR)
    );
}

/// Remembers what it was asked, and answers from a list.
struct Fake {
    given: Mutex<Vec<(SessionId, PathBuf)>>,
    answers: Mutex<Vec<Continued>>,
}

impl SessionContinuer for Fake {
    fn go_on(
        &self,
        session: SessionId,
        directory: PathBuf,
        _text: &'static str,
        submission_id: String,
    ) -> Pin<Box<dyn Future<Output = Continued> + Send>> {
        assert!(is_go_on(&submission_id));
        self.given.lock().unwrap().push((session, directory));
        let answer = self.answers.lock().unwrap().remove(0);
        Box::pin(std::future::ready(answer))
    }

    fn supply(
        &self,
        _session: SessionId,
        _directory: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Continued> + Send>> {
        unreachable!("only messages to go on are given here")
    }
}

#[tokio::test]
async fn a_message_that_did_not_arrive_is_given_again_and_one_that_may_have_is_not() {
    let limits = Arc::new(UsageLimits::default());
    limits.configure(None, true, true);
    let fake = Arc::new(Fake {
        given: Mutex::default(),
        answers: Mutex::new(vec![
            Continued::Failed("no answer".into()),
            Continued::Uncertain("lost".into()),
        ]),
    });
    let continuer = Arc::clone(&fake) as Arc<dyn SessionContinuer>;
    let session = SessionId::new();
    hit(&limits, session, Some(T0 + MINUTE), T0);
    let directory = |_, _| std::future::ready(Ok(PathBuf::from("/work")));
    let mut now = T0;
    for _ in 0..24 * 60 {
        now += MINUTE;
        for task in go_on(&limits, &continuer, directory, now).await {
            task.await.unwrap();
        }
    }
    assert_eq!(
        *fake.given.lock().unwrap(),
        [(session, "/work".into()), (session, "/work".into())]
    );
    assert_eq!(limits.pending(), 0);

    // A session that was deleted meanwhile is forgotten.
    let deleted = SessionId::new();
    hit(&limits, deleted, Some(T0 + MINUTE), T0);
    let missing = |_, _| std::future::ready(Err(Missing::Over));
    assert!(
        go_on(&limits, &continuer, missing, T0 + HOUR)
            .await
            .is_empty()
    );
    assert_eq!(limits.waiting(deleted), None);
}

#[test]
fn whoever_acts_while_the_message_is_under_way_wins() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    let at = T0 + 2 * MINUTE + SPREAD;
    let claimed = || {
        hit(&limits, session, Some(T0 + MINUTE), T0);
        let claim = limits.due(at).remove(0).claim;
        assert!(limits.waiting(session).is_some() && limits.holds_input(session));
        claim
    };

    // Cancelled: the message is refused, and no failure plans another one.
    let claim = claimed();
    assert!(limits.cancel(session));
    assert!(limits.turn_begins(session, &claim, at).is_err());
    limits.continued(session, &claim, &Continued::Failed("refused".into()), at);
    assert_eq!((limits.waiting(session), limits.pending()), (None, 0));

    // The user writes: their message goes on, and the other one does not follow it.
    limits.forget(session);
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    hit(&limits, session, Some(T0 + MINUTE), T0);
    let claim = limits.due(at).remove(0).claim;
    writes(&limits, session, at).unwrap();
    assert!(limits.turn_begins(session, &claim, at).is_err());
    // Also when the wait is gone altogether.
    limits.forget(session);
    assert!(limits.turn_begins(session, &claim, at).is_err());
}

#[test]
fn after_a_cancellation_queued_input_stays_until_the_reset_or_the_next_message() {
    let root = tempfile::tempdir().unwrap();
    let limits = waiting_limits(root.path());
    let (rests, writes_again) = (SessionId::new(), SessionId::new());
    let reset = T0 + HOUR;
    for session in [rests, writes_again] {
        hit(&limits, session, Some(reset), T0);
        assert!(limits.cancel(session));
        assert_eq!(limits.waiting(session), None);
        assert!(limits.holds_input(session));
    }
    writes(&limits, writes_again, T0 + MINUTE);
    assert!(!limits.holds_input(writes_again));
    // The next daemon knows it too.
    drop(limits);
    let next = waiting_limits(root.path());
    next.adopt(T0 + MINUTE);
    assert_eq!(due(&next, reset - 1), []);
    assert!(next.holds_input(rests));
    assert_eq!(next.pending(), 0);
    assert_eq!(due(&next, reset), []);
    assert!(!next.holds_input(rests));
}

#[test]
fn a_wait_of_another_daemon_can_be_cancelled_and_written_over() {
    let root = tempfile::tempdir().unwrap();
    let owner = waiting_limits(root.path());
    let other = waiting_limits(root.path());
    let (cancelled, written) = (SessionId::new(), SessionId::new());
    for session in [cancelled, written] {
        hit(&owner, session, Some(T0 + HOUR), T0);
    }
    other.adopt(T0);
    assert!(other.holds_input(cancelled));
    assert!(other.cancel(cancelled));
    assert!(!other.cancel(cancelled));
    assert_eq!(other.waiting(cancelled), None);
    assert!(other.holds_input(cancelled));
    assert_eq!(due(&owner, T0 + 9 * HOUR), [written]);
    assert_eq!(owner.waiting(cancelled), None);

    // A message there ends the wait there at once. One that is refused does not.
    let before = writes(&other, written, T0 + MINUTE).unwrap();
    assert_eq!(other.waiting(written), None);
    assert!(!other.cancel(written));
    other.turn_refused(written, before, T0 + 3 * MINUTE);
    assert!(other.waiting(written).is_some());
    writes(&other, written, T0 + MINUTE);
    other.adopt(T0 + 2 * MINUTE);
    assert_eq!(other.waiting(written), None);

    // One that was cancelled although its daemon had just ended does not go on either.
    let third = SessionId::new();
    hit(&owner, third, Some(T0 + HOUR), T0);
    other.adopt(T0);
    drop(owner);
    assert!(other.cancel(third));
    let next = waiting_limits(root.path());
    next.adopt(T0);
    assert_eq!(next.waiting(third), None);
}

#[test]
fn a_limit_that_stays_reached_is_tried_again_every_hour() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    let mut now = T0;
    hit(&limits, session, None, now);
    // Longer than a week, as some limits are.
    while now < T0 + 8 * 24 * HOUR {
        let at = continues_at(&limits, session);
        assert!(at > now && at <= now + HOUR + SPREAD, "{}", at - now);
        assert!(!limits.waiting(session).unwrap().gave_up);
        goes_on(&limits, session, at);
        now = at + SECOND;
        hit(&limits, session, None, now);
    }
    assert!(limits.cancel(session));
    assert_eq!(due(&limits, now + 48 * HOUR), []);
}

#[test]
fn an_embedded_host_leaves_waits_of_others_alone_and_ends_its_own() {
    let root = tempfile::tempdir().unwrap();
    let ended = waiting_limits(root.path());
    let session = SessionId::new();
    hit(&ended, session, Some(T0 + 2 * HOUR), T0);
    drop(ended);
    let embedded = UsageLimits::default();
    embedded.configure(Some(root.path().to_owned()), false, false);
    embedded.adopt(T0);
    assert!(embedded.waiting(session).is_some());
    let own = SessionId::new();
    hit(&embedded, own, Some(T0 + HOUR), T0);
    assert!(embedded.holds_input(own));
    assert_eq!(due(&embedded, T0 + HOUR), []);
    assert_eq!(embedded.waiting(own), None);
    assert!(!embedded.holds_input(own));

    let next = waiting_limits(root.path());
    next.adopt(T0 + HOUR);
    assert!(continues_at(&next, session) >= T0 + 2 * HOUR);
}

#[tokio::test]
async fn a_session_that_went_on_in_another_daemon_waits_no_longer() {
    // Its agent got one message.
    let (_root, sessions, owner, ..) =
        Box::pin(crate::harness::canonical_tests::submission_fixture(
            crate::harness::canonical_tests::accepted,
        ))
        .await;
    let session = owner.session_id;
    let now = sessions.external_harness_position(session).await.unwrap();
    let observations = page(session, vec![limit(Some(T0 + HOUR)), ended()]);
    for (position, waits) in [(Some(0), false), (Some(now), true), (None, true)] {
        let limits = UsageLimits::default();
        limits.configure(None, true, true);
        limits.observed(session, &sign_in("a"), &observations, position, T0);
        compare_history(&limits, &sessions).await;
        assert_eq!(limits.waiting(session).is_some(), waits, "{position:?}");
        if waits {
            // One that was not known is taken from when it was first seen.
            assert_eq!(limits.position(session), Some(now));
        }
    }
    // Only a message of somebody else counts.
    assert_eq!(
        sessions
            .external_harness_submissions_after(session, 0)
            .await
            .unwrap(),
        ["submit"]
    );
    assert!(is_go_on(&format!("{GO_ON_ID}1")) && !is_go_on("submit"));
    // Neither does the daemon ask the agent again after somebody else let it go on.
    assert!(!is_go_on(&format!("{ASKED_ID}1")));
    let deleted = SessionId::new();
    assert!(moved_on(&sessions, deleted, 0).await.is_err());
}

#[tokio::test]
async fn a_wait_outlasts_a_message_that_the_agent_refused() {
    use crate::harness::canonical_tests::{receipt, submission_fixture};
    use bcode_harness_models::{
        HarnessDeliveryState as State, HarnessFailure as Failure,
        HarnessServiceResponseKind as Kind,
    };
    let failure = |response| Kind::Failure { response };
    for (outcome, waits) in [
        (Err(Failure::Unavailable), true),
        (Ok(State::Rejected), true),
        (Err(Failure::Uncertain), false),
        (Ok(State::NativeAccepted), false),
    ] {
        let (_root, sessions, owner, ..) = Box::pin(submission_fixture(|owner| {
            outcome.map_or_else(failure, |state| receipt(owner, state))
        }))
        .await;
        let session = owner.session_id;
        let limits = UsageLimits::default();
        limits.configure(None, true, true);
        let observations = page(session, vec![limit(Some(T0 + HOUR)), ended()]);
        limits.observed(session, &sign_in("a"), &observations, Some(0), T0);
        let at = continues_at(&limits, session);
        let before = writes(&limits, session, T0 + MINUTE).unwrap();
        // While it was under way nothing was compared, and now it is known what became of it.
        limits.turn_refused(session, before, T0 + MINUTE);
        compare_history(&limits, &sessions).await;
        assert_eq!(limits.waiting(session).is_some(), waits, "{outcome:?}");
        if waits {
            assert_eq!(continues_at(&limits, session), at);
            assert_eq!(due(&limits, at), [session]);
        }
    }
}

#[test]
fn after_two_messages_that_met_and_were_refused_it_waits_again() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    hit(&limits, session, Some(T0 + MINUTE), T0);
    let at = continues_at(&limits, session);
    let claim = limits.due(at).remove(0).claim;
    let before = writes(&limits, session, at).unwrap();
    assert!(limits.turn_begins(session, &claim, at).is_err());
    limits.continued(session, &claim, &Continued::Failed("refused".into()), at);
    limits.turn_refused(session, before, at);
    let again = continues_at(&limits, session);
    assert!(again > at);
    // The first message to go on counts no more, however late it is.
    assert!(limits.turn_begins(session, &claim, at).is_err());
    goes_on(&limits, session, again);

    // One that is refused itself is tried again as before.
    hit(&limits, session, Some(again + HOUR), again);
    let at = continues_at(&limits, session);
    let claim = limits.due(at).remove(0).claim;
    let before = limits.turn_begins(session, &claim, at).unwrap().unwrap();
    limits.turn_refused(session, before, at);
    limits.continued(session, &claim, &Continued::Failed("refused".into()), at);
    assert!(continues_at(&limits, session) > at);
}

#[test]
fn what_was_found_out_about_one_wait_does_not_end_the_next() {
    let limits = UsageLimits::default();
    limits.configure(None, true, true);
    let session = SessionId::new();
    let observations = page(session, vec![limit(Some(T0 + HOUR)), ended()]);
    let reach = |position, now| {
        limits.observed(session, &sign_in("a"), &observations, position, now);
        limits.unproven().remove(0).1
    };
    let first = reach(None, T0);
    writes(&limits, session, T0 + MINUTE);
    let second = reach(None, T0 + 2 * MINUTE);
    limits.proven_from(session, first, 5);
    assert_eq!(limits.position(session), None);
    limits.forget_seen(session, first);
    assert!(limits.waiting(session).is_some());
    // Also when a message was refused meanwhile.
    let before = writes(&limits, session, T0 + 3 * MINUTE).unwrap();
    limits.turn_refused(session, before, T0 + 3 * MINUTE);
    limits.forget_seen(session, second);
    limits.forget_claimed(session, "usage-limit-go-on:1");
    assert!(limits.waiting(session).is_some());
    let now = limits.unproven().remove(0).1;
    limits.forget_seen(session, now);
    assert_eq!(limits.waiting(session), None);
}

#[test]
fn a_session_that_does_not_go_on_by_itself_stays_known_until_its_agent_gets_a_message() {
    let root = tempfile::tempdir().unwrap();
    let limits = UsageLimits::default();
    limits.configure(Some(root.path().into()), false, true);
    let stopped = |limits: &UsageLimits| -> Vec<SessionId> {
        let stopped = limits.all_stopped();
        stopped.iter().map(|wait| wait.session_id).collect()
    };
    let (stays, cancelled, went_on) = (SessionId::new(), SessionId::new(), SessionId::new());
    let reset = T0 + HOUR;
    for session in [stays, cancelled, went_on] {
        hit(&limits, session, Some(reset), T0);
    }
    assert!(limits.cancel(cancelled));
    writes(&limits, went_on, T0 + MINUTE);
    limits.observed(
        went_on,
        &sign_in("a"),
        &page(went_on, vec![ended()]),
        None,
        T0 + 2 * MINUTE,
    );
    assert_eq!(stopped(&limits), [], "it waits");
    assert_eq!(due(&limits, reset), []);
    assert_eq!(stopped(&limits), [stays]);
    // It neither waits nor holds anything back.
    assert_eq!(limits.waiting(stays), None);
    assert!(!limits.holds_input(stays));
    assert_eq!(limits.pending(), 0);

    // The next daemon knows it too, also one that lets sessions go on by themselves.
    drop(limits);
    let next = waiting_limits(root.path());
    next.adopt(reset + 100 * HOUR);
    assert_eq!(due(&next, reset + 100 * HOUR), []);
    assert_eq!(stopped(&next), [stays]);
    // A message that it did not get changes nothing.
    let before = writes(&next, stays, reset + 100 * HOUR).unwrap();
    assert_eq!(stopped(&next), []);
    next.turn_refused(stays, before, reset + 100 * HOUR);
    assert_eq!(stopped(&next), [stays]);
    writes(&next, stays, reset + 100 * HOUR);
    next.observed(
        stays,
        &sign_in("a"),
        &page(stays, vec![ended()]),
        None,
        reset + 101 * HOUR,
    );
    assert_eq!(stopped(&next), []);
}

#[test]
fn what_did_not_go_on_is_forgotten_after_some_days_or_a_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let limits = UsageLimits::default();
    limits.configure(Some(root.path().into()), false, true);
    let (forgotten, cancelled, elsewhere) = (SessionId::new(), SessionId::new(), SessionId::new());
    let reset = T0 + HOUR;
    for session in [forgotten, cancelled, elsewhere] {
        hit(&limits, session, Some(reset), T0);
    }
    assert_eq!(due(&limits, reset), []);
    let files = || {
        std::fs::read_dir(root.path().join(DIRECTORY))
            .unwrap()
            .count()
    };
    assert_eq!((limits.all_stopped().len(), files()), (3, 3));

    // It did not wait, so that whoever cancels goes on to what the agent does.
    assert!(!limits.cancel(cancelled));
    assert_eq!((limits.all_stopped().len(), files()), (2, 2));
    assert!(asked(&limits, cancelled, "1", reset).is_err());
    let other = waiting_limits(root.path());
    other.adopt(reset);
    assert!(!other.cancel(elsewhere));
    assert_eq!(other.all_stopped().len(), 1);
    assert_eq!(due(&limits, reset + MINUTE), []);
    let stopped = limits.all_stopped();
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].session_id, forgotten);

    assert_eq!(due(&limits, reset + STOPPED_KEPT - 1), []);
    assert_eq!(limits.all_stopped().len(), 1);
    assert_eq!(due(&limits, reset + STOPPED_KEPT), []);
    assert_eq!((limits.all_stopped().len(), files()), (0, 0));
}

#[test]
fn what_another_daemon_did_meanwhile_counts_before_the_next_look_at_its_waits() {
    let root = tempfile::tempdir().unwrap();
    let owner = waiting_limits(root.path());
    let other = waiting_limits(root.path());
    let sessions = [0; 4].map(|_| SessionId::new());
    let [went_on, over, cancelled, marked] = sessions;
    for session in sessions {
        hit(&owner, session, Some(T0 + HOUR), T0);
    }
    other.adopt(T0);
    writes(&owner, went_on, T0);
    writes(&owner, over, T0);
    let ended = page(over, vec![ended()]);
    owner.observed(over, &sign_in("a"), &ended, None, T0);
    assert!(owner.cancel(cancelled));
    std::fs::write(
        root.path().join(DIRECTORY).join(format!("{marked}.cancel")),
        b"",
    )
    .unwrap();
    for (session, is_cancelled) in [
        (went_on, false),
        (over, false),
        (cancelled, true),
        (marked, true),
    ] {
        assert!(asked(&other, session, "1", T0).is_err());
        assert_eq!(other.next_start(session, T0), None);
        assert_eq!(other.was_cancelled(session), is_cancelled);
    }
}

#[test]
fn a_session_whose_daemon_ended_while_it_went_on_can_be_told_to() {
    let root = tempfile::tempdir().unwrap();
    let first = waiting_limits(root.path());
    let (claimed, tries) = (SessionId::new(), SessionId::new());
    hit(&first, claimed, Some(T0 + MINUTE), T0);
    let at = continues_at(&first, claimed);
    assert_eq!(due(&first, at), [claimed]);
    let observations = page(tries, vec![limit(Some(T0 + HOUR)), ended()]);
    first.observed(tries, &sign_in("a"), &observations, Some(3), T0);
    writes(&first, tries, at).unwrap();
    drop(first);

    let next = waiting_limits(root.path());
    next.adopt(at);
    let stopped = next.all_stopped();
    let stopped = stopped.iter().map(|wait| wait.session_id);
    assert_eq!(
        stopped.collect::<BTreeSet<_>>(),
        BTreeSet::from([claimed, tries])
    );
    // The message whose turn did not end is no sign that the session went on.
    assert_eq!(next.position(tries), None);
    // Neither goes on by itself.
    assert_eq!((next.pending(), due(&next, at + 9 * HOUR)), (0, vec![]));
    asked(&next, claimed, "1", at).unwrap().unwrap();
}
