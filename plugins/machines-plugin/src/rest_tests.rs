use super::*;
use crate::{
    cli::{Fresh, Task, give_task},
    find::tests::{Fake, Fakes, machine},
    placement::{
        limits::Commitment,
        starts::{Start, Starts, State},
    },
    work::Work,
};
use bcode_session_models::SessionId;
use std::{os::unix::fs::PermissionsExt as _, path::Path};

#[path = "sizing_tests.rs"]
mod sizing_tests;

const NOW: u64 = 1_800_000_000;
const HOUR: u64 = 60 * 60;
const NOTHING: [&str; 0] = [];
const WAITS: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10";
const OTHER: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11";

/// Stands in for a machine's Bcode, which tells what the files `states` and `limits` say.
const BCODE: &str = r#"#!/bin/sh
echo "$*" >>"$HOME/asked"
case "$1 $2 $4" in
"session list --with-status")
    [ -e "$HOME/status" ] || echo '"loaded"' >"$HOME/status"
    printf '{"catalog_status":%s,"sessions":[]}\n' "$(cat "$HOME/status")" ;;
"session list "*)
    while read -r id state parent; do
        if [ -n "$parent" ]; then parent="\"$parent\""; else parent=null; fi
        printf '{"parent_id":%s,"id":"%s","updated_at_ms":1}\n' "$parent" "$id"
    done <"$HOME/states" ;;
"session activity "*)
    while read -r id state _; do
        [ "$id" != "$3" ] || printf '%s\t["%s"]\n' "$id" "$state"
    done <"$HOME/states"
    [ "${4:-}" = --children ] || exit 0
    # One on each page.
    sed -n "s/^\([^ ]*\) \([a-z_]*\) $3$/\1 \2/p" "$HOME/states" | sort |
        awk -v after="${8:-}" 'after == "" || is_past; $1 == after { is_past = 1 }' >"$HOME/children"
    read -r id state <"$HOME/children" || exit 0
    printf '%s\t["%s"]\n' "$id" "$state"
    if [ "$(wc -l <"$HOME/children")" -gt 1 ]; then next=$id; else next=none; fi
    echo "coverage=\"complete\" next_after=$next observed_at_ms=1" ;;
"session limits "*) cat "$HOME/limits" ;;
"session start "*)
    # The agent takes its time.
    touch "$HOME/starting"
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        [ ! -e "$HOME/started" ] || break
        sleep 0.5
    done
    echo '{"session_id":"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a19"}' ;;
esac
"#;

/// The home directory of a machine, and what this computer remembers.
struct Runs(std::process::Child);

impl Drop for Runs {
    fn drop(&mut self) {
        self.0.kill().expect("ended");
        self.0.wait().expect("ended");
    }
}

struct There {
    directory: tempfile::TempDir,
}

impl There {
    fn new() -> Self {
        let there = Self {
            directory: tempfile::tempdir().expect("directory"),
        };
        std::fs::create_dir(there.home().join("bin")).expect("bin");
        there.program("bin/bcode", BCODE);
        there.program("bin/ps", &crate::fleet::ps("cat \"$HOME/programs\""));
        // Whatever the login shell of this computer sets, only these are found.
        there.program(
            "shell",
            "#!/bin/sh\nPATH=\"$HOME/bin:$PATH\"\nexport PATH\nexec sh -c \"$2\"\n",
        );
        there.program(
            ".local/state/bcode/work/save",
            "#!/bin/sh\necho saved >>\"$HOME/asked\"\ncat \"$HOME/unsaved\"\n",
        );
        there.write("programs", "?\n");
        there.write("unsaved", "");
        there.worked(0);
        there.waits_until(Some(NOW + HOUR));
        record::use_directory(there.home().join("records"));
        there
    }

    fn home(&self) -> &Path {
        self.directory.path()
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.home().join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("written");
    }

    fn program(&self, name: &str, text: &str) {
        self.write(name, text);
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(self.home().join(name), mode).expect("mode");
    }

    /// One session waits for a limit that is reset at this time.
    fn waits_until(&self, until: Option<u64>) {
        let at = until.map_or_else(|| "null".to_owned(), |until| format!("{until}000"));
        self.write("states", &format!("{WAITS} limit_wait\n{OTHER} idle\n"));
        self.write(
            "limits",
            &format!(
                r#"[{{"continues_at_ms":{},"limit":null,"resets_at_ms":{at},"session_id":"{WAITS}"}}]"#,
                format_args!("{}000", until.unwrap_or(NOW + HOUR))
            ),
        );
    }

