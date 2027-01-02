//! Which sign-in is chosen, with a simulated clock: every time is passed in.

use super::*;
use bcode_harness_models::{
    HarnessAuthBinding, HarnessAuthCustody, HarnessCompleteness, HarnessObservation,
};

/// 2026-01-31 12:00 UTC, in milliseconds.
const T0: u64 = 1_769_860_800_000;
const WORK: &str = "work";
const API: &str = "api";

fn sign_in(name: &str, costs: bool) -> HarnessSignIn {
    HarnessSignIn {
        name: name.into(),
        title: if costs { "API credit" } else { "Subscription" }.into(),
        costs,
    }
}

/// The agent's own subscription, a key, and a subscription that was added after it.
fn catalog() -> Catalog {
    let kept = |name: &str| {
        let kept = HarnessKeptCredential {
            method: "m".into(),
            credential_namespace: format!("vault:{name}"),
        };
        (name.to_owned(), kept)
    };
    Catalog {
        instance: HarnessInstance {
            instance_id: "fake".into(),
            plugin_id: "fake".into(),
            executable: "/fake".into(),
            config_namespace: "/config".into(),
            auth: HarnessAuthBinding {
                provider_id: "fake".into(),
                profile: "native".into(),
                credential_namespace: "/config".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        },
        sign_ins: vec![
            sign_in(OWN_SIGN_IN, false),
            sign_in(API, true),
            sign_in(WORK, false),
        ],
        kept: [kept(API), kept(WORK)].into(),
        added: vec![API.into(), WORK.into()],
        config: HarnessSignInsConfig::default(),
    }
}

struct Computer {
    root: tempfile::TempDir,
    sign_ins: SignIns,
    catalog: Catalog,
    session: SessionId,
    generation: std::cell::Cell<u64>,
}

impl Computer {
    fn new(settings: HarnessSignInsConfig) -> Self {
        let root = tempfile::tempdir().unwrap();
        let sign_ins = SignIns::default();
        sign_ins.configure(Some(root.path()));
        let mut catalog = catalog();
        catalog.config = settings;
        Self {
            root,
            sign_ins,
            catalog,
            session: SessionId::new(),
            generation: 0.into(),
        }
    }

    /// The next native process begins. What it uses, and what the conversation tells of it.
    fn begins(&self, now: u64) -> (String, Option<String>) {
        self.generation.set(self.generation.get() + 1);
        let begins = self
            .sign_ins
            .begin(self.session, self.generation.get(), &self.catalog, now)
            .unwrap();
        (begins.name, begins.note)
    }

    fn sees(&self, kind: HarnessObservationKind, now: u64) -> Ended {
        let page = [HarnessObservation {
            observation_id: "o".into(),
            session_id: self.session.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind,
        }];
        self.sign_ins.observed(self.session, &page, now)
    }

    fn limit(&self, resets_at_ms: u64, now: u64) -> Ended {
        let limit = HarnessUsageLimit {
            resets_at_ms: Some(resets_at_ms),
            window: Some("five_hour".into()),
        };
        self.sees(limit.observation(), now)
    }

    fn wants(&self, now: u64) -> Wants {
        let generation = self.generation.get();
        (self.sign_ins).wants(self.session, generation, Some(&self.catalog), now)
    }

    fn set(&self, session: Option<SessionId>, settings: HarnessSignInsConfig, now: u64) {
        self.sign_ins
            .set(session, settings, &self.catalog, now)
            .unwrap();
    }
}

fn goes_on(ended: &Ended) -> bool {
    matches!(ended, Ended::Waits { goes_on: true, .. })
}

fn waits_until(ended: &Ended) -> Option<u64> {
    match ended {
        Ended::Waits {
            limit,
            goes_on: false,
            ..
        } => limit.resets_at_ms,
        _ => None,
    }
}

fn costs(micros: u64) -> HarnessObservationKind {
    serde_json::from_value(serde_json::json!({
        "kind": "usage", "input_tokens": 1, "output_tokens": 1,
        "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
        "total_cost_micros": micros, "duration_ms": null, "model": null
    }))
    .expect("usage")
}

const OTHER: Wants = Wants::Other { is_allowed: true };
const OTHER_ONLY: Wants = Wants::Other { is_allowed: false };

#[test]
fn it_goes_through_subscriptions_then_credit_and_back() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    assert_eq!(computer.begins(T0), (OWN_SIGN_IN.into(), None));
    assert_eq!(computer.wants(T0), Wants::Same);

    assert!(goes_on(&computer.limit(T0 + 2 * HOUR, T0)));
    assert_eq!(computer.wants(T0), OTHER);
    let (name, note) = computer.begins(T0);
    assert_eq!(name, WORK, "subscriptions come before what costs");
    assert!(!note.unwrap().contains("costs money"));

    assert!(goes_on(&computer.limit(T0 + HOUR, T0 + 1)));
    let (name, note) = computer.begins(T0 + 1);
    assert_eq!(name, API);
    let note = note.unwrap();
    assert!(
        note.contains("costs money") && note.contains("--at-limit wait"),
        "{note}"
    );

    // Back to each after its reset, the first one last.
    assert_eq!(computer.wants(T0 + HOUR), Wants::Same);
    assert_eq!(computer.wants(T0 + HOUR + MARGIN), OTHER);
    assert_eq!(computer.begins(T0 + HOUR + MARGIN).0, WORK);
    assert_eq!(computer.wants(T0 + 2 * HOUR + MARGIN), OTHER);
    assert_eq!(computer.begins(T0 + 2 * HOUR + MARGIN).0, OWN_SIGN_IN);
}

