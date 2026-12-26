//! Waits for a usage limit with a simulated clock: every time is passed in.

use super::*;
use bcode_harness_models::{HarnessAuthCustody, HarnessCompleteness, HarnessTerminalDisposition};
use std::collections::BTreeSet;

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
    limits.observed(session, &sign_in("a"), &observations, now);
}

fn waiting_limits(root: &Path) -> UsageLimits {
    let limits = UsageLimits::default();
    limits.configure(Some(root.to_owned()), true);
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

    assert_eq!(limits.due(at - 1), []);
    assert_eq!(limits.due(at), [session]);
    assert_eq!(limits.due(at + HOUR), []);
    // Until the agent has the message the daemon must not stop, but nothing waits.
    assert_eq!(limits.pending(), 1);
    assert_eq!(limits.waiting(session), None);
    limits.continued(session, &Continued::Delivered, at);
    assert_eq!(limits.pending(), 0);

    limits.observed(
        session,
        &sign_in("a"),
        &page(session, vec![ended()]),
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
    limits.configure(None, true);
    let session = SessionId::new();
    let mut now = T0;
    let mut waits = Vec::new();
    for _ in 0..7 {
        hit(&limits, session, None, now);
        let at = continues_at(&limits, session);
        waits.push(at - now - spread(session));
        assert_eq!(limits.due(at), [session]);
        limits.continued(session, &Continued::Delivered, at);
        now = at + MINUTE;
    }
    assert_eq!(waits[..5], GROWING);
    assert_eq!(waits[5..], [HOUR, HOUR]);

    // The harness still names a reset that has passed: no better than an unknown one.
    hit(&limits, session, Some(now - HOUR), now);
    assert!(continues_at(&limits, session) >= now + HOUR);
    // A turn that ends otherwise ends the count.
    limits.turn_begins(session).unwrap();
    limits.observed(session, &sign_in("a"), &page(session, vec![ended()]), now);
    hit(&limits, session, None, now);
    assert_eq!(
        continues_at(&limits, session),
        now + GROWING[0] + spread(session)
    );
}

#[test]
fn many_sessions_of_one_sign_in_do_not_start_together() {
    let limits = UsageLimits::default();
    limits.configure(None, true);
    let reset = T0 + HOUR;
    let sessions = (0..20).map(|_| SessionId::new()).collect::<BTreeSet<_>>();
    for session in &sessions {
        hit(&limits, *session, Some(reset), T0);
    }
    let other = SessionId::new();
    let observations = page(other, vec![limit(Some(reset))]);
    limits.observed(other, &sign_in("b"), &observations, T0);

    let mut starts = Vec::new();
    for second in 0..HOUR / SECOND {
        let now = reset + second * SECOND;
        starts.extend(limits.due(now).into_iter().map(|session| (now, session)));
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
    first.turn_begins(tries).unwrap();
    let at = continues_at(&first, waits);

    // While the first daemon lives, a second one leaves its waits alone.
    let second = waiting_limits(root.path());
    second.adopt(T0 + MINUTE);
    assert_eq!(second.all_waiting(), []);
    assert_eq!(second.due(T0 + 9 * HOUR), []);

    drop(first);
    second.adopt(T0 + 9 * HOUR);
    assert_eq!(continues_at(&second, waits), at);
    // The turn that ran when the daemon ended is not begun again.
    assert_eq!(second.waiting(tries), None);
    assert_eq!(second.due(T0 + 9 * HOUR), [waits]);

    // The daemon ends before it is known whether the message arrived: it is not given again.
    drop(second);
    let third = waiting_limits(root.path());
    third.adopt(T0 + 10 * HOUR);
    assert_eq!(third.pending(), 0);
}

#[test]
fn the_user_goes_on_earlier_or_cancels() {
    let limits = UsageLimits::default();
    limits.configure(None, true);
    let session = SessionId::new();
    let reset = T0 + 3 * HOUR;
    hit(&limits, session, Some(reset), T0);
    assert!(limits.go_on_now(session, T0 + MINUTE));
    assert_eq!(limits.due(T0 + MINUTE), [session]);
    assert!(!limits.go_on_now(session, T0 + MINUTE));
    limits.continued(session, &Continued::Delivered, T0 + MINUTE);
    // Too early: it waits for the reset as before, not longer.
    hit(&limits, session, Some(reset), T0 + 2 * MINUTE);
    assert!(continues_at(&limits, session) < reset + MARGIN + SPREAD);

    // An own message goes on too. One that is refused changes nothing.
    let before = limits.turn_begins(session).unwrap();
    assert_eq!(limits.waiting(session), None);
    limits.turn_refused(session, before);
    assert!(limits.waiting(session).is_some());

    assert!(limits.cancel(session));
    assert!(!limits.cancel(session));
    assert_eq!(limits.due(reset + HOUR), []);
    assert_eq!(limits.pending(), 0);
}

#[test]
fn with_the_setting_off_the_wait_is_only_shown() {
    let limits = UsageLimits::default();
    limits.configure(None, false);
    let session = SessionId::new();
    hit(&limits, session, Some(T0 + HOUR), T0);
    let wait = limits.waiting(session).unwrap();
    assert_eq!(
        (wait.resets_at_ms, wait.continues_at_ms),
        (Some(T0 + HOUR), None)
    );
    assert_eq!(limits.pending(), 0);
    assert!(!limits.go_on_now(session, T0));
    assert_eq!(limits.due(T0 + HOUR - 1), []);
    assert!(limits.waiting(session).is_some());
    assert_eq!(limits.due(T0 + HOUR), []);
    assert_eq!(limits.waiting(session), None);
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
    ) -> Pin<Box<dyn Future<Output = Continued> + Send>> {
        self.given.lock().unwrap().push((session, directory));
        let answer = self.answers.lock().unwrap().remove(0);
        Box::pin(std::future::ready(answer))
    }
}

#[tokio::test]
async fn a_message_that_did_not_arrive_is_given_again_and_one_that_may_have_is_not() {
    let limits = Arc::new(UsageLimits::default());
    limits.configure(None, true);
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
    let directory = |_| std::future::ready(Ok(PathBuf::from("/work")));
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
    let missing = |_| std::future::ready(Err(Missing::Deleted));
    assert!(
        go_on(&limits, &continuer, missing, T0 + HOUR)
            .await
            .is_empty()
    );
    assert_eq!(limits.waiting(deleted), None);
}
