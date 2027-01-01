//! Work that moves on while its machine is still there.
use super::access_tests::{IDENTIFIES, Owner};
use super::place_tests::{seller, size};
use super::queue_tests::{change, is_shown_by_now, looks, start};
use super::several_tests::{does_with, exits_with};
use super::*;
use crate::{
    find::tests::{Attempts, Fakes, machine},
    fleet::Fleet,
    next::{Followed, follow, hand_over},
    placement::limits::Commitment,
    stores::tests::Files,
};

#[path = "moves_tests.rs"]
mod moves_tests;

const WORKS: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10";

/// Its sessions are the lines of `~/states`, and it notes what it is told.
const BCODE: &str = r#"#!/bin/sh
[ ! -e "$HOME/broken" ] || exit 1
case "$1 $2" in
"session limits") cat "$HOME/limits" 2>/dev/null ;;
"server "*) echo "$2" >>"$HOME/server" ;;
"session list")
    while read -r id state; do
        printf '{"parent_id":null,"id":"%s","updated_at_ms":1000}\n' "$id"
    done <"$HOME/states" ;;
"session activity")
    while read -r id state; do
        [ "$id" != "$3" ] || printf '%s\t["%s"]\n' "$id" "$state"
    done <"$HOME/states" ;;
"cancel "*) sed "/^$2 /d" "$HOME/states" >"$HOME/states.$$" && mv "$HOME/states.$$" "$HOME/states" ;;
"send "*) [ ! -e "$HOME/mute" ] || exit 1
    text=$(cat); echo "$2" >>"$HOME/sent"; echo "$2 $text" >>"$HOME/said" ;;
esac
"#;

/// A machine called `web` at `one` whose agent works, with places for other machines at `one` and
/// `two`. `one` keeps nothing.
struct There {
    fleet: Fleet,
    fakes: Fakes,
    settings: Settings,
    ends: u64,
}

impl There {
    /// `typed` is what the user typed of its place.
    fn new(settings: &str, typed: Typed) -> Self {
        let mut fleet = Fleet::new(["a", "web-m2", "web-m3"]);
        for name in ["a", "web-m2", "web-m3"] {
            fleet.program(name, "bcode", BCODE);
            // Whoever runs the tests may have terminals.
            fleet.program(name, "ps", &crate::fleet::ps("echo '?'"));
            fleet.write(name, "states", "");
            // As its own program does, which puts the work into the store.
            let save = fleet.home(name).join(".local/state/bcode/work/save");
            std::fs::create_dir_all(save.parent().expect("parent")).expect("directory");
            std::fs::write(save, "echo saved >>\"$HOME/saved\"\n").expect("save");
        }
        fleet.write("a", "states", &format!("{WORKS} running\n"));
        let reach = std::mem::take(&mut fleet.fake.reach);
        let mut one = seller(vec![size("a", 4, 0.5)]);
        one.reach.clone_from(&reach);
        one.disposable = true;
        let mut own = machine("a", "web");
        let ends = now() + 10 * 60;
        own.stops_at = Some(ends);
        one.machines = vec![own];
        let mut two = seller(vec![size("a", 4, 0.1)]);
        two.reach = reach;
        let there = Self {
            fleet,
            fakes: Fakes::new([("one", one), ("two", two)]),
            settings: Settings::of(settings),
            ends,
        };
        there.saved_work();
        let work = Work {
            provider: "one".to_owned(),
            machine: "a".to_owned(),
            name: "web".to_owned(),
            file: "work.tar.gz".to_owned(),
            ends,
        };
        let record = Record {
            name: Some("web".to_owned()),
            plugin: Some("plugin.one".to_owned()),
            target: typed.target.clone(),
            typed: Some(typed),
            work: Some(work.clone()),
            moves_on: true,
            ..Record::default()
        };
        record::save_for(&work, &record).expect("saved");
        let made = Start {
            state: State::Done,
            machine: Some("a".to_owned()),
            commitment: Commitment {
                provider: "one".to_owned(),
                target: record.target,
                awake: vec![(now() - 600, ends)],
                ..Commitment::default()
            },
            is_unnamed: true,
            tasks: 1,
            ..Start::new("web", now() - 600)
        };
        let made = Starts::here().reserve(0, |_| ((), Some(made)));
        drop(made.expect("written"));
        there
    }

    /// What the machine saved, with one session.
    fn saved_work(&self) {
        let store = record::directory().with_file_name("store");
        let work = store.join("work");
        std::fs::create_dir_all(work.join("sessions/one")).expect("directory");
        std::fs::write(
            work.join("home"),
            self.fleet.home("a").display().to_string(),
        )
        .expect("home");
        let packed = std::process::Command::new("tar")
            .current_dir(&work)
            .args(["-czf", "../work.tar.gz", "home", "sessions"])
            .status();
        assert!(packed.expect("tar").success());
        Files::use_directory(store);
    }

    async fn hands_over(&self, at: u64) -> Result<(), String> {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let providers = self.fakes.providers();
        let settings = &self.settings;
        let done = hand_over(&client, &providers, settings, "one", "a", None, at);
        Box::pin(done).await
    }

    /// The background looks at the new machine, which is at `one`.
    async fn looks_at_new(&self, at: u64) -> Result<(), String> {
        self.sees_to("rest", "plugin.one", "web-m2", at).await
    }

    /// What the background does for one of its tasks.
    async fn sees_to(&self, kind: &str, of: &str, id: &str, at: u64) -> Result<(), String> {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let providers = self.fakes.providers();
        let settings = &self.settings;
        if kind == "hand-over" {
            let done = hand_over(&client, &providers, settings, of, id, None, at);
            return Box::pin(done).await;
        }
        Box::pin(rest::look(&client, &providers, settings, of, id, at)).await
    }

    /// The background looks. Here the machine is left as its provider made it.
    async fn settles(&self) {
        Self::is_left_as_made();
        looks(&self.settings, &self.fakes).await;
    }

    fn is_left_as_made() {
        for start in Starts::here().read().starts {
            if start.moves.is_some() && start.wanted.is_some() {
                change(&start.name, |start| {
                    start.wanted.as_mut().expect("wanted").no_setup = true;
                    start.waits.as_mut().expect("waits").looked = 0;
                });
            }
        }
    }

    async fn does(&self, words: &[&str]) -> Result<(), String> {
        does_with(&self.settings, &self.fakes, words).await
    }

    /// Which machine a name means.
    async fn means(&self, name: &str) -> Option<String> {
        let providers = self.fakes.providers();
        let found = find(&providers, name).await.ok();
        found.map(|(_, machine)| machine.id)
    }

    fn sent(&self, name: &str) -> String {
        std::fs::read_to_string(self.fleet.home(name).join("sent")).unwrap_or_default()
    }

    /// Whether the new machine got what the old one saved.
    fn has_work(&self, name: &str) -> bool {
        let sessions = self.fleet.home(name).join(".local/state/bcode/sessions");
        sessions.join("one").exists()
    }

    fn goes_on(&self) -> bool {
        let states = std::fs::read_to_string(self.fleet.home("a").join("states"));
        !states.expect("states").is_empty()
    }
}

/// Bound to one target.
fn at(target: &str) -> Typed {
    Typed {
        target: Some(target.to_owned()),
        ..Typed::default()
    }
}

const NEAR: &str = "[placement.targets.near]\nprovider = \"one\"\n\
                    limits = [{ most = 1, unit = \"machines\" }]\n\
                    [placement.targets.far]\nprovider = \"two\"\n";
const NOTHING: [&str; 0] = [];

