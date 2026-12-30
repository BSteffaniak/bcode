//! Machines that have a layer from before its script changed.
use super::queue_tests::{change, homes, left, start, tasks};
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Fakes, machine},
    fleet::Fleet,
    placement::starts::{MOST_TRIES, State},
};

const NOTES: &str = ".local/state/bcode/machine-layers";

/// One layer, `tool`, with this script.
fn settings(run: &str, more: &str) -> Settings {
    Settings::of(&format!(
        "inherit = false\nprofile = \"dev\"\n{more}\n[layers.tool]\nrun = '{run}'\n\
         [profiles.dev]\nlayers = [\"tool\"]"
    ))
}

/// A machine for a task with these layers, and a kind of machine that has the last one.
fn settings_of(layers: &str) -> Settings {
    Settings::of(&format!(
        "inherit = false\nprofile = \"dev\"\n{layers}\n[profiles.dev]\nlayers = [\"web\"]"
    ))
}

const RUNS: &str = "echo ran >>ran";

/// A machine for a task, which is to be set up. What it notes of the layer is this, if anything.
fn made(noted: &str) -> (Fleet, Fakes) {
    let fleet = homes(["web"]);
    if !noted.is_empty() {
        std::fs::create_dir_all(fleet.home("web").join(NOTES)).expect("notes");
        fleet.write("web", &format!("{NOTES}/tool"), noted);
    }
    left("web", State::Made, |start| {
        start.set_up = Some(SetUp {
            record: Some(Record {
                profile: Some("dev".to_owned()),
                ..Record::default()
            }),
            ..SetUp::default()
        });
        start.wanted.as_mut().expect("wanted").no_setup = false;
    });
    let mut fakes = fleet.fakes();
    fakes.plugins.get_mut("one").expect("one").machines = vec![machine("web", "web")];
    (fleet, fakes)
}

fn ran(fleet: &Fleet) -> String {
    std::fs::read_to_string(fleet.home("web").join("ran")).unwrap_or_default()
}

