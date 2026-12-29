use super::*;
use crate::{
    cli::several_tests::does_with,
    find::tests::{Access, Fakes, machine},
    fleet::Fleet,
    record::{self, Record},
};
use bcode_machine_models::CredentialsConcern;

const GENERAL: &str = r#"
    claude = "subscription"
    github = "machine"
    git_author = false
    [credentials.npm]
    from = { command = "echo npm-secret" }
    to = { file = "~/.npm-token" }
"#;

fn forbids() -> CredentialsConcern {
    CredentialsConcern {
        why: "Its terms forbid them.".to_owned(),
        link: Some("https://example.com/terms".to_owned()),
    }
}

fn claude_token() -> String {
    format!("sk-ant-oat01-{}", "a".repeat(95))
}

/// The user made both credentials for machines.
fn saved() {
    let _ = std::fs::remove_dir_all(crate::claude::directory());
    let write = |slot: Slot, text: &str| crate::claude::write_private(&slot.file(), text);
    write(Slot::Claude, &claude_token()).expect("saved");
    write(Slot::Github, r#"{"token":"gho_machines","login":null}"#).expect("saved");
}

fn place(fleet: &mut Fleet, against: Result<Option<CredentialsConcern>, &'static str>) -> Fakes {
    fleet.fake.against = Some(against);
    fleet.fakes()
}

struct Given {
    claude: Option<SignIn>,
    config: MachinesConfig,
    note: Option<String>,
}

async fn given(fakes: &Fakes, text: &str, choice: Option<ClaudeSignIn>) -> Given {
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let settings = Settings::of(text);
    let placed = settings.placed(
        text.contains("profiles.web").then_some("web"),
        "one",
        false,
        false,
    );
    let mut config = placed.expect("settings");
    let limits = Limits::of(&settings, provider).expect("limits");
    let ruled = crate::sign_ins::older::apply(&mut config, &Record::default(), &limits);
    let ruled = ruled.expect("rules");
    let settled = settle(&settings, provider, &limits, &mut config, choice, ruled).await;
    let (claude, note) = settled.expect("settled");
    Given {
        claude,
        config,
        note,
    }
}

#[tokio::test]
async fn nothing_goes_where_something_speaks_against_it() {
    saved();
    let subscription = Some(SignIn::Subscription(claude_token()));
    let open = place(&mut Fleet::new(["web"]), Ok(None));
    let usual = given(&open, GENERAL, None).await;
    assert_eq!((&usual.claude, &usual.note), (&subscription, &None));
    assert!(usual.config.credentials.contains_key("npm"));

    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    // Neither the general settings, nor a profile, nor a choice for one machine names the place.
    let profile = "[profiles.web]\nclaude = \"subscription\"\ngithub = \"host\"\n";
    for (text, choice) in [
        (GENERAL.to_owned(), None),
        (format!("{GENERAL}{profile}"), None),
        (GENERAL.to_owned(), Some(ClaudeSignIn::Subscription)),
        (String::new(), None),
    ] {
        let kept = given(&fakes, &text, choice).await;
        assert_eq!(kept.claude, Some(SignIn::None), "{text}");
        assert_eq!(kept.config.github, Some(GithubSignIn::None), "{text}");
        assert!(kept.config.credentials.is_empty(), "{text}");
        if text != GENERAL {
            continue;
        }
        let note = kept.note.expect("told");
        for part in [
            "Its terms forbid them. https://example.com/terms",
            "Claude",
            "GitHub",
            "npm",
        ] {
            assert!(note.contains(part), "{note}");
        }
        // What it says to add does it.
        let (_, more) = note.split_once("settings:\n").expect("settings");
        let more = more.replace("plugins.config.\"bcode.machines\".", "");
        let named = given(&fakes, &format!("{GENERAL}{more}"), None).await;
        assert_eq!((&named.claude, &named.note), (&subscription, &None));
        assert_eq!(named.config.github, Some(GithubSignIn::Machine));
        let npm = &named.config.credentials["npm"];
        assert_eq!(npm.from.command.as_deref(), Some("echo npm-secret"));
    }
}

#[tokio::test]
async fn what_the_user_chose_is_not_filled_from_elsewhere() {
    saved();
    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    let broker = "[broker]\nurl = \"https://broker.example\"\nowner_device = \"x\"\n\
                  claude = \"team\"\ngithub = \"team\"\n";
    for (choice, claude, brokered) in [
        ("none", SignIn::None, false),
        ("broker", SignIn::Broker, true),
    ] {
        let text = format!("claude = \"{choice}\"\ngithub = \"{choice}\"\n{broker}");
        let kept = given(&fakes, &text, None).await;
        assert_eq!((kept.claude, kept.note), (Some(claude), None), "{choice}");
        assert_eq!(github::brokered(&kept.config), brokered, "{choice}");
    }
    // One that stays here is not replaced by the broker's when it was chosen.
    let text = format!("claude = \"subscription\"\n{broker}");
    assert_eq!(given(&fakes, &text, None).await.claude, Some(SignIn::None));
    // Nobody chose any, and the broker comes next.
    let usual = given(&fakes, broker, None).await;
    assert_eq!(usual.claude, Some(SignIn::Broker));
    assert!(github::brokered(&usual.config));
}

#[tokio::test]
async fn another_level_sends_no_more_than_was_named_for_the_place() {
    saved();
    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    let text = |profile: &str| {
        format!("[providers.one]\ngithub = \"machine\"\n[profiles.web]\n{profile}\n")
    };
    let github = async |profile| given(&fakes, &text(profile), None).await.config.github;
    let machine = Some(GithubSignIn::Machine);
    assert_eq!(github("github = \"host\"").await, machine);
    assert_eq!(github("github = \"none\"").await, Some(GithubSignIn::None));
    assert_eq!(github("inherit = false").await, Some(GithubSignIn::None));
}

#[tokio::test]
async fn only_what_there_is_is_told() {
    let _ = std::fs::remove_dir_all(crate::claude::directory());
    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    let nothing = "github = \"machine\"\nclaude = \"subscription\"\n\
                   [credentials.gone]\nfrom = { file = \"/nowhere/at/all\" }\nto = { env = \"A\" }\n\
                   [credentials.off]\nenabled = false\nfrom = { command = \"x\" }\n";
    let kept = given(&fakes, nothing, None).await;
    assert_eq!(kept.note, None);
    let more =
        "github = \"none\"\n[credentials.npm]\nfrom = { command = \"x\" }\nto = { env = \"A\" }";
    let note = given(&fakes, more, None).await.note.expect("told");
    assert!(note.contains("does not get the credential npm. "), "{note}");
    assert!(
        !note.contains("Claude") && !note.contains("GitHub"),
        "{note}"
    );
}

/// What a machine has of all three.
fn on(fleet: &Fleet, name: &str) -> [bool; 3] {
    let has = |file: &str, secret: &str| {
        let text = std::fs::read_to_string(fleet.home(name).join(file));
        text.is_ok_and(|text| text.contains(secret))
    };
    [
        has(".claude/settings.json", &claude_token()),
        has(".config/bcode/machine/credentials/github", "gho_machines"),
        has(".npm-token", "npm-secret"),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_loses_them_unless_nobody_could_say() {
    saved();
    let mut fleet = Fleet::new(["web"]);
    let settings = Settings::of(GENERAL);
    let open = place(&mut fleet, Ok(None));
    let providers = open.providers();
    let provider = providers.named("one").await.expect("provider");
    record::save(provider, &machine("web", "web"), &Record::default()).expect("record");
    let sync = ["sync", "web", "--yes"];
    assert_eq!(does_with(&settings, &open, &sync).await, Ok(()));
    assert_eq!(on(&fleet, "web"), [true; 3]);

    // It keeps what it has, and a new one gets nothing.
    let unsure = place(&mut fleet, Err("not now"));
    for words in [sync, ["setup", "web", "--yes"]] {
        assert!(does_with(&settings, &unsure, &words).await.is_err());
    }
    assert_eq!(on(&fleet, "web"), [true; 3]);
    let kept = given(&unsure, GENERAL, None).await;
    assert_eq!(kept.claude, Some(SignIn::None));
    assert!(kept.note.expect("told").contains("could not say"));
    let named = "github = \"none\"\nclaude = \"none\"";
    assert_eq!(
        does_with(&Settings::of(named), &unsure, &sync).await,
        Ok(())
    );
    assert_eq!(does_with(&settings, &open, &sync).await, Ok(()));

    let forbidden = place(&mut fleet, Ok(Some(forbids())));
    assert_eq!(does_with(&settings, &forbidden, &sync).await, Ok(()));
    assert_eq!(on(&fleet, "web"), [false; 3]);
}

/// A machine called `new`, as it is after it was made from a disk with both sign-ins.
fn with_sign_ins(fleet: &Fleet) {
    let claude =
        serde_json::json!({"model": "opus", "env": {"CLAUDE_CODE_OAUTH_TOKEN": claude_token()}});
    for directory in [".claude", ".config/bcode/machine/credentials"] {
        std::fs::create_dir_all(fleet.home("new").join(directory)).expect("directory");
    }
    fleet.write("new", ".claude/settings.json", &claude.to_string());
    fleet.write(
        "new",
        ".config/bcode/machine/credentials/github",
        "gho_machines",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_from_a_snapshot_loses_what_came_with_it() {
    // This computer has none that could be held back, so only the snapshot brings some.
    let _ = std::fs::remove_dir_all(crate::claude::directory());
    let mut fleet = Fleet::new(["new"]);
    fleet.fake.machines.clear();
    fleet.fake = fleet.fake.offering(&bcode_machine_models::Ability::ALL);
    let create = ["create", "new", "--snapshot", "base", "--yes"];
    let bare = [&create[..], &["--no-setup"]].concat();
    let quiet = "git_author = false\ngithub = \"none\"\n";
    for (against, text, stays) in [
        (Ok(None), quiet.to_owned(), true),
        (Ok(Some(forbids())), quiet.to_owned(), false),
        (
            Ok(Some(forbids())),
            format!("{quiet}inherit = false\n"),
            false,
        ),
        (Err("not now"), quiet.to_owned(), false),
    ] {
        with_sign_ins(&fleet);
        let speaks = against != Ok(None);
        let fakes = place(&mut fleet, against);
        let settings = Settings::of(&text);
        // Without being set up it would keep them.
        let refused = does_with(&settings, &fakes, &bare).await;
        assert_eq!(refused.is_err(), speaks, "{refused:?}");
        let made = fakes.changes();
        assert_eq!(made.is_empty(), speaks, "{made:?}");
        assert!(on(&fleet, "new")[0]);

        assert_eq!(does_with(&settings, &fakes, &create).await, Ok(()));
        assert_eq!(on(&fleet, "new"), [stays, false, false], "{text}");
        let settings = std::fs::read_to_string(fleet.home("new").join(".claude/settings.json"));
        assert!(settings.expect("settings").contains("opus"));
        let id = machine("new", "new").id;
        record::forget("one", &id).expect("forgotten");
    }
}

#[tokio::test]
async fn a_profile_does_not_replace_what_was_named_for_the_place() {
    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    let source = async |text: &str| {
        let kept = given(&fakes, &format!("github = \"none\"\n{text}"), None).await;
        let npm = kept.config.credentials.get("npm").filter(|npm| npm.enabled);
        npm.map(|npm| npm.from.command.clone().expect("command"))
    };
    let general = "[credentials.npm]\nfrom = { command = \"general\" }\nto = { env = \"A\" }\n";
    let profile =
        "[profiles.web.credentials.npm]\nfrom = { command = \"profile\" }\nto = { env = \"A\" }\n";
    let named = "[providers.one]\ncredentials.npm.enabled = true\n";
    let own =
        "[providers.one.credentials.npm]\nfrom = { command = \"own\" }\nto = { env = \"A\" }\n";
    for (text, expected) in [
        (format!("{general}{profile}"), None),
        (format!("{general}{named}{profile}"), Some("general")),
        (format!("{general}{own}{profile}"), Some("own")),
        // It replaces nothing where nobody else says where it comes from.
        (format!("{named}{profile}"), Some("profile")),
        (
            format!("{general}{own}[profiles.web.credentials.npm]\nenabled = false\n"),
            None,
        ),
    ] {
        assert_eq!(source(&text).await.as_deref(), expected, "{text}");
    }
}

#[tokio::test]
async fn keys_in_the_settings_that_go_along_are_told() {
    let directory = tempfile::tempdir().expect("directory");
    let file = directory.path().join("bcode.toml");
    std::fs::write(&file, "[tool.one]\napi_key = \"hush\"\n").expect("file");
    let config = MachinesConfig {
        inherit: Some(false),
        github: Some(GithubSignIn::None),
        config: vec![file.clone()],
        ..MachinesConfig::default()
    };
    let keys = async || {
        let share = crate::share::Share::read(&config, &[], &[], Copies::default())
            .await
            .expect("share");
        share.written_keys().expect("keys")
    };
    assert_eq!(keys().await, ["tool.one.api_key"]);
    let told = async |against, keys: &[String]| {
        let fakes = place(&mut Fleet::new(["web"]), against);
        let providers = fakes.providers();
        told_of_keys(providers.named("one").await.expect("provider"), keys)
    };
    let text = told(Ok(Some(forbids())), &keys().await)
        .await
        .expect("told");
    assert!(
        text.contains("tool.one.api_key") && text.contains("Its terms forbid them."),
        "{text}"
    );
    assert!(!text.contains("hush"), "{text}");
    assert_eq!(told(Ok(None), &keys().await).await, None);
    std::fs::write(&file, "[tool.one]\napi_key_env = \"NAME\"\n").expect("file");
    assert_eq!(told(Ok(Some(forbids())), &keys().await).await, None);
}

#[tokio::test]
async fn one_that_is_there_already_goes_away_though_nobody_chose_anything() {
    let _ = std::fs::remove_dir_all(crate::claude::directory());
    let claude = async |against, text| {
        let fakes = place(&mut Fleet::new(["web"]), against);
        given(&fakes, text, None).await.claude
    };
    for text in ["", "[profiles.web]\ninherit = false\n"] {
        assert_eq!(
            claude(Ok(Some(forbids())), text).await,
            Some(SignIn::None),
            "{text}"
        );
        // Such a machine keeps what it has.
        assert_eq!(claude(Err("not now"), text).await, None, "{text}");
        assert_eq!(claude(Ok(None), text).await, None, "{text}");
    }
}

#[tokio::test]
async fn rules_send_the_older_two_only_when_the_place_names_them() {
    saved();
    let fakes = place(&mut Fleet::new(["web"]), Ok(Some(forbids())));
    let rules = "[sign_ins.claude]\nways = [\"token\"]\n[sign_ins.github]\nways = [\"token\"]\n";
    let kept = given(&fakes, rules, None).await;
    assert_eq!(kept.claude, Some(SignIn::None));
    assert_eq!(kept.config.github, Some(GithubSignIn::None));
    // What it says to add does it, over the rules.
    let note = kept.note.expect("told");
    let (_, more) = note.split_once("settings:\n").expect("settings");
    let more = more.replace("plugins.config.\"bcode.machines\".", "");
    let rule = "[providers.one.sign_ins]\nclaude.ways = [\"token\"]\ngithub.ways = [\"token\"]\n";
    for more in [&*more, rule] {
        let named = given(&fakes, &format!("{rules}{more}"), None).await;
        assert_eq!(named.claude, Some(SignIn::Subscription(claude_token())));
        assert_eq!(named.config.github, Some(GithubSignIn::Machine));
        assert_eq!(named.note, None, "{more}");
    }
    // Neither do rules of a profile name the place, nor does the place when it says none.
    let profile = "[profiles.web.sign_ins]\nclaude.ways = [\"token\"]\ngithub.ways = [\"token\"]\n";
    let refused = format!("{rule}[providers.one]\nclaude = \"none\"\ngithub = \"none\"\n");
    for text in [profile.to_owned(), format!("{refused}{profile}")] {
        let kept = given(&fakes, &text, None).await;
        assert_eq!(kept.claude, Some(SignIn::None), "{text}");
        assert_eq!(kept.config.github, Some(GithubSignIn::None), "{text}");
    }
}

#[tokio::test]
async fn the_next_way_of_a_rule_is_used_when_the_first_has_to_stay() {
    saved();
    let broker = "[broker]\nurl = \"https://broker.example\"\nowner_device = \"x\"\n\
                  claude = \"team\"\ngithub = \"team\"\n";
    for against in [Ok(Some(forbids())), Err("not now")] {
        let fakes = place(&mut Fleet::new(["web"]), against);
        let text = format!("sign_ins.\"*\".ways = [\"token\", \"relay\"]\n{broker}");
        let next = given(&fakes, &text, None).await;
        assert_eq!(next.claude, Some(SignIn::Broker));
        assert!(github::brokered(&next.config));
        let note = next.note.expect("told");
        assert!(note.contains("Claude") && note.contains("GitHub"), "{note}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_for_one_machine_is_nothing_and_a_name_that_nothing_has_is_refused() {
    saved();
    let mut fleet = Fleet::new(["web"]);
    let settings = Settings::of(GENERAL);
    let open = place(&mut fleet, Ok(None));
    assert_eq!(
        does_with(&settings, &open, &["setup", "web", "--yes"]).await,
        Ok(())
    );
    assert_eq!(on(&fleet, "web"), [true; 3]);
    for words in [
        &["setup", "web", "--yes", "--sign-in", "codx=none"][..],
        &["create", "new", "--yes", "--sign-in", "codx=copy"],
        &["task", "Do it.", "--sign-in", "codx=none"],
    ] {
        let error = does_with(&settings, &open, words).await;
        let error = error.expect_err("it has no meaning");
        assert!(
            error.contains("codx") && error.contains("github"),
            "{error}"
        );
    }
    assert_eq!(open.changes(), Vec::<String>::new());
    let nothing = ["setup", "web", "--yes", "--sign-in", "*=none"];
    assert_eq!(does_with(&settings, &open, &nothing).await, Ok(()));
    // The npm token is a credential of the settings and no sign-in.
    assert_eq!(on(&fleet, "web"), [false, false, true]);
    // It stays so, and a later choice for one of them goes over it.
    assert_eq!(
        does_with(&settings, &open, &["sync", "web", "--yes"]).await,
        Ok(())
    );
    assert_eq!(on(&fleet, "web"), [false, false, true]);
    let one = ["setup", "web", "--yes", "--sign-in", "github=token"];
    assert_eq!(does_with(&settings, &open, &one).await, Ok(()));
    assert_eq!(on(&fleet, "web"), [false, true, true]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_gets_a_renewed_credential_only_while_the_settings_give_it_one() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let mut fleet = Fleet::new(["desk"]);
    fleet.fake.access = Access::OwnShared;
    let fakes = place(&mut fleet, Ok(None));
    saved();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let desk = machine("desk", "desk");
    let private = "providers.one.private = [\"desk\"]\n";
    for (text, stays) in [
        (private.to_owned(), false),
        (String::new(), true),
        ("providers.one.private = [\"lap\"]".to_owned(), true),
        (
            "claude = \"subscription\"\ngithub = \"machine\"".to_owned(),
            true,
        ),
        (
            format!("claude = \"none\"\ngithub = \"none\"\n{private}"),
            true,
        ),
        (
            "providers.one = { claude = \"subscription\", github = \"machine\" }".to_owned(),
            false,
        ),
    ] {
        for slot in Slot::ALL {
            let result = stays_by(&Settings::of(&text), provider, &desk, slot).await;
            assert_eq!(result, Ok(stays), "{text} {slot:?}");
        }
    }
}
