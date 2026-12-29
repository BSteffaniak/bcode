use super::*;
use crate::{fleet::Fleet, providers::Providers};
use std::{
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// What was shown so far.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<u8>>>);

impl Seen {
    fn all(&self) -> Vec<u8> {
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
    let done = run(provider, &web(&providers).await, command, input, shown).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_command_is_the_users_alone_and_ends_with_all_that_it_started() {
    let fleet = Fleet::new(["web"]);
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let machine = web(&providers).await;
    let run = Run {
        provider: providers.all().await[0],
        machine: &machine,
        id: "one".to_owned(),
        command: "trap '' TERM; sleep 300 & echo $! >below; touch began; wait; sleep 300",
    };
    let shown = Shown::to(std::io::sink(), std::io::sink());
    let home = fleet.home("web");
    let follows = run.follow(true, &shown);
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
    run.cancel().await;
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