    /// Its processors have worked for so many seconds.
    fn worked(&self, seconds: u64) {
        // Every system that Bcode runs on counts 100 in a second.
        let text = format!("cpu {seconds}00 0 0 999 0 0 0 0 0 0\ncpu0 1 1 1 1 1 1 1 1 1 1\n");
        self.write("proc/stat", &text);
    }

    /// Something that a shell there prints.
    fn told(&self, script: &str) -> String {
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("{}\n{script}", crate::again::marks())])
            .env("HOME", self.home())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.home().join("bin").display()),
            )
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    }

    /// For how long the commands of `bcode machine run` there have run.
    fn commands(&self) -> Vec<u64> {
        LookedOver::read(&self.told("marks")).commands
    }

    /// One that began so many seconds ago, for as long as this lives.
    fn runs(&self, ago: u64) -> Runs {
        let child = std::process::Command::new("sleep").arg("600").spawn();
        let child = Runs(child.expect("sleep"));
        let who = self.told(&format!("which_one {}", child.0.id()));
        assert_ne!(who.trim(), "");
        let began = crate::cli::now() - ago;
        self.mark(child.0.id(), &format!("{began} {who}"));
        child
    }

    fn mark(&self, process: u32, text: &str) {
        self.write(&format!(".local/state/bcode/uses/{process}"), text);
    }

    /// What Bcode there was asked since the last time, apart from what it only tells.
    fn asked(&self) -> Vec<String> {
        let path = self.home().join("asked");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .filter(|line| !line.starts_with("session "))
            .map(str::to_owned)
            .collect()
    }

    fn fakes(&self, disposable: bool) -> Fakes {
        let home = self.home().display();
        Fakes::new([(
            "one",
            Fake {
                machines: vec![machine("a", "web")],
                reach: vec![
                    "-c".to_owned(),
                    format!(
                        "HOME='{home}' SHELL='{home}/shell' BCODE_PROC='{home}/proc' \
                         BCODE_CGROUP='{home}/proc'; \
                         export HOME SHELL BCODE_PROC BCODE_CGROUP; \
                         unset XDG_STATE_HOME; eval \"$0\""
                    ),
                ],
                disposable,
                ..Fake::default()
            },
        )])
    }
}

fn record() -> Record {
    record::load("one", &machine("a", "web")).expect("record")
}

async fn look_at(fakes: &Fakes, now: u64) -> Vec<String> {
    let (looked, asked) = look_with(fakes, &Settings::default(), now).await;
    looked.expect("looked");
    asked
}

async fn look_with(
    fakes: &Fakes,
    settings: &Settings,
    now: u64,
) -> (Result<(), String>, Vec<String>) {
    let client = BcodeClient::default_endpoint_without_runtime_context();
    fakes.asked();
    let providers = fakes.providers();
    let looked = look(&client, &providers, settings, "plugin.one", "a", now);
    let looked = Box::pin(looked).await;
    let mut asked = fakes.asked();
    asked.retain(|asked| {
        ["start", "stop", "delete"]
            .iter()
            .any(|does| asked.ends_with(does))
    });
    (looked, asked)
}

fn deleting() -> Settings {
    Settings::of("delete_for_limits = true\nsize_up = \"off\"")
}

/// The record of a machine that saves its work.
fn saving() -> Record {
    Record {
        work: Some(Work {
            provider: "one".to_owned(),
            machine: "a".to_owned(),
            name: "web".to_owned(),
            file: "work/one-a.tar.gz".to_owned(),
            ends: NOW + 2 * HOUR,
        }),
        moves_on: true,
        ..Record::default()
    }
}

fn limited(until: u64) -> Limited {
    Limited {
        id: WAITS.parse::<SessionId>().expect("id"),
        until,
    }
}

#[test]
fn only_a_machine_on_which_all_wait_for_long_rests() {
    let waits = |untils: &[u64]| InUse {
        limited: untils.iter().copied().map(limited).collect(),
        ..InUse::default()
    };
    let until = |in_use: &InUse| rest_of(in_use, NOW).map(|resting| resting.until);
    assert_eq!(
        until(&waits(&[NOW + 2 * HOUR, NOW + HOUR])),
        Some(NOW + HOUR)
    );
    assert_eq!(until(&InUse::default()), None);
    assert_eq!(until(&waits(&[NOW + 60])), None, "not worth it");
    assert_eq!(until(&waits(&[NOW + HOUR, 0])), None, "one is not known");
    let id = limited(0).id;
    let works = InUse {
        working: vec![id],
        ..waits(&[NOW + HOUR])
    };
    let shown = InUse {
        shown: Some(id),
        ..waits(&[NOW + HOUR])
    };
    assert_eq!((until(&works), until(&shown)), (None, None));
    assert_eq!(until_reset(&waits(&[NOW]), NOW), None);
}

