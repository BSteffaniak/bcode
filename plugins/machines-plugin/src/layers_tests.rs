//! Machines that have a layer from before its script changed.
use super::queue_tests::{change, homes, left, start, tasks};
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Fakes, machine},
    fleet::Fleet,
    placement::starts::State,
};

const NOTES: &str = ".local/state/bcode/machine-layers";

/// One layer, `tool`, with this script.
fn settings(run: &str, more: &str) -> Settings {
    Settings::of(&format!(
        "inherit = false\nprofile = \"dev\"\n{more}\n[layers.tool]\nrun = '{run}'\n\
         [profiles.dev]\nlayers = [\"tool\"]"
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
    let settings = Settings::of(
        "inherit = false\nprofile = \"dev\"\n[layers.tool]\nrun = \"echo tool >>ran\"\n\
         [layers.web]\nneeds = [\"tool\"]\nrun = \"echo web >>ran\"\n\
         [profiles.dev]\nlayers = [\"web\"]",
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

    // With more, it goes on where it was.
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
            assert_eq!(tries, 0, "{note}");
            assert!(!note.contains("memory"), "{note}");
        }
        later();
    }
    // That could go on without end.
    for tries in 1..=2 {
        let (tried, note) = settles().await;
        assert_eq!((tried, ran(&fleet).lines().count()), (tries, 4));
        assert!(
            note.contains("it was cut off four times in a row"),
            "{note}"
        );
        assert!(
            note.contains("`bcode machine apply web --with tool`"),
            "{note}"
        );
        later();
    }
    assert!(
        !Starts::here().need_care(now()),
        "the user has to see to it"
    );
    fleet.write("web", "enough", "");
    for words in [
        &["apply", "web", "--with", "tool"][..],
        &["queue", "start", "web"],
    ] {
        assert_eq!(does_with(&settings, &fakes, words).await, Ok(()));
    }
    assert_eq!(tasks(&fleet, "web"), "Do it.\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_whose_connection_ends_is_no_failed_try() {
    use crate::setup::breaks::{Breaks, Fault, NOW};
    let (fleet, fakes) = made("");
    let run = "echo ran >>ran; while [ ! -e enough ]; do sleep 0.1; done";
    let settings = settings(run, "");
    let ends = async {
        while ran(&fleet).is_empty() {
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
        fleet.write("web", "enough", "");
    };
    let (settled, ()) = tokio::join!(does_with(&settings, &fakes, &["settle"]), ends);
    NOW.set(None);
    assert_eq!(settled, Ok(()));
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
