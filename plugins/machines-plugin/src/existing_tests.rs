//! Computers that the user already had: their first use, and what is said of them.
use super::*;
use crate::{
    claude,
    cli::several_tests::does_with,
    find::tests::{Access, Fakes},
    fleet::Fleet,
    sign_ins::{
        consent,
        place::tests::{Agent, Both},
    },
};
use bcode_machine_models::Ability;
use std::{collections::BTreeMap, path::Path};

/// Computers in a list that is not Bcode's, on which no command gets a terminal.
fn listed_elsewhere<'n>(names: impl IntoIterator<Item = &'n str>) -> Fleet {
    let mut fleet = own(names);
    fleet.fake = fleet.fake.offering(&Ability::ALL);
    fleet.fake.told(Ability::Add).missing = Some("its list is that of bmux".to_owned());
    fleet.fake.told(Ability::Terminal).missing = Some("there is no terminal".to_owned());
    fleet
}

fn own<'n>(names: impl IntoIterator<Item = &'n str>) -> Fleet {
    let mut fleet = Fleet::new(names);
    fleet.fake.access = Access::Own;
    fleet
}

async fn refused(fakes: &Fakes, words: &[&str]) -> String {
    let error = does_with(&Settings::default(), fakes, words).await;
    let error = error.expect_err("refused");
    assert_eq!(fakes.changes(), Vec::<String>::new(), "{error}");
    error
}