/// Which of its layers are noted to be outdated.
fn outdated() -> Vec<String> {
    let record = record::load("one", &machine("web", "web")).expect("record");
    record.outdated_layers
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_of_an_older_script_holds_up_no_task() {
    // One that was finished on an outdated one is outdated too.
    for noted in ["older\n", "was older\n"] {
        let (fleet, fakes) = made(noted);
        let settings = settings(RUNS, "");
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        assert_eq!(tasks(&fleet, "web"), "Do it.\n");
        assert_eq!(ran(&fleet), "", "it was built again first");
        let told = "the layer tool is outdated; `bcode machine apply web --with tool` brings that up \
                    to date";
        let providers = fakes.providers();
        let one = One {
            provider: providers.all().await[0],
            machine: machine("web", "web"),
            named: true,
        };
        let status = overview::look_at(one, look::LIMIT).await;
        assert_eq!(status.outdated.as_deref(), Some(told));

        // Whoever asks for it has it at once.
        let words = ["apply", "web", "--with", "tool"];
        assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
        assert_eq!(ran(&fleet), "ran\n");
        assert_eq!(outdated(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_of_another_repository_is_missing() {
    let repositories = "export GIT_AUTHOR_NAME=me GIT_AUTHOR_EMAIL=me@example.com
        export GIT_COMMITTER_NAME=me GIT_COMMITTER_EMAIL=me@example.com
        git init -q one/tool; git -C one/tool commit -q --allow-empty -m one
        git clone -q one/tool two/tool; git -C two/tool commit -q --allow-empty -m two
        git init -q three/tool; git -C three/tool commit -q --allow-empty -m three
        git clone -q \"$PWD/one/tool\" tool";
    for (from, layer_ran, origin) in [
        ("one", "", "one"),
        ("two", "ran\n", "two"),
        // Nothing there can become that one, and nobody but the user removes what is there.
        ("three", "", "one"),
    ] {
        let (fleet, fakes) = made("older\n");
        let home = fleet.home("web");
        let sh = |script: &str| {
            let mut sh = std::process::Command::new("sh");
            let output = sh.args(["-ec", script]).current_dir(&home).output();
            let output = output.expect("sh");
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).expect("text")
        };
        sh(repositories);
        let settings = Settings::of(&format!(
            "inherit = false\nprofile = \"dev\"\n[layers.tool]\nrun = \"echo ran >>../ran\"\n\
             repository = \"{}/{from}/tool\"\n[profiles.dev]\nlayers = [\"tool\"]",
            home.display()
        ));
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        assert_eq!(ran(&fleet), layer_ran, "{from}");
        assert_eq!(outdated().len(), usize::from(from == "one"), "{from}");
        assert_eq!(tasks(&fleet, "web").is_empty(), from == "three", "{from}");
        let has = sh("git -C tool remote get-url origin");
        assert!(has.ends_with(&format!("/{origin}/tool\n")), "{from}: {has}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_that_is_missing_or_has_to_be_current_comes_before_the_task() {
    for (noted, more) in [("", ""), ("older\n", "outdated_layers = \"wait\"")] {
        let (fleet, fakes) = made(noted);
        let settings = settings("[ ! -e tasks ] && echo ran >>ran", more);
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        assert_eq!(ran(&fleet), "ran\n");
        assert_eq!(tasks(&fleet, "web"), "Do it.\n");
        assert_eq!(outdated(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_layer_on_an_outdated_one_runs_now_and_once_more_after_that() {
    let (fleet, fakes) = made("older\n");
    let settings = settings_of(
        "[layers.tool]\nrun = \"echo tool >>ran\"\n\
         [layers.web]\nneeds = [\"tool\"]\nrun = \"echo web >>ran\"",
    );
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!(
        (&*ran(&fleet), &*tasks(&fleet, "web")),
        ("web\n", "Do it.\n")
    );
    assert_eq!(outdated(), ["tool", "web"]);
    let words = ["apply", "web", "--with", "web"];
    for _ in 0..2 {
        assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
        assert_eq!(ran(&fleet), "web\ntool\nweb\n");
        assert_eq!(outdated(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_layer_that_fails_on_an_outdated_one_has_that_brought_up_to_date() {
    for (tool, tries, ran_there) in [
        ("touch new", 0, "web\ntool\nweb\n"),
        // Without an end it does not repeat that.
        (":", 1, "web\ntool\nweb\n"),
    ] {
        let (fleet, fakes) = made("older\n");
        let settings = settings_of(&format!(
            "[layers.tool]\nrun = \"echo tool >>ran; {tool}\"\n\
             [layers.web]\nneeds = [\"tool\"]\nrun = \"echo web >>ran; [ -e new ]\""
        ));
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        assert_eq!(ran(&fleet), ran_there);
        let starts = Starts::here().read().starts;
        assert_eq!(starts.iter().map(|start| start.tries).max(), Some(tries));
        assert_eq!(tasks(&fleet, "web").is_empty(), tries > 0);
        assert_eq!(outdated(), Vec::<String>::new());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_without_its_whole_checkout_is_missing() {
    let (fleet, fakes) = made("older\n");
    let home = fleet.home("web");
    let address = home.join("from/web");
    let sh = std::process::Command::new("sh")
        .args([
            "-ec",
            // One in place of Git, after whose first clone the machine stops.
            "mkdir shim; echo 'PATH=$HOME/shim:$PATH' >>.profile
            printf '#!/bin/sh\\n%s \"$@\" || exit\\ncase \" $* \" in *\" clone \"*) %s ;; esac\\n' \\
                \"$(command -v git)\" \\
                '[ -e cloned ] || { touch cloned; kill -TERM $PPID; }' >shim/git
            chmod +x shim/git; git init -q from/web; cd from/web
            git -c user.name=me -c user.email=me@example.com commit -q --allow-empty -m one",
        ])
        .current_dir(&home)
        .status();
    assert!(sh.expect("sh").success());
    let settings = settings_of(&format!(
        "[layers.web]\nrun = \"echo ran >>../ran\"\nrepository = \"{}\"",
        address.display()
    ));
    fleet.write("web", &format!("{NOTES}/web"), "older\n");
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!((&*ran(&fleet), start("web").cuts), ("", 1));
    later();
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!(ran(&fleet), "ran\n");
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");

    // It is of no use without, though it was finished.
    std::fs::remove_dir_all(home.join("web")).expect("checkout");
    let words = ["apply", "web", "--with", "web"];
    assert_eq!(does_with(&settings, &fakes, &words).await, Ok(()));
    assert_eq!(ran(&fleet), "ran\nran\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_waits_for_another_that_makes_a_layer_has_it_then() {
    let (fleet, fakes) = made("");
    let home = fleet.home("web");
    let mut git = std::process::Command::new("git");
    let git = git.args(["init", "-q", "from/web"]).current_dir(&home);
    assert!(git.status().expect("git").success());
    let settings = settings_of(&format!(
        "[layers.web]\nrun = \"echo ran >>../ran; sleep 1\"\nrepository = \"{}\"",
        home.join("from/web").display()
    ));
    let mut others = fleet.fakes();
    others.plugins.get_mut("one").expect("one").machines = vec![machine("web", "web")];
    let words = ["apply", "web", "--with", "web"];
    let both = tokio::join!(
        does_with(&settings, &fakes, &words),
        does_with(&settings, &others, &words)
    );
    assert_eq!(both, (Ok(()), Ok(())));
    assert_eq!(ran(&fleet), "ran\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pack_is_not_unpacked_again_once_a_layer_has_begun() {
    let (fleet, fakes) = made("");
    let settings = settings("exit 1", "");
    let (_, layers) = wanted_layers(&settings, Some("dev"), Vec::new()).expect("layers");
    let providers = fakes.providers();
    let one = providers.all().await[0];
    let machine = machine("web", "web");
    let begun = async || layers::have_begun(one, &machine, &layers).await;
    assert_eq!(begun().await, Ok(false));
    std::fs::create_dir_all(fleet.home("web").join(NOTES)).expect("notes");
    fleet.write("web", &format!("{NOTES}/other"), "key\n");
    assert_eq!(begun().await, Ok(false));
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!(begun().await, Ok(true));
}

/// So much time went by that it may be tried again.
fn later() {
    change("web", |start| start.tried = start.tried.saturating_sub(100));
}

/// The machine has 8 GB, and tells what the test says of that.
fn sees_memory(fleet: &Fleet, fakes: &mut Fakes) {
    std::fs::create_dir(fleet.home("web").join("proc")).expect("proc");
    let one = fakes.plugins.get_mut("one").expect("one");
    let proc = fleet.home("web").join("proc").display().to_string();
    let sees =
        format!("BCODE_PROC='{proc}' BCODE_CGROUP='{proc}'; export BCODE_PROC BCODE_CGROUP; ");
    one.reach[1].insert_str(0, &sees);
    fleet.write(
        "web",
        "proc/meminfo",
        "MemTotal: 8000000 kB\nSwapTotal: 0 kB\n",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_for_which_memory_ran_out_is_not_begun_again_on_that_size() {
    let (fleet, mut fakes) = made("");
    sees_memory(&fleet, &mut fakes);
    fleet.write("web", "proc/vmstat", "oom_kill 3\n");
    // Some print the title of the window, without a line break.
    let profile = fleet.home("web").join(".profile");
    let usual = std::fs::read_to_string(&profile).unwrap_or_default();
    fleet.write("web", ".profile", &format!("{usual}\nprintf title\n"));
    // As a build tool does whose compiler was killed.
    let killed = "echo ran >>ran; [ -e enough ] || { echo \"oom_kill 4\" >proc/vmstat; exit 101; }";
    let settings = settings(killed, "");
    for _ in 0..4 {
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        later();
    }
    assert_eq!(ran(&fleet), "ran\n", "it runs once");
    assert_eq!(tasks(&fleet, "web"), "");
    let told = start("web").note.expect("note");
    let says = "memory ran out on web, which has 8.2 GB. It is not tried again until the machine has more \
                memory. `bcode machine size web SIZE` gives it more";
    assert!(told.contains(says), "{told}");
    for command in ["apply web --with tool --again", "queue start web"] {
        let command = format!("`bcode machine {command}`");
        assert!(told.contains(&command), "{told}");
    }

    // With more, it goes on where it was.
    fleet.write("web", ".profile", &usual);
    fleet.write("web", "enough", "");
    let go_on = ["queue", "start", "web"];
    assert!(does_with(&settings, &fakes, &go_on).await.is_err());
    fleet.write(
        "web",
        "proc/meminfo",
        "MemTotal: 16000000 kB\nSwapTotal: 0 kB\n",
    );
    assert_eq!(does_with(&settings, &fakes, &go_on).await, Ok(()));
    assert_eq!(ran(&fleet), "ran\nran\n");
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
    assert_eq!(outdated(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_that_is_ended_from_outside_is_no_failed_try() {
    let (fleet, mut fakes) = made("");
    sees_memory(&fleet, &mut fakes);
    // Something was killed for want of memory too.
    let run = "echo ran >>ran; echo \"oom_kill 9\" >proc/vmstat; [ -e enough ] || kill -TERM $$";
    let settings = settings(run, "");
    let settles = async || {
        fleet.write("web", "proc/vmstat", "oom_kill 0\n");
        assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
        let start = start("web");
        (start.tries, start.note.expect("note"))
    };
    for times in 1..=4 {
        // The second one comes too early.
        for _ in 0..2 {
            let (tries, note) = settles().await;
            assert_eq!(ran(&fleet).lines().count(), times);
            assert_eq!(tries, if times < 4 { 0 } else { MOST_TRIES }, "{note}");
            assert!(!note.contains("memory ran out"), "{note}");
            let is_over = note.contains("It was cut off four times in a row");
            assert_eq!(is_over, times == 4, "{note}");
        }
        later();
    }
    // That could go on without end.
    settles().await;
    assert_eq!(ran(&fleet).lines().count(), 4);
    fleet.write("web", "enough", "");
    for words in [
        &["apply", "web", "--with", "tool"][..],
        &["queue", "start", "web"],
    ] {
        assert_eq!(does_with(&settings, &fakes, words).await, Ok(()));
    }
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
}

/// Settle, and lose the connection for good once the layer has begun so many times. That `goes_on`
/// lets it end.
async fn settles_until(times: usize, goes_on: &str, on: (&Settings, &Fleet, &Fakes)) {
    use crate::setup::breaks::{Breaks, Fault, NOW};
    let (settings, fleet, fakes) = on;
    let ends = async {
        while ran(fleet).lines().count() < times {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // From now on no answer arrives, and the first one is that of the layer.
        NOW.set(Some(Breaks {
            fault: Some(Fault::Unanswered),
            at: 0,
            lasts: 1000,
            on: None,
            steps: 1,
            homes: fleet.home("web"),
            gone: Vec::new(),
            did: Vec::new(),
        }));
        fleet.write("web", goes_on, "");
    };
    let (settled, ()) = tokio::join!(does_with(settings, fakes, &["settle"]), ends);
    NOW.set(None);
    assert_eq!(settled, Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_whose_connection_ends_is_no_failed_try() {
    let (fleet, fakes) = made("");
    let run = "echo ran >>ran; while [ ! -e enough ]; do sleep 0.1; done";
    let settings = settings(run, "");
    settles_until(1, "enough", (&settings, &fleet, &fakes)).await;
    let start = start("web");
    let note = start.note.expect("note");
    assert!(
        note.contains("the layer tool did not finish: the connection ended"),
        "{note}"
    );
    assert_eq!(start.tries, 0);

    // It was finished there meanwhile.
    later();
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!(ran(&fleet), "ran\n");
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
}

/// It writes to a connection that is gone, and fails for that.
#[tokio::test(flavor = "multi_thread")]
async fn a_layer_that_fails_as_its_connection_ends_is_not_begun_without_end() {
    let (fleet, fakes) = made("");
    let run = "echo ran >>ran; while [ ! -e gone ]; do sleep 0.1; done; rm gone; exit 141";
    let settings = settings(run, "");
    for times in 1..=4 {
        settles_until(times, "gone", (&settings, &fleet, &fakes)).await;
        // The machine goes on after the connection has ended.
        while fleet.home("web").join("gone").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        later();
    }
    assert_eq!(does_with(&settings, &fakes, &["settle"]).await, Ok(()));
    assert_eq!(ran(&fleet).lines().count(), 4);
    assert_eq!(start("web").tries, MOST_TRIES);
}
