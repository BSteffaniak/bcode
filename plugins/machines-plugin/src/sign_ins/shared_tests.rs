//! With an agent whose sign-in is made on one machine, and directories as machines.
use super::*;
use crate::{
    cli::several_tests::exits_on,
    config::Settings,
    ending::tests::ANSWER,
    find::tests::{Access, machine},
    fleet::Fleet,
    record::Record,
    sign_ins::{
        found,
        place::tests::{Agent, Both, SECRET},
        there,
    },
};

/// Signs in, and has the agent write a new key each time.
const SIGNS_IN: &str = "mkdir -p ~/.agent; echo x >>~/.signed-in; \
                        printf 'a-secret-that-nobody-sees%s' \"$(wc -l <~/.signed-in | tr -d ' ')\" >~/.agent/key";
const CHECK: &str = "grep -qs secret ~/.agent/key || exit 1";
const NAMES: [&str; 3] = ["web", "api", "off"];

struct There {
    agent: Agent,
    fleet: Fleet,
    /// More of the user's settings.
    rules: &'static str,
    _directory: tempfile::TempDir,
}

impl There {
    async fn new(agent: Agent, is_private: bool) -> Self {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        let mut fleet = Fleet::new(NAMES);
        fleet.fake.against = Some(Ok(None));
        if !is_private {
            fleet.fake.access = Access::Shared;
        }
        for name in NAMES {
            fleet.program(name, "bcode", "#!/bin/sh\ncat >/dev/null\necho '{\"session_id\":\"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10\"}'\n");
        }
        let there = Self {
            agent,
            fleet,
            rules: "",
            _directory: directory,
        };
        let both = there.both();
        let providers = both.providers();
        let provider = providers.wanted("one").await.expect("provider");
        for name in NAMES {
            let record = Record {
                noted_there: Some(true),
                ..Record::default()
            };
            record::save(provider, &machine(name, name), &record).expect("saved");
        }
        drop(providers);
        drop(both);
        there
    }

    fn both(&self) -> Both<'_> {
        Both::new(&self.agent, &self.fleet)
    }

    /// Do this at a terminal where the user types this at each question.
    async fn does(&self, words: &[&str], typed: Option<&'static str>) -> Result<(), String> {
        let both = self.both();
        let mut providers = both.providers();
        providers.lets_sign_in = typed.is_some();
        providers.offers_there = typed.is_some();
        ANSWER.set(typed);
        let settings = format!("github = \"none\"\nclaude = \"none\"\n{}", self.rules);
        let settings = Settings::of(&settings);
        let done = exits_on(&providers, &settings, words).await;
        ANSWER.set(None);
        done.map(drop)
    }

    async fn task(&self, name: &str, typed: Option<&'static str>) {
        let words = ["task", name, "Do it", "--harness", "agent"];
        assert_eq!(self.does(&words, typed).await, Ok(()));
    }

    fn key(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.fleet.home(name).join(".agent/key")).ok()
    }

    /// The machines that have it by copy.
    fn copies() -> BTreeSet<String> {
        let records = record::all().into_iter();
        let with = records.filter(|(_, record)| record.sign_ins.contains_key("agent-key"));
        with.map(|(known, _)| known.id).collect()
    }
}

fn agent() -> Agent {
    Agent::shared(SIGNS_IN, CHECK, "$HOME/.agent/key")
}