#[test]
fn a_machine_is_looked_at_while_that_is_of_use() {
    let mut record = Record {
        plugin: Some("plugin.one".to_owned()),
        may_rest_until: Some(NOW + HOUR),
        ..Record::default()
    };
    assert!(is_watched(&record, NOW) && !is_watched(&record, NOW + HOUR));
    assert_eq!(due(&record, None), 0);
    assert_eq!(due(&record, Some(NOW)), NOW + LOOK);
    record.resting = Some(Resting {
        until: NOW + 5 * HOUR,
        ..Resting::default()
    });
    assert_eq!(due(&record, Some(NOW)), NOW + 5 * HOUR);
    assert!(is_watched(&record, NOW + 6 * HOUR), "it is started late");
    assert!(!is_watched(&record, NOW + 5 * HOUR + LATE));
    record.moving = Some(InUse::default());
    assert!(!is_watched(&record, NOW), "its work moves on");
}

#[tokio::test]
async fn a_machine_is_off_until_the_limit_is_reset() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    record::save(provider, &web, &Record::default()).expect("saved");
    assert_eq!(note(&Settings::default(), provider, &web, NOW), Ok(true));

    // Somebody uses it: a terminal there, or a program here.
    there.write("programs", "?\npts/0\n");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    there.write("programs", "?\n");
    let used = using("one", "a", "web").await.expect("used");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    drop(used);
    // An agent works, or nobody knows when the limit is reset.
    there.write(
        "states",
        &format!("{WAITS} limit_wait\n{OTHER} permission_wait\n"),
    );
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    there.waits_until(None);
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    assert_eq!(record().resting, None);

    there.waits_until(Some(NOW + HOUR));
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);
    let resting = Resting {
        until: NOW + HOUR,
        sessions: vec![limited(NOW + HOUR)],
        unconfirmed: false,
    };
    assert_eq!(record().resting, Some(resting));
    assert_eq!(there.asked(), NOTHING, "Bcode there still waits");
    assert_eq!(look_at(&fakes, NOW + HOUR - 1).await, NOTHING);

    assert_eq!(look_at(&fakes, NOW + HOUR).await, ["plugin.one start"]);
    assert_eq!(record().resting, None);
    assert_eq!(there.asked().last().expect("asked"), "server start");

    // One that the user stops stays off.
    stays_off(provider, &web).expect("noted");
    assert!(!is_watched(&record(), NOW));
}

#[tokio::test]
async fn limits_count_a_machine_only_while_it_runs() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let web = machine("a", "web");
    record::save(providers.all().await[0], &web, &Record::default()).expect("saved");
    let begun = crate::cli::now();
    let start = Start {
        state: State::Done,
        machine: Some("a".to_owned()),
        commitment: Commitment {
            provider: "one".to_owned(),
            awake: vec![(begun, begun + 2 * HOUR)],
            keeps_disk: true,
            ..Commitment::default()
        },
        ..Start::new("web", begun)
    };
    let starts = Starts::here();
    starts.reserve(0, |_| ((), Some(start))).expect("reserved");
    let is_awake = || starts.read().commitments()[0].is_awake(crate::cli::now());
    assert!(is_awake());
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);
    assert!(!is_awake(), "another machine may run meanwhile");
    assert_eq!(look_at(&fakes, NOW + HOUR).await, ["plugin.one start"]);
    assert!(is_awake());
}

#[tokio::test]
async fn a_machine_that_was_started_meanwhile_is_left_running() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let record = Record {
        resting: Some(Resting {
            until: NOW,
            ..Resting::default()
        }),
        ..Record::default()
    };
    record::save(providers.all().await[0], &machine("a", "web"), &record).expect("saved");
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    assert_eq!(self::record().resting, None);
    assert_eq!(there.asked(), ["server start"]);
}