#[test]
fn turned_off_nothing_is_sent_with_another_one() {
    let wait = HarnessSignInsConfig {
        at_limit: Some(HarnessAtLimit::Wait),
        ..HarnessSignInsConfig::default()
    };
    let computer = Computer::new(wait.clone());
    computer.begins(T0);
    let ended = computer.limit(T0 + HOUR, T0);
    assert_eq!(waits_until(&ended), Some(T0 + HOUR));
    assert_eq!(computer.wants(T0), Wants::Same);
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);
    let free = |now| {
        computer
            .sign_ins
            .free_for(computer.session, &computer.catalog, now)
    };
    assert_eq!(free(T0 + 1), None);

    // Also for a session that already went on with another one.
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    assert_eq!(computer.begins(T0).0, WORK);
    computer.set(None, wait, T0);
    assert_eq!(computer.wants(T0), OTHER_ONLY);
    computer.set(
        None,
        HarnessSignInsConfig {
            at_limit: Some(HarnessAtLimit::Wait),
            sessions: Some(HarnessSwitchSessions::New),
            ..HarnessSignInsConfig::default()
        },
        T0,
    );
    assert_eq!(computer.wants(T0), OTHER_ONLY);
}

#[test]
fn damaged_settings_cost_nothing() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    let path = computer.root.path().join(DIRECTORY).join(ALL);
    std::fs::write(&path, b"{").unwrap();
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);
    assert_eq!(std::fs::read(path).unwrap(), b"{", "it is left as it is");
}

#[test]
fn with_damaged_settings_the_configuration_counts_and_credit_is_off() {
    let computer = Computer::new(HarnessSignInsConfig {
        first: Some(API_CREDIT.into()),
        ..off(&[OWN_SIGN_IN])
    });
    assert_eq!(computer.begins(T0).0, API);
    let path = computer.root.path().join(DIRECTORY).join(ALL);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{").unwrap();
    // It may say that credit is off, or that it cost enough.
    assert_eq!(computer.wants(T0), OTHER_ONLY);
    assert_eq!(computer.begins(T0).0, WORK);
}

#[test]
fn one_that_is_off_is_never_used_and_one_has_to_stay_on() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.set(None, off(&[API]), T0);
    computer.begins(T0);
    computer.limit(T0 + 2 * HOUR, T0);
    assert_eq!(computer.begins(T0).0, WORK);
    let ended = computer.limit(T0 + 3 * HOUR, T0);
    assert_eq!(
        waits_until(&ended),
        Some(T0 + 2 * HOUR),
        "it waits for the first reset"
    );
    let set = |settings| computer.sign_ins.set(None, settings, &computer.catalog, T0);
    assert!(matches!(
        set(off(&[OWN_SIGN_IN, API, WORK])),
        Err(NotSet::AllOff)
    ));
    let unknown = HarnessSignInsConfig {
        first: Some("nobody".into()),
        ..HarnessSignInsConfig::default()
    };
    assert!(matches!(set(unknown), Err(NotSet::Unknown(_))));
    assert!(matches!(set(off(&["wrok"])), Err(NotSet::Unknown(_))));
    let chosen = HarnessSignInsConfig {
        first: Some(API.into()),
        ..off(&[API])
    };
    assert!(matches!(set(chosen), Err(NotSet::Off(_))));
}