#[tokio::test]
async fn one_sign_in_serves_all_private_machines_until_it_is_forgotten() {
    let there = There::new(agent(), true).await;
    assert_eq!(
        there.does(&["sign-in", "web", "agent"], Some("y\n")).await,
        Ok(())
    );
    let first = format!("{SECRET}1");
    assert_eq!(there.key("web").as_deref(), Some(&*first));
    assert!(is_kept("agent-key"));
    let mode = std::fs::metadata(file("agent-key"))
        .expect("kept")
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );

    // The others get it without a word, also in the background, and where it was made stays as it is.
    for name in NAMES {
        there.task(name, None).await;
        assert_eq!(there.key(name).as_deref(), Some(&*first), "{name}");
    }
    let made_there = |name: &str| there.fleet.home(name).join(".signed-in").exists();
    assert!(made_there("web") && !made_there("api"));
    assert_eq!(There::copies(), ["api".to_owned(), "off".to_owned()].into());
    for entry in std::fs::read_dir(record::directory()).expect("records") {
        let path = entry.expect("entry").path();
        if path.is_file() {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(!text.contains(SECRET), "{}", path.display());
        }
    }

    // One that does not work any more is offered there, and a new one takes its place everywhere.
    there.fleet.write("api", ".agent/key", "ended");
    there.fleet.write("api", ".signed-in", "x\n");
    there.task("api", Some("y\n")).await;
    let new = format!("{SECRET}2");
    assert_eq!(there.key("api").as_deref(), Some(&*new));
    there.task("off", None).await;
    assert_eq!(there.key("off").as_deref(), Some(&*new));

    // Somebody signed in on that one, so that it has nothing from here any more.
    assert_eq!(There::copies(), ["off".to_owned()].into());
    let both = there.both();
    let providers = both.providers();
    assert_eq!(forget(&providers, "agent-key").await, Ok(()));
    assert!(!is_kept("agent-key"));
    assert!(There::copies().is_empty());
    assert_eq!(there.key("off"), None);
    // Those that somebody made stay.
    assert!(there.key("web").is_some() && there.key("api").is_some());
    assert!(forget(&providers, "other").await.is_err());
    assert!(forget(&providers, "../agent-key").await.is_err());
}

#[tokio::test]
async fn a_machine_with_its_own_that_ended_is_asked_before_that_is_replaced() {
    let there = There::new(agent(), true).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    std::fs::create_dir_all(there.fleet.home("api").join(".agent")).expect("directory");
    there.fleet.write("api", ".agent/key", "ended");
    there.task("api", None).await;
    assert_eq!(there.key("api").as_deref(), Some("ended"));
    assert!(There::copies().is_empty(), "it has none from here");
    let packed = ".config/bcode/machine/sign-ins/agent-key";
    assert!(!there.fleet.home("api").join(packed).exists());

    // When the other one cannot be placed, it has its own again, and signs in there instead.
    there.fleet.program("api", "cp", "#!/bin/sh\nexit 1\n");
    there.task("api", Some("y\n")).await;
    let old = there.fleet.home("api").join(".agent/key.before-bcode");
    assert!(!old.exists() && There::copies().is_empty());
    let signed_in = there.fleet.home("api").join(".signed-in");
    std::fs::remove_file(signed_in).expect("it was asked");
    there.fleet.write("api", ".agent/key", "ended");
    there.fleet.program(
        "api",
        "cp",
        "#!/bin/sh\nPATH=/usr/bin:/bin exec cp \"$@\"\n",
    );

    there.task("api", Some("y\n")).await;
    assert_eq!(there.key("api"), there.key("web"));
    assert_eq!(There::copies(), ["api".to_owned()].into());
    assert_eq!(std::fs::read_to_string(old).expect("old"), "ended");
    assert!(!there.fleet.home("api").join(".signed-in").exists());
}

#[tokio::test]
async fn nothing_is_placed_while_a_machine_cannot_tell_whether_somebody_is_in() {
    let mut there = There::new(agent(), true).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    there.agent = Agent::shared(SIGNS_IN, "exit 3", "$HOME/.agent/key");
    let told = || {
        let mut all = record::all().into_iter();
        all.any(|(_, record)| record.told_to_set_up.contains("agent-key"))
    };
    for _ in 0..2 {
        there.task("api", None).await;
        assert_eq!(there.key("api"), None);
        assert!(told(), "once is enough");
    }
    there.agent = agent();
    there.task("api", None).await;
    assert!(there.key("api").is_some());
    assert!(!told());
}