#[tokio::test]
async fn a_machine_that_the_user_stops_before_it_wakes_stays_off() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    let resting = Record {
        resting: Some(Resting {
            until: NOW,
            ..Resting::default()
        }),
        ..Record::default()
    };
    record::save(provider, &web, &resting).expect("saved");
    fakes.set("a", MachineState::Stopping);
    let user = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stays_off(provider, &web).expect("noted");
        fakes.set("a", MachineState::Stopped);
    };
    let (asked, ()) = tokio::join!(look_at(&fakes, NOW), user);
    assert_eq!(asked, NOTHING);
    assert_eq!(there.asked(), NOTHING);
}

#[tokio::test]
async fn a_machine_that_keeps_nothing_saves_its_work_until_the_reset() {
    let there = There::new();
    let fakes = there.fakes(true);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    let settings = deleting();
    // Its work would be lost.
    let lost = Record {
        moves_on: false,
        ..saving()
    };
    record::save(provider, &web, &lost).expect("saved");
    assert_eq!(note(&settings, provider, &web, NOW), Ok(false));
    record::save(provider, &web, &saving()).expect("saved");
    assert_eq!(note(&settings, provider, &web, NOW), Ok(true));
    // Only when the user wants that.
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    let off = Settings::of("size_up = \"off\"");
    assert_eq!(note(&off, provider, &web, NOW), Ok(false));
    // Whether it lacks memory or disk is seen all the same.
    assert_eq!(note(&Settings::default(), provider, &web, NOW), Ok(true));

    let (looked, asked) = look_with(&fakes, &settings, NOW).await;
    assert_eq!(looked, Ok(()));
    assert_eq!(asked, ["plugin.one delete"]);
    assert_eq!(there.asked(), ["saved", "server stop", "saved"]);
    let after = record();
    let resting = after.resting.clone().expect("resting");
    assert_eq!(resting.until, NOW + HOUR);
    assert_eq!(after.moving.expect("moving").limited, resting.sessions);
    // Until then nothing else happens.
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let over = next::hand_over(&client, &providers, &settings, "one", "a", None, NOW + 1);
    Box::pin(over).await.expect("waits");
    let asked = fakes.asked();
    assert!(!asked.iter().any(|asked| asked.ends_with("create")));
}

#[tokio::test]
async fn a_machine_with_work_that_cannot_be_saved_is_not_deleted() {
    let there = There::new();
    let fakes = there.fakes(true);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    record::save(provider, &machine("a", "web"), &saving()).expect("saved");
    there.write("unsaved", "unsaved web\nunsaved own work\n");

    // While its agents wait for a usage limit: they still do.
    let (looked, asked) = look_with(&fakes, &deleting(), NOW).await;
    assert_eq!((looked, asked), (Ok(()), Vec::new()));
    assert_eq!(there.asked(), ["saved"]);
    let expected = Record {
        name: Some("web".to_owned()),
        plugin: Some("plugin.one".to_owned()),
        unsaved: vec!["web".to_owned(), "own work".to_owned()],
        ..saving()
    };
    assert_eq!(record(), expected);

    // Shortly before it ends: agents go on until then, and the work moves on after it.
    there.write("states", &format!("{WAITS} running\n"));
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let settings = Settings::default();
    let soon = NOW + 2 * HOUR - 60;
    let hand_over = || {
        let moves = next::hand_over(&client, &providers, &settings, "one", "a", None, soon);
        Box::pin(moves)
    };
    hand_over().await.expect("a new machine is asked for");
    let error = hand_over().await.expect_err("kept");
    assert!(error.contains("web is not deleted"), "{error}");
    assert_eq!(there.asked(), ["saved"]);
    assert!(!fakes.asked().iter().any(|asked| asked.ends_with("delete")));
    let mut kept = record();
    let shown = kept.refused.take().expect("the user can see why");
    assert_eq!((shown.tries, shown.why), (0, error));
    assert_eq!(kept, expected);

    // Once everything can be saved it is as ever.
    there.write("unsaved", "");
    there.waits_until(Some(NOW + HOUR));
    hand_over().await.expect("saved");
    assert!(fakes.asked().iter().any(|asked| asked.ends_with("delete")));
    assert_eq!(record().unsaved, NOTHING);
}

#[tokio::test]
async fn a_machine_on_which_an_agent_of_another_works_runs_on() {
    const CHILD: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a12";
    const GRANDCHILD: &str = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a13";
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    record::save(provider, &machine("a", "web"), &Record::default()).expect("saved");
    let states = |child: &str, grandchild: &str| {
        let text = format!(
            "{WAITS} limit_wait\n{OTHER} idle {WAITS}\n{CHILD} {child} {WAITS}\n\
             {GRANDCHILD} {grandchild} {CHILD}\n"
        );
        there.write("states", &text);
    };
    for (child, grandchild) in [("running", "idle"), ("idle", "input_wait")] {
        states(child, grandchild);
        assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    }
    states("idle", "failed");
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);
}

