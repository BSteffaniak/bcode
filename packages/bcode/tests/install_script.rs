//! `scripts/install.sh` and `bcode update` against a local server with small releases.
#![cfg(unix)]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/install.sh");
const TARGET: &str = "x86_64-unknown-linux-gnu.tar.gz";

#[derive(Clone)]
struct Answer {
    body: Vec<u8>,
    /// The length that the header claims.
    length: usize,
}

type Files = Arc<Mutex<BTreeMap<String, Answer>>>;

fn answer(stream: &TcpStream, files: &Files) -> std::io::Result<()> {
    let mut lines = BufReader::new(stream).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    while lines
        .next()
        .transpose()?
        .is_some_and(|line| !line.is_empty())
    {}
    let path = request.split(' ').nth(1).unwrap_or_default();
    let file = files.lock().unwrap().get(path).cloned();
    let mut stream = stream;
    if let Some(Answer { body, length }) = file {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )?;
        stream.write_all(&body)
    } else {
        write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }
}

/// A home directory and the releases that an installation in it can find.
struct World {
    home: tempfile::TempDir,
    address: SocketAddr,
    files: Files,
    tags: Vec<String>,
}

impl World {
    fn new(tags: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let files = Files::default();
        let served = Arc::clone(&files);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                // A client that goes away early is part of some tests.
                let _ = answer(&stream, &served);
            }
        });
        let mut world = Self {
            home: tempfile::tempdir().unwrap(),
            address,
            files,
            tags: Vec::new(),
        };
        // The releases are for one system, whatever this one is.
        world.script(
            "tools/uname",
            "case $1 in -s) echo Linux ;; -m) echo x86_64 ;; esac",
        );
        world.publish(tags);
        world
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.path().join(relative)
    }

    fn installation(&self) -> PathBuf {
        self.path(".local/lib/bcode-releases")
    }

    fn script(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn serve(&self, path: String, body: Vec<u8>) {
        let length = body.len();
        let answer = Answer { body, length };
        self.files.lock().unwrap().insert(path, answer);
    }

    fn change(&self, path: &str, change: impl FnOnce(&mut Answer)) {
        change(self.files.lock().unwrap().get_mut(path).unwrap());
    }

    /// Releases whose program tells the version of the file beside it.
    fn publish(&mut self, tags: &[&str]) {
        for tag in tags {
            self.script(
                "build/bcode",
                // As Bcode does, fail on a configuration that cannot be read.
                "[ ! -e \"$XDG_CONFIG_HOME/bcode/bcode.toml\" ] || exit 1\n\
                 echo \"bcode $(cat \"$(dirname \"$(readlink -f \"$0\")\")/data/version\")\"",
            );
            std::fs::create_dir_all(self.path("build/data")).unwrap();
            std::fs::write(self.path("build/data/version"), tag).unwrap();
            let archive = self.path("archive");
            let packed = Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(self.path("build"))
                .arg(".")
                .status()
                .unwrap();
            assert!(packed.success());
            let archive = std::fs::read(archive).unwrap();
            let checksum = Self::checksum(&self.path("archive"));
            self.serve(Self::archive(tag), archive);
            self.serve(
                format!("{}.sha256", Self::archive(tag)),
                format!("{checksum}  bcode-{tag}-{TARGET}\n").into_bytes(),
            );
            self.tags.push((*tag).to_owned());
        }
        let mut list = String::new();
        for tag in &self.tags {
            // A description can contain anything.
            write!(
                list,
                r#"{{"tag_name": "{tag}","body":"\"tag_name\": \"v99.0.0\", {{}}"}},"#
            )
            .unwrap();
        }
        let list = format!("[{}]", list.trim_end_matches(','));
        self.serve("/list".to_owned(), list.into_bytes());
    }

    fn checksum(file: &Path) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(std::fs::read(file).unwrap()))
    }

    fn archive(tag: &str) -> String {
        format!("/releases/download/{tag}/bcode-{tag}-{TARGET}")
    }

    /// `command` with this home and these releases.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("tools").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env(
                "BCODE_RELEASES_URL",
                format!("http://{}/releases", self.address),
            )
            .env(
                "BCODE_RELEASES_API",
                format!("http://{}/list", self.address),
            )
            .env("NO_PROXY", "*");
        command
    }

    fn install(&self, arguments: &[&str]) -> Output {
        self.command("sh")
            .arg(SCRIPT)
            .args(arguments)
            .output()
            .unwrap()
    }

    fn succeeds(&self, arguments: &[&str]) -> String {
        let output = self.install(arguments);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn fails(&self, arguments: &[&str]) -> String {
        let output = self.install(arguments);
        assert!(!output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// What the installed command answers, or nothing without one.
    fn installed(&self) -> Option<String> {
        let output = self.command(self.path(".local/bin/bcode")).output().ok()?;
        let text = String::from_utf8(output.stdout).unwrap();
        Some(text.trim().trim_start_matches("bcode ").to_owned())
    }

    /// The versions kept; nothing else may be left of an installation.
    fn kept(&self) -> Vec<String> {
        let names = |directory: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let root = self.installation();
        for name in names(&root) {
            assert!(
                ["bcode", "channel", "previous", "versions"].contains(&name.as_str()),
                "left behind: {name}"
            );
        }
        names(&root.join("versions"))
    }
}

#[test]
fn installs_updates_and_goes_back() {
    let mut world = World::new(&["v0.9.0", "v0.10.0", "v0.11.0-alpha.1"]);
    let output = world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v0.10.0"));
    assert!(output.contains("is not in PATH"), "{output}");
    assert!(output.contains(world.path(".local/bin/bcode").to_str().unwrap()));

    // A second run finds everything done, and downloads nothing.
    world.change(&World::archive("v0.10.0"), |file| file.body.clear());
    assert!(world.succeeds(&[]).contains("v0.10.0 is installed"));

    world.publish(&["v0.10.1", "v0.10.2"]);
    let output = world.succeeds(&["--check"]);
    assert!(output.contains("v0.10.2 is available"), "{output}");
    assert_eq!(world.installed().as_deref(), Some("v0.10.0"));
    world.succeeds(&["--version", "v0.10.1"]);
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v0.10.2"));
    assert_eq!(world.kept(), ["v0.10.1", "v0.10.2"]);

    let output = world.succeeds(&["--rollback"]);
    assert!(output.contains("from Bcode v0.10.2 to v0.10.1"), "{output}");
    assert_eq!(world.installed().as_deref(), Some("v0.10.1"));
    world.succeeds(&["--rollback"]);
    assert_eq!(world.installed().as_deref(), Some("v0.10.2"));
    assert_eq!(world.kept(), ["v0.10.1", "v0.10.2"]);
}

#[test]
fn channels_follow_semantic_versions() {
    let mut world = World::new(&["v1.0.0-alpha.2", "v1.0.0-alpha.10", "v1.0.0-alpha"]);
    assert!(world.fails(&["--channel", "stable"]).contains("no release"));
    // Until there is a stable release, an installation without a choice takes alphas.
    assert!(world.succeeds(&[]).contains("takes the newest alpha"));
    assert_eq!(world.installed().as_deref(), Some("v1.0.0-alpha.10"));
    world.publish(&["v1.0.0-alpha.11"]);
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v1.0.0-alpha.11"));

    // From then on it stays with the stable ones.
    world.publish(&["v1.0.0", "v1.0.0-beta.1", "v0.9.9", "v1.1.0-alpha.1"]);
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v1.0.0"));
    assert!(world.succeeds(&[]).contains("v1.0.0 is installed"));
    world.succeeds(&["--channel", "alpha"]);
    assert_eq!(world.installed().as_deref(), Some("v1.1.0-alpha.1"));

    // Changing to stable never installs an older version, and stays chosen.
    let output = world.succeeds(&["--channel", "stable"]);
    assert!(output.contains("is newer than v1.0.0"), "{output}");
    assert_eq!(world.installed().as_deref(), Some("v1.1.0-alpha.1"));
    world.publish(&["v1.1.0", "v1.2.0-alpha.1"]);
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v1.1.0"));
}

#[test]
fn a_withdrawn_stable_release_does_not_lead_to_an_alpha() {
    let mut world = World::new(&["v1.0.0", "v1.1.0-alpha.1"]);
    world.succeeds(&[]);
    world.tags.retain(|tag| tag != "v1.0.0");
    world.publish(&[]);
    // Without a choice, and with one.
    assert!(world.fails(&[]).contains("no release in the stable"));
    world.publish(&["v1.0.0"]);
    world.succeeds(&["--channel", "stable"]);
    world.tags.retain(|tag| tag != "v1.0.0");
    world.publish(&[]);
    assert!(world.fails(&[]).contains("no release in the stable"));
    assert_eq!(world.installed().as_deref(), Some("v1.0.0"));
    let channel = std::fs::read_to_string(world.installation().join("channel")).unwrap();
    assert_eq!(channel, "stable\n");
}

#[test]
fn only_one_changes_the_versions_at_a_time() {
    let mut world = World::new(&["v1.0.0"]);
    world.succeeds(&[]);
    world.publish(&["v1.0.1"]);
    world.succeeds(&[]);
    let lock = world.installation().join(".lock");
    let hold = |holder: &str| {
        std::fs::create_dir(&lock).unwrap();
        std::fs::write(lock.join("holder"), holder).unwrap();
    };

    // The test's `uname` gives no name of the machine.
    hold(&format!("{} \n", std::process::id()));
    world.publish(&["v1.0.2"]);
    assert!(world.fails(&[]).contains("another installation or update"));
    assert!(
        world
            .fails(&["--rollback"])
            .contains("another installation")
    );
    assert!(world.succeeds(&["--check"]).contains("v1.0.2 is available"));
    assert_eq!(world.installed().as_deref(), Some("v1.0.1"));
    std::fs::remove_dir_all(&lock).unwrap();
    hold("1 elsewhere\n");
    assert!(world.fails(&[]).contains("another installation or update"));
    std::fs::remove_dir_all(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    assert!(world.fails(&[]).contains("another installation or update"));
    std::fs::remove_dir_all(&lock).unwrap();

    // One that ended without releasing the lock does not block the next.
    let mut ended = Command::new("true").spawn().unwrap();
    ended.wait().unwrap();
    hold(&format!("{} \n", ended.id()));
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v1.0.2"));

    // At the same time, all end with a program that runs, and nothing is left behind.
    world.publish(&["v1.0.3"]);
    std::thread::scope(|scope| {
        for arguments in [&[][..], &["--version", "v1.0.0"], &["--rollback"], &[]] {
            scope.spawn(|| world.install(arguments));
        }
    });
    assert!(
        world
            .installed()
            .is_some_and(|version| version.starts_with('v'))
    );
    assert!(world.kept().len() <= 2);
}

#[test]
fn versions_of_other_programs_are_kept() {
    let mut world = World::new(&["v1.0.0"]);
    let versions = world.installation().join("versions");
    std::fs::create_dir_all(versions.join("3.12.1")).unwrap();
    assert!(world.fails(&[]).contains("versions of another program"));
    assert_eq!(world.kept(), ["3.12.1"]);

    // Also when they come into an installation of this script later.
    std::fs::remove_dir(versions.join("3.12.1")).unwrap();
    world.succeeds(&[]);
    std::fs::create_dir(versions.join("3.12.1")).unwrap();
    std::fs::create_dir(versions.join("v1.0.2")).unwrap();
    world.publish(&["v1.0.1"]);
    world.succeeds(&[]);
    world.publish(&["v1.0.2"]);
    assert!(world.fails(&[]).contains("v1.0.2 is not from this script"));
    assert_eq!(world.kept(), ["3.12.1", "v1.0.0", "v1.0.1", "v1.0.2"]);
}

#[test]
fn a_bad_download_changes_nothing() {
    let mut world = World::new(&["v1.0.0"]);
    let archive = World::archive("v1.0.0");
    let checksum = format!("{archive}.sha256");

    world.change(&checksum, |file| file.body[..64].fill(b'0'));
    assert!(world.fails(&[]).contains("does not match its checksum"));
    assert_eq!(world.installed(), None);
    // An empty checksum file matches nothing either.
    world.change(&checksum, |file| {
        file.body.clear();
        file.length = 0;
    });
    assert!(world.fails(&[]).contains("does not match its checksum"));

    world.publish(&["v1.0.0"]);
    world.succeeds(&[]);
    world.publish(&["v1.0.1"]);
    world.change(&World::archive("v1.0.1"), |file| file.body.truncate(100));
    assert!(world.fails(&[]).contains("could not download Bcode v1.0.1"));
    assert_eq!(world.installed().as_deref(), Some("v1.0.0"));
    assert_eq!(world.kept(), ["v1.0.0"]);
}

#[test]
fn a_full_disk_changes_nothing() {
    let mut world = World::new(&["v1.0.0"]);
    world.succeeds(&[]);
    world.publish(&["v1.0.1"]);
    // Larger than the limit below.
    let archive = World::archive("v1.0.1");
    world.change(&archive, |file| {
        file.body.resize(4 << 20, 0);
        file.length = file.body.len();
    });
    // A write beyond the limit fails, as it does on a full disk, once the signal is ignored.
    let output = world
        .command("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 1024; exec sh \"$0\"", SCRIPT])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("could not download Bcode v1.0.1"), "{error}");
    assert_eq!(world.installed().as_deref(), Some("v1.0.0"));
    assert_eq!(world.kept(), ["v1.0.0"]);
}

#[test]
fn a_command_from_elsewhere_is_kept() {
    let world = World::new(&["v1.0.0"]);
    world.script(".local/bin/bcode", "echo bcode mine");
    assert!(world.fails(&[]).contains("is not from this script"));
    assert_eq!(world.installed().as_deref(), Some("mine"));

    // The link that `bcode machine` makes is taken over.
    let command = world.path(".local/bin/bcode");
    std::fs::remove_file(&command).unwrap();
    symlink("../lib/bcode/bcode", &command).unwrap();
    world.succeeds(&[]);
    assert_eq!(world.installed().as_deref(), Some("v1.0.0"));
}

#[cfg(feature = "app")]
#[test]
fn bcode_update_replaces_its_own_installation_only() {
    let world = World::new(&["v1.0.0"]);
    // Nothing of the configuration is needed to repair an installation.
    let config = world.path("config/bcode");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("bcode.toml"), "not toml [").unwrap();
    let update = |program: &Path, arguments: &[&str]| {
        world
            .command(program)
            .env("XDG_CONFIG_HOME", world.path("config"))
            .arg("update")
            .args(arguments)
            .output()
            .unwrap()
    };

    let output = update(Path::new(env!("CARGO_BIN_EXE_bcode")), &[]);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("not from Bcode's install script"), "{error}");

    // The program of this build in the place of an installed version.
    let root = world.path("elsewhere");
    let program = root.join("versions/v0.1.0/bcode");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_bcode"), &program).unwrap();
    symlink("versions/v0.1.0/bcode", root.join("bcode")).unwrap();
    let command = root.join("bcode");

    let output = update(&command, &["--check"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("installed is v0.1.0"), "{text}");
    let output = update(&command, &[]);
    assert!(output.status.success(), "{output:?}");
    let version = world.command(&command).output().unwrap();
    assert_eq!(version.stdout, b"bcode v1.0.0\n");
    // The version before is still there, for what runs and for going back.
    assert!(program.exists());
    assert!(!world.path(".local/bin/bcode").exists());
}