#[tokio::test]
async fn whoever_forgets_it_is_told_which_machines_may_still_have_it() {
    let mut there = There::new(agent(), true).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    for name in ["api", "off"] {
        there.task(name, None).await;
    }
    // Nobody noted the name of this one.
    for entry in std::fs::read_dir(record::directory()).expect("records") {
        let path = entry.expect("entry").path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let record = serde_json::from_str::<serde_json::Value>(&text);
        if let Ok(mut record) = record
            && record["name"] == "off"
        {
            record["name"] = serde_json::Value::Null;
            std::fs::write(&path, record.to_string()).expect("written");
        }
    }
    there.fleet.fake.fails = Some("no answer");
    let forgets = async |there: &There| {
        let both = there.both();
        let providers = both.providers();
        forget(&providers, "agent-key").await
    };
    let error = forgets(&there).await.expect_err("nobody was asked");
    assert!(error.contains("may still have it: api, off"), "{error}");
    assert_eq!(There::copies().len(), 1, "one has no name");
    there.fleet.fake.fails = None;
    // What somebody put in its place is theirs.
    there.fleet.write("api", ".agent/key", "somebody's own");
    assert_eq!(forgets(&there).await, Ok(()));
    assert_eq!(there.key("api").as_deref(), Some("somebody's own"));
    assert_eq!(there.key("off"), None);
    let known = record::known_all();
    let has = |record: &Record| record.sign_ins.contains_key("agent-key");
    assert!(known.iter().all(|(_, record)| !has(record)));
}

#[tokio::test]
async fn it_stays_where_it_was_made_unless_the_user_wants_it() {
    let there = There::new(agent(), true).await;
    let signs_in = ["sign-in", "web", "agent"];
    // Without a terminal nothing is asked.
    assert!(there.does(&signs_in, None).await.is_err());
    assert!(!file("agent-key").exists());
    assert_eq!(there.does(&signs_in, Some("n\n")).await, Ok(()));
    assert!(file("agent-key").exists() && !is_kept("agent-key"));
    there.task("api", None).await;
    assert_eq!(there.key("api"), None);
    // They can say yes later.
    let shares = ["sign-in", "web", "agent", "--share"];
    assert_eq!(there.does(&shares, Some("y\n")).await, Ok(()));
    there.task("api", None).await;
    assert!(there.key("api").is_some());
}

#[tokio::test]
async fn an_old_file_beside_the_sign_in_that_is_used_is_not_shared() {
    let mut there = There::new(agent(), true).await;
    there.agent.in_use = Some("exit 1");
    let signs_in = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&signs_in, Some("y\n")).await, Ok(()));
    let shares = ["sign-in", "web", "agent", "--share"];
    assert_eq!(there.does(&shares, Some("y\n")).await, Ok(()));
    assert!(there.key("web").is_some() && !file("agent-key").exists());
    there.agent.in_use = Some("grep -q secret ~/.agent/key");
    assert_eq!(there.does(&shares, Some("y\n")).await, Ok(()));
    assert!(is_kept("agent-key"));
}

#[tokio::test]
async fn private_machines_get_it_before_its_agent_works_there() {
    let there = There::new(agent(), true).await;
    assert_eq!(
        there.does(&["sign-in", "web", "agent"], Some("y\n")).await,
        Ok(())
    );
    // Neither sending the settings nor giving another agent a task names the agent of the sign-in.
    assert_eq!(there.does(&["sync", "api", "--yes"], None).await, Ok(()));
    assert!(there.key("api").is_some());
    let task = ["task", "off", "Do it", "--harness", "none"];
    assert_eq!(there.does(&task, None).await, Ok(()));
    assert!(there.key("off").is_some());
}

#[tokio::test]
async fn a_machine_without_the_agent_is_asked_once_and_gets_nothing() {
    let check = "echo x >>~/.checked; command -v agent-program >/dev/null || exit 3; \
                 grep -qs secret ~/.agent/key || exit 1";
    let there = There::new(Agent::shared(SIGNS_IN, check, "$HOME/.agent/key"), true).await;
    there.fleet.program("web", "agent-program", "#!/bin/sh\n");
    assert_eq!(
        there.does(&["sign-in", "web", "agent"], Some("y\n")).await,
        Ok(())
    );
    let checked = || {
        let path = there.fleet.home("api").join(".checked");
        std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
    };
    for _ in 0..2 {
        assert_eq!(there.does(&["sync", "api", "--yes"], None).await, Ok(()));
        assert_eq!((there.key("api"), checked()), (None, 1));
    }
    // Once its agent is to work there, it is looked for again.
    there.fleet.program("api", "agent-program", "#!/bin/sh\n");
    there.task("api", None).await;
    assert!(there.key("api").is_some());
}

