//! Tests with a stand-in for the program `bmux`.
use super::*;
use crate::{
    bmux::Bmux,
    known::{Known, Times},
    program::Server,
};
use bcode_machine_contract_tests::{Given, Provider, check};
use bcode_machine_models::MachineState;
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

mod reaching;

const SCRIPT: &str = include_str!("bmux.sh");

struct Fake {
    directory: tempfile::TempDir,
}

/// One computer, as `bmux` tells of it, with what is different about this one.
fn host(name: &str, different: &str) -> String {
    let mut host = serde_json::json!({
        "name": name, "source": "saved", "how": "direct", "last_path": null, "online": true,
        "system": "linux", "processor": "x86_64", "version": "1", "may_run": true, "known_at": 1,
        "terminal": true, "host_key": format!("key-{name}"), "role": "full", "problem": null,
    });
    let different: serde_json::Value =
        serde_json::from_str(&format!("{{{different}}}")).expect("fields");
    for (field, value) in different.as_object().expect("fields") {
        host[field] = value.clone();
    }
    host.to_string()
}

fn all(hosts: &[String]) -> String {
    format!(
        r#"{{"hosts":[{}],"complete":true,"problems":[]}}"#,
        hosts.join(",")
    )
}

impl Fake {
    fn new(hosts: &[String]) -> Self {
        let directory = tempfile::tempdir().expect("directory");
        let fake = Self { directory };
        fake.write("hosts.json", &all(hosts));
        fake.write("checked.json", &all(hosts));
        // Another process writes it. A program this one is still writing cannot run, and programs
        // started by other tests meanwhile would keep it open.
        let mut writer = Command::new("sh")
            .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
            .arg(fake.program())
            .stdin(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = writer.stdin.take().expect("input");
        input.write_all(SCRIPT.as_bytes()).expect("script");
        drop(input);
        assert!(writer.wait().expect("shell").success());
        fake
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn program(&self) -> PathBuf {
        self.path("bmux")
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).expect("written");
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn bmux(&self) -> Bmux {
        Bmux {
            program: Some(self.program().into()),
            bcode: Some("/bin/bcode".into()),
            known: Arc::default(),
        }
    }

    /// What `bmux` tells first, with one computer less and that it may not be all.
    fn is_not_running(&self) {
        let why = "bmux is not running: hosts that its plugins know are missing";
        let some = format!(r#"{{"hosts":[],"complete":false,"problems":["{why}"]}}"#);
        self.write("hosts.json", &some);
    }

    /// The same, which waits and remembers for so long.
    fn bmux_with(&self, times: Times) -> Bmux {
        Bmux {
            known: Arc::new(Known::with(times)),
            ..self.bmux()
        }
    }

    /// How often `bmux` was asked this.
    fn asked(&self, words: &str) -> usize {
        self.read("log").lines().filter(|it| *it == words).count()
    }
}

impl Bmux {
    fn machines(&self) -> Vec<Machine> {
        self.list().expect("listed").machines
    }
}

fn named<'a>(machines: &'a [Machine], name: &str) -> &'a Machine {
    let mut all = machines.iter().filter(|machine| machine.name == name);
    let found = all.next().unwrap_or_else(|| panic!("no {name}"));
    assert!(all.next().is_none(), "{name} is there twice");
    found
}

#[tokio::test]
async fn it_does_what_it_says_it_can() {
    let fake = Fake::new(&[host("desk", "")]);
    let machines = fake.bmux().machines();
    let plugin = Arc::new(BmuxMachinesPlugin { bmux: fake.bmux() });
    let provider = Provider::new(&plugin, PLUGIN_MANIFEST)
        .with_offers(&plugin)
        .with_account(&plugin)
        .with_care(&plugin)
        .with_kind(&plugin);
    let given = Given {
        running: &named(&machines, "desk").id,
        stopped: None,
        gone: "bmux-00000000000000000000000000000000",
        may_be_hidden: false,
        address: Some("me@other"),
    };
    check(&provider, given).await;
    let log = fake.read("log");
    assert!(!log.contains("forget"), "{log}");
}

#[test]
fn who_has_no_bmux_is_told_what_to_do_in_one_line() {
    let missing = Bmux {
        program: Some(PathBuf::from("/nowhere/bmux").into()),
        bcode: None,
        known: Arc::default(),
    };
    let old = Fake::new(&[]);
    old.write(
        "broken",
        "error: unexpected argument '--json' found\n\nUsage: bmux\n",
    );
    let older = Fake::new(&[]);
    older.write("broken", "error: unrecognized subcommand 'hosts'\n");
    let lonely = Fake::new(&[]);
    for (bmux, says) in [
        (missing, "install bmux"),
        (old.bmux(), "too old"),
        (older.bmux(), "too old"),
        (lonely.bmux(), "bmux connect --pair"),
    ] {
        let info = bmux.describe();
        let problem = info.problem.expect("a problem");
        assert!(
            problem.contains(says) && !problem.contains('\n'),
            "{problem}"
        );
        assert!(info.not_set_up, "nobody asked for it: {problem}");
    }
}

#[test]
fn a_bmux_that_fails_is_no_missing_one() {
    // What it says may have any words in it.
    for says in [
        "could not read its settings",
        "the key of desk is unknown",
        "unexpected argument 'x' in its settings",
    ] {
        let fake = Fake::new(&[]);
        fake.write("broken", &format!("bmux: {says}\n"));
        let info = fake.bmux().describe();
        let problem = info.problem.expect("a problem");
        assert!(problem.ends_with(says), "{problem}");
        assert!(!info.not_set_up);
    }
    let cut_off = Fake::new(&[]);
    cut_off.write("hosts.json", "{\"hosts\":[{\"name\":\"de");
    let info = cut_off.bmux().describe();
    let problem = info.problem.expect("a problem");
    assert!(problem.ends_with("cannot be read"), "{problem}");
    assert!(!info.not_set_up);
}

const SHORT: Duration = Duration::from_millis(200);
/// Far less than what is waited for, and more than a busy computer needs.
const SOON: Duration = Duration::from_secs(3);

#[test]
fn a_bmux_that_hangs_costs_a_moment_and_then_nothing() {
    let fake = Fake::new(&[host("desk", "")]);
    fake.write("slow", "20");
    let times = Times {
        wait: SHORT,
        patience: 2 * SHORT,
        ..Times::default()
    };
    let bmux = fake.bmux_with(times);
    let began = Instant::now();
    // It may still answer whoever names a computer.
    assert_eq!(bmux.describe().problem, None);
    let failure = bmux.list().expect_err("not known");
    assert!(
        failure.message.contains("did not answer in time"),
        "{failure:?}"
    );
    std::thread::sleep(4 * SHORT);
    // It is left alone now.
    for _ in 0..3 {
        bmux.list().expect_err("not known");
    }
    assert!(began.elapsed() < SOON, "{:?}", began.elapsed());
    assert_eq!(fake.asked("remote hosts --json"), 1);
}

#[test]
fn a_slow_bmux_still_shows_what_it_told_before() {
    let fake = Fake::new(&[host("desk", "")]);
    let bmux = fake.bmux_with(Times {
        wait: SHORT,
        list: Duration::ZERO,
        ..Times::default()
    });
    // The first answer may itself come late here.
    wait_for("it answered", || bmux.list().is_ok());
    fake.write("slow", "20");
    let began = Instant::now();
    let list = bmux.list().expect("known");
    assert_eq!(list.machines[0].name, "desk");
    assert!(list.problems[0].contains("computers of before"), "{list:?}");
    assert!(began.elapsed() < SOON, "{:?}", began.elapsed());
}

#[test]
fn a_name_that_another_computer_has_now_reaches_nobody() {
    let fake = Fake::new(&[host("desk", "")]);
    let bmux = fake.bmux_with(Times {
        wait: SHORT,
        list: Duration::ZERO,
        ..Times::default()
    });
    wait_for("it answered", || bmux.list().is_ok());
    let mine = bmux.machines()[0].id.clone();
    // The user forgot it and paired a friend's by the name, and `bmux` is slow.
    let friend = host("desk", r#""host_key":"key-friend""#);
    fake.write("later.json", &all(&[friend]));
    fake.write("slow", "1");
    assert_eq!(bmux.machines()[0].id, mine, "it is shown for a while");
    for failure in [
        bmux.reach(&mine, false).expect_err("another computer"),
        bmux.get(&mine).expect_err("another computer"),
        bmux.rename(&mine, "study").expect_err("another computer"),
    ] {
        assert_eq!(failure.code, "machine_not_found", "{failure:?}");
    }
    assert!(!fake.read("log").contains("remote rename"));
    let friend = bmux.machines()[0].id.clone();
    assert_ne!(friend, mine);
    let reached = bmux.reach(&friend, false).expect("a command");
    let program = fake.program().display().to_string();
    let words = format!("bmux-machines reach --bmux {program} --key key-friend desk --");
    assert_eq!(reached.args.join(" "), words);
}

#[test]
fn a_computer_that_is_missing_in_part_of_a_list_is_not_gone() {
    let web = host("web", r#""source":"cloud","host_key":null"#);
    let fake = Fake::new(&[web]);
    let bmux = fake.bmux_with(Times {
        list: Duration::ZERO,
        ..Times::default()
    });
    let id = bmux.machines()[0].id.clone();
    fake.is_not_running();
    for failure in [
        bmux.get(&id).expect_err("nobody knows"),
        bmux.reach(&id, false).expect_err("nobody knows"),
        bmux.delete(&id).expect_err("nobody knows"),
    ] {
        assert_eq!(failure.code, "bmux_failed");
        assert!(failure.message.contains("cannot tell"), "{failure:?}");
    }
    let list = bmux.list().expect("listed");
    assert_eq!(list.problems.len(), 1, "{list:?}");
    assert!(list.problems[0].contains("not running"));
    // Whoever has no computer there need not hear of it.
    let info = bmux.describe();
    assert_eq!((info.problem, info.not_set_up), (None, true));
    fake.write("hosts.json", &all(&[]));
    let failure = bmux.get(&id).expect_err("gone");
    assert_eq!(failure.code, "machine_not_found");
}

#[test]
fn a_bmux_that_is_back_is_used_at_once() {
    let fake = Fake::new(&[host("desk", "")]);
    let bmux = fake.bmux_with(Times {
        wait: SHORT,
        patience: 2 * SHORT,
        list: Duration::ZERO,
        ..Times::default()
    });
    wait_for("it answered", || bmux.list().is_ok());
    let id = bmux.machines()[0].id.clone();
    fake.write("slow", "20");
    bmux.machines();
    std::thread::sleep(4 * SHORT);
    // What it told before is still shown.
    assert_eq!(bmux.list().expect("known").problems.len(), 1);
    fs::remove_file(fake.path("slow")).expect("fast");
    assert_eq!(bmux.describe().problem, None);
    bmux.reach(&id, false).expect("reached");
    assert_eq!(bmux.list().expect("known").problems, Vec::<String>::new());
}

#[test]
fn nobody_waits_for_a_computer_that_is_off() {
    let fake = Fake::new(&[host("desk", ""), host("away", r#""online":null"#)]);
    let off = r#""online":false,"problem":"it is off""#;
    fake.write("checked.json", &all(&[host("desk", ""), host("away", off)]));
    fake.write("slow-check", "20");
    let bmux = fake.bmux_with(Times {
        wait: SHORT,
        patience: 4 * SHORT,
        ask_again: Duration::ZERO,
        ..Times::default()
    });
    wait_for("it answered", || bmux.list().is_ok());
    let away = |machines: &[Machine]| {
        let away = named(machines, "away");
        (away.state, away.detail.clone().unwrap_or_default())
    };
    let began = Instant::now();
    let machines = bmux.machines();
    assert!(began.elapsed() < SOON, "{:?}", began.elapsed());
    // Of the other one it is known at once.
    assert_eq!(named(&machines, "desk").state, MachineState::Running);
    let (state, detail) = away(&machines);
    assert_eq!(state, MachineState::Stopped);
    assert!(detail.starts_with("not known yet"), "{detail}");

    // The answer comes while nobody waits, and is remembered.
    fs::remove_file(fake.path("slow-check")).expect("fast");
    wait_for("the answer is known", || {
        away(&bmux.machines()).1 == "it is off"
    });
    fake.write("slow-check", "20");
    let began = Instant::now();
    for _ in 0..3 {
        let machines = bmux.machines();
        assert_eq!(away(&machines), (MachineState::Stopped, "it is off".into()));
    }
    assert!(began.elapsed() < SOON, "{:?}", began.elapsed());
}

#[test]
fn each_computer_is_told_with_what_is_in_the_way() {
    let hosts = [
        host("desk", ""),
        host("away", r#""online":false,"problem":"it is off""#),
        host("guest", r#""may_run":false,"role":"view-only""#),
        host("closed", r#""may_run":false"#),
        host(
            "old",
            r#""online":false,"problem":"the bmux on old is too old","why":"too-old""#,
        ),
        host("pc", r#""system":"windows""#),
    ];

    let fake = Fake::new(&hosts);
    let machines = fake.bmux().machines();
    let state = |name| {
        let one = named(&machines, name);
        (one.state, one.detail.clone().unwrap_or_default())
    };
    assert_eq!(state("desk"), (MachineState::Running, String::new()));
    assert_eq!(state("away"), (MachineState::Stopped, "it is off".into()));
    for (name, says) in [
        ("guest", "only look"),
        ("closed", "no commands"),
        ("old", "too old"),
        ("pc", "Windows"),
    ] {
        let (state, detail) = state(name);
        assert_eq!(state, MachineState::Failed, "{name}");
        assert!(detail.contains(says), "{detail}");
    }
    let checked = fake.bmux().check().expect("checked");
    assert_eq!(checked.problems.len(), 5, "{:?}", checked.problems);
}

#[test]
fn one_that_just_answered_is_not_asked_again() {
    let fake = Fake::new(&[
        host("desk", r#""online":null"#),
        host("away", r#""online":null"#),
    ]);
    let bmux = |just_now| Bmux {
        known: Arc::new(Known::with(Times {
            just_now,
            ..Times::default()
        })),
        ..fake.bmux()
    };
    let asked = |bmux: &Bmux, name: &str| {
        // As their names are, not as a list says that they are.
        let id = named(&bmux.machines(), name).id.clone();
        fs::remove_file(fake.path("log")).expect("log");
        let states = [(); 3].map(|()| bmux.get(&id).expect("told").state);
        let times = fake.read("log").matches("remote result").count();
        (states[2], times)
    };
    let usual = bmux(Times::default().just_now);
    assert_eq!(asked(&usual, "desk"), (MachineState::Running, 1));
    // It may be there at any time.
    assert_eq!(asked(&usual, "away"), (MachineState::Stopped, 3));
    let never = bmux(Duration::ZERO);
    assert_eq!(asked(&never, "desk"), (MachineState::Running, 3));
}

#[test]
fn the_first_list_ever_is_waited_for() {
    let fake = Fake::new(&[host("desk", "")]);
    fake.write("late", "1");
    let known = |first| Bmux {
        known: Arc::new(Known::with(Times {
            wait: SHORT,
            first,
            ..Times::default()
        })),
        ..fake.bmux()
    };
    assert!(known(SHORT).list().is_err(), "it was not slow");
    let list = known(Duration::from_secs(20)).list().expect("a list");
    named(&list.machines, "desk");
    assert!(list.problems.is_empty(), "{:?}", list.problems);
}

#[test]
fn after_a_restart_the_last_list_is_shown_until_bmux_answers() {
    let fake = Fake::new(&[host("desk", "")]);
    let bmux = |server: Option<&str>| Bmux {
        known: Arc::new(Known::kept_with(
            fake.path("state/computers.json"),
            Times {
                wait: SHORT,
                ..Times::default()
            },
        )),
        program: Some(crate::program::Program {
            path: fake.program(),
            server: server.map_or_else(Default::default, |at| Server::read(at).expect("server")),
        }),
        ..fake.bmux()
    };
    wait_for("it answered", || {
        bmux(None).list().is_ok_and(|list| list.problems.is_empty())
    });
    fake.write("slow", "20");
    fake.write("slow-check", "20");

    let list = bmux(None).list().expect("the last list");
    let desk = named(&list.machines, "desk");
    // It was on then. Nobody knows whether it is.
    assert_eq!(desk.state, MachineState::Stopped);
    assert!(
        list.problems[0].contains("of before"),
        "{:?}",
        list.problems
    );
    // What another server told is no list of this one.
    assert!(bmux(Some("/run/other")).list().is_err());
    // Nobody is connected to one of these: another computer may have the name by now.
    let id = desk.id.clone();
    fs::remove_file(fake.path("slow")).expect("fast");
    fake.write("hosts.json", &all(&[host("lap", "")]));
    let failure = bmux(None).reach(&id, false).expect_err("it is gone");
    assert_eq!(failure.code, "machine_not_found");
}

#[test]
fn whoever_connects_is_told_which_bmux_was_chosen() {
    let fake = Fake::new(&[host("desk", "")]);
    let bmux = Bmux {
        program: Some(crate::program::Program {
            path: fake.program(),
            server: Server::Inherited,
        }),
        ..fake.bmux()
    };
    let id = bmux.machines()[0].id.clone();
    let args = bmux.reach(&id, false).expect("command").args;
    let program = fake.program().display().to_string();
    assert_eq!(args[2..6], ["--bmux", &*program, "--server", "inherit"]);
}

#[test]
fn nobody_waits_for_computers_that_are_known_to_be_there() {
    let fake = Fake::new(&[host("desk", "")]);
    fake.bmux().machines();
    assert!(!fake.read("log").contains("--check"));
}

#[test]
fn a_computer_of_ssh_is_not_told_a_second_time() {
    let fake = Fake::new(&[
        host("desk", ""),
        host("shed", r#""source":"ssh","host_key":null"#),
        host("web", r#""source":"cloud","host_key":null"#),
    ]);
    let machines = fake.bmux().machines();
    let names: Vec<_> = machines.iter().map(|one| &*one.name).collect();
    assert_eq!(names, ["desk", "web"]);
}

#[test]
fn a_computer_stays_the_same_one_by_another_name() {
    let fake = Fake::new(&[host("desk", ""), host("lap", "")]);
    let bmux = fake.bmux();
    let before = named(&bmux.machines(), "desk").id.clone();
    let renamed = bmux.rename(&before, "study").expect("renamed");
    assert_eq!((&*renamed.id, &*renamed.name), (&*before, "study"));
    let failure = bmux
        .rename(&before, "taken")
        .expect_err("a name of another");
    assert_eq!(failure.message, "there is a taken already");
}

#[test]
fn a_name_of_two_sources_is_still_that_of_one() {
    let ids = |text: &str| {
        let fake = Fake::new(&[host(text, r#""source":"cloud","host_key":null"#)]);
        fake.bmux().machines()[0].id.clone()
    };
    // It is called so for as long as a paired one has its name.
    assert_eq!(ids("web"), ids("cloud:web"));
    assert_ne!(ids("web"), ids("other"));
}

#[test]
fn one_computer_is_asked_alone() {
    let fake = Fake::new(&[
        host("desk", r#""online":null"#),
        host("away", r#""online":null"#),
    ]);
    let bmux = fake.bmux();
    let id = |name| {
        let checked = bmux.machines();
        named(&checked, name).id.clone()
    };
    let (desk, away) = (id("desk"), id("away"));
    fs::remove_file(fake.path("log")).expect("log");
    assert_eq!(bmux.get(&desk).expect("told").state, MachineState::Running);
    let gone = bmux.get(&away).expect("told");
    assert_eq!(gone.state, MachineState::Stopped);
    assert_eq!(gone.detail.as_deref(), Some("could not reach away"));
    let log = fake.read("log");
    assert!(!log.contains("--check"));
    assert!(log.contains("remote result --key key-away away "), "{log}");
}

#[test]
fn a_command_is_run_by_this_program_on_the_computer_with_that_key() {
    let web = host("web", r#""source":"cloud","host_key":null"#);
    // Whether it can give a terminal is not known of it yet.
    let lap = host("lap", r#""terminal":null"#);
    let fake = Fake::new(&[host("desk", ""), lap, web]);
    let bmux = fake.bmux();
    let machines = bmux.machines();
    for (name, place) in [
        ("desk", "--key key-desk desk"),
        ("lap", "--key key-lap lap"),
        // Of this one `bmux` knows no key.
        ("web", "web"),
    ] {
        let id = &named(&machines, name).id;
        for (terminal, with) in [(false, ""), (true, "--terminal ")] {
            let command = bmux.reach(id, terminal).expect("a command");
            assert_eq!(command.program, "/bin/bcode");
            let program = fake.program().display().to_string();
            let words = format!("bmux-machines reach --bmux {program} {with}{place} --");
            assert_eq!(command.args.join(" "), words);
        }
    }
    assert!(!fake.read("log").contains("--check"), "nobody waited");
}

/// The same computer, as a `bmux` from before terminals and keys tells of it.
fn before_terminals(host: &str) -> String {
    let before = host.replace(r#""terminal":true"#, r#""older":true"#);
    assert_ne!(before, host);
    before
}

#[test]
fn what_is_in_the_way_of_a_terminal_is_said_in_a_sentence() {
    let web = host("web", r#""source":"cloud","host_key":null"#);
    let fake = Fake::new(&[
        host("old", r#""terminal":false"#),
        host("closed", r#""may_run":false"#),
        host("guest", r#""may_run":false,"role":"view-only""#),
        before_terminals(&web),
    ]);
    let bmux = fake.bmux();
    let machines = bmux.machines();
    for (name, says) in [
        ("old", "the bmux on old is too old"),
        ("closed", "no commands"),
        ("guest", "only look"),
        ("web", "the bmux here is too old"),
    ] {
        let failure = bmux.reach(&named(&machines, name).id, true);
        let failure = failure.expect_err("no terminal").message;
        assert!(failure.contains(says), "{failure}");
        let helps = format!("`bmux connect {name}`");
        assert!(failure.contains(&helps), "{failure}");
        assert!(!failure.contains('\n'), "{failure}");
    }
    for name in ["old", "web"] {
        let command = bmux.reach(&named(&machines, name).id, false);
        command.expect("commands without a terminal still run");
    }
}

#[test]
fn a_computer_that_was_updated_meanwhile_gets_its_terminal() {
    let fake = Fake::new(&[host("desk", r#""terminal":false"#)]);
    fake.write("learned.json", &all(&[host("desk", "")]));
    let bmux = fake.bmux();
    let id = bmux.machines()[0].id.clone();
    bmux.reach(&id, true).expect("a terminal");
}

#[test]
fn a_bmux_that_knows_no_keys_is_asked_nothing_of_a_computer_that_has_one() {
    let desk = before_terminals(&host("desk", r#""online":null"#));
    let fake = Fake::new(&[desk]);
    let bmux = fake.bmux();
    let machine = bmux.machines().remove(0);
    let seen = bmux.get(&machine.id).expect("told");
    assert_eq!(seen.state, MachineState::Failed);
    let detail = seen.detail.expect("why");
    assert!(detail.contains("the bmux here is too old"), "{detail}");
    assert!(detail.contains("`bmux connect desk`"), "{detail}");
    for terminal in [false, true] {
        let failure = bmux.reach(&machine.id, terminal).expect_err("too old");
        assert_eq!(failure.message, detail);
    }
    assert!(!fake.read("log").contains("remote result"));
}

fn wait_for(what: &str, is_so: impl Fn() -> bool) {
    for _ in 0..500 {
        if is_so() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited in vain until {what}");
}

fn exists(path: &Path) -> bool {
    path.exists()
}
