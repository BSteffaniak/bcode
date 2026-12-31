//! With an agent whose sign-in has to be made on a machine, and directories as machines.
use super::*;
use crate::{
    cli::several_tests::exits_on,
    config::Settings,
    ending::tests::ANSWER,
    fleet::Fleet,
    record::Record,
    sign_ins::place::tests::{Agent, Both, NOT_TOLD},
};
use bcode_session_models::SessionId;

/// Signs in as a program does that shows something and reads nothing here.
const SIGNS_IN: &str = "echo 'Open https://example.com' && echo x >>~/.agent-signed-in";
const YES: Option<&str> = Some("\n");
const NO: Option<&str> = Some("n\n");
const CHECK: &str = "echo a@example.com; [ -e ~/.agent-signed-in ]";

/// A machine that was set up from here, whose Bcode starts sessions.
async fn web(both: &Both<'_>, fleet: &Fleet) {
    let session = format!(
        "#!/bin/sh\necho \"$*\" >>\"$HOME/asked\"\ncat >/dev/null\necho '{{\"session_id\":\"{}\"}}'\n",
        SessionId::new()
    );
    fleet.program("web", "bcode", &session);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let record = Record {
        noted_there: Some(true),
        ..Record::default()
    };
    record::save(
        provider,
        &crate::find::tests::machine("web", "web"),
        &record,
    )
    .expect("saved");
}

/// Give the agent a task, as at a terminal where the user types this.
async fn task(both: &Both<'_>, answer: Option<&'static str>) -> Result<(), String> {
    task_for(both, "agent", answer).await
}

async fn task_for(
    both: &Both<'_>,
    harness: &str,
    answer: Option<&'static str>,
) -> Result<(), String> {
    let mut providers = both.providers();
    providers.offers_there = answer.is_some();
    ANSWER.set(answer);
    let words = ["task", "web", "Do it", "--harness", harness];
    // Nothing of whoever runs the test goes into it.
    let settings = Settings::of("github = \"none\"\nclaude = \"none\"");
    let done = exits_on(&providers, &settings, &words).await;
    ANSWER.set(None);
    done.map(drop)
}

fn begun(fleet: &Fleet) -> usize {
    fleet.asked("web").matches("session start --stdin").count()
}

fn signed_in(fleet: &Fleet) -> usize {
    let file = fleet.home("web").join(".agent-signed-in");
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
}

fn has_said_no() -> bool {
    let web = crate::find::tests::machine("web", "web");
    !record::load("one", &web)
        .expect("record")
        .not_there
        .is_empty()
}

#[tokio::test]
async fn a_sign_in_is_made_there_before_the_task_and_only_once() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    // It is refused while an agent has the task already.
    let agent = Agent::made_there(
        "! grep -q 'session start --stdin' ~/asked && echo x >>~/.agent-signed-in",
        Some(CHECK),
    );
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    web(&both, &fleet).await;
    assert_eq!(task(&both, YES).await, Ok(()));
    assert_eq!((signed_in(&fleet), begun(&fleet)), (1, 1));
    // Nothing is noted of it, as it is not Bcode's to take back.
    let note = record::load("one", &crate::find::tests::machine("web", "web")).expect("record");
    assert!(!note.sign_ins.contains_key("agent-key"));
    assert!(!note.may_copy.contains("agent-key"));
    assert_eq!(task(&both, YES).await, Ok(()));
    assert_eq!((signed_in(&fleet), begun(&fleet)), (1, 2));
}

#[tokio::test]
async fn a_task_is_not_given_when_the_sign_in_fails() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let fleet = Fleet::new(["web"]);
    // The second one ends well, though nobody signed in.
    for command in ["exit 130", "true"] {
        let agent = Agent::made_there(command, Some(CHECK));
        let both = Both::new(&agent, &fleet);
        web(&both, &fleet).await;
        let error = task(&both, YES).await.expect_err("nobody");
        for part in [
            "web: nobody was signed in (Key of Agent)",
            "`bcode machine sign-in web agent-key`",
            "No agent has the task",
            "`bcode machine task web \"TASK\" --harness agent`",
        ] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(begun(&fleet), 0);
        assert!(!has_said_no(), "it is offered again");
    }
}

#[tokio::test]
async fn who_says_no_or_has_no_terminal_gets_the_task_begun_all_the_same() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let agent = Agent::made_there(SIGNS_IN, Some(CHECK));
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    web(&both, &fleet).await;
    assert_eq!(task(&both, None).await, Ok(()));
    assert!(!has_said_no());
    // Another agent has no use for it.
    assert_eq!(task_for(&both, "other", YES).await, Ok(()));
    assert_eq!(task(&both, NO).await, Ok(()));
    assert!(has_said_no());
    // They are not asked again until the machine is set up.
    assert_eq!(task(&both, YES).await, Ok(()));
    assert_eq!((signed_in(&fleet), begun(&fleet)), (0, 4));
}

#[tokio::test]
async fn who_ends_the_question_gives_no_task_and_is_asked_again() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let agent = Agent::made_there(SIGNS_IN, Some(CHECK));
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    web(&both, &fleet).await;
    let error = task(&both, Some("")).await.expect_err("cancelled");
    assert!(error.contains("No agent has the task"), "{error}");
    assert!(!has_said_no());
    assert_eq!((signed_in(&fleet), begun(&fleet)), (0, 0));
}

