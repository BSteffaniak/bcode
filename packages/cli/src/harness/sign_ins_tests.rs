use super::*;
use clap::Parser;

#[derive(Debug, Parser)]
struct Command {
    #[command(flatten)]
    options: SignInsOptions,
}

fn over(arguments: &[&str], before: HarnessSignInsConfig) -> HarnessSignInsConfig {
    let arguments = std::iter::once("sign-ins").chain(arguments.iter().copied());
    let command = Command::try_parse_from(arguments).expect("the arguments are known");
    assert!(command.options.changes());
    command.options.over(before)
}

#[test]
fn only_what_is_named_changes() {
    let before = HarnessSignInsConfig {
        first: Some("work".to_owned()),
        per_day_usd: Some(5),
        ..HarnessSignInsConfig::default()
    };
    let set = over(&["--at-limit", "wait"], before.clone());
    assert_eq!(set.at_limit, Some(HarnessAtLimit::Wait));
    assert_eq!(set.first.as_deref(), Some("work"));
    assert_eq!(set.per_day_usd, Some(5));

    assert_eq!(over(&["--use", "auto"], before.clone()).first, None);
    let set = over(&["--reset", "--order", "work,own"], before);
    assert_eq!(set.per_day_usd, None);
    assert_eq!(set.order, Some(vec!["work".to_owned(), "own".to_owned()]));
}

#[test]
fn turning_one_off_ends_its_choice_and_keeps_others_off() {
    let before = HarnessSignInsConfig {
        first: Some("work".to_owned()),
        off: Some(["old".to_owned()].into()),
        ..HarnessSignInsConfig::default()
    };
    let set = over(&["--off", "work"], before.clone());
    assert_eq!(set.off, Some(["old".to_owned(), "work".to_owned()].into()));
    assert_eq!(set.first, None);
    let set = over(&["--on", "old"], before);
    assert_eq!(set.off, None);
    assert_eq!(set.on, Some(["old".to_owned()].into()));
    assert_eq!(set.first.as_deref(), Some("work"));
    let set = over(&["--off", "old"], set);
    assert_eq!((set.off, set.on), (Some(["old".to_owned()].into()), None));
}

#[test]
fn what_costs_is_named_with_the_way_to_turn_it_off() {
    let shown = managed::ManagedSignIns {
        sign_ins: vec![
            managed::ManagedSignIn {
                name: "own".to_owned(),
                title: "Subscription".to_owned(),
                costs: false,
                is_off: false,
                blocked: Some("is at its usage limit".to_owned()),
                blocked_until_ms: None,
                day_cost_micros: 0,
                month_cost_micros: 0,
            },
            managed::ManagedSignIn {
                name: "work".to_owned(),
                title: "API credit".to_owned(),
                costs: true,
                is_off: false,
                blocked: None,
                blocked_until_ms: None,
                day_cost_micros: 1_230_000,
                month_cost_micros: 12_050_000,
            },
        ],
        effective: serde_json::json!({}),
        settings: serde_json::json!({}),
        in_use: None,
        next: Some(managed::ManagedSignInUse {
            name: "work".to_owned(),
            title: "API credit".to_owned(),
            costs: true,
            reason: "Subscription is at its usage limit".to_owned(),
        }),
    };
    let text = words(&shown, None).expect("the settings are read");
    assert!(
        text.contains("own  Subscription: is at its usage limit"),
        "{text}"
    );
    assert!(
        text.contains("about $1.23 today and $12.05 this month"),
        "{text}"
    );
    assert!(
        text.contains("New sessions: work (API credit), because Subscription"),
        "{text}"
    );
    assert!(text.contains(TURN_OFF), "{text}");
}
