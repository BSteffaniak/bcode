use super::{attached::run, *};
use crate::{fleet::Fleet, providers::Providers};
use std::{
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// What was shown so far.
#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<Vec<u8>>>);

impl Seen {
    pub fn all(&self) -> Vec<u8> {
        self.0.lock().expect("seen").clone()
    }
}

impl Write for Seen {
    fn write(&mut self, part: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("seen").extend(part);
        Ok(part.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Wants to know nothing beside the output.
struct Nobody;

impl Hears for Nobody {
    fn note(&self, _text: &str) {}
}

async fn web(providers: &Providers<'_>) -> Machine {
    let provider = providers.all().await[0];
    provider.machines().await.expect("asked").machines.remove(0)
}

/// What a command came to, and what it printed.
async fn ran(
    fleet: &Fleet,
    command: &str,
    input: &'static [u8],
) -> (Result<u8, String>, Vec<u8>, Vec<u8>) {
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let (output, errors) = (Seen::default(), Seen::default());
    let shown = Shown::to(output.clone(), errors.clone());
    let done = run(
        None,
        provider,
        &web(&providers).await,
        command,
        input,
        shown,
    )
    .await;
    (done, output.all(), errors.all())
}

fn files(directory: PathBuf) -> Vec<PathBuf> {
    std::fs::read_dir(directory).map_or_else(
        |_| Vec::new(),
        |all| all.map(|one| one.expect("entry").path()).collect(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_gets_its_input_and_passes_all_on() {
    let fleet = Fleet::new(["web"]);
    let bytes: &'static [u8] = &[0, 255, b'\n', 0, b'a'];
    let done = ran(&fleet, "cat; echo \"it's\" >&2; exit 7", bytes).await;
    assert_eq!(done, (Ok(7), bytes.to_vec(), b"it's\n".to_vec()));
    let done = ran(&fleet, "cat; kill -9 $$", b"").await;
    assert_eq!(done, (Ok(137), Vec::new(), Vec::new()));
    // Much of it arrives whole, also what comes without anybody waiting for input.
    let much = "head -c 3000000 /dev/zero | tr '\\0' a";
    let (done, output, _) = ran(&fleet, much, b"unread").await;
    assert_eq!((done, output.len()), (Ok(0), 3_000_000));
    // Something that goes on with its output does not hold it up.
    let done = ran(&fleet, "sleep 20 & echo on", b"").await;
    assert_eq!(done, (Ok(0), b"on\n".to_vec(), Vec::new()));
    // Nothing of them stays.
    let state = fleet.home("web").join(".local/state/bcode");
    assert_eq!(files(state.join("runs")), Vec::<PathBuf>::new());
    assert_eq!(files(state.join("uses")), Vec::<PathBuf>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_goes_on_when_its_connection_breaks_and_runs_once() {
    let fleet = Fleet::new(["web"]);
    // Whoever follows it is gone in the middle.
    let command = "echo ran >>ran; echo before; sleep 1\n\
                   read -r reader _ <.local/state/bcode/runs/*/read && kill -9 \"$reader\"\n\
                   echo after; exit 3";
    let (done, output, _) = ran(&fleet, command, b"").await;
    assert_eq!((done, &*output), (Ok(3), &b"before\nafter\n"[..]));
    let ran = std::fs::read_to_string(fleet.home("web").join("ran"));
    assert_eq!(ran.expect("ran"), "ran\n");
}

/// Have something happen on a machine whenever it is reached.
pub(super) fn first(fleet: &mut Fleet, does: &str) {
    let last = fleet.fake.reach.last_mut().expect("command");
    *last = last.replace(
        "[ ! -e unreachable ]",
        &format!("{does}; [ ! -e unreachable ]"),
    );
}

/// Gives this, and then nothing for ever.
struct Open(&'static [u8]);

impl std::io::Read for Open {
    fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> {
        if self.0.is_empty() {
            std::thread::park_timeout(Duration::from_mins(5));
        }
        std::io::Read::read(&mut self.0, to)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_gets_signals_as_from_a_terminal() {
    let fleet = Fleet::new(["web"]);
    for signal in ["INT", "QUIT"] {
        let command = format!("trap 'echo caught; exit 5' {signal}; kill -{signal} $$; echo not");
        let done = ran(&fleet, &command, b"").await;
        assert_eq!(done, (Ok(5), b"caught\n".to_vec(), Vec::new()), "{signal}");
    }
}

#[test]
fn whoever_reads_slowly_gets_the_end_too() {
    let home = tempfile::tempdir().expect("directory");
    let print = "dd if=/dev/zero bs=65536 count=512 2>/dev/null; sleep 0.5; head -c 5000 /dev/zero";
    let mut child = std::process::Command::new("sh")
        .args(["-c", &script("begin_run one ''; follow_run one 0 0")])
        .env("HOME", home.path())
        .env("BCODE_RUN_KEEPS", "1000000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("shell");
    let mut stdin = child.stdin.take().expect("input");
    write!(stdin, "\n{print}\nend").expect("written");
    drop(stdin);
    let mut output = std::io::BufReader::new(child.stdout.take().expect("output"));
    let (mut size, mut line) = (0, Vec::new());
    loop {
        line.clear();
        std::io::BufRead::read_until(&mut output, b'\n', &mut line).expect("read");
        match read(&line).expect("told") {
            Told::Printed(Stream::Output, part) => {
                // Longer than what the output of something that goes on gets.
                if size < 2_000_000 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                size += part.len();
            }
            Told::Nothing => {}
            Told::Sizes(sizes) => assert_eq!(sizes, [512 * 65536 + 5000, 0]),
            told => {
                assert_eq!(told, Told::Ended(0));
                break;
            }
        }
    }
    child.wait().expect("ended");
    assert_eq!(size, 512 * 65536 + 5000);
}

#[tokio::test(flavor = "multi_thread")]
async fn printing_line_by_line_takes_no_program_for_each() {
    let mut fleet = Fleet::new(["web"]);
    for program in ["dd", "wc", "tail"] {
        let count = format!(
            "#!/bin/sh\necho >>\"$HOME/started\"\nPATH=${{PATH#*:}} exec {program} \"$@\"\n"
        );
        fleet.program("web", program, &count);
    }
    first(&mut fleet, "PATH=$HOME/bin:$PATH");
    let command = "i=0; while [ $i -lt 100000 ]; do echo line; i=$((i + 1)); done";
    let (done, output, _) = ran(&fleet, command, b"").await;
    assert_eq!((done, output.len()), (Ok(0), 500_000));
    let started = std::fs::read(fleet.home("web").join("started")).expect("started");
    assert!(started.len() < 400, "{}", started.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn input_is_sent_again_until_the_first_of_it_arrived() {
    let mut fleet = Fleet::new(["web"]);
    let breaks = "case $0 in *'feed_run '*-*-*) [ -e tried ] || { : >tried; exit 255; };; esac";
    first(&mut fleet, breaks);
    let done = ran(&fleet, "cat", b"all of it").await;
    assert_eq!(done, (Ok(0), b"all of it".to_vec(), Vec::new()));
    assert!(fleet.home("web").join("tried").exists());

    // Also when it breaks right after the machine said that it is ready.
    let mut fleet = Fleet::new(["web"]);
    let breaks = "case $0 in *'feed_run '*-*-*) [ -e tried ] || { : >tried; PATH=$HOME/half:$PATH; export PATH; };; esac";
    first(&mut fleet, breaks);
    // The shell of the first feeder ends when it reads.
    let half = fleet.home("web").join("half");
    std::fs::create_dir(&half).expect("directory");
    let shell = "#!/bin/sh\ncase $2 in *'feed_run '*-*-*) exec /bin/sh -c \"read() { exit 1; }\n$2\";; esac\nexec /bin/sh \"$@\"\n";
    fleet.program("web", "../half/sh", shell);
    let done = ran(&fleet, "cat", b"all of it").await;
    assert_eq!(done, (Ok(0), b"all of it".to_vec(), Vec::new()));
    assert!(fleet.home("web").join("tried").exists());

    // After that, nobody knows how much arrived.
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let provider = providers.all().await[0];
    let output = Seen::default();
    let shown = Shown::to(output.clone(), std::io::sink());
    let command = "read -r line; echo \"$line\"; pkill -f \"feed_run $(ls ~/.local/state/bcode/runs)\"; sleep 60";
    let done = run(
        None,
        provider,
        &web(&providers).await,
        command,
        Open(b"first\n"),
        shown,
    )
    .await;
    let error = done.expect_err("broke off");
    assert!(error.contains("its input broke off"), "{error}");
    // What was there before is shown.
    assert_eq!(output.all(), b"first\n");
}

#[test]
fn what_is_left_of_a_command_goes_after_a_week() {
    let home = tempfile::tempdir().expect("directory");
    let runs = home.path().join(".local/state/bcode/runs");
    let does = |what: &str| {
        let mut child = std::process::Command::new("sh")
            .args(["-c", &script(what)])
            .env("HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("shell");
        let mut stdin = child.stdin.take().expect("input");
        let _ = write!(stdin, "\nsleep 30\nend");
        drop(stdin);
        assert!(child.wait().expect("ended").success());
    };
    does("begin_run quiet ''; while [ ! -e \"$runs/quiet/pid\" ]; do sleep 0.1; done");
    // As after a restart in the middle.
    std::fs::create_dir(runs.join("lost")).expect("directory");
    std::fs::write(runs.join("lost/command"), "secret").expect("written");
    std::fs::write(runs.join("lost/pid"), "1 somebody else\n").expect("written");
    let old = std::process::Command::new("touch")
        .args(["-t", "202001010000"])
        .args([runs.join("quiet"), runs.join("lost")])
        .status();
    assert!(old.expect("touch").success());
    // Also while nobody can tell which process that is.
    does("which_one() { :; }; begin_run new ''");
    let mut left = files(runs);
    left.sort();
    let left: Vec<_> = left.iter().filter_map(|path| path.file_name()).collect();
    assert_eq!(left, ["new", "quiet"]);
    let command = home.path().join(".local/state/bcode/runs/quiet/command");
    assert_eq!(std::fs::read(command).expect("command"), b"");
    // It has not ended because nobody can tell for a moment, and ends once somebody can.
    does(
        "read -r pid _ <\"$runs/quiet/pid\"; which_one() { :; }
        pause() { eval \"$which_one\"; sleep 0.1; }
        [ \"$(end_run quiet)\" = ended ] && ! kill -0 \"$pid\" 2>/dev/null",
    );
    does("end_run new");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_is_the_users_alone_and_ends_with_all_that_it_started() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let machine = web(&providers).await;
    let shown = Shown::to(std::io::sink(), std::io::sink());
    let command = "trap '' TERM; sleep 300 & echo $! >below; touch began; wait; sleep 300";
    let run = Run {
        pending_server: None,
        there: There {
            provider: providers.all().await[0],
            machine: &machine,
            id: "one",
        },
        begins: Some(&Begins {
            command: command.to_owned(),
            input: true,
            ..Begins::default()
        }),
        output: Some(&shown.0),
        hears: &Nobody,
        asks: true,
        is_ending: &AtomicBool::new(false),
    };
    let home = fleet.home("web");
    let follows = run.follow([0; 2]);
    let begins = async {
        while !home.join("began").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        ended = follows => panic!("{ended:?}"),
        () = begins => {}
    }
    let state = home.join(".local/state/bcode");
    let directory = state.join("runs/one");
    assert_eq!(files(state.join("uses")).len(), 1);
    for (path, wanted) in [
        (state.join("runs"), 0o700),
        (directory.clone(), 0o700),
        (directory.join("command"), 0o600),
    ] {
        let mode = std::fs::metadata(&path)
            .expect("there")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, wanted, "{path:?}");
    }
    let below = std::fs::read_to_string(home.join("below")).expect("process");
    run.cancel_after(std::future::ready(())).await;
    assert!(!directory.exists());
    assert_eq!(files(state.join("uses")), Vec::<PathBuf>::new());
    let runs = std::process::Command::new("kill")
        .args(["-0", below.trim()])
        .output();
    assert!(!runs.expect("kill").status.success());
    // Neither is anything left that saw to it, also when nobody gave it the input that it could have.
    let left = || {
        let directory = directory.to_str().expect("text");
        let left = std::process::Command::new("pgrep")
            .args(["-f", directory])
            .output();
        left.expect("pgrep").status.success()
    };
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while left() {
        assert!(std::time::Instant::now() < until, "something is left");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // One that is gone is not started again when somebody still follows it.
    let lost = std::process::Command::new("sh")
        .args(["-c", &script("follow_run one 0 0")])
        .env("HOME", &home)
        .output()
        .expect("shell");
    assert_eq!(read(&lost.stdout), Some(Told::Lost));
}

#[test]
fn what_a_machine_tells_is_read_with_care() {
    let output = |text: &str| Told::Printed(Stream::Output, text.into());
    assert_eq!(read(b"o aGk=\n"), Some(output("hi")));
    assert_eq!(read(b"o !\n"), None);
    assert_eq!(read(b"status 900\n"), None);
    let skipped = Told::Skipped(Stream::Errors, 9);
    assert_eq!(read(b"skipped e 9\n"), Some(skipped));
    let refused = Told::Refused("no\u{fffd}".to_owned());
    assert!(
        matches!(read(b"refused no\x1b\n"), Some(Told::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(read(b"waiting\n"), Some(Told::Nothing));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_never_sees_a_break_as_the_end_of_its_input() {
    let mut fleet = Fleet::new(["web"]);
    first(&mut fleet, "PATH=$HOME/bin:$PATH");
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let machine = web(&providers).await;
    for (id, is_whole) in [("whole", true), ("cut", false), ("killed", false)] {
        if id == "killed" {
            // The program that passes the input on ends in the middle.
            let cat = "#!/bin/sh\nif [ $# = 0 ] && (: >&4) 2>/dev/null; then head -c 4; kill -9 $$; fi\n\
                       exec /bin/cat \"$@\"\n";
            fleet.program("web", "cat", cat);
        }
        let run = Run {
            pending_server: None,
            there: There {
                provider: providers.all().await[0],
                machine: &machine,
                id,
            },
            begins: Some(&Begins {
                command: format!("cat >{id}; touch {id}.ended"),
                input: true,
                ..Begins::default()
            }),
            output: None,
            hears: &Nobody,
            asks: true,
            is_ending: &AtomicBool::new(false),
        };
        let feeds = async {
            let mut feeder = loop {
                match run.there.feeder(true).await {
                    Ok(Some(feeder)) => break feeder,
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            };
            let mut to = feeder.stdin.take().expect("input");
            tokio::io::AsyncWriteExt::write_all(&mut to, b"some")
                .await
                .expect("written");
            if is_whole {
                run.there.does("whole_input").await.expect("noted");
            }
            drop(to);
            feeder.wait().await.expect("ended");
        };
        let (ended, ()) = tokio::join!(run.follow([0; 2]), feeds);
        let status = ended.expect("ended").status;
        let has_ended = fleet.home("web").join(format!("{id}.ended")).exists();
        assert_eq!((status == 0, has_ended), (is_whole, is_whole), "{id}");
    }
}