async fn signs_in(providers: &Providers<'_>) -> Result<(), String> {
    let options = SigningIn {
        name: "web".to_owned(),
        agent: "agent".to_owned(),
        share: false,
    };
    run(providers, &Settings::default(), options).await
}

#[tokio::test]
async fn only_the_user_signs_in() {
    let agent = Agent::made_there(SIGNS_IN, Some(CHECK));
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    let mut providers = both.providers();
    let error = signs_in(&providers).await.expect_err("an agent");
    assert!(error.contains("terminal of your own"), "{error}");
    assert_eq!(signed_in(&fleet), 0);
    providers.lets_sign_in = true;
    assert_eq!(signs_in(&providers).await, Ok(()));
    assert_eq!(signed_in(&fleet), 1);
    // Once is enough.
    assert_eq!(signs_in(&providers).await, Ok(()));
    assert_eq!(signed_in(&fleet), 1);
}

#[tokio::test]
async fn a_plugin_that_does_not_answer_is_no_sign_that_nobody_is_in() {
    let agent = Agent::made_there(SIGNS_IN, Some(NOT_TOLD));
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = crate::find::tests::machine("web", "web");
    let error = none_is_in(provider, &web).await.expect_err("not known");
    assert!(error.contains("no checks today"), "{error}");
}

#[tokio::test]
async fn without_an_answer_of_the_machine_only_the_command_is_told() {
    let directory = tempfile::tempdir().expect("directory");
    record::use_directory(directory.path().join("machines"));
    let fleet = Fleet::new(["web"]);
    // The plugin has no check, as an older one, or the program is missing.
    for check in [None, Some("some-agents-cli login --status")] {
        let agent = Agent::made_there(SIGNS_IN, check);
        let both = Both::new(&agent, &fleet);
        web(&both, &fleet).await;
        assert_eq!(task(&both, YES).await, Ok(()));
        assert_eq!(signed_in(&fleet), 0);
    }
    assert_eq!(begun(&fleet), 2);
}

#[tokio::test]
async fn publication_does_not_require_a_remote_login_check_for_a_local_account() {
    let agent = Agent::copy_only();
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = crate::find::tests::machine("web", "web");
    assert_eq!(ready_to_publish(provider, &web).await, Ok(()));
    let credentials = fleet.home("web").join(".config/bcode/machine/credentials");
    std::fs::create_dir_all(&credentials).expect("credentials");
    std::fs::write(credentials.join("github"), "test-only").expect("credential");
    assert!(ready_to_publish(provider, &web).await.is_err());
}

#[tokio::test]
async fn publication_requires_unambiguous_discovery_and_remote_sign_out() {
    let fleet = Fleet::new(["web"]);
    let web = crate::find::tests::machine("web", "web");
    for agent in [
        Agent::default(), // Includes a malformed discovery entry.
        Agent::made_there(SIGNS_IN, None),
        Agent::made_there(SIGNS_IN, Some(NOT_TOLD)),
        Agent::made_there(SIGNS_IN, Some("exit 3")),
        Agent::made_there(SIGNS_IN, Some("exit 127")),
        Agent::shared(SIGNS_IN, "exit 0", ".agent-signed-in"),
    ] {
        let both = Both::new(&agent, &fleet);
        let providers = both.providers();
        let provider = providers.wanted("one").await.expect("provider");
        assert!(ready_to_publish(provider, &web).await.is_err());
    }
}

#[tokio::test]
async fn a_machine_tells_whether_somebody_signed_in_there() {
    let agent = Agent::made_there(SIGNS_IN, Some(CHECK));
    let fleet = Fleet::new(["web"]);
    let both = Both::new(&agent, &fleet);
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = crate::find::tests::machine("web", "web");
    let (host, plugins) = providers.sign_ins();
    let all = found::ask(host, plugins).await;
    // Both the agent and the sign-in name it.
    let found = all.made_there("agent").expect("by the agent");
    assert_eq!(
        found.told.name,
        all.made_there("agent-key").expect("one").told.name
    );
    let error = all.made_there("other").expect_err("none");
    assert!(
        error.contains("other") && error.contains("agent-key"),
        "{error}"
    );

    assert_eq!(signed(provider, &web, found).await, Ok(Signed::Out));
    assert_eq!(none_is_in(provider, &web).await, Ok(()));
    assert_eq!(ready_to_publish(provider, &web).await, Ok(()));
    sign_in(provider, &web, found).await.expect("signed in");
    assert_eq!(signed(provider, &web, found).await, Ok(Signed::In));
    assert!(ready_to_publish(provider, &web).await.is_err());
    // So that it is not copied with the machine.
    let error = none_is_in(provider, &web).await.expect_err("signed in");
    assert!(error.contains("Key of Agent"), "{error}");
    fleet.write("web", "unreachable", "");
    let web = crate::find::tests::machine("web", "web");
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    assert!(none_is_in(provider, &web).await.is_err());
    assert!(ready_to_publish(provider, &web).await.is_err());
}