#[test]
fn who_wants_to_be_asked_hears_which_one_is_free_and_says_when_to_use_it() {
    let ask = |at_limit| HarnessSignInsConfig {
        at_limit: Some(at_limit),
        ..HarnessSignInsConfig::default()
    };
    let computer = Computer::new(ask(HarnessAtLimit::Ask));
    computer.begins(T0);
    let Ended::Waits {
        goes_on: false,
        could_use: Some(other),
        ..
    } = computer.limit(T0 + HOUR, T0)
    else {
        panic!("it waits and names another one");
    };
    assert!(other.contains(WORK), "{other}");
    let free = |now| (computer.sign_ins).free_for(computer.session, &computer.catalog, now);
    assert_eq!(free(T0), None);
    computer.set(Some(computer.session), ask(HarnessAtLimit::Next), T0);
    assert_eq!(free(T0).as_deref(), Some(WORK));
    assert_eq!(computer.begins(T0).0, WORK);
    // That was no choice for good.
    assert_eq!(computer.begins(T0 + 2 * HOUR).0, OWN_SIGN_IN);
}

#[test]
fn a_change_is_told_until_the_conversation_has_it() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    // The first process did not start.
    assert!(computer.begins(T0).1.is_some());
    assert!(computer.begins(T0).1.is_some());
    let note = HarnessObservationKind::Diagnostic {
        code: SIGN_IN_NOTE_CODE.into(),
        message: "This session goes on".into(),
    };
    computer.sees(note, T0);
    assert_eq!(computer.begins(T0), (WORK.into(), None));
}

#[test]
fn what_was_added_first_is_used_first() {
    let mut computer = Computer::new(HarnessSignInsConfig::default());
    computer.catalog.sign_ins.push(sign_in("a", false));
    computer.catalog.added = vec![API.into(), WORK.into(), "a".into()];
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    assert_eq!(computer.begins(T0).0, WORK, "not by the name");
}

fn off(names: &[&str]) -> HarnessSignInsConfig {
    HarnessSignInsConfig {
        off: Some(names.iter().map(|name| (*name).to_owned()).collect()),
        ..HarnessSignInsConfig::default()
    }
}

#[test]
fn one_that_was_chosen_by_name_is_not_used_after_it_was_turned_off() {
    let first = HarnessSignInsConfig {
        first: Some(API.into()),
        ..HarnessSignInsConfig::default()
    };
    // Chosen for this session, and turned off for everything.
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.set(Some(computer.session), first.clone(), T0);
    assert_eq!(computer.begins(T0).0, API);
    computer.set(None, off(&[API]), T0);
    assert_eq!(computer.wants(T0), OTHER_ONLY);
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);

    // Both on one level, where turning it off is not refused either.
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.set(None, first, T0);
    assert_eq!(computer.begins(T0).0, API);
    let both = HarnessSignInsConfig {
        first: Some(API.into()),
        ..off(&[API])
    };
    computer.set(None, both, T0);
    assert_eq!(computer.wants(T0), OTHER_ONLY);
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);
}

#[test]
fn one_that_was_taken_away_keeps_nobody_from_turning_others_off() {
    let mut computer = Computer::new(HarnessSignInsConfig::default());
    let order = HarnessSignInsConfig {
        order: Some(vec![WORK.into(), OWN_SIGN_IN.into(), API.into()]),
        ..HarnessSignInsConfig::default()
    };
    computer.set(None, order.clone(), T0);
    computer.catalog.sign_ins.pop();
    let wait = HarnessSignInsConfig {
        at_limit: Some(HarnessAtLimit::Wait),
        ..order
    };
    computer.set(None, wait, T0);
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);
}

#[test]
fn a_plugin_that_does_not_answer_lets_nothing_go_out_on_credit_that_is_off() {
    let computer = Computer::new(HarnessSignInsConfig {
        first: Some(API.into()),
        ..HarnessSignInsConfig::default()
    });
    assert_eq!(computer.begins(T0).0, API);
    let wants = || (computer.sign_ins).wants(computer.session, 1, None, T0);
    assert_eq!(wants(), Wants::Same);
    computer.set(None, off(&[API]), T0);
    assert_eq!(wants(), OTHER_ONLY);
}