/// Every file below a directory with its text, except for what the stand-in notes for the test.
fn files(home: &Path) -> BTreeMap<String, String> {
    fn add(home: &Path, directory: &Path, all: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(directory).expect("directory") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                add(home, &path, all);
            } else {
                let name = path.strip_prefix(home).expect("below").display();
                let text = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8_lossy(&text).into_owned();
                all.insert(name.to_string(), text);
            }
        }
    }
    let mut all = BTreeMap::new();
    add(home, home, &mut all);
    all.remove("asked");
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_of_another_list_is_not_taken_off_it() {
    let fakes = listed_elsewhere(["desk", "lap"]).fakes();
    let error = refused(&fakes, &["delete", "desk", "--yes"]).await;
    assert!(
        error.contains("desk stays") && error.contains("list is that of bmux"),
        "{error}"
    );
    // Whoever means all that can be deleted does not mean these.
    let _ = does_with(&Settings::default(), &fakes, &["delete", "*", "--yes"]).await;
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_that_nobody_gets_is_refused_before_anything_is_done() {
    let fleet = listed_elsewhere(["desk"]);
    let fakes = fleet.fakes();
    let before = files(&fleet.home("desk"));
    for words in [&["open", "desk"][..], &["shell", "desk"]] {
        let error = refused(&fakes, words).await;
        assert!(error.contains("there is no terminal"), "{error}");
    }
    assert_eq!(files(&fleet.home("desk")), before);
    let run = does_with(&Settings::default(), &fakes, &["run", "desk", "true"]).await;
    assert_eq!(run, Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_task_sets_a_computer_up() {
    let fleet = listed_elsewhere(["desk"]);
    let fakes = fleet.fakes();
    let settings = Settings::of("providers.one.git = { name = \"Ada\" }");
    let known = || record::is_known("one", "desk");
    assert!(!known());
    // Its Bcode answers with no session that a task could have.
    let task = ["task", "desk", "Do it."];
    let _ = does_with(&settings, &fakes, &task).await;
    assert!(known());
    let git = files(&fleet.home("desk")).remove(".config/bcode/machine/gitconfig");
    assert!(git.is_some_and(|git| git.contains("Ada")));
}

/// Set a computer up as the user would, with one agent that is signed in here.
async fn set_up(fleet: &Fleet, settings: &str) {
    let agent = Agent::default();
    let both = Both::new(&agent, fleet);
    let providers = both.providers();
    let cli = Cli::try_parse_from(["machine", "setup", "desk", "--yes"]).expect("command");
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let command = cli.command.expect("command");
    let done = run_with(&client, &providers, &Settings::of(settings), command).await;
    done.expect("set up");
}

fn claude_token() -> String {
    format!("sk-ant-oat01-{}", "a".repeat(95))
}

/// The sign-ins of the agent and of Claude Code on a computer.
fn sign_ins(home: &Path) -> (bool, Option<String>) {
    let settings = std::fs::read_to_string(home.join(".claude/settings.json"));
    let token = claude::token_in(&settings.unwrap_or_default()).expect("settings");
    (home.join(".agent/key").exists(), token)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_gets_sign_ins_once_the_user_calls_it_private() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    claude::write_private(&Slot::Claude.file(), &claude_token()).expect("saved");
    consent::allow(["agent-key".to_owned()]).expect("allowed");
    let desk = |id: &str| {
        let mut fleet = own([id]);
        fleet.fake.machines = vec![crate::find::tests::machine(id, "desk")];
        fleet.fake.access = Access::OwnShared;
        fleet.fake.against = Some(Ok(None));
        fleet
    };
    let agent = "providers.one.agent.harness = \"agent\"\n";
    let private = format!("{agent}providers.one.private = [\"desk\"]\n");

    let fleet = desk("mine");
    set_up(&fleet, agent).await;
    assert_eq!(sign_ins(&fleet.home("mine")), (false, None));
    set_up(&fleet, &private).await;
    let home = fleet.home("mine");
    assert_eq!(sign_ins(&home), (true, Some(claude_token())));
    // Nothing else of this computer goes there.
    let settings = home.join(".config/bcode/bcode.toml");
    assert!(!settings.exists() && !home.join(".gitconfig").exists());
    // What the user says of all machines holds for it as well.
    let none = "claude = \"none\"\nsign_ins.agent-key.ways = []\n";
    for less in [none, "inherit = false\n", "providers.one.inherit = false\n"] {
        set_up(&fleet, &private).await;
        set_up(&fleet, &format!("{less}{private}")).await;
        assert_eq!(sign_ins(&home), (false, None), "{less}");
    }
    set_up(&fleet, &private).await;
    set_up(&fleet, agent).await;
    assert_eq!(sign_ins(&home), (false, None));

    // Another computer that is called so later is not private by that.
    let friend = desk("friend");
    set_up(&friend, &private).await;
    assert_eq!(sign_ins(&friend.home("friend")), (false, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_with_another_address_is_not_private_by_itself() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    claude::write_private(&Slot::Claude.file(), &claude_token()).expect("saved");
    let desk = |address| {
        // Its identifier is made of its name alone.
        let mut fleet = own(["desk"]);
        fleet.fake.access = Access::OwnShared;
        fleet.fake.against = Some(Ok(None));
        fleet.fake.address = Some(address);
        fleet
    };
    let private = "providers.one.private = [\"desk\"]\n";
    for (address, token) in [
        ("me@10.0.0.1", Some(claude_token())),
        ("friend@10.0.0.2", None),
        ("me@10.0.0.1", Some(claude_token())),
    ] {
        let fleet = desk(address);
        set_up(&fleet, private).await;
        assert_eq!(sign_ins(&fleet.home("desk")).1, token, "{address}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_keeps_the_claude_sign_in_that_it_had() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    claude::write_private(&Slot::Claude.file(), &claude_token()).expect("saved");
    let mut fleet = own(["desk"]);
    fleet.fake.against = Some(Ok(None));
    let home = fleet.home("desk");
    std::fs::create_dir_all(home.join(".claude")).expect("directory");
    let its_own = r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"its own"}}"#;
    fleet.write("desk", ".claude/settings.json", its_own);
    for usual in [
        "providers.one.private = [\"desk\"]",
        "providers.one.inherit = true",
        "providers.one.claude = \"none\"",
    ] {
        set_up(&fleet, usual).await;
        assert_eq!(sign_ins(&home).1.as_deref(), Some("its own"), "{usual}");
    }
    set_up(&fleet, "providers.one.claude = \"subscription\"").await;
    assert_eq!(sign_ins(&home).1, Some(claude_token()));
    // Without that choice its own comes back from under it.
    set_up(&fleet, "providers.one.private = [\"desk\"]").await;
    assert_eq!(sign_ins(&home).1.as_deref(), Some("its own"));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_somebody_signed_in_with_at_a_computer_is_not_overridden() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    claude::write_private(&Slot::Claude.file(), &claude_token()).expect("saved");
    let private = "providers.one.private = [\"desk\"]";
    let login = r#"{"mcpOAuth":{"x":{"accessToken":"b"}},"claudeAiOauth":{"accessToken":"a","scopes":["x"]}}"#;
    let logged_out = r#"{"claudeAiOauth":{"accessToken":""},"mcpOAuth":{"x":{"accessToken":"b"}}}"#;
    let settings = ".claude/settings.json";
    for (file, text, is_own) in [
        (".claude/.credentials.json", login, true),
        (".claude/.credentials.json", logged_out, false),
        (".claude.json", r#"{"primaryApiKey": "sk"}"#, true),
        (".claude.json", r#"{"theme": "dark"}"#, false),
        (settings, r#"{"apiKeyHelper":"mine"}"#, true),
        (settings, r#"{"env":{"ANTHROPIC_API_KEY":"sk"}}"#, true),
        (settings, r#"{"env":{"EDITOR":"vi"}}"#, false),
        (
            ".profile",
            "export ANTHROPIC_API_KEY=sk PATH=\"$HOME/bin:$PATH\"\n",
            true,
        ),
    ] {
        let mut fleet = own(["desk"]);
        fleet.fake.against = Some(Ok(None));
        let home = fleet.home("desk");
        std::fs::create_dir_all(home.join(".claude")).expect("directory");
        fleet.write("desk", file, text);
        let _ = std::fs::remove_dir_all(record::directory());
        set_up(&fleet, private).await;
        let token = (!is_own).then(claude_token);
        assert_eq!(sign_ins(&home).1, token, "{file} {text}");
        if file != ".profile" && file != settings {
            assert_eq!(
                std::fs::read_to_string(home.join(file)).expect("kept"),
                text
            );
        }
        // Whoever chooses one for this computer wants it instead.
        set_up(&fleet, "providers.one.claude = \"subscription\"").await;
        assert_eq!(sign_ins(&home).1, Some(claude_token()), "{file} {text}");
        if is_own {
            // Without that choice it is used again.
            set_up(&fleet, private).await;
            assert_eq!(sign_ins(&home).1, None, "{file} {text}");
            let now = std::fs::read_to_string(home.join(file)).expect("kept");
            assert_eq!(now, text);
        }
        // One that somebody made there since takes the place of what came from here.
        fleet.write("desk", ".claude/.credentials.json", login);
        set_up(&fleet, private).await;
        assert_eq!(sign_ins(&home).1, None, "{file} {text}");
    }
}

#[test]
fn only_a_provider_has_names_of_private_computers() {
    for elsewhere in ["private = [\"desk\"]", "profiles.web.private = [\"desk\"]"] {
        let text: toml::Table = toml::from_str(elsewhere).expect("TOML");
        let error = Settings::parse(toml::Value::Table(text)).expect_err("refused");
        assert!(error.contains("providers.NAME"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_computer_that_two_providers_know_is_never_confused() {
    let fleet = own(["desk"]);
    let fakes = Fakes::new([("ssh", fleet.fake.clone()), ("bmux", fleet.fake.clone())]);
    let error = refused(&fakes, &["run", "desk", "echo >ran"]).await;
    assert!(
        error.contains("ssh/desk") && error.contains("bmux/desk"),
        "{error}"
    );
    assert!(!fleet.home("desk").join("ran").exists());
    let run = ["run", "bmux/desk", "echo >ran"];
    let run = does_with(&Settings::default(), &fakes, &run).await;
    assert_eq!(run, Ok(()));
    assert!(fleet.home("desk").join("ran").exists());
}
