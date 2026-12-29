//! Computers that the user already had: their first use, and what is said of them.
use super::*;
use crate::{
    cli::several_tests::does_with,
    find::tests::{Access, Fakes},
    fleet::Fleet,
    held::Limits,
    sign_ins::rules::{Way, settle},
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

#[tokio::test(flavor = "multi_thread")]
async fn the_user_says_which_computers_are_private() {
    let mut fleet = own(["desk"]);
    fleet.fake.access = Access::Shared;
    fleet.fake.against = Some(Ok(None));
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.named("one").await.expect("provider");
    let settings = Settings::of("providers.one.private = [\"desk\"]");
    let copies = |name: Option<&str>| {
        let limits = Limits::of(&settings, provider).expect("limits").on(name);
        let rule = settle(&BTreeMap::new(), "some-agent", true);
        rule.ways().contains(&Way::Copy) && rule.copies_to(limits.kind())
    };
    assert!(copies(Some("desk")));
    assert!(!copies(Some("other")) && !copies(None));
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