#[test]
fn credit_that_ends_leads_to_the_wait_for_the_subscription_and_no_loop() {
    let mut computer = Computer::new(HarnessSignInsConfig::default());
    computer.catalog.sign_ins.pop();
    computer.begins(T0);
    let reset = T0 + 3 * DAY;
    computer.limit(reset, T0);
    assert_eq!(computer.begins(T0).0, API);
    let ended = computer.sees(HarnessSignInEnd::NoCredit.observation(), T0 + 1);
    let Ended::Waits {
        limit,
        title,
        goes_on,
        ..
    } = ended
    else {
        panic!("it waits")
    };
    assert_eq!((limit.resets_at_ms, goes_on), (Some(reset), false));
    assert_eq!(title.as_deref(), Some("Subscription"));
    let free = |now| {
        computer
            .sign_ins
            .free_for(computer.session, &computer.catalog, now)
    };
    assert_eq!(free(T0 + HOUR), None);
    // Somebody paid.
    computer.sign_ins.retry(&computer.catalog, API).unwrap();
    assert_eq!(free(T0 + HOUR).as_deref(), Some(API));
}

#[test]
fn the_one_that_ended_is_not_waited_for_when_there_is_no_other() {
    let computer = Computer::new(HarnessSignInsConfig {
        first: Some(API_CREDIT.into()),
        at_limit: Some(HarnessAtLimit::Wait),
        ..HarnessSignInsConfig::default()
    });
    let (name, note) = computer.begins(T0);
    assert_eq!(name, API);
    assert!(note.unwrap().contains("you chose it"));
    let ended = computer.sees(HarnessSignInEnd::Refused.observation(), T0);
    assert_eq!(ended, Ended::Otherwise);
}

#[test]
fn a_reset_that_did_not_help_does_not_make_sessions_go_round_and_round() {
    let mut computer = Computer::new(HarnessSignInsConfig::default());
    computer.catalog.sign_ins.truncate(2);
    computer
        .sign_ins
        .set(
            None,
            HarnessSignInsConfig {
                off: Some([API.to_owned()].into()),
                ..HarnessSignInsConfig::default()
            },
            &computer.catalog,
            T0,
        )
        .unwrap();
    computer.begins(T0);
    let mut now = T0;
    let mut waits = Vec::new();
    for _ in 0..5 {
        // The harness tells a reset that is over already.
        computer.limit(T0 - HOUR, now);
        let next = (0..=DAY / MINUTE)
            .map(|step| now + step * MINUTE)
            .find(|at| {
                computer
                    .sign_ins
                    .free_for(computer.session, &computer.catalog, *at)
                    .is_some()
            })
            .unwrap();
        waits.push((next - now) / MINUTE);
        now = next;
    }
    assert_eq!(waits, [5, 15, 30, 60, 60]);
}

#[test]
fn what_is_set_nearer_counts() {
    let computer = Computer::new(HarnessSignInsConfig {
        first: Some(WORK.into()),
        ..HarnessSignInsConfig::default()
    });
    assert_eq!(computer.begins(T0).0, WORK);
    let first = |name: &str| HarnessSignInsConfig {
        first: Some(name.into()),
        ..HarnessSignInsConfig::default()
    };
    computer.set(None, first(SUBSCRIPTION), T0);
    assert_eq!(computer.begins(T0).0, OWN_SIGN_IN);
    computer.set(Some(computer.session), first(API_CREDIT), T0);
    assert_eq!(computer.wants(T0), OTHER);
    assert_eq!(computer.begins(T0).0, API);
    let other = Computer {
        session: SessionId::new(),
        generation: 0.into(),
        ..computer
    };
    assert_eq!(other.begins(T0).0, OWN_SIGN_IN);
}