#[tokio::test]
async fn nothing_is_taken_from_a_machine_that_others_can_get_at() {
    let there = There::new(agent(), false).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    let error = there.does(&["sign-in", "web", "agent", "--share"], Some("y\n"));
    let error = error.await.expect_err("shared");
    assert!(error.contains("others may get at it"), "{error}");
    assert!(!file("agent-key").exists());
}

#[tokio::test]
async fn a_rule_for_all_sign_ins_sends_it_to_no_machine_that_others_can_get_at() {
    let mut there = There::new(agent(), true).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    there.task("api", None).await;
    assert!(there.key("api").is_some());
    there.fleet.fake.access = Access::Shared;
    for rule in [
        "sign_ins.\"*\".copy_to = [\"private\", \"shared\"]",
        "sign_ins.\"*\".copy_to = [\"kept\"]",
        "sign_ins.agent-key.ways = [\"copy\"]",
    ] {
        there.rules = rule;
        for name in ["api", "off"] {
            there.task(name, None).await;
            assert_eq!(there.key(name), None, "{rule}");
        }
        assert!(There::copies().is_empty());
    }
    // Only a rule of its own says that they may have this one.
    there.rules = "sign_ins.agent-key.copy_to = [\"shared\"]";
    there.task("off", None).await;
    assert!(there.key("off").is_some());
}

#[tokio::test]
async fn what_a_machine_sends_is_only_kept_when_its_plugin_knows_it() {
    let there = There::new(agent(), true).await;
    let both = there.both();
    let providers = both.providers();
    let provider = providers.wanted("one").await.expect("provider");
    let web = machine("web", "web");
    let (host, plugins) = providers.sign_ins();
    let all = found::ask(host, plugins).await;
    let found = all.made_there("agent").expect("one");
    let offers = async || {
        ANSWER.set(Some("y\n"));
        let done = offer(provider, &web, found, true, true).await;
        ANSWER.set(None);
        assert!(!is_kept("agent-key"));
        done
    };
    // A password store has it.
    assert_eq!(offers().await, Ok(()));
    let home = there.fleet.home("web");
    let key = home.join(".agent/key");
    std::fs::create_dir_all(&key).expect("directory");
    assert!(offers().await.is_err(), "a directory");
    std::fs::remove_dir(&key).expect("removed");
    std::fs::write(home.join("other"), SECRET).expect("other");
    std::os::unix::fs::symlink(home.join("other"), &key).expect("link");
    assert!(offers().await.is_err(), "a link");
    std::fs::remove_file(&key).expect("removed");
    std::fs::write(&key, SECRET.repeat(100)).expect("large");
    assert!(offers().await.is_err(), "too large");
    std::fs::write(&key, "$(touch ~/ran)").expect("something else");
    let error = offers().await.expect_err("unknown");
    assert!(!error.contains("touch"), "{error}");
    // The input ended, so that it is asked again.
    ANSWER.set(Some(""));
    assert!(offer(provider, &web, found, true, false).await.is_err());
    ANSWER.set(None);
    assert!(!file("agent-key").exists());
}

#[tokio::test]
async fn a_kept_one_that_cannot_be_read_takes_nothing_off_machines() {
    let there = There::new(agent(), true).await;
    let words = ["sign-in", "web", "agent"];
    assert_eq!(there.does(&words, Some("y\n")).await, Ok(()));
    there.task("api", None).await;
    std::fs::write(file("agent-key"), SECRET).expect("damaged");
    there.task("api", None).await;
    assert!(there.key("api").is_some());
    let both = there.both();
    let providers = both.providers();
    let (host, plugins) = providers.sign_ins();
    let problems = found::ask(host, plugins).await.problems.join("\n");
    assert!(problems.contains("is damaged") && !problems.contains(SECRET));
    // Whoever asks the machine is told the truth all the same.
    let provider = providers.wanted("one").await.expect("provider");
    let all = found::ask(host, plugins).await;
    let found = all.made_there("agent").expect("one");
    let signed = there::signed(provider, &machine("api", "api"), found).await;
    assert_eq!(signed, Ok(there::Signed::In));
    assert_eq!(forget(&providers, "agent-key").await, Ok(()));
    assert_eq!(there.key("api"), None);
}