#[tokio::test]
async fn a_machine_that_may_have_stopped_starts_again() {
    for stopped in [true, false] {
        let there = There::new();
        let mut fakes = there.fakes(false);
        fakes.plugins.get_mut("one").expect("fake").stops = Some(stopped);
        let settings = Settings::default();
        let web = machine("a", "web");
        {
            let providers = fakes.providers();
            record::save(providers.all().await[0], &web, &Record::default()).expect("saved");
        }
        let (looked, _) = look_with(&fakes, &settings, NOW).await;
        assert!(looked.is_err());
        assert!(record().resting.is_some_and(|resting| resting.unconfirmed));
        assert_eq!(due(&record(), Some(NOW)), NOW + LOOK);

        // The next look tells.
        fakes.plugins.get_mut("one").expect("fake").stops = None;
        let again = if stopped {
            &[][..]
        } else {
            &["plugin.one stop"]
        };
        assert_eq!(look_at(&fakes, NOW + LOOK).await, again);
        let started = look_at(&fakes, NOW + HOUR).await;
        assert_eq!(started, ["plugin.one start"]);
        assert_eq!(record().resting, None);
    }
}

#[tokio::test]
async fn a_machine_that_gets_a_task_is_not_stopped() {
    let there = There::new();
    let fakes = there.fakes(false);
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    record::save(provider, &web, &Record::default()).expect("saved");
    let settings = Settings::default();
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let task = Task {
        words: vec!["web".to_owned(), "Do it.".to_owned()],
        file: None,
        wait: false,
        fresh: Fresh::default(),
    };
    // Until its agent has the task, all sessions there wait for the limit.
    let giver = give_task(&client, &providers, &settings, task);
    let watcher = async {
        while !there.home().join("starting").exists() {
            tokio::time::sleep(MOMENT).await;
        }
        let stopped = look_at(&fakes, NOW).await;
        there.write("started", "");
        stopped
    };
    let (result, stopped) = tokio::join!(giver, watcher);
    assert_eq!((result, stopped.as_slice()), (Ok(0), &[][..]));
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);

    // Whoever comes just after that is told, although it ran when it was looked up.
    let late = keep_running(provider, &web, For::Moment).await;
    assert_eq!(late.err().as_deref(), Some("web is stopped"));
}

#[tokio::test]
async fn a_task_waits_for_a_machine_that_is_starting() {
    let there = There::new();
    let fakes = there.fakes(false);
    fakes.set("a", MachineState::Starting);
    // What its agent waits for otherwise.
    there.write("started", "");
    let providers = fakes.providers();
    let settings = Settings::default();
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let task = Task {
        words: vec!["web".to_owned(), "Do it.".to_owned()],
        file: None,
        wait: false,
        fresh: Fresh::default(),
    };
    let giver = give_task(&client, &providers, &settings, task);
    let provider = async {
        tokio::time::sleep(MOMENT * 20).await;
        let was_given = there.home().join("starting").exists();
        fakes.set("a", MachineState::Running);
        was_given
    };
    assert_eq!(tokio::join!(giver, provider), (Ok(0), false));
    assert!(there.home().join("starting").exists());
}

#[tokio::test]
async fn a_machine_that_would_lose_something_is_not_stopped_unasked() {
    let there = There::new();
    let mut fakes = there.fakes(false);
    let fake = fakes.plugins.remove("one").expect("fake");
    let mut fake = fake.offering(&[Ability::Stop, Ability::Start]);
    fake.told(Ability::Stop).loses = Some("what is in memory".to_owned());
    fakes.plugins.insert("one", fake);
    {
        let providers = fakes.providers();
        let web = machine("a", "web");
        record::save(providers.all().await[0], &web, &Record::default()).expect("saved");
    }
    assert_eq!(look_at(&fakes, NOW).await, NOTHING);
    let fake = fakes.plugins.get_mut("one").expect("fake");
    fake.told(Ability::Stop).loses = None;
    assert_eq!(look_at(&fakes, NOW).await, ["plugin.one stop"]);
}