#[test]
fn a_running_session_can_stay_and_need_not_go_back() {
    let computer = Computer::new(HarnessSignInsConfig {
        sessions: Some(HarnessSwitchSessions::New),
        ..HarnessSignInsConfig::default()
    });
    computer.begins(T0);
    let ended = computer.limit(T0 + HOUR, T0);
    assert_eq!(waits_until(&ended), Some(T0 + HOUR));
    assert_eq!(computer.wants(T0), Wants::Same);
    let new = Computer {
        session: SessionId::new(),
        generation: 0.into(),
        ..computer
    };
    assert_eq!(new.begins(T0).0, WORK);

    let computer = Computer::new(HarnessSignInsConfig {
        back: Some(HarnessSwitchBack::Never),
        ..HarnessSignInsConfig::default()
    });
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    assert_eq!(computer.begins(T0).0, WORK);
    assert_eq!(computer.wants(T0 + DAY), Wants::Same);
    assert!(goes_on(&computer.limit(T0 + 2 * DAY, T0 + DAY)));
    assert_eq!(computer.begins(T0 + DAY).0, OWN_SIGN_IN);
}

#[test]
fn no_more_is_spent_than_the_user_allows() {
    let computer = Computer::new(HarnessSignInsConfig {
        per_day_usd: Some(1),
        per_month_usd: Some(2),
        ..HarnessSignInsConfig::default()
    });
    computer.begins(T0);
    computer.sees(costs(5 * MICROS), T0);
    computer.set(
        Some(computer.session),
        HarnessSignInsConfig {
            first: Some(API.into()),
            at_limit: Some(HarnessAtLimit::Wait),
            ..HarnessSignInsConfig::default()
        },
        T0,
    );
    assert_eq!(computer.begins(T0).0, API);
    assert_eq!(
        computer.wants(T0),
        Wants::Same,
        "a subscription costs nothing"
    );
    computer.sees(costs(MICROS / 2), T0);
    assert_eq!(computer.wants(T0), Wants::Same);
    computer.sees(costs(MICROS / 2 - 1), T0);
    assert_eq!(computer.wants(T0), Wants::Same, "it is just below");
    computer.sees(costs(1), T0);
    assert_eq!(computer.wants(T0), Wants::Nothing);
    // No process begins with it either, also not after a restart of the daemon.
    let begin = |sign_ins: &SignIns, now| {
        let generation = computer.generation.get() + 1;
        sign_ins.begin(computer.session, generation, &computer.catalog, now)
    };
    let another = SignIns::default();
    another.configure(Some(computer.root.path()));
    assert_eq!(begin(&another, T0), Err(NoSignIn));
    // The next day is also the next month.
    let february = T0 + DAY;
    assert_eq!(computer.wants(february), Wants::Same);
    computer.sees(costs(MICROS), february);
    assert_eq!(computer.wants(february), Wants::Nothing);
    assert_eq!(computer.wants(february + DAY), Wants::Same);
    computer.sees(costs(MICROS), february + DAY);
    // Another day does not help when the month is used up.
    assert_eq!(computer.wants(february + 2 * DAY), Wants::Nothing);
    assert_eq!(begin(&another, february + 2 * DAY), Err(NoSignIn));
    assert_eq!(computer.wants(february + 28 * DAY), Wants::Same);
    // With others allowed it goes on with one of them instead.
    let now = february + 2 * DAY;
    let with_other = HarnessSignInsConfig {
        first: Some(API.into()),
        ..HarnessSignInsConfig::default()
    };
    computer.set(Some(computer.session), with_other, now);
    assert_eq!(computer.wants(now), OTHER_ONLY);
    assert_eq!(begin(&another, now).unwrap().name, OWN_SIGN_IN);
}

#[test]
fn the_same_process_is_told_the_same_and_others_get_no_credential() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    let first = computer.begins(T0);
    let again = computer
        .sign_ins
        .begin(computer.session, 2, &computer.catalog, T0 + DAY)
        .unwrap();
    assert_eq!((again.name, again.note), first);
    let admits = |generation, name, place| {
        (computer.sign_ins).admits(computer.session, generation, name, place)
    };
    assert!(admits(2, WORK, "vault:work"));
    assert!(!admits(1, WORK, "vault:work"));
    assert!(!admits(2, API, "vault:api"));
    assert!(!admits(2, WORK, "vault:api"));
}

#[test]
fn another_daemon_knows_all_of_it() {
    let computer = Computer::new(HarnessSignInsConfig::default());
    computer.begins(T0);
    computer.limit(T0 + HOUR, T0);
    let other = SignIns::default();
    other.configure(Some(computer.root.path()));
    let begins = other
        .begin(computer.session, 7, &computer.catalog, T0)
        .unwrap();
    assert_eq!(begins.name, WORK);
    assert!(begins.note.is_some(), "it is another one than before");
}
