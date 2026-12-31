//! Machines that are used again.
use super::place_tests::{seller, size};
use super::several_tests::does_with;
use super::*;
use crate::{
    find::tests::{Fake, Fakes},
    fleet::{Fleet, git, ps},
    placement::{
        limits::Commitment,
        starts::{Start, State},
    },
};
use std::os::unix::process::CommandExt as _;

const WEB: &str = "https://github.com/me/web";
/// Tells one session, whose state is in a file, and takes tasks.
const BCODE: &str = r#"#!/bin/sh
state=$(cat "$HOME/state" 2>/dev/null)
id=6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10
case "$*" in
"session list --all-directories --with-status --json") echo '{"catalog_status":"loaded"}' ;;
"session list --all-directories --json")
    [ -z "$state" ] || echo "{\"parent_id\":null,\"id\":\"$id\",\"updated_at_ms\":1000}" ;;
"session activity $id") printf '%s\t["%s"]\n' "$id" "$state" ;;
"session limits --json") echo '[]' ;;
esac
"#;

/// Tells the terminals of programs from one file, and all programs from another.
const PS: &str = "case \"$*\" in *-A*) cat \"$HOME/all\" ;; *) cat \"$HOME/programs\" ;; esac";
/// What a machine wrote down when it was new.
const NOTED: &str = ".local/state/bcode/programs";
/// What runs on one that is idle: the system, Bcode with an agent that is done, which a program of
/// another name started, and a zombie.
const RUNS: &str = "    1     0 /sbin/init\n    2     0 [kthreadd]\n    3     2 [kworker/0:1]\n   \
                    10     1 sshd: me@notty\n   20     1 /home/me/.local/bin/bcode server\n   \
                    21    20 node /opt/tool serve --stdio\n   22    21 /opt/tool-x serve --stdio\n   \
                    23     1 [cargo] <defunct>\n";

/// Machines that a start without a name made for the project, idle and with everything pushed.
struct Idle {
    fleet: Fleet,
}

