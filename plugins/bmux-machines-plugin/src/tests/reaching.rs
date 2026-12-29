//! Commands that run there, each in a process of its own as `bcode` starts it.
use super::*;
use crate::{bmux::Place, reach::Reach};
use std::{
    os::unix::process::CommandExt as _,
    process::{Child, Output},
    time::Duration,
};

const PROGRAM: &str = "BCODE_TEST_BMUX";
const HOST: &str = "BCODE_TEST_HOST";
const LINE: &str = "BCODE_TEST_LINE";
/// The key that the computer must have, if any.
const KEY: &str = "BCODE_TEST_KEY";
/// Set where the command is to have a terminal.
const TERMINAL: &str = "BCODE_TEST_TERMINAL";

/// Not a test but `bcode bmux-machines reach`, when the tests below start it.
#[tokio::test]
async fn stands_for_the_program() {
    let Some(program) = std::env::var_os(PROGRAM) else {
        return;
    };
    let place = Place {
        name: std::env::var(HOST).expect("host"),
        key: std::env::var(KEY).ok(),
    };
    let mut reach = Reach::new(program, place, std::env::var_os(TERMINAL).is_some());
    reach.asks_for = Duration::from_secs(1);
    reach.pause = Duration::from_millis(50);
    let line = std::env::var(LINE).expect("command");
    let code = reach.run(Some(&line)).await;
    std::process::exit(code.into());
}

fn program(fake: &Fake, host: &str, line: &str) -> Command {
    let mut program = Command::new(std::env::current_exe().expect("this program"));
    program
        .args(["--exact", "tests::reaching::stands_for_the_program"])
        .args(["--nocapture", "--quiet"])
        .env(PROGRAM, fake.program())
        .env(HOST, host)
        .env(LINE, line)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Not in the foreground, wherever the tests are run.
        .process_group(0);
    program
}

fn start(fake: &Fake, host: &str, line: &str) -> Child {
    program(fake, host, line).spawn().expect("started")
}

fn run(fake: &Fake, host: &str, line: &str, input: &str) -> Output {
    let mut child = start(fake, host, line);
    let mut to = child.stdin.take().expect("input");
    to.write_all(input.as_bytes()).expect("sent");
    drop(to);
    child.wait_with_output().expect("ended")
}

fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Send it to the program alone, or to everything that it started in its group too.
fn signal(child: &Child, name: &str, to_all: bool) {
    let group = if to_all { "-" } else { "" };
    let sent = Command::new("kill")
        .args([name, "--", &format!("{group}{}", child.id())])
        .status();
    assert!(sent.expect("kill").success());
}

/// How often a command was started.
fn starts(fake: &Fake) -> usize {
    fake.read("ids").lines().count()
}

#[test]
fn a_command_has_its_streams_its_words_and_its_exit_code() {
    let fake = Fake::new(&[]);
    let line = r#"printf '<%s>' "a  b" '$HOME' "ü\"" ''; cat; echo wrong >&2; exit 7"#;
    let output = run(&fake, "desk", line, "from here");
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.ends_with(r#"<a  b><$HOME><ü"><>from here"#),
        "{printed}"
    );
    assert_eq!(errors(&output), "wrong\n");
    assert_eq!(output.status.code(), Some(7));
}

#[test]
fn what_bmux_says_itself_is_enough() {
    let fake = Fake::new(&[]);
    let output = run(&fake, "off", "true", "");
    assert_eq!(errors(&output), "bmux: could not reach off\n");
    assert_eq!(output.status.code(), Some(255));
    assert!(
        !exists(&fake.path("asked")),
        "it never ran, which is certain"
    );
}