/// Look every few minutes until this time, and tell what was done and when.
async fn look_until(
    fakes: &Fakes,
    settings: &Settings,
    from: u64,
    until: u64,
) -> Vec<(u64, String)> {
    let mut done = Vec::new();
    let mut now = from;
    while now <= until {
        let (looked, asked) = look_with(fakes, settings, now).await;
        looked.expect("looked");
        done.extend(asked.into_iter().map(|asked| (now - from, asked)));
        now += LOOK;
    }
    done
}

/// A machine on which no agent does anything.
async fn calm(there: &There, fakes: &Fakes, settings: &Settings, record: &Record) -> bool {
    there.write("states", &format!("{OTHER} idle\n"));
    there.write("limits", "[]");
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = machine("a", "web");
    record::save(provider, &web, record).expect("saved");
    note(settings, provider, &web, NOW).expect("noted")
}

#[tokio::test]
async fn a_machine_that_nobody_uses_is_off_until_it_is_used() {
    let there = There::new();
    let fakes = there.fakes(false);
    let settings = Settings::default();
    assert!(calm(&there, &fakes, &settings, &Record::default()).await);
    let stopped = [(30 * 60, "plugin.one stop".to_owned())];
    let done = look_until(&fakes, &settings, NOW, NOW + 40 * 60).await;
    assert_eq!(done, stopped);
    assert_eq!(record().unused_since, Some(NOW));

    // A script that comes back uses it, without a question.
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let web = provider.look_up("a").await.expect("asked").expect("there");
    assert_eq!(unused_since(provider, &web), Some(NOW));
    fakes.asked();
    let (used, web) = keep_running(provider, &web, For::Moment)
        .await
        .expect("started");
    assert_eq!(web.state, MachineState::Running);
    let asked = fakes.asked();
    assert!(asked.contains(&"plugin.one start".to_owned()), "{asked:?}");
    assert_eq!(record().unused_since, None);
    drop(used);

    // One that the user stops stays off.
    let mut record = record();
    record.unused_since = Some(NOW);
    record::save(provider, &web, &record).expect("saved");
    stays_off(provider, &web).expect("noted");
    fakes.set("a", MachineState::Stopped);
    let web = provider.look_up("a").await.expect("asked").expect("there");
    assert!(keep_running(provider, &web, For::Moment).await.is_err());
}

#[tokio::test]
async fn a_machine_is_left_alone_when_its_provider_says_so() {
    let there = There::new();
    let mut fakes = there.fakes(false);
    let settings = Settings::default();
    assert!(calm(&there, &fakes, &settings, &Record::default()).await);
    fakes.plugins.get_mut("one").expect("fake").leaves = Some("a");
    let done = look_until(&fakes, &settings, NOW, NOW + 40 * 60).await;
    assert_eq!(done, []);
    let providers = fakes.providers();
    let client = BcodeClient::default_endpoint_without_runtime_context();
    fakes.asked();
    let look = look(&client, &providers, &settings, "plugin.one", "a", NOW);
    let looked = Box::pin(look).await;
    looked.expect("left alone");
    let asked = fakes.asked();
    assert!(!asked.contains(&"plugin.one reach".to_owned()), "{asked:?}");
    // Whoever names it reaches it.
    let provider = providers.all().await[0];
    provider.reach("a", false).await.expect("reached");
    drop(providers);
    // It says so only of that one.
    fakes.plugins.get_mut("one").expect("fake").leaves = Some("b");
    let done = look_until(&fakes, &settings, NOW, NOW + 40 * 60).await;
    assert_eq!(done, [(30 * 60, "plugin.one stop".to_owned())]);
}

#[test]
fn a_command_that_ended_leaves_nothing_that_counts() {
    let there = There::new();
    let command = there.runs(HOUR);
    assert!((HOUR..HOUR + 60).contains(&there.commands()[0]));
    let process = command.0.id();
    let mark = there
        .home()
        .join(format!(".local/state/bcode/uses/{process}"));
    let known = std::fs::read_to_string(&mark).expect("mark");
    // Another process has its number, or the machine started again meanwhile.
    there.mark(process, &format!("{} another", crate::cli::now()));
    assert_eq!(there.commands(), Vec::<u64>::new());
    assert!(!mark.exists());
    // One of an older Bcode says nothing of itself, and counts for a day.
    there.mark(process, "");
    assert_eq!(there.commands(), [0]);
    there.told(&format!("touch -t 202001010000 '{}'", mark.display()));
    assert_eq!(there.commands(), Vec::<u64>::new());
    there.mark(process, &known);
    drop(command);
    assert_eq!(there.commands(), Vec::<u64>::new());
}