impl Idle {
    fn new<const N: usize>(names: [&'static str; N]) -> Self {
        let mut fleet = Fleet::new(names);
        let mut reach = std::mem::take(&mut fleet.fake.reach);
        for word in &mut reach {
            let with = "BCODE_PROC=\"$HOME/proc\"; export BCODE_PROC HOME";
            *word = word.replace("export HOME", with);
        }
        let machines = std::mem::take(&mut fleet.fake.machines);
        fleet.fake = Fake {
            machines,
            reach,
            ..seller(vec![size("a", 4, 0.1)])
        }
        .offering(&[Ability::Create, Ability::Extend, Ability::Stop]);
        let server = fleet.home(names[0]).join("../server");
        std::fs::create_dir_all(&server).expect("directory");
        git(&server, &["init", "-q", "-b", "main"]);
        git(&server, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let idle = Self { fleet };
        for name in names {
            idle.fleet.program(name, "bcode", BCODE);
            for directory in [".local/state/bcode", "proc/21", "proc/22", "proc/40"] {
                let directory = idle.fleet.home(name).join(directory);
                std::fs::create_dir_all(directory).expect("directory");
            }
            idle.fleet.program(name, "ps", &ps(PS));
            idle.fleet.write(name, "programs", "?\n");
            idle.fleet.write(name, "all", RUNS);
            idle.fleet
                .write(name, NOTED, "/sbin/init\nsshd: me@notty\n");
            for agent in ["21", "22"] {
                let file = format!("proc/{agent}/environ");
                idle.fleet.write(name, &file, "HOME=/home/me\0");
            }
            let home = idle.fleet.home(name);
            git(&home, &["clone", "-q", "../server", "web"]);
            Self::known(name, |_, _| {});
        }
        idle
    }

    /// Note what this computer knows of a machine.
    fn known(name: &str, change: impl FnOnce(&mut Record, &mut Start)) {
        let starts = Starts::here();
        if let Some(before) = starts.of_machine("one", name) {
            let file = starts.directory().join(format!("{}.json", before.id));
            std::fs::remove_file(file).expect("removed");
        }
        let mut record = Record {
            name: Some(name.to_owned()),
            origin: Some(WEB.to_owned()),
            ..Record::default()
        };
        let mut start = Start {
            commitment: Commitment {
                provider: "one".to_owned(),
                awake: vec![(now() - 60, now() + 3 * 3600)],
                hour: Some(0.1),
                asleep: Some(0.0),
                unit: "USD".to_owned(),
                keeps_disk: true,
                ..Commitment::default()
            },
            state: State::Done,
            machine: Some(name.to_owned()),
            size: Some("a".to_owned()),
            is_unnamed: true,
            ends: Some("stops".to_owned()),
            until: Some(now() + 3 * 3600),
            ..Start::new(name, now() - 60)
        };
        change(&mut record, &mut start);
        std::fs::create_dir_all(record::directory()).expect("directory");
        let file = record::file_in(&record::directory(), "one", name);
        std::fs::write(file, serde_json::to_string(&record).expect("record")).expect("written");
        drop(starts.reserve(0, |_| ((), Some(start))).expect("written"));
    }

    fn write(&self, name: &str, file: &str, text: &str) {
        self.fleet.write(name, file, text);
    }

    fn fakes(&self) -> Fakes {
        self.fleet.fakes()
    }
}

/// What `task` or `open` with these flags gets for the project.
async fn gets(settings: &str, fakes: &Fakes, words: &[&str]) -> Result<Got, String> {
    let words = [&["machine", "open"], words].concat();
    let Some(Operation::Open(open)) = Cli::try_parse_from(words).expect("words").command else {
        panic!("it opens");
    };
    let settings = Settings::of(&format!("inherit = false\n{settings}"));
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let providers = fakes.providers();
    let new = Create {
        fresh: open.fresh,
        origin: Some(WEB.to_owned()),
        may_reuse: true,
        no_setup: true,
        ..Create::default()
    };
    let made = Box::pin(make(&client, &providers, &settings, new)).await?;
    let Outcome::Made(made) = made else {
        return Err("it waits".to_owned());
    };
    Ok(Got {
        name: made.machine.name,
        is_again: made.is_again,
        _claim: made.claim,
    })
}

struct Got {
    name: String,
    is_again: bool,
    _claim: Option<Claim>,
}

impl Got {
    fn again(&self) -> Option<&str> {
        self.is_again.then_some(&*self.name)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_machine_is_used_again_and_never_by_two_tasks() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    let (one, other) = tokio::join!(gets("", &fakes, &[]), gets("", &fakes, &[]));
    let (one, other) = (one.expect("one"), other.expect("other"));
    let again = [one.again(), other.again()];
    assert_eq!(again.iter().flatten().collect::<Vec<_>>(), [&"web-1"]);
    let made = fakes.changes();
    assert!(
        made.len() == 1 && made[0].starts_with("create web-2"),
        "{made:?}"
    );
    // The new one is not taken for an idle one either, until its task has begun.
    let third = gets("", &fakes, &[]).await.expect("third");
    assert_eq!((third.again(), &*third.name), (None, "web-3"));
    drop((one, other));
    fakes.changes();
    let next = gets("", &fakes, &[]).await.expect("next");
    assert_eq!(next.again(), Some("web-1"));
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

/// What makes a machine that is idle otherwise one that is left alone, and how that is told.
type Reason = (&'static str, fn(&Idle));

/// One more program runs there.
fn runs(idle: &Idle, program: &str) {
    idle.write("web-1", "all", &format!("{RUNS}{program}\n"));
}

#[test]
fn a_machine_tells_what_was_started_since_it_was_new() {
    let home = tempfile::tempdir().expect("home");
    let does = |what: &str| {
        let script = format!(
            "tell() {{ echo \"$*\"; }}\n{}\n{what}",
            include_str!("programs.sh")
        );
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("HOME", home.path())
            .env_remove("XDG_STATE_HOME")
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    };
    assert_eq!(does("programs"), "programs\n", "it was never noted");
    does("note_programs");
    // Other tests start programs too, but none of this name.
    assert!(!does("programs").contains("bench-of-this-test"));
    // A shell with another name, as a copy of a program need not run. It ends with its input.
    let mut bench = std::process::Command::new("sh")
        .arg0(home.path().join("bench-of-this-test"))
        .args(["-c", "read -r _"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("bench");
    let told = does("programs");
    bench.wait().expect("ended");
    assert!(told.contains("program bench-of-this-test\n"), "{told}");
}

fn reasons() -> [Reason; 18] {
    [
        ("an agent works there", |idle| {
            idle.write("web-1", "state", "queued");
        }),
        ("an agent works there", |idle| {
            idle.write("web-1", "state", "input_wait");
        }),
        ("did not tell everything", |idle| {
            idle.write("web-1", "state", "unknown");
        }),
        ("a terminal is open there", |idle| {
            idle.write("web-1", "programs", "?\npts/0\n");
        }),
        ("a program runs there: bench", |idle| {
            runs(idle, "40 1 ./bench --all");
        }),
        // An agent that is done did not end it.
        ("a program runs there: bench", |idle| {
            runs(idle, "40 22 /home/me/web/bench --all");
        }),
        ("a program runs there: cargo", |idle| {
            runs(idle, "40 20 cargo bench");
            idle.write("web-1", "proc/40/environ", "A=1\0BCODE_SESSION_ID=x\0");
        }),
        ("nobody knows which programs run there", |idle| {
            std::fs::remove_file(idle.fleet.home("web-1").join(NOTED)).expect("removed");
        }),
        ("1 uncommitted file in ~/web/.claude/worktrees/x", |idle| {
            let web = idle.fleet.home("web-1").join("web");
            git(&web, &["worktree", "add", "-q", ".claude/worktrees/x"]);
            idle.write("web-1", "web/.claude/worktrees/x/new", "text");
            idle.write("web-1", "web/.git/info/exclude", ".claude\n");
        }),
        ("1 uncommitted file in ~/web", |idle| {
            idle.write("web-1", "web/new", "text");
        }),
        ("1 unpushed commit in ~/web", |idle| {
            let web = idle.fleet.home("web-1").join("web");
            git(&web, &["commit", "-q", "--allow-empty", "-m", "two"]);
        }),
        ("1 stash in ~/web", |idle| {
            let web = idle.fleet.home("web-1").join("web");
            idle.write("web-1", "web/a", "1");
            git(&web, &["add", "a"]);
            git(&web, &["stash", "-q"]);
        }),
        ("you named it", |_| {
            Idle::known("web-1", |_, start| start.is_unnamed = false);
        }),
        ("not known to have what the work needs", |_| {
            Idle::known("web-1", |_, start| start.size = None);
        }),
        ("set up in another way", |_| {
            Idle::known("web-1", |record, _| record.with = vec!["tools".to_owned()]);
        }),
        ("set up in another way", |_| {
            Idle::known("web-1", |record, _| {
                record.instructions = vec!["Only for that task.".to_owned()];
            });
        }),
        ("set up in another way", |_| {
            Idle::known("web-1", |record, _| {
                record.agent.model = Some("other".to_owned());
            });
        }),
        ("connection", |idle| idle.write("web-1", "unreachable", "")),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_somebody_may_need_is_left_alone() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    let told = async || {
        let settings = Settings::of("need = { processors = 2 }");
        let providers = fakes.providers();
        let answers = crate::find::asked(&providers).await;
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let fresh = Fresh::default();
        let sought = seek(
            &client,
            &providers,
            &settings,
            Fresher {
                fresh: &fresh,
                is_agents: false,
                is_alone: false,
            },
            None,
            Some(WEB),
            None,
        );
        let search = sought.await.expect("sought").search;
        let mut again = Again::new(&answers, None, Some("github.com/me/web"));
        again.told(&search, &fresh).await
    };
    assert!(
        told()
            .await
            .contains("web-1 is idle, and everything there is pushed")
    );
    let home = idle.fleet.home("web-1");
    for (why, change) in reasons() {
        change(&idle);
        let told = told().await;
        if why != "connection" {
            assert!(told.contains(why), "{why}: {told}");
        }
        assert!(
            told.starts_with("no machine of this project is idle: web-1: "),
            "{told}"
        );
        // As it was.
        let web = home.join("web");
        std::fs::remove_dir_all(&web).expect("removed");
        git(&home, &["clone", "-q", "../server", "web"]);
        idle.write("web-1", "state", "");
        idle.write("web-1", "programs", "?\n");
        idle.write("web-1", "all", RUNS);
        idle.write("web-1", NOTED, "/sbin/init\nsshd: me@notty\n");
        let _ = std::fs::remove_file(home.join("unreachable"));
        Idle::known("web-1", |_, _| {});
    }
    assert!(told().await.contains("web-1 is idle"));
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_runs_there_keeps_other_tasks_away() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    let runs = async {
        let words = ["run", "web-1", "touch began; sleep 4"];
        does_with(&Settings::default(), &fakes, &words).await
    };
    let looks = async {
        while !idle.fleet.home("web-1").join("began").exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // As another computer sees it, which only has the mark on the machine.
        let script = crate::again::script();
        let output = std::process::Command::new("sh")
            .args(["-c", &script])
            .env("HOME", idle.fleet.home("web-1"))
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    idle.fleet.home("web-1").join("bin").display()
                ),
            )
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    };
    let (ran, told) = tokio::join!(runs, looks);
    assert_eq!(ran, Ok(()));
    assert!(told.contains("\ncommand "), "{told}");
    let next = gets("", &fakes, &[]).await.expect("next");
    assert_eq!(next.again(), Some("web-1"), "its mark went with it");
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_flags_and_marks_decide_about_using_machines_again() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    let again = async |settings: &str, words: &[&str]| {
        let got = gets(settings, &fakes, words).await.expect("made");
        got.again().map(str::to_owned)
    };
    let yes = Some("web-1".to_owned());
    assert_eq!(again("", &["--new"]).await, None);
    assert_eq!(again("reuse = false", &[]).await, None);
    let profile = "[profiles.fast]\nreuse = false";
    assert_eq!(again(profile, &["--profile", "fast"]).await, None);
    assert_eq!(again("[profiles.fast]", &["--profile", "fast"]).await, None);
    assert_eq!(again(profile, &[]).await, yes);

    let settings = Settings::default();
    Idle::known("web-1", |_, start| start.is_unnamed = false);
    assert_eq!(again("", &[]).await, None, "somebody named it");
    let marks = ["reuse", "web-1"];
    assert_eq!(does_with(&settings, &fakes, &marks).await, Ok(()));
    assert_eq!(again("", &[]).await, yes);
    let marks = ["reuse", "web-1", "--never"];
    assert_eq!(does_with(&settings, &fakes, &marks).await, Ok(()));
    assert_eq!(again("", &[]).await, None);

    Idle::known("web-1", |record, _| {
        record.origin = Some(format!("{WEB}-other"));
    });
    assert_eq!(again("", &[]).await, None, "it has another project");
}

/// A target with this limit.
fn near(limit: &str) -> String {
    format!(
        "target = \"near\"\n[placement]\nwhen_full = \"fail\"\n\
         [placement.targets.near]\nprovider = \"one\"\nlimits = [{limit}]"
    )
}

fn at_near(_: &mut Record, start: &mut Start) {
    start.commitment.target = Some("near".to_owned());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_target_still_has_its_idle_machine() {
    let idle = Idle::new(["web-1"]);
    Idle::known("web-1", at_near);
    let fakes = idle.fakes();
    let one = near("{ most = 1, unit = \"machines\" }");
    let got = gets(&one, &fakes, &[]).await.expect("again");
    assert_eq!(got.again(), Some("web-1"));
    // While that is taken, there is nothing.
    let error = gets(&one, &fakes, &[]).await.err().expect("full");
    assert!(error.contains("the limit is 1 machines"), "{error}");
    assert_eq!(fakes.changes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_gets_the_time_that_the_task_needs_where_limits_allow_it() {
    let idle = Idle::new(["web-1"]);
    let short = |record: &mut Record, start: &mut Start| {
        at_near(record, start);
        start.commitment.awake = vec![(now() - 60, now() + 600)];
    };
    Idle::known("web-1", short);
    let fakes = idle.fakes();
    // An hour costs 0.1, so that two do not pass for this one, nor for a new one.
    let dear = near("{ most = 0.05, unit = \"USD\", per = \"month\" }");
    let error = gets(&dear, &fakes, &[]).await.err().expect("too dear");
    assert!(error.contains("0.05"), "{error}");
    let ends = Starts::here().of_machine("one", "web-1").expect("start");
    assert!(ends.commitment.ends() < now() + 700, "nothing is reserved");
    assert_eq!(fakes.changes(), Vec::<String>::new());

    let enough = near("{ most = 5, unit = \"USD\", per = \"month\" }");
    let got = gets(&enough, &fakes, &["--hours", "5"])
        .await
        .expect("again");
    assert_eq!(got.again(), Some("web-1"));
    assert_eq!(fakes.changes(), ["extend web-1 18000"]);
    drop(got);

    // Where it cannot get more, a new one is made.
    Idle::known("web-1", short);
    let mut fixed = Idle::new(["web-9"]);
    Idle::known("web-9", short);
    fixed.fleet.fake.told(Ability::Extend).missing = Some("it has no such thing".to_owned());
    let got = gets("", &fixed.fakes(), &["--provider", "one"]).await;
    assert_eq!(got.expect("new").again(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn time_that_a_machine_got_counts_though_it_is_not_used_after_all() {
    let idle = Idle::new(["web-1"]);
    Idle::known("web-1", |_, start| {
        start.commitment.awake = vec![(now() - 60, now() + 600)];
        start.ends = Some("sleeps".to_owned());
    });
    // It cannot be told its end.
    let in_the_way = ".local/state/bcode/ends.new/file";
    let home = idle.fleet.home("web-1");
    std::fs::create_dir_all(home.join(in_the_way)).expect("directory");
    let fakes = idle.fakes();
    let got = gets("", &fakes, &[]).await.expect("new");
    assert_eq!(got.again(), None);
    assert!(fakes.changes()[0].starts_with("extend web-1"));
    let ends = Starts::here().of_machine("one", "web-1").expect("start");
    assert!(ends.commitment.ends() > now() + 3000, "it costs that");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_sleeps_is_woken_only_when_no_other_will_do() {
    let mut idle = Idle::new(["s1", "s2", "s3", "s4", "awake"]);
    let names = ["s1", "s2", "s3", "s4"];
    let asleep = |_: &mut Record, start: &mut Start| {
        start.commitment.awake = vec![(now() - 7200, now() - 3600)];
        start.ends = Some("sleeps".to_owned());
    };
    for name in names {
        Idle::known(name, asleep);
    }
    for machine in &mut idle.fleet.fake.machines {
        if names.contains(&&*machine.name) {
            machine.state = MachineState::Stopped;
        }
    }
    idle.fleet.fake.asleep = names.to_vec();
    let fake = idle.fleet.fake.clone();
    idle.fleet.fake = fake.offering(&[Ability::Create]);
    let mut fakes = idle.fakes();
    let took = |name: &str| {
        idle.fleet
            .home(name)
            .join(".local/state/bcode/ends")
            .exists()
    };
    let first = gets("", &fakes, &[]).await.expect("awake");
    assert_eq!(first.again(), Some("awake"));
    // Three are looked at, and only the last of them has nothing of its own.
    for name in ["s1", "s2", "s3", "s4"] {
        idle.write(name, "web/new", "text");
    }
    let woken = || {
        names
            .into_iter()
            .filter(|name| idle.fleet.home(name).join("looked").exists())
    };
    for name in names {
        let looks = ps(&format!("touch \"$HOME/looked\"\n{PS}"));
        idle.fleet.program(name, "ps", &looks);
    }
    let new = gets("", &fakes, &[]).await.expect("new");
    assert_eq!((new.again(), woken().count()), (None, 3));
    for name in names {
        let start = Starts::here().of_machine("one", name).expect("start");
        assert!(!start.commitment.is_awake(now()), "it sleeps again");
        assert!(!took(name));
        std::fs::remove_file(idle.fleet.home(name).join("web/new")).expect("removed");
    }
    let again = gets("", &fakes, &[]).await.expect("woken");
    let name = again.again().expect("again").to_owned();
    assert!(names.contains(&&*name) && took(&name), "it knows its end");
    let start = Starts::here().of_machine("one", &name).expect("start");
    assert!(start.commitment.is_awake(now()));
    drop(again);

    // A place that is free comes before one that sleeps elsewhere.
    fakes.plugins.insert(
        "free",
        Fake {
            id: "free",
            ..seller(vec![size("f", 4, 0.0)])
        },
    );
    drop(first);
    Idle::known("awake", |_, start| start.is_unnamed = false);
    let free = gets("", &fakes, &[]).await.expect("free");
    assert_eq!(free.again(), None);
    assert!(
        fakes
            .asked()
            .contains(&"plugin.free create-once".to_owned())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_with_other_sign_ins_is_not_used_again() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    let none = ["--sign-in", "claude=none"];
    let new = gets("", &fakes, &none).await.expect("new");
    assert_eq!(new.again(), None, "it may have what the task must not have");
    drop(new);
    Idle::known("web-1", |record, _| {
        record.ways = [("claude".to_owned(), Vec::new())].into();
    });
    let usual = gets("", &fakes, &[]).await.expect("usual");
    assert_ne!(
        usual.again(),
        Some("web-1"),
        "it may lack what the task needs"
    );
    drop(usual);
    let same = gets("", &fakes, &none).await.expect("same");
    assert_eq!(same.again(), Some("web-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_with_another_claude_account_is_not_used_again() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    for its in [ClaudeSignIn::Broker, ClaudeSignIn::None] {
        Idle::known("web-1", |record, _| record.claude = Some(its));
        let usual = gets("", &fakes, &[]).await.expect("usual");
        assert_eq!(usual.again(), None, "the task did not ask for {its:?}");
    }
    let same = gets("", &fakes, &["--claude", "none"]).await.expect("same");
    assert_eq!(same.again(), Some("web-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_keeps_a_sign_in_it_must_not_have_is_not_used_again() {
    let idle = Idle::new(["web-1"]);
    let fakes = idle.fakes();
    Idle::known("web-1", |record, _| {
        let copy = crate::sign_ins::place::Placed::unfinished(crate::sign_ins::rules::Way::Copy);
        record.sign_ins = [("agent-key".to_owned(), copy)].into();
    });
    let place = ".config/bcode/machine/sign-ins/agent-key";
    let home = idle.fleet.home("web-1");
    std::fs::create_dir_all(home.join(place)).expect("directory");
    idle.write("web-1", &format!("{place}/remove"), "exit 1\n");
    let new = gets("", &fakes, &[]).await.expect("new");
    assert_eq!(new.again(), None);
    drop(new);
    idle.write("web-1", &format!("{place}/remove"), "exit 0\n");
    let again = gets("", &fakes, &[]).await.expect("again");
    assert_eq!(again.again(), Some("web-1"));
    assert!(!home.join(place).exists());
}