#[tokio::test(flavor = "multi_thread")]
async fn work_moves_on_once_its_new_machine_is_ready() {
    let there = There::new("", Typed::default());
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(
        there.hands_over(now()).await,
        Ok(()),
        "it is asked for once"
    );
    assert_eq!(start("web-m2").state, State::Waiting);
    there.settles().await;
    // By the rules, which takes it to the cheaper place.
    assert_eq!(there.fakes.changes(), ["create web-m2 None"]);
    assert!(there.goes_on(), "nobody was interrupted yet");
    assert_eq!(there.means("web").await.as_deref(), Some("a"));
    assert_eq!(there.means("web-m2").await.as_deref(), Some("web-m2"));

    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete a"]);
    assert!(there.has_work("web-m2") && !there.goes_on());
    assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
    assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
    assert_eq!(there.means("two/web").await.as_deref(), Some("web-m2"));
    assert_eq!(there.means("web-m2").await, None, "it has one name");
    assert!(!record::is_known("one", "a"));
    let new = start("web");
    assert!(new.is_unnamed && new.moves.is_none() && new.tasks == 1);
    let note = new.note.expect("note");
    assert!(note.contains("from one to two"), "{note}");

    let error = there.does(&["create", "--no-setup", "web"]).await;
    assert!(error.expect_err("taken").contains("already a machine"));

    // A terminal goes on there.
    let providers = there.fakes.providers();
    let one = providers.of("plugin.one").await.expect("provider");
    let followed = follow(&providers, one, &machine("a", "web")).await;
    let name = "two/web".to_owned();
    assert_eq!(followed, Ok(Some(Followed { name, shown: None })));
    // Nothing is left to do.
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    assert_eq!(there.fakes.changes(), NOTHING);
    assert!(!Starts::here().need_care(now()));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_stays_while_nobody_knows_whether_its_new_machine_was_made() {
    // Its old machine ends before it is tried once more, or after that.
    for ends_first in [false, true] {
        let _ = std::fs::remove_dir_all(record::directory());
        let mut there = There::new("", Typed::default());
        let two = there.fakes.plugins.get_mut("two").expect("two");
        two.attempts = Attempts::Unknown;
        two.create_fails = 1;
        there.hands_over(now()).await.expect("asked for");
        there.settles().await;
        there.fakes.changes();
        assert_eq!(start("web-m2").state, State::Asked);
        for at in [there.ends - 200, there.ends - 10] {
            let error = there.hands_over(at).await.expect_err("it stays");
            assert!(error.contains("goes on until it ends"), "{error}");
        }
        assert!(there.goes_on(), "nobody was interrupted");
        assert_eq!(there.fakes.changes(), NOTHING);
        if ends_first {
            // The old one told that before it ended.
            let store = record::directory().with_file_name("store");
            let told = store.join("work.tar.gz.in-use");
            std::fs::write(told, format!("working 0 {WORKS}\n")).expect("told");
            let one = there.fakes.plugins.get_mut("one").expect("one");
            one.machines.clear();
            there.hands_over(there.ends + 60).await.expect("waits");
            assert_eq!(there.fakes.changes(), NOTHING);
        }
        is_shown_by_now("web-m2");
        there.settles().await;
        there.settles().await;
        assert_eq!(there.fakes.changes(), ["create web-m2"]);
        let two = there.fakes.plugins.get_mut("two").expect("two");
        two.machines = vec![machine("web-m2", "web-m2")];
        there.hands_over(there.ends + 60).await.expect("moved");
        assert!(there.has_work("web-m2"));
        assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
        assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_stays_at_its_place_takes_the_one_of_its_old_machine() {
    // It is bound to that target, or the target is the best one of a group.
    for (settings, typed) in [
        (NEAR.to_owned(), at("near")),
        (
            format!("{NEAR}[placement.groups.all]\nof = [\"near\", \"far\"]"),
            at("all"),
        ),
    ] {
        let _ = std::fs::remove_dir_all(record::directory());
        // What the user configured for other machines.
        let settings = format!("target = \"near\"\n{settings}");
        let there = There::new(&settings, typed);
        change("web", |start| {
            start.commitment.target = Some("near".to_owned());
        });
        there.hands_over(now()).await.expect("asked for");
        there.settles().await;
        there.hands_over(now()).await.expect("waits");
        assert_eq!(there.fakes.changes(), NOTHING);
        assert!(there.goes_on());
        assert_eq!(start("web-m2").waits.expect("waits").at[0].target, "near");

        // In its last minutes the work is saved, and the machine makes room.
        there.hands_over(there.ends - 200).await.expect("left");
        assert_eq!(there.fakes.changes(), ["delete a"]);
        // Nobody else takes that place before it.
        let words = ["create", "--no-setup", "other"];
        let other = exits_with(&there.settings, &there.fakes, &words).await;
        assert_eq!(other, Ok(WAITS));
        there.settles().await;
        assert_eq!(there.fakes.changes(), ["create web-m2 None"]);
        assert!(!there.has_work("web-m2"));
        there.hands_over(there.ends).await.expect("moved");
        assert!(there.has_work("web-m2"));
        assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
        assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_got_the_work_is_told_once_whatever_fails_after_that() {
    let mut there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    there.fakes.plugins.get_mut("one").expect("one").keeps_all = Some("not now");
    for _ in 0..2 {
        let error = there.hands_over(now()).await.expect_err("it stays");
        assert!(error.contains("not now"), "{error}");
        // Both are there, and the name means one of them.
        assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
        assert_eq!(there.means("web-before").await.as_deref(), Some("a"));
    }
    there.fakes.plugins.get_mut("one").expect("one").keeps_all = None;
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete a"]);
    assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
    // The next one has another name at its provider.
    let (_, record) = record::after("one", "a").expect("record");
    assert_eq!(record.there.as_deref(), Some("web-m2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_that_nobody_needs_is_given_up() {
    // Nobody is busy any more, or the user deleted the old one.
    for deletes in [false, true] {
        let _ = std::fs::remove_dir_all(record::directory());
        let there = There::new("", Typed::default());
        there.hands_over(now()).await.expect("asked for");
        there.settles().await;
        assert_eq!(there.fakes.changes(), ["create web-m2 None"]);
        there.fleet.write("a", "states", "");
        if deletes {
            assert_eq!(there.does(&["delete", "web", "--yes"]).await, Ok(()));
            assert_eq!(there.fakes.changes(), ["delete a"]);
            assert!(Starts::here().need_care(now()));
        } else {
            // Somebody may still begin.
            there.hands_over(now()).await.expect("waits");
            assert_eq!(there.fakes.changes(), NOTHING);
        }
        there.hands_over(there.ends - 200).await.expect("given up");
        assert_eq!(there.fakes.changes(), ["delete web-m2"]);
        assert!(!Starts::here().need_care(now()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_stays_when_its_new_machine_is_given_up_or_cannot_be_made() {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    assert_eq!(there.does(&["queue", "cancel", "web-m2"]).await, Ok(()));
    for at in [now(), there.ends - 200] {
        assert_eq!(there.hands_over(at).await, Ok(()));
        assert!(there.goes_on());
    }
    let (_, record) = record::with_work().remove(0);
    assert!(!record.moves_on, "the user goes on with it by hand");
    there.settles().await;
    assert_eq!(there.fakes.changes(), NOTHING);

    let _ = std::fs::remove_dir_all(record::directory());
    let there = There::new(
        "",
        Typed {
            // It is not enabled any more.
            provider: Some("three".to_owned()),
            ..Typed::default()
        },
    );
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    let error = there.hands_over(there.ends - 200).await;
    assert!(error.expect_err("stays").contains("cannot be made"));
    assert!(there.goes_on(), "it is better there than nowhere");
    assert_eq!(there.fakes.changes(), NOTHING);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_new_machine_has_the_sign_ins_that_were_chosen_since_it_was_made() {
    let there = There::new("", Typed::default());
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    let old = machine("a", "web");
    let mut record = record::load("one", &old).expect("record");
    record.ways = [("claude".to_owned(), Vec::new())].into();
    record.may_copy = ["codex".to_owned()].into();
    let work = record.work.clone().expect("work");
    record::save_for(&work, &record).expect("saved");

    assert_eq!(there.hands_over(now()).await, Ok(()));
    let new = record::load("two", &machine("web-m2", "web")).expect("record");
    assert_eq!(new.ways, record.ways);
    assert!(new.may_copy.contains("codex"));
}

const PLACED: &str = ".config/bcode/machine/sign-ins/agent-key";

/// Have the new machine be ready, with a sign-in that is taken back by this script.
async fn is_ready(there: &There, remove: &str) {
    is_ready_at(there, "two", remove).await;
}

async fn is_ready_at(there: &There, provider: &str, remove: &str) {
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    let directory = there.fleet.home("web-m2").join(PLACED);
    std::fs::create_dir_all(directory).expect("directory");
    let script = format!("{PLACED}/remove");
    there.fleet.write("web-m2", &script, remove);
    let new = machine("web-m2", "web-m2");
    let mut record = record::load(provider, &new).unwrap_or_default();
    let copy = crate::sign_ins::place::Placed::unfinished(crate::sign_ins::rules::Way::Copy);
    record.sign_ins = [("agent-key".to_owned(), copy)].into();
    let providers = there.fakes.providers();
    let owner = providers.named(provider).await.expect("provider");
    record::save(owner, &new, &record).expect("saved");
}

/// Change what is noted of the old machine.
fn changes(change: impl FnOnce(&mut Record)) {
    let mut record = record::load("one", &machine("a", "web")).expect("record");
    change(&mut record);
    let work = record.work.clone().expect("work");
    record::save_for(&work, &record).expect("saved");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_that_is_chosen_late_decides_what_the_new_machine_keeps() {
    let there = There::new(
        "sign_ins.agent-key.copy_to = [\"private\", \"shared\"]\n\
         [profiles.guest.sign_ins]\nagent-key.ways = []\n",
        Typed::default(),
    );
    is_ready(&there, "exit 1\n").await;
    there.fakes.changes();
    changes(|record| record.profile = Some("guest".to_owned()));
    // The work does not go where such a sign-in may still be.
    let error = there.hands_over(now()).await.expect_err("it stays");
    assert!(error.contains("agent-key may still be there"), "{error}");
    assert!(!there.has_work("web-m2"));
    assert_eq!(there.means("web").await.as_deref(), Some("a"));
    assert!(there.goes_on(), "nobody was interrupted for that");
    // In its last minutes the work is saved all the same, and the reason is shown to who waits.
    there.hands_over(there.ends - 200).await.expect_err("stays");
    assert!(!there.goes_on() && !there.has_work("web-m2"));
    assert_eq!(there.fakes.changes(), NOTHING);
    let old = record::load("one", &machine("a", "web")).expect("record");
    assert!(old.moving.is_some());
    let refused = old.refused.expect("noted");
    assert!(refused.tries == 2 && refused.why.contains("agent-key"));

    let script = format!("{PLACED}/remove");
    there.fleet.write("web-m2", &script, "exit 0\n");
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert!(there.has_work("web-m2"));
    assert!(!there.fleet.home("web-m2").join(PLACED).exists());
    let new = record::load("two", &machine("web-m2", "web")).expect("record");
    assert_eq!(new.profile.as_deref(), Some("guest"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_broker_that_is_chosen_late_is_connected_before_the_work_moves() {
    let owner = Owner::new();
    let settings = format!("claude = \"none\"\n{}", owner.settings());
    let there = There::new(&settings, Typed::default());
    let bcode = BCODE.replace(
        "case \"$1 $2\" in\n",
        &format!("case \"$1 $2\" in\n{IDENTIFIES}"),
    );
    there.fleet.program("web-m2", "bcode", &bcode);
    is_ready(&there, "exit 0\n").await;
    assert_eq!(owner.asked(), NOTHING);
    changes(|record| record.claude = Some(ClaudeSignIn::Broker));
    // Without the broker it could not work there.
    owner.answers(false);
    there.hands_over(now()).await.expect_err("it stays");
    assert!(!there.has_work("web-m2") && there.goes_on());
    owner.answers(true);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert!(there.has_work("web-m2"));
    let asked = owner.asked();
    let added = "add web-m2 --public-key a-key --allow team";
    assert!(asked.iter().any(|one| one == added), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_that_is_never_right_is_given_up_with_the_reason() {
    let there = There::new("sign_ins.agent-key.ways = []\n", Typed::default());
    is_ready(&there, "exit 1\n").await;
    there.fakes.changes();
    let mut tries = 1;
    let last = loop {
        let error = there.hands_over(now()).await.expect_err("it stays");
        if error.contains("bcode machine continue web") {
            break error;
        }
        assert_eq!(there.fakes.changes(), NOTHING);
        tries += 1;
        assert!(tries < 50, "it is tried for ever");
    };
    assert!(
        tries > 5 && last.contains("agent-key may still be there"),
        "{last}"
    );
    assert_eq!(there.fakes.changes(), ["delete web-m2"]);
    assert!(there.goes_on(), "it goes on until its machine ends");
    let old = machine("a", "web");
    assert!(!record::load("one", &old).expect("record").moves_on);
    // A terminal that waited ends with that.
    let providers = there.fakes.providers();
    let one = providers.of("plugin.one").await.expect("provider");
    assert_eq!(follow(&providers, one, &old).await, Err(last));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_is_saved_in_time_while_the_new_machine_hangs() {
    let there = There::new("sign_ins.agent-key.ways = []\n", Typed::default());
    is_ready(&there, "sleep 60\n").await;
    there.fakes.changes();
    // It is asked just before the last minutes begin.
    let began = std::time::Instant::now();
    let error = there.hands_over(there.ends - 4 * 60 - 2).await;
    let error = error.expect_err("it is not right");
    assert!(began.elapsed().as_secs() < 50, "nobody waited for it");
    assert!(error.contains("not brought up to date within"), "{error}");
    assert!(!there.goes_on() && !there.has_work("web-m2"));
    let saved = there.fleet.home("a").join("saved");
    assert!(saved.exists(), "its work is saved");
    assert_eq!(there.fakes.changes(), NOTHING, "both machines are there");
    let old = record::load("one", &machine("a", "web")).expect("record");
    assert!(old.moving.is_some() && old.refused.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_that_somebody_uses_is_never_deleted() {
    let git = "cd && git init -q shop && : >shop/new";
    // What makes it used, and whether anybody can tell.
    for (does, tells, why) in [
        (
            format!("printf '{WORKS} running\\n' >states"),
            true,
            "sessions",
        ),
        (git.to_owned(), true, "checkouts"),
        (
            format!(
                "cat >bin/ps <<'EOF'\n{}EOF\nchmod +x bin/ps",
                crate::fleet::ps("echo pts/1")
            ),
            true,
            "terminal",
        ),
        (": >unreachable".to_owned(), false, ""),
    ] {
        let _ = std::fs::remove_dir_all(record::directory());
        let there = There::new("", Typed::default());
        there.hands_over(now()).await.expect("asked for");
        there.settles().await;
        there.fakes.changes();
        let home = there.fleet.home("web-m2");
        let done = std::process::Command::new("sh")
            .args(["-c", &does])
            .current_dir(&home)
            .env("HOME", &home)
            .status();
        assert!(done.expect("shell").success());
        // Nobody needs it any more.
        there.fleet.write("a", "states", "");
        let given_up = there.hands_over(there.ends - 200).await;
        assert_eq!(given_up.is_ok(), tells, "{does}: {given_up:?}");
        assert_eq!(there.fakes.changes(), NOTHING, "{does}");
        assert_eq!(there.means("web-m2").await.as_deref(), Some("web-m2"));
        let new = start("web-m2");
        // Once it can be told, it is one like any other.
        assert_eq!(new.moves.is_none(), tells);
        assert!(new.note.unwrap_or_default().contains(why));
        assert!(new.kept.expect("shown").contains(why));
        if !tells {
            std::fs::remove_file(home.join("unreachable")).expect("reachable");
            there.hands_over(there.ends - 200).await.expect("given up");
            assert_eq!(there.fakes.changes(), ["delete web-m2"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_new_machine_is_not_blamed_for_the_one_before() {
    let there = There::new("sign_ins.agent-key.ways = []\n", Typed::default());
    is_ready(&there, "exit 1\n").await;
    changes(|record| {
        record.refused = Some(record::Refused {
            tries: 9,
            why: "it was not right".to_owned(),
        });
    });
    there.hands_over(now()).await.expect_err("the last one");
    assert!(there.fakes.changes().contains(&"delete web-m2".to_owned()));
    // The user wants it to go on by itself after all.
    changes(|record| record.moves_on = true);
    there.hands_over(now()).await.expect("asked for");
    assert_eq!(start("web-m2").state, State::Waiting);
    let record = || record::load("one", &machine("a", "web")).expect("record");
    assert_eq!(record().refused, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_that_could_not_be_given_up_is_given_up_later() {
    // Its work stops moving on after ten failures, or as the old machine ended with nobody busy.
    for ends in [false, true] {
        let _ = std::fs::remove_dir_all(record::directory());
        let mut there = There::new("sign_ins.agent-key.ways = []\n", Typed::default());
        is_ready(&there, "exit 1\n").await;
        there.fakes.changes();
        let mut at = now();
        if ends {
            at = there.ends + 60;
            there.fakes.plugins.get_mut("one").expect("one").machines = Vec::new();
        } else {
            changes(|record| {
                record.refused = Some(record::Refused {
                    tries: 9,
                    why: String::new(),
                });
            });
        }
        assert_eq!(Starts::here().orphans().len(), 0, "it is needed");
        there.fleet.write("web-m2", "unreachable", "");
        there.hands_over(at).await.expect_err("nobody can tell");
        assert_eq!(there.fakes.changes(), NOTHING);
        assert!(!record::with_work()[0].1.moves_on);
        // The user sees it, and the background tries again.
        let new = start("web-m2");
        let (name, kept) = listed_as("web-m2", Some(&new));
        assert_eq!(name, "web-m2");
        assert!(kept.contains("still there") && kept.contains("bcode machine delete web-m2"));
        assert_eq!(Starts::here().notes().len(), 1);
        let orphans = Starts::here().orphans();
        assert!(orphans.len() == 1 && orphans[0].is_from("one", "a"));
        assert!(Starts::here().need_care(at));

        there.hands_over(at).await.expect_err("still not");
        assert_eq!(Starts::here().notes(), [], "it is told once");
        let home = there.fleet.home("web-m2");
        std::fs::remove_file(home.join("unreachable")).expect("reachable");
        assert_eq!(there.hands_over(at).await, Ok(()));
        assert_eq!(there.fakes.changes(), ["delete web-m2"]);
        assert_eq!(Starts::here().orphans().len(), 0);
        assert!(there.goes_on(), "nobody was interrupted");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_on_which_the_user_goes_on_is_not_given_up_any_more() {
    let mut there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    let set = |there: &mut There, keeps_all| {
        there.fakes.plugins.get_mut("two").expect("two").keeps_all = keeps_all;
    };
    there.fakes.plugins.get_mut("one").expect("one").machines = Vec::new();
    set(&mut there, Some("not now"));
    let words = ["continue", "web", "--as", "web-m2", "--yes"];
    assert_eq!(there.does(&words).await, Ok(()));
    assert!(there.has_work("web-m2"));
    let new = start("web-m2");
    assert_eq!((&new.moves, &new.kept, &new.note), (&None, &None, &None));
    // It could be deleted now, and nobody does that.
    set(&mut there, None);
    assert_eq!(Starts::here().orphans().len(), 0);
    // The same for one that stayed as somebody used it: that is not why it is there any more.
    (Starts::here().is_kept(&new, "it stays", false)).expect("noted");
    Starts::here().has_work("two", "web-m2").expect("noted");
    let new = start("web-m2");
    assert_eq!((new.kept, new.note), (None, None));
    there.hands_over(now()).await.expect("nothing to do");
    assert_eq!(there.fakes.changes(), NOTHING);
    assert_eq!(there.means("web-m2").await.as_deref(), Some("web-m2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_is_not_given_up_while_a_task_begins_there() {
    // The task fails to begin, or an agent has it.
    for begins in [false, true] {
        let _ = std::fs::remove_dir_all(record::directory());
        let there = There::new("", Typed::default());
        there.hands_over(now()).await.expect("asked for");
        there.settles().await;
        there.fakes.changes();
        // Nobody needs it any more, but a command just gives an agent there its task.
        there.fleet.write("a", "states", "");
        let used = rest::using("two", "web-m2", "web").await.expect("used");
        let error = there.hands_over(there.ends - 200).await;
        let error = error.expect_err("it is used");
        assert!(error.contains("a command of this computer uses it"));
        assert_eq!(there.fakes.changes(), NOTHING);
        if begins {
            Starts::here().has_task("two", "web-m2").expect("noted");
        }
        drop(used);
        there.hands_over(there.ends - 200).await.expect("decided");
        let deleted = there.fakes.changes();
        if begins {
            assert_eq!(deleted, NOTHING);
            assert!(start("web-m2").moves.is_none());
        } else {
            assert_eq!(deleted, ["delete web-m2"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_begins_to_use_a_new_machine_between_the_look_and_its_end() {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    there.fleet.write("a", "states", "");
    let slow = crate::fleet::ps(": >\"$HOME/looked\"\nsleep 1\necho '?'");
    there.fleet.program("web-m2", "ps", &slow);
    let looked = there.fleet.home("web-m2").join("looked");
    let comes = async {
        while !looked.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while rest::unused("two", "web-m2").is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        there.fakes.changes()
    };
    let (given_up, changes) = tokio::join!(there.hands_over(there.ends - 200), comes);
    assert_eq!(given_up, Ok(()));
    assert_eq!(changes, ["delete web-m2"], "it is gone by then");
}

/// A new machine that is not needed any more, and that stopped as nobody had used it for a while.
async fn unneeded_and_off() -> There {
    let _ = std::fs::remove_dir_all(record::directory());
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fleet.write("a", "states", "");
    let new = machine("web-m2", "web-m2");
    let mut record = record::load("two", &new).unwrap_or_default();
    record.unused_since = Some(now() - 3600);
    let providers = there.fakes.providers();
    let two = providers.named("two").await.expect("provider");
    record::save(two, &new, &record).expect("saved");
    drop(providers);
    there.fakes.set("web-m2", MachineState::Stopped);
    there.fakes.changes();
    there
}

/// What was done with which machine since the last question.
fn did(there: &There) -> Vec<String> {
    let changes = there.fakes.changes().into_iter();
    let words = changes.map(|did| did.split(' ').take(2).collect::<Vec<_>>().join(" "));
    words.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_that_is_off_is_started_once_to_give_it_up() {
    // It tells that nobody used it.
    let there = unneeded_and_off().await;
    there.hands_over(there.ends - 200).await.expect("given up");
    assert_eq!(did(&there), ["start web-m2", "delete web-m2"]);

    // It does not tell, and is off again.
    let there = unneeded_and_off().await;
    there.fleet.write("web-m2", "unreachable", "");
    let error = there.hands_over(there.ends - 200).await;
    error.expect_err("nobody can tell");
    assert_eq!(did(&there), ["start web-m2", "stop web-m2"]);
    let new = record::load("two", &machine("web-m2", "web-m2")).expect("record");
    assert!(new.unused_since.is_some(), "it starts when it is used");
    // From then on it rests, and the user knows how to delete it.
    there.hands_over(there.ends - 200).await.expect("it stays");
    let new = start("web-m2");
    let kept = new.kept.expect("shown");
    assert!(kept.contains("`bcode machine delete web-m2`"), "{kept}");
    assert_eq!((new.moves, Starts::here().orphans().len()), (None, 0));
    there.hands_over(there.ends - 200).await.expect("over");
    assert_eq!(did(&there), NOTHING);

    // What is known here needs no start.
    let there = unneeded_and_off().await;
    Starts::here().has_task("two", "web-m2").expect("noted");
    there.hands_over(there.ends - 200).await.expect("it stays");
    assert_eq!(did(&there), NOTHING);
    assert!(start("web-m2").kept.expect("shown").contains("task"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_with_an_open_shell_is_kept_after_the_shell_is_closed() {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    there.fleet.write("a", "states", "");
    // `bcode machine shell web-m2` is a terminal there, and uses the machine here.
    let terminal = |tty: &str| {
        let text = crate::fleet::ps(&format!("echo '{tty}'"));
        there.fleet.program("web-m2", "ps", &text);
    };
    let used = rest::using("two", "web-m2", "web").await.expect("used");
    terminal("pts/1");
    there.hands_over(there.ends - 200).await.expect("it stays");
    drop(used);
    terminal("?");
    there.hands_over(there.ends - 200).await.expect("over");
    assert_eq!(there.fakes.changes(), NOTHING);
    let new = start("web-m2");
    assert!(new.moves.is_none());
    assert!(new.kept.expect("shown").contains("terminal"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_nobody_used_is_deleted_later_when_that_failed() {
    // Its provider cannot do it for a moment, or never.
    for recovers in [true, false] {
        let mut there = unneeded_and_off().await;
        let at = there.ends - 200;
        let set = |there: &mut There, keeps_all| {
            there.fakes.plugins.get_mut("two").expect("two").keeps_all = keeps_all;
        };
        set(&mut there, Some("not now"));
        there.hands_over(at).await.expect_err("it is still there");
        assert_eq!(did(&there), ["start web-m2", "stop web-m2"]);
        if recovers {
            set(&mut there, None);
            assert_eq!(there.hands_over(at).await, Ok(()));
            assert_eq!(did(&there), ["start web-m2", "delete web-m2"]);
            assert_eq!(Starts::here().orphans().len(), 0);
            continue;
        }
        let mut tries = 1;
        while there.hands_over(at).await.is_err() {
            tries += 1;
            assert!(tries < 50, "it is tried for ever");
        }
        assert!(tries > 5);
        // It is looked at each time, and off after that.
        let again = ["start web-m2", "stop web-m2"];
        assert_eq!(did(&there), again.repeat(tries - 1));
        let new = start("web-m2");
        assert!(new.moves.is_none());
        let kept = new.kept.expect("shown");
        assert!(kept.contains("could not be deleted") && kept.contains("not now"));
        assert!(kept.contains("`bcode machine delete web-m2`"), "{kept}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_was_used_elsewhere_is_not_deleted_after_a_failed_deletion() {
    let mut there = unneeded_and_off().await;
    let at = there.ends - 200;
    let set = |there: &mut There, keeps_all| {
        there.fakes.plugins.get_mut("two").expect("two").keeps_all = keeps_all;
    };
    set(&mut there, Some("not now"));
    there.hands_over(at).await.expect_err("it is still there");
    // Another computer starts it, an agent works there, and it stops again. Nothing here tells that.
    let states = format!("{WORKS} running\n");
    there.fleet.write("web-m2", "states", &states);
    set(&mut there, None);
    did(&there);
    there.hands_over(at).await.expect("it stays");
    assert_eq!(did(&there), ["start web-m2"]);
    assert!(start("web-m2").kept.expect("shown").contains("sessions"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_hangs_after_its_start_is_off_again() {
    let there = unneeded_and_off().await;
    // Whatever it is told takes longer than anybody waits.
    there.fleet.write("web-m2", "slow", "");
    let error = there.hands_over(there.ends - 200).await;
    let error = error.expect_err("nobody can tell");
    assert!(error.contains("was not ready within"), "{error}");
    assert_eq!(did(&there), ["start web-m2", "stop web-m2"]);
    assert!(rest::unused("two", "web-m2").is_some(), "nothing holds it");
    // The user is told.
    let kept = start("web-m2").kept.expect("shown");
    assert!(kept.contains("was not ready within"), "{kept}");
}

/// The user agreed that the work moves on to a machine of this size at `one`, for so much an hour. Its own
/// lasts for long.
fn is_to_grow(to: &str, hour: f64) {
    let costs = crate::placement::larger::costs(&size(to, 4, hour));
    let mut record = record::load("one", &machine("a", "web")).expect("record");
    record.sizing.doing = Some(sizing::Doing {
        to: to.to_owned(),
        moves: true,
        place: record.target.clone().unwrap_or_else(|| "one".to_owned()),
        costs,
        agreed: true,
        since: now(),
        ..sizing::Doing::default()
    });
    let work = record.work.as_mut().expect("work");
    work.ends = now() + 40 * 60 * 60;
    let work = work.clone();
    record::save_for(&work, &record).expect("saved");
}

/// Its machine ends then after all.
fn ends(there: &There) {
    changes(|record| record.work.as_mut().expect("work").ends = there.ends);
}

fn its_sizing() -> sizing::Sizing {
    let record = record::load("one", &machine("a", "web"));
    *record.expect("record").sizing
}

#[tokio::test(flavor = "multi_thread")]
async fn work_moves_on_to_a_larger_machine_long_before_its_own_ends() {
    let mut there = There::new("", at("one"));
    let one = there.fakes.plugins.get_mut("one").expect("one");
    one.machines[0].stops_at = Some(now() + 40 * 60 * 60);
    let sizes = one.sizes.as_mut().expect("sizes");
    sizes.sizes.push(size("large", 8, 0.9));
    is_to_grow("large", 0.9);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    assert_eq!(there.fakes.changes(), ["create web-m2 Some(\"large\")"]);
    // Its agent is told first, and gets time.
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    assert!(there.goes_on() && there.fakes.changes().is_empty());
    assert_eq!(there.sent("a"), format!("{WORKS}\n"));
    assert_eq!(there.hands_over(at + sizing::NOTICE + 60).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete a"]);
    assert!(there.has_work("web-m2"));
    assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
    assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_stays_when_there_is_no_larger_machine_for_it() {
    // Its place takes only one.
    let mut there = There::new(NEAR, at("near"));
    let one = there.fakes.plugins.get_mut("one").expect("one");
    one.sizes
        .as_mut()
        .expect("sizes")
        .sizes
        .push(size("large", 8, 0.9));
    is_to_grow("large", 0.9);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.fakes.changes(), NOTHING);
    // The user gives the new one up.
    assert_eq!(there.does(&["queue", "cancel", "web-m2"]).await, Ok(()));
    assert_eq!(there.hands_over(now()).await, Ok(()));
    let sizing = its_sizing();
    assert_eq!(sizing.doing, None);
    assert!(sizing.problem.is_some_and(|it| it.contains("was given up")));
    assert!(there.goes_on(), "nobody was interrupted");
    assert_eq!(
        (there.sent("a"), there.fakes.changes()),
        (String::new(), vec![])
    );
}

/// An hour of the large size costs so much at this provider.
fn costs(there: &mut There, name: &str, hour: f64) {
    let its = there.fakes.plugins.get_mut(name).expect("fake");
    let sizes = &mut its.sizes.as_mut().expect("sizes").sizes;
    sizes.truncate(1);
    sizes.push(size("large", 8, hour));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_larger_machine_is_where_the_user_was_told_and_costs_no_more() {
    // Nothing was typed of its place, and the other one is cheaper.
    let mut there = There::new("", Typed::default());
    costs(&mut there, "two", 0.1);
    costs(&mut there, "one", 0.9);
    is_to_grow("large", 0.8);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    let sizing = its_sizing();
    assert_eq!(sizing.doing, None);
    let asked = sizing.asks.expect("asked again").text;
    assert!(
        asked.contains("0.90 USD") && asked.contains("new one at one"),
        "{asked}"
    );
    // It becomes dearer while it waits to be made.
    is_to_grow("large", 0.9);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    costs(&mut there, "one", 1.1);
    there.settles().await;
    assert_eq!(there.fakes.changes(), NOTHING);
    let why = start("web-m2").waits.expect("waits").problem;
    let why = why.expect("told");
    assert!(
        why.contains("costs more now than what you agreed to"),
        "{why}"
    );
    // The work stays, and the reason is told.
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(its_sizing().doing, None);
    assert!(its_sizing().problem.is_some_and(|it| it.contains(&why)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_larger_machine_is_not_made_elsewhere_though_that_is_cheaper() {
    let mut there = There::new("", Typed::default());
    costs(&mut there, "two", 0.1);
    costs(&mut there, "one", 0.9);
    is_to_grow("large", 0.9);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    let changes = there.fakes.changes();
    assert!(changes[0].starts_with("create web-m"), "{changes:?}");
    let ledger = Starts::here().read();
    let new = ledger.starts.iter().find(|start| start.moves.is_some());
    assert_eq!(new.expect("new").commitment.provider, "one");
}

/// The machine lasts for long, and its work is to move on to a large one.
fn grows(settings: &str) -> There {
    let mut there = There::new(settings, at("one"));
    let one = there.fakes.plugins.get_mut("one").expect("one");
    one.machines[0].stops_at = Some(now() + 40 * 60 * 60);
    let sizes = one.sizes.as_mut().expect("sizes");
    sizes.sizes.push(size("large", 8, 0.9));
    is_to_grow("large", 0.9);
    there
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_told_of_a_larger_machine_that_is_not_right_for_the_work() {
    let there = grows("sign_ins.agent-key.ways = []\n");
    is_ready_at(&there, "one", "exit 1\n").await;
    there.fakes.changes();
    let mut tries = 0;
    while its_sizing().doing.is_some() {
        assert_eq!(there.fakes.changes(), NOTHING);
        let _ = there.hands_over(now()).await;
        tries += 1;
        assert!(tries < 50, "it is tried for ever");
    }
    assert!(tries > 5, "{tries}");
    assert!(there.goes_on(), "nobody was interrupted");
    assert_eq!(there.sent("a"), "", "nobody was told");
    let problem = its_sizing().problem.expect("told");
    assert!(
        problem.contains("agent-key may still be there"),
        "{problem}"
    );
    assert_eq!(there.fakes.changes(), ["delete web-m2"]);
    let old = record::load("one", &machine("a", "web")).expect("record");
    assert!(
        old.moves_on && old.refused.is_none(),
        "it does when it ends"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_larger_machine_that_is_right_later_gets_the_work() {
    let there = grows("sign_ins.agent-key.ways = []\n");
    is_ready_at(&there, "one", "exit 1\n").await;
    there.hands_over(now()).await.expect_err("not right");
    let script = format!("{PLACED}/remove");
    there.fleet.write("web-m2", &script, "exit 0\n");
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    assert_eq!(there.sent("a"), format!("{WORKS}\n"), "now it is told");
    assert_eq!(there.hands_over(at + sizing::NOTICE + 60).await, Ok(()));
    assert!(there.has_work("web-m2"));
    assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
}

/// The last of what was saved cannot be written to the new machine, after the sessions are there.
fn is_written_in_part(there: &There) {
    let store = record::directory().with_file_name("store");
    let codex = store.join("work/.codex/sessions");
    std::fs::create_dir_all(&codex).expect("directory");
    std::fs::write(codex.join("one"), "").expect("session");
    let packed = std::process::Command::new("tar")
        .current_dir(store.join("work"))
        .args(["-czf", "../work.tar.gz", "home", "sessions", ".codex"])
        .status();
    assert!(packed.expect("tar").success());
    let codex = there.fleet.home("web-m2").join(".codex/sessions");
    std::fs::create_dir_all(&codex).expect("directory");
    std::os::unix::fs::symlink("/nowhere/at/all", codex.join("one")).expect("link");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_larger_machine_with_only_a_part_of_the_work_does_not_stay() {
    let there = grows("");
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    there.fakes.changes();
    is_written_in_part(&there);
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    assert_eq!(there.hands_over(at + sizing::NOTICE + 60).await, Ok(()));
    assert!(there.has_work("web-m2"), "it got its sessions");
    assert_eq!(there.fakes.changes(), ["delete web-m2"]);
    assert_eq!(there.means("web").await.as_deref(), Some("a"));
    // Before, and that it goes on after all.
    assert_eq!(there.sent("a"), format!("{WORKS}\n{WORKS}\n"));
    assert_eq!(its_sizing().doing, None);
    assert!(its_sizing().problem.is_some());
}

/// The larger machine has the work, and its agents are told next. Returns when that was.
async fn has_moved(there: &There) -> (u64, Result<(), String>) {
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    there.fakes.changes();
    there.fleet.write("web-m2", "mute", "");
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    let at = at + sizing::NOTICE + 60;
    (at, there.hands_over(at).await)
}

fn is_noted_of_the_new_one(at: u64) -> Option<String> {
    let record = record::load("one", &machine("web-m2", "web")).expect("record");
    let short = crate::short::Short::default();
    sizing::noted(("one", "web"), &record, &short, false, at)
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_on_a_new_machine_are_told_once_it_answers() {
    let there = grows("");
    let (at, done) = has_moved(&there).await;
    assert_eq!(done, Ok(()), "that is seen to where the agents are");
    // Nobody pays for the old one meanwhile.
    assert_eq!(there.fakes.changes(), ["delete a"]);
    assert_eq!(there.means("web").await.as_deref(), Some("web-m2"));
    let noted = is_noted_of_the_new_one(at).expect("noted");
    assert!(noted.contains("is tried again: could not tell"), "{noted}");
    let late = at + 30 * 60;
    let error = there.looks_at_new(late).await.expect_err("still not");
    assert!(error.contains("could not tell session"), "{error}");
    std::fs::remove_file(there.fleet.home("web-m2").join("mute")).expect("there");
    assert_eq!(there.looks_at_new(late + 60).await, Ok(()));
    assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"));
    assert_eq!(is_noted_of_the_new_one(late + 60), None);
    assert!(!record::is_known("one", "a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_on_a_new_machine_that_cannot_be_told_are_shown_to_the_user() {
    let there = grows("");
    let (at, done) = has_moved(&there).await;
    assert_eq!(done, Ok(()));
    // Since the first try, which was a little after that.
    let late = at + sizing::TOLD + 5 * 60;
    assert_eq!(there.looks_at_new(late).await, Ok(()));
    let noted = is_noted_of_the_new_one(late).expect("noted");
    assert!(
        noted.contains("not all of its agents go on: could not tell session"),
        "{noted}"
    );
    assert!(!record::is_known("one", "a"));
    assert_eq!(there.sent("web-m2"), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_larger_machine_that_nobody_reaches_is_not_waited_for_without_end() {
    for state in [
        MachineState::Stopped,
        MachineState::Failed,
        MachineState::Running,
    ] {
        let _ = std::fs::remove_dir_all(record::directory());
        let there = grows("");
        assert_eq!(there.hands_over(now()).await, Ok(()));
        there.settles().await;
        there.fakes.changes();
        there.fakes.set("web-m2", state);
        there.fleet.write("web-m2", "unreachable", "");
        let mut tries = 0;
        while its_sizing().doing.is_some() {
            if tries > 0 {
                let record = record::load("one", &machine("a", "web")).expect("record");
                let short = crate::short::Short::default();
                let noted = sizing::noted(("one", "web"), &record, &short, false, now());
                let noted = noted.expect("noted");
                assert!(noted.contains("that fails so far"), "{noted}");
            }
            let _ = there.hands_over(now()).await;
            tries += 1;
            assert!(tries < 50, "{state:?}: it is tried for ever");
        }
        // One that failed never comes, so that is not tried again.
        assert_eq!(tries > 5, state != MachineState::Failed, "{state:?}");
        assert!(there.goes_on(), "nobody was interrupted");
        assert_eq!(there.sent("a"), "", "nobody was told");
        let problem = its_sizing().problem.expect("told");
        assert!(problem.contains("could not get the size"), "{problem}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_user_did_on_a_larger_machine_is_not_deleted_when_the_work_stays() {
    let there = grows("");
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    there.fakes.changes();
    let home = there.fleet.home("web-m2");
    let done = std::process::Command::new("sh")
        .args(["-c", "cd && git init -q shop && : >shop/new"])
        .current_dir(&home)
        .env("HOME", &home)
        .status();
    assert!(done.expect("shell").success());
    is_written_in_part(&there);
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    assert_eq!(there.hands_over(at + sizing::NOTICE + 60).await, Ok(()));
    assert!(its_sizing().problem.is_some(), "the work stays");
    assert_eq!(there.fakes.changes(), NOTHING);
    assert_eq!(there.means("web").await.as_deref(), Some("a"));
    assert_eq!(there.means("web-m2").await.as_deref(), Some("web-m2"));
    assert!(home.join("shop/new").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_that_wait_for_a_word_get_it_when_a_larger_machine_costs_more() {
    let mut there = There::new("", at("one"));
    costs(&mut there, "one", 0.9);
    is_to_grow("large", 0.8);
    changes(|record| {
        let doing = record.sizing.doing.as_mut().expect("doing");
        doing.untold = vec![WORKS.parse().expect("session")];
    });
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert!(its_sizing().asks.is_some());
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let providers = there.fakes.providers();
    let sizer = sizing::Sizer {
        client: &client,
        settings: &there.settings,
        provider: providers.of("plugin.one").await.expect("provider"),
    };
    let done = Box::pin(sizer.go_on(machine("a", "web"), now())).await;
    assert!(done.is_ok(), "{done:?}");
    assert_eq!(there.sent("a"), format!("{WORKS}\n"));
    let sizing = its_sizing();
    assert!(sizing.doing.is_none() && sizing.asks.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn work_moves_on_when_its_machine_ends_before_a_larger_one_is_there() {
    // Its place takes only one, so that the larger one waits.
    let there = There::new(NEAR, at("near"));
    is_to_grow("large", 0.9);
    ends(&there);
    let work = |ends| {
        let mut record = record::load("one", &machine("a", "web")).expect("record");
        let mut work = record.work.take().expect("work");
        work.ends = ends;
        (work, record)
    };
    // Whatever the larger one waits for, the work is saved in time.
    let (its, record) = work(there.ends);
    let due = |next: &Next, clock| crate::next::moves_at(&its, &record, next, clock);
    for next in [Next::Waits(None), Next::Starting] {
        assert_eq!(due(&next, now()), there.ends - 4 * 60);
    }
    // One that does not move on when it ends only waits.
    let mut other = record.clone();
    other.moves_on = false;
    let due = crate::next::moves_at(&its, &other, &Next::Starting, there.ends);
    assert_eq!(due, u64::MAX);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.hands_over(there.ends - 200).await, Ok(()));
    let saved = there.fleet.home("a").join("saved");
    assert!(saved.exists(), "its work is saved");
    assert_eq!(there.fakes.changes(), ["delete a"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_without_the_larger_machine_that_cannot_be_had() {
    // The larger one costs more than the user agreed to, so that it is not made.
    let mut there = There::new("", at("one"));
    let one = there.fakes.plugins.get_mut("one").expect("one");
    one.sizes
        .as_mut()
        .expect("sizes")
        .sizes
        .push(size("large", 8, 0.9));
    is_to_grow("large", 0.8);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    // Meanwhile its machine ends.
    ends(&there);
    changes(|record| {
        record.moving = Some(work::InUse {
            working: vec![WORKS.parse().expect("id")],
            ..work::InUse::default()
        });
    });
    there.fakes.set_gone("a");
    let late = there.ends + 60;
    assert_eq!(there.hands_over(late).await, Ok(()));
    assert_eq!(its_sizing().doing, None);
    assert_eq!(there.hands_over(late).await, Ok(()));
    there.settles().await;
    let changes = there.fakes.changes();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(
        changes[0].ends_with("Some(\"a\")") || changes[0].ends_with("None"),
        "{changes:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_is_not_saved_does_not_move_to_a_larger_machine() {
    let there = There::new("", at("one"));
    is_to_grow("a", 0.5);
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    assert_eq!(there.fakes.changes(), ["create web-m2 Some(\"a\")"]);
    let save = there.fleet.home("a").join(".local/state/bcode/work/save");
    std::fs::write(save, "echo unsaved web\n").expect("save");
    let at = now();
    assert_eq!(there.hands_over(at).await, Ok(()));
    assert_eq!(there.hands_over(at + sizing::NOTICE + 60).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete web-m2"]);
    assert!(there.goes_on(), "nobody was interrupted");
    // Before, and that it stays after all.
    assert_eq!(there.sent("a"), format!("{WORKS}\n{WORKS}\n"));
    assert!(its_sizing().problem.is_some());
    assert_eq!(there.means("web").await.as_deref(), Some("a"));
}

/// A machine's record as the version before this one wrote it.
fn is_written_before(file: &str, text: &str) {
    std::fs::write(record::directory().join(file), text).expect("written");
}

const RESTS: &str = "0b0e7f2a-91c5-4f0b-9a53-5f7f0f3c1d22";

/// The work of `a` is on `web-m2`, whose agents an earlier version did not tell yet when it ended.
async fn was_moved_before() -> There {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    let ends = there.ends;
    is_written_before(
        "one-a.json",
        &format!(
            r#"{{"name":"web","plugin":"plugin.one","moves_on":true,
            "work":{{"provider":"one","machine":"a","name":"web","file":"work.tar.gz","ends":{ends}}},
            "moving":{{"working":["{WORKS}"],"shown":null,
                "limited":[{{"id":"{RESTS}","until":0}}]}}}}"#
        ),
    );
    is_written_before(
        "two-web-m2.json",
        &format!(
            r#"{{"name":"web","called":"web","there":"web-m2","plugin":"plugin.two",
            "took_over":{{"provider":"one","machine":"a","untold":["{WORKS}"],"lacks":[]}}}}"#
        ),
    );
    there
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_are_told_that_an_earlier_version_did_not_tell() {
    // Whoever looks first: at the old machine, or at the new one, whose old one the user deleted.
    for deletes in [false, true] {
        let _ = std::fs::remove_dir_all(record::directory());
        let there = was_moved_before().await;
        if deletes {
            assert_eq!(there.does(&["delete", "web-before", "--yes"]).await, Ok(()));
        } else {
            there.hands_over(now()).await.expect("moved");
        }
        for _ in 0..2 {
            let looks = there.sees_to("rest", "plugin.two", "web-m2", now());
            looks.await.expect("looked");
        }
        assert_eq!(there.sent("web-m2"), format!("{WORKS}\n"), "{deletes}");
        let home = there.fleet.home("web-m2");
        // Whoever tries that finds the same name.
        let told = format!(".local/state/bcode/told/moved-one-a-{WORKS}/done");
        assert!(home.join(told).exists());
        let server = home.join("server");
        let server = std::fs::read_to_string(server).unwrap_or_default();
        assert_eq!(server, "start\n", "another waits for its limit, {deletes}");
        assert_eq!(there.fakes.changes(), ["delete a"]);
    }
}

#[test]
fn a_machine_with_older_work_gets_another_name_and_blocks_nothing() {
    // One that waits for a lock that it has itself never ends.
    let (done, is_done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build();
        runtime.expect("runtime").block_on(async {
            let there = was_moved_before().await;
            let providers = there.fakes.providers();
            let two = providers.named("two").await.expect("two");
            let is_now = machine("other", "shop");
            let renamed = record::rename(two, &machine("web-m2", "web"), &is_now);
            assert_eq!(renamed, Ok(true));
            // The old one only ends, and knows where its work is.
            let (_, old) = record::with_work().remove(0);
            assert_eq!(old.stage(), record::Stage::Left);
            assert_eq!(old.left.expect("left").machine, "other");
            let (known, _) = record::after("one", "a").expect("still known");
            assert_eq!(known.id, "other");
        });
        done.send(()).expect("sent");
    });
    let limit = std::time::Duration::from_secs(30);
    is_done.recv_timeout(limit).expect("it ends");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_work_arrives_while_its_machine_is_deleted() {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    let (old, new) = (machine("a", "web"), machine("web-m2", "web-m2"));
    let read = record::load("one", &old).expect("record");
    for (provider, machine) in [("one", &old), ("two", &new)] {
        let ends = record::is_to_end(provider, machine).expect("the same");
        assert!(ends.is_some());
        let error = there.hands_over(now()).await.expect_err("it stays");
        assert!(error.contains("is being deleted"), "{error}");
        assert!(record::after("one", "a").is_none());
    }
    // It was not deleted after all.
    there.hands_over(now()).await.expect("moved");
    // Whoever looked it up before means something else.
    let error = record::is_to_end("two", &new).err().expect("another");
    assert!(error.contains("just moved on"), "{error}");
    let now_called = machine("web-m2", "web");
    assert!(record::is_to_end("two", &now_called).is_ok());
    // What was read before does not bring the old one back.
    assert!(!record::is_known("one", "a"));
    let work = read.work.clone().expect("work");
    record::save_for(&work, &read).expect("nothing to do");
    assert!(!record::is_known("one", "a"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_process_waits_until_the_first_one_moved_the_work() {
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    let first = record::claim_move("one", "a").expect("told");
    assert!(first.is_some());
    // It would put the work onto a machine whose agents go on already.
    let mut second = std::pin::pin!(there.hands_over(now()));
    let a_while = std::time::Duration::from_millis(500);
    assert!(tokio::time::timeout(a_while, &mut second).await.is_err());
    assert!(there.goes_on() && !there.has_work("web-m2"));
    drop(first);
    assert_eq!(second.await, Ok(()));
    assert_eq!(there.fakes.changes(), NOTHING, "it looks anew after that");
    there.hands_over(now()).await.expect("moved");
    assert_eq!(there.fakes.changes(), ["delete a"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_means_another_machine_by_now_deletes_nothing() {
    let there = was_moved_before().await;
    for name in ["web", "web-before"] {
        let done = record::is_to_end("one", &machine("a", name));
        assert_eq!(done.is_ok(), name == "web-before", "{name}");
    }
    assert_eq!(there.fakes.changes(), NOTHING);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_tells_why_the_new_machine_does_not_save_its_work() {
    let there = was_moved_before().await;
    let save = ".local/state/bcode/work/save";
    there.fleet.write("web-m2", save, "exit 1\n");
    let why = there.hands_over(now()).await.expect_err("it does not save");
    let (work, record) = record::with_work().remove(0);
    let told = after_end(&work, record, &Next::Unasked);
    assert!(
        told.contains("went on at two") && told.contains(&why),
        "{told}"
    );
}

fn seed_feedback_export(fleet: &Fleet, machine_name: &str, script_snippet: &str) {
    let db_dir = fleet.home(machine_name).join(".local/state/bcode/feedback");
    std::fs::create_dir_all(&db_dir).expect("feedback dir");
    std::fs::write(db_dir.join("feedback.db"), b"placeholder").expect("feedback db");
    let patched = BCODE.replace(
        "esac",
        &format!("\"feedback export-reports\")\n    {script_snippet} ;;\nesac"),
    );
    fleet.program(machine_name, "bcode", &patched);
}

fn sample_offline_export_json(title: &str, transcript: &str) -> String {
    serde_json::json!({
        "reports": [{
            "id": null,
            "at_ms": 5000,
            "delivery_id": "offline-turnover-1",
            "report": {
                "app": "bcode",
                "title": title,
                "what_happened": "queued offline before replacement"
            },
            "reporter": {
                "kind": "agent",
                "session_id": WORKS,
                "machine": "web"
            },
            "transcript": {
                "text": transcript,
                "bytes": transcript.len(),
                "truncated": false,
                "events": 1
            }
        }],
        "has_more": false
    })
    .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_replacement_preserves_offline_feedback_and_transcript_before_delete() {
    let sink = crate::feedback::test_support::TestFeedbackSink::install();
    let there = There::new("", Typed::default());
    there.fleet.write(
        "a",
        "fb.json",
        &sample_offline_export_json("turnover bug", "offline replacement transcript"),
    );
    seed_feedback_export(&there.fleet, "a", "cat \"$HOME/fb.json\"");

    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    there.fakes.changes();
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete a"]);

    let saved = sink.take();
    drop(sink);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].imported);
    assert_eq!(saved[0].report.title, "turnover bug");
    assert_eq!(saved[0].reporter.machine.as_deref(), Some("web"));
    assert_eq!(
        saved[0].transcript.as_ref().map(|t| t.text.as_str()),
        Some("offline replacement transcript")
    );
    let notes = Starts::here().notes();
    assert!(
        notes
            .iter()
            .all(|(_, text)| !text.contains("could not be fetched")),
        "{notes:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_replacement_warns_explicitly_when_feedback_collection_fails() {
    let _sink = crate::feedback::test_support::TestFeedbackSink::install();
    // 1. Post-handoff replacement where export emits valid-looking framed JSON then fails (exit 1).
    let there = There::new("", Typed::default());
    seed_feedback_export(
        &there.fleet,
        "a",
        "printf -- '--- bcode-feedback-export ---\\n{\"reports\":[],\"has_more\":false}\\n--- bcode-feedback-export-end ---\\n' >&2; exit 1",
    );
    assert_eq!(there.hands_over(now()).await, Ok(()));
    there.settles().await;
    there.fakes.changes();
    assert_eq!(there.hands_over(now()).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete a"]);
    let notes = Starts::here().notes();
    assert!(
        notes
            .iter()
            .any(|(_, text)| text.contains("feedback reports") && text.contains("lost")),
        "expected explicit feedback-loss warning in notes: {notes:?}"
    );

    // 2. Usage-limit replacement where export returns interrupted/truncated JSON.
    let _ = std::fs::remove_dir_all(record::directory());
    let resting = There::new("", Typed::default());
    let until_ms = (now() + 3600) * 1000;
    resting
        .fleet
        .write("a", "states", &format!("{WORKS} limit_wait\n"));
    resting.fleet.write(
        "a",
        "limits",
        &format!(
            "[{{\"continues_at_ms\":{until_ms},\"resets_at_ms\":{until_ms},\"session_id\":\"{WORKS}\"}}]\n"
        ),
    );
    seed_feedback_export(&resting.fleet, "a", "printf '{\"reports\":[{\"at_ms\":1'");
    assert_eq!(resting.hands_over(resting.ends - 60).await, Ok(()));
    assert_eq!(resting.fakes.changes(), ["delete a"]);
    let limit_notes = Starts::here().notes();
    assert!(
        limit_notes
            .iter()
            .any(|(_, text)| text.contains("feedback reports") && text.contains("lost")),
        "expected explicit feedback-loss warning on usage-limit replacement: {limit_notes:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unused_replacement_cleanup_collects_feedback_or_warns_before_delete() {
    let sink = crate::feedback::test_support::TestFeedbackSink::install();
    // 1. Unused replacement machine with valid offline feedback preserves it before deletion.
    let there = There::new("", Typed::default());
    there.hands_over(now()).await.expect("asked for");
    there.settles().await;
    there.fakes.changes();
    there.fleet.write("a", "states", "");
    there.fleet.write(
        "web-m2",
        "fb.json",
        &sample_offline_export_json("unused replacement bug", "unused vm transcript"),
    );
    seed_feedback_export(&there.fleet, "web-m2", "cat \"$HOME/fb.json\"");
    assert_eq!(there.hands_over(there.ends - 200).await, Ok(()));
    assert_eq!(there.fakes.changes(), ["delete web-m2"]);
    let saved = sink.take();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].report.title, "unused replacement bug");
    assert_eq!(
        saved[0].transcript.as_ref().map(|t| t.text.as_str()),
        Some("unused vm transcript")
    );

    // 2. Unused replacement machine whose feedback export fails warns explicitly before deletion.
    let _ = std::fs::remove_dir_all(record::directory());
    let broken = There::new("", Typed::default());
    broken.hands_over(now()).await.expect("asked for");
    broken.settles().await;
    broken.fakes.changes();
    broken.fleet.write("a", "states", "");
    seed_feedback_export(&broken.fleet, "web-m2", "echo 'corrupt db' >&2; exit 1");
    assert_eq!(broken.hands_over(broken.ends - 200).await, Ok(()));
    assert_eq!(broken.fakes.changes(), ["delete web-m2"]);
    let notes = Starts::here().notes();
    assert!(
        notes
            .iter()
            .any(|(_, text)| text.contains("feedback reports") && text.contains("lost")),
        "expected explicit feedback-loss warning on unused replacement cleanup: {notes:?}"
    );
    let remaining = sink.take();
    drop(sink);
    assert_eq!(remaining.len(), 0);
}