#[test]
fn a_command_that_nobody_can_tell_from_others_counts_while_its_number_is_taken() {
    let there = There::new();
    let command = there.runs(HOUR);
    // As when the machine has no room for another process right now.
    let unsure = || LookedOver::read(&there.told("which_one() { :; }\nmarks")).commands;
    assert_eq!(unsure().len(), 1);
    assert_eq!(there.commands().len(), 1, "its mark stays");
    drop(command);
    assert_eq!(unsure(), Vec::<u64>::new());
}

#[test]
fn it_is_told_for_how_long_commands_keep_a_machine_on() {
    let told = |commands: &[u64], limit| {
        let longest = commands.iter().max().expect("one");
        kept_by(commands, *longest, limit)
    };
    assert_eq!(
        told(&[2 * HOUR], None).as_deref(),
        Some("a command that has run for 2h00m keeps it on until its hours are over")
    );
    assert_eq!(
        told(&[2 * HOUR, HOUR], Some(3 * HOUR)).as_deref(),
        Some("2 commands, the first for 2h00m, keep it on for 2h00m more at most")
    );
    assert_eq!(told(&[2 * HOUR], Some(HOUR)), None);
}

/// What tells that a machine may be used, and how that begins.
type Sign = (&'static str, fn(&There));

#[tokio::test]
async fn a_machine_that_is_used_stays_on() {
    let settings = Settings::default();
    let signs: [Sign; 8] = [
        ("an agent works", |there| {
            there.write("states", &format!("{OTHER} running\n"));
        }),
        ("somebody has a terminal", |there| {
            there.write("programs", "?\npts/0\n");
        }),
        ("nobody knows what an agent does", |there| {
            there.write("states", &format!("{OTHER} unknown\n"));
        }),
        ("nor what one that it began does", |there| {
            there.write(
                "states",
                &format!("{WAITS} idle\n{OTHER} unknown {WAITS}\n"),
            );
        }),
        ("nobody knows whether there are terminals", |there| {
            there.program("bin/ps", "#!/bin/sh\nexit 127\n");
        }),
        ("sessions may be missing in the list", |there| {
            there.write("status", r#"{"degraded":"maintenance required"}"#);
        }),
        ("Bcode there does not answer", |there| {
            there.program("bin/bcode", "#!/bin/sh\nexit 1\n");
        }),
        ("nobody knows whether it works", |there| {
            std::fs::remove_file(there.home().join("proc/stat")).expect("removed");
        }),
    ];
    for (what, begin) in signs {
        let there = There::new();
        let fakes = there.fakes(false);
        calm(&there, &fakes, &settings, &Record::default()).await;
        begin(&there);
        let done = look_until(&fakes, &settings, NOW, NOW + 35 * 60).await;
        assert_eq!(done, [], "{what}");
    }

    // A command of this computer, for a while after it ended too.
    let there = There::new();
    let fakes = there.fakes(false);
    calm(&there, &fakes, &settings, &Record::default()).await;
    let used = using("one", "a", "web").await.expect("used");
    let done = look_until(&fakes, &settings, NOW, NOW + HOUR).await;
    assert_eq!(done, []);
    drop(used);
    let done = look_until(&fakes, &settings, NOW + HOUR, NOW + 2 * HOUR).await;
    assert_eq!(done, [(30 * 60, "plugin.one stop".to_owned())]);

    // One that lost its connection, or is of another computer, for as long as it runs.
    let brief = Settings::of("command_minutes = 180");
    for (settings, ran, stops) in [
        (&settings, 9 * HOUR, None),
        (&brief, HOUR, None),
        (&brief, 4 * HOUR, Some(30 * 60)),
    ] {
        let there = There::new();
        let fakes = there.fakes(false);
        calm(&there, &fakes, settings, &Record::default()).await;
        let command = there.runs(ran);
        let done = look_until(&fakes, settings, NOW, NOW + 40 * 60).await;
        assert_eq!(done.first().map(|done| done.0), stops);
        drop(command);
        assert_eq!(there.commands(), Vec::<u64>::new(), "it ended");
    }

    // A build that no agent waits for.
    let there = There::new();
    let fakes = there.fakes(false);
    calm(&there, &fakes, &settings, &Record::default()).await;
    for look in 0..12 {
        there.worked(look * LOOK);
        assert_eq!(look_at(&fakes, NOW + look * LOOK).await, NOTHING);
    }
}

#[tokio::test]
async fn whether_an_unused_machine_stops_is_up_to_the_user_and_the_provider() {
    let there = There::new();
    let stays = Record {
        stays_on: true,
        ..Record::default()
    };
    // Then nothing else is a reason to look at it.
    let limits_off = "stop_for_limits = false\nsize_up = \"off\"";
    let never = Settings::of(&format!("{limits_off}\nidle_minutes = 0"));
    let soon = Settings::of(&format!("{limits_off}\nidle_minutes = 10"));
    for (settings, record, disposable, stops) in [
        (&never, &Record::default(), false, None),
        (&soon, &stays, false, None),
        (&soon, &Record::default(), true, None),
        (&soon, &Record::default(), false, Some(10 * 60)),
    ] {
        let fakes = there.fakes(disposable);
        assert_eq!(
            calm(&there, &fakes, settings, record).await,
            stops.is_some()
        );
        let done = look_until(&fakes, settings, NOW, NOW + 20 * 60).await;
        assert_eq!(done.first().map(|done| done.0), stops);
    }
}

#[tokio::test]
async fn a_machine_that_did_not_stop_is_off_for_its_own_reason_later() {
    let there = There::new();
    let mut fakes = there.fakes(false);
    let settings = Settings::default();
    calm(&there, &fakes, &settings, &Record::default()).await;
    fakes.plugins.get_mut("one").expect("one").stops = Some(false);
    look_until(&fakes, &settings, NOW, NOW + 25 * 60).await;
    let (looked, asked) = look_with(&fakes, &settings, NOW + 30 * 60).await;
    assert!(looked.is_err() && asked == ["plugin.one stop"], "{asked:?}");
    assert_eq!(record().unused_since, Some(NOW));

    // Somebody uses it, and it stops when its hours are over.
    there.write("programs", "?\npts/0\n");
    look_with(&fakes, &settings, NOW + 35 * 60)
        .await
        .0
        .expect("looked");
    assert_eq!(record().unused_since, None);
}

#[tokio::test]
async fn a_machine_that_never_had_a_session_stops_too() {
    let there = There::new();
    let fakes = there.fakes(false);
    let settings = Settings::default();
    calm(&there, &fakes, &settings, &Record::default()).await;
    there.write("states", "");
    there.write("status", r#"{"degraded":"maintenance required"}"#);
    let done = look_until(&fakes, &settings, NOW, NOW + 30 * 60).await;
    assert_eq!(done, [(30 * 60, "plugin.one stop".to_owned())]);
}

#[tokio::test]
async fn whoever_waits_for_a_machine_holds_up_nothing_else() {
    let _there = There::new();
    let held = unused("one", "a").expect("nobody uses it");
    // On one thread, so that a wait that blocks would never end.
    let others = async {
        drop(using("one", "b", "b").await.expect("another is free"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(held);
    };
    let (used, ()) = tokio::join!(using("one", "a", "web"), others);
    let used = used.expect("it is free now");
    assert!(unused("one", "a").is_none(), "it is used");
    assert!(using("one", "a", "web").await.is_some(), "others may too");
    drop(used);
    assert!(unused("one", "a").is_some());
}

#[tokio::test]
async fn a_machine_that_may_still_come_up_is_stopped_and_looked_at() {
    // Its start took long, so that its provider still says that it is off, or it runs.
    for state in [MachineState::Stopped, MachineState::Running] {
        let there = There::new();
        let fakes = there.fakes(false);
        let settings = Settings::default();
        let now = crate::cli::now();
        fakes.set("a", state);
        let providers = fakes.providers();
        let provider = providers.all().await[0];
        let web = provider.look_up("a").await.expect("asked").expect("there");
        let unwatched = Record {
            plugin: Some("plugin.one".to_owned()),
            ..Record::default()
        };
        record::save(provider, &web, &unwatched).expect("saved");
        fakes.asked();
        stop_again(provider, "a", now - HOUR)
            .await
            .expect("stopped");
        assert!(fakes.asked().contains(&"plugin.one stop".to_owned()));
        assert_eq!(record().unused_since, Some(now - HOUR));
        assert!(is_watched(&record(), now));
        // It came up all the same, and stops as nobody uses it.
        fakes.set("a", MachineState::Running);
        let done = look_until(&fakes, &settings, now, now + 40 * 60).await;
        assert_eq!(done.len(), 1, "{done:?}");
        assert_eq!(done[0].1, "plugin.one stop");
    }
}