#[test]
fn a_lost_command_is_asked_for_and_never_run_again() {
    for host in ["lost", "killed"] {
        for (became, code, says) in [
            (r#"{"state":"exited","code":3}"#, 3, "ended on"),
            (r#"{"state":"exited","code":0}"#, 255, "succeeded on"),
            (r#"{"state":"signalled","signal":9}"#, 137, "signal 9"),
            (r#"{"state":"none"}"#, 255, "never ran"),
            (r#"{"state":"unknown"}"#, 255, "may still run"),
            (r#"{"state":"something new"}"#, 255, "may still run"),
        ] {
            let fake = Fake::new(&[]);
            fake.write("became.json", became);
            let line = format!("echo ran >>'{}'", fake.path("ran").display());
            let output = run(&fake, host, &line, "");
            let errors = errors(&output);
            assert_eq!(output.status.code(), Some(code), "{became}: {errors}");
            assert!(errors.contains(says), "{errors}");
            assert_eq!((starts(&fake), &*fake.read("ran")), (1, "ran\n"));
            let id = fake.read("ids");
            let asked = format!("remote result {host} {} --json", id.trim());
            assert!(fake.read("log").contains(&asked), "asked by its own name");
        }
    }
}

#[test]
fn one_that_nobody_can_tell_of_is_given_up() {
    let fake = Fake::new(&[]);
    fake.write("became.json", r#"{"state":"running"}"#);
    let output = run(&fake, "lost", "true", "");
    assert_eq!(output.status.code(), Some(255));
    assert!(errors(&output).contains("may still run"));
    assert_eq!(starts(&fake), 1);
}

/// A command that tells when it runs, and when it is asked to end.
fn long(fake: &Fake) -> String {
    format!(
        "trap 'echo >\"{0}/told\"; exit 0' TERM; echo >'{0}/runs'; while :; do sleep 0.05; done",
        fake.directory.path().display()
    )
}

#[test]
fn whoever_cancels_ends_the_command_there() {
    for (name, to_all) in [
        ("TERM", false),
        ("INT", false),
        ("HUP", false),
        ("INT", true),
        ("TERM", true),
    ] {
        let fake = Fake::new(&[]);
        let mut child = start(&fake, "desk", &long(&fake));
        wait_for("it runs", || exists(&fake.path("runs")));
        signal(&child, &format!("-{name}"), to_all);
        wait_for("it was told", || exists(&fake.path("told")));
        let status = child.wait().expect("ended");
        assert_eq!(status.code(), Some(143), "{name}");
        // The second one would kill the command.
        assert_eq!(fake.read("ended"), format!("{name}\n"));
    }
}

/// `script` gives it a terminal, in the foreground of which it runs with all that it starts. `first`
/// is done there before.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn in_a_terminal(fake: &Fake, host: &str, line: &str, first: &str) -> Command {
    let start = format!(
        "{first}; exec '{}' --exact tests::reaching::stands_for_the_program --nocapture --quiet",
        std::env::current_exe().expect("this program").display()
    );
    let mut terminal = if cfg!(target_os = "macos") {
        let mut script = Command::new("/usr/bin/script");
        script.args(["-q", "/dev/null", "sh", "-c", &start]);
        script
    } else {
        let mut script = Command::new("script");
        script.args(["-qec", &start, "/dev/null"]);
        script
    };
    terminal
        .env(PROGRAM, fake.program())
        .env(HOST, host)
        .env(LINE, line)
        .stdin(Stdio::piped());
    terminal
}

/// The same for a command that has the terminal too. Returns what was on it, and the exit code.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn with_the_terminal(fake: &Fake, host: &str, line: &str) -> (String, Option<i32>) {
    let mut terminal = in_a_terminal(fake, host, line, "stty cols 71 rows 23")
        .env(TERMINAL, "1")
        .env(KEY, format!("key-{host}"))
        .stdout(Stdio::piped())
        .spawn()
        .expect("script");
    // It ends when its input does.
    let keys = terminal.stdin.take();
    let output = terminal.stdout.take().expect("output");
    let shown = std::io::read_to_string(output).expect("shown");
    drop(keys);
    (shown, terminal.wait().expect("ended").code())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_shell_has_the_terminal_and_its_exit_code() {
    let fake = Fake::new(&[host("desk", "")]);
    let (shown, code) = with_the_terminal(&fake, "desk", "stty size; exit 7");
    assert!(shown.contains("23 71"), "{shown}");
    assert_eq!(code, Some(7), "{shown}");
    let log = fake.read("log");
    assert!(log.contains("remote exec --terminal --id bcode-"), "{log}");
    assert!(
        log.contains(" --key key-desk desk -- sh -c stty size"),
        "{log}"
    );
}

/// A shell is over then, and whoever sits there does not wait to hear how it ended.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_lost_terminal_is_told_at_once() {
    for name in ["lost", "killed"] {
        let fake = Fake::new(&[host(name, "")]);
        let (shown, code) = with_the_terminal(&fake, name, "true");
        assert_eq!(code, Some(255), "{shown}");
        let says = format!("the connection to {name} was lost");
        assert!(shown.contains(&says), "{shown}");
        assert_eq!(starts(&fake), 1);
        assert!(!exists(&fake.path("asked")), "{shown}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_computer_that_turns_out_to_be_too_old_still_connects() {
    let fake = Fake::new(&[host("aged", "")]);
    let (shown, code) = with_the_terminal(&fake, "aged", "true");
    assert_eq!(code, Some(255), "{shown}");
    assert!(shown.contains("`bmux connect aged` still works"), "{shown}");
    assert_eq!(starts(&fake), 0);
}

#[test]
fn another_computer_by_that_name_gets_nothing() {
    let fake = Fake::new(&[host("desk", r#""host_key":"key-friend""#)]);
    let line = format!("cat >'{}'", fake.path("given").display());
    let mut child = program(&fake, "desk", &line)
        .env(KEY, "key-desk")
        .spawn()
        .expect("started");
    // It does not wait for its input.
    let input = child.stdin.take();
    let output = child.wait_with_output().expect("ended");
    drop(input);
    assert_eq!(output.status.code(), Some(255));
    let errors = errors(&output);
    assert!(
        errors.contains("not the computer with that key"),
        "{errors}"
    );
    assert_eq!(starts(&fake), 0);
    assert!(!exists(&fake.path("asked")), "it never ran");
}

#[test]
fn what_became_of_a_command_is_asked_of_the_same_computer() {
    let fake = Fake::new(&[host("lost", "")]);
    fake.write("became.json", r#"{"state":"exited","code":3}"#);
    let mut lost = program(&fake, "lost", "true");
    let output = lost.env(KEY, "key-lost").output().expect("ended");
    assert_eq!(output.status.code(), Some(3), "{}", errors(&output));
    let id = fake.read("ids");
    let asked = format!("remote result --key key-lost lost {} --json", id.trim());
    assert!(fake.read("log").contains(&asked));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_interrupt_in_a_terminal_reaches_the_command_once() {
    // By the key, which the terminal sends to `bmux` as well, or for it alone, which only Linux tells.
    let ways: &[bool] = if cfg!(target_os = "linux") {
        &[true, false]
    } else {
        &[true]
    };
    for &is_key in ways {
        let fake = Fake::new(&[]);
        let first = format!("echo $$ >'{}'", fake.path("pid").display());
        let mut terminal = in_a_terminal(&fake, "desk", &long(&fake), &first)
            .stdout(Stdio::null())
            .spawn()
            .expect("script");
        let mut keys = terminal.stdin.take().expect("keys");
        wait_for("it runs", || exists(&fake.path("runs")));
        if is_key {
            keys.write_all(b"\x03").expect("Ctrl-C");
        } else {
            let sent = Command::new("kill")
                .args(["-INT", fake.read("pid").trim()])
                .status();
            assert!(sent.expect("kill").success());
        }
        wait_for("it was told", || exists(&fake.path("told")));
        assert_eq!(terminal.wait().expect("ended").code(), Some(143));
        assert_eq!(fake.read("ended"), "INT\n");
    }
}

#[tokio::test]
async fn nobody_waits_longer_for_one_answer_than_for_all() {
    let fake = Fake::new(&[]);
    // The second answer is still to come when the time is over.
    fake.write("slow-result", "1.5");
    let place = Place {
        name: "lost".to_owned(),
        key: None,
    };
    let mut reach = Reach::new(fake.program(), place, false);
    reach.asks_for = Duration::from_secs(2);
    reach.pause = Duration::from_millis(50);
    let began = Instant::now();
    assert_eq!(reach.run(Some("true")).await, 255);
    let took = began.elapsed();
    assert!(took < Duration::from_millis(2800), "{took:?}");
}

#[test]
fn it_ends_there_too_when_this_program_is_killed() {
    let fake = Fake::new(&[]);
    let mut child = start(&fake, "desk", &long(&fake));
    wait_for("it runs", || exists(&fake.path("runs")));
    child.kill().expect("killed");
    child.wait().expect("ended");
    wait_for("it was told", || exists(&fake.path("told")));
}
