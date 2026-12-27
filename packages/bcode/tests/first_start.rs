//! The first start of Bcode in a real terminal, as a new user sees it: no account, no model
//! and no sessions.
//!
//! The configuration only names the plugins, so that a build with every plugin shows the same,
//! and turns off the prompt cache, which the offline fake provider does not have. The fake
//! provider signs in, lists its model and answers the first prompt. No real model provider,
//! account, network or user data is used.
#![cfg(all(
    unix,
    feature = "app",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyExit, PtyProcess, PtySize};
use bmux_terminal_grid::{GridLimits, TerminalGridStream, visible_text};

const NORMAL: PtySize = PtySize { cols: 80, rows: 24 };
const SMALL: PtySize = PtySize { cols: 40, rows: 12 };

const ACCEPTED_TOKEN: &str = "fake-token-nobody-may-read-1234567890";
const REFUSED_TOKEN: &str = "wrong-token-nobody-may-read-0987654321";

const ENTER: &str = "\r";
const ESCAPE: &str = "\x1b";
const ADVANCED: &str = "\x1bOQ";
/// F2 again: the setup from the list of models.
const SETUP: &str = ADVANCED;
const DOWN: &str = "\x1b[B";
const CONFIG: &str = r#"[plugins]
default = "none"
enabled = ["bcode.fake-provider", "bcode.default-agents"]
disabled = ["bcode.openai-compatible", "bcode.bedrock"]

[model.prompt_cache]
mode = "off"
"#;
const PATIENCE: Duration = Duration::from_secs(60);

/// The home of a new user. Its daemon is stopped when the test ends.
struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self::with_config(CONFIG)
    }

    fn with_config(config: &str) -> Self {
        let home = Self {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(home.path("work")).unwrap();
        std::fs::create_dir_all(home.path("config/bcode")).unwrap();
        std::fs::write(home.path("config/bcode/bcode.toml"), config).unwrap();
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// The environment of every process: nothing of the machine that runs the test.
    fn environment(&self) -> Vec<(&'static str, String)> {
        let path = |name| self.path(name).display().to_string();
        vec![
            ("HOME", path("")),
            ("XDG_CONFIG_HOME", path("config")),
            ("XDG_DATA_HOME", path("data")),
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
            ("LANG", "C.UTF-8".to_owned()),
            ("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1".to_owned()),
            ("BCODE_STATE_DIR", path("state")),
        ]
    }

    fn start(&self, size: PtySize, arguments: &[&str]) -> Screen {
        let process = PtyCommand::new("/usr/bin/env")
            .arg("-i")
            .args(
                self.environment()
                    .iter()
                    .map(|(name, value)| format!("{name}={value}")),
            )
            .arg(env!("CARGO_BIN_EXE_bcode"))
            .args(arguments)
            .current_dir(self.path("work"))
            .spawn(size)
            .unwrap();
        Screen {
            process,
            stream: TerminalGridStream::new(size.cols, size.rows, GridLimits::default()).unwrap(),
            output: Vec::new(),
            exit: None,
            size,
        }
    }

    /// Neither token is readable in any file that Bcode wrote; the vault encrypts them.
    fn assert_no_secret_in_files(&self) {
        let mut files = Vec::new();
        collect(self.root.path(), &mut files);
        assert_ne!(files.len(), 0);
        for file in files {
            let content = std::fs::read(&file).unwrap_or_default();
            assert_no_secret(&content, &file.display().to_string());
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_bcode"))
            .args(["server", "stop"])
            .env_clear()
            .envs(self.environment())
            .current_dir(self.path("work"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect(&entry.path(), files),
            Ok(kind) if kind.is_file() => files.push(entry.path()),
            _ => {}
        }
    }
}

fn assert_no_secret(bytes: &[u8], place: &str) {
    for token in [ACCEPTED_TOKEN, REFUSED_TOKEN] {
        assert!(
            !bytes
                .windows(token.len())
                .any(|window| window == token.as_bytes()),
            "a token is in {place}"
        );
    }
}

/// A terminal that runs Bcode, and what it shows.
struct Screen {
    process: PtyProcess,
    stream: TerminalGridStream,
    /// Everything that was ever written to the terminal.
    output: Vec<u8>,
    exit: Option<PtyExit>,
    size: PtySize,
}

impl Screen {
    fn read(&mut self, wait: Duration) {
        match self.process.next_event_timeout(wait) {
            Some(PtyEvent::Output(bytes)) => {
                self.stream.process(&bytes);
                self.output.extend(bytes);
            }
            Some(PtyEvent::Exited(exit)) => self.exit = Some(exit),
            Some(PtyEvent::Stdout(_)) | None => {}
        }
    }

    fn text(&self) -> String {
        visible_text(self.stream.grid(), 0, self.size.rows.into())
    }

    /// Read until `shown` holds for the screen, with every run of blanks as one.
    fn until(&mut self, what: &str, shown: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !shown(&words(&self.text())) {
            assert!(
                Instant::now() < deadline && self.exit.is_none(),
                "{what} did not appear:\n{}",
                self.text()
            );
            self.read(Duration::from_millis(50));
        }
    }

    fn see(&mut self, text: &str) {
        self.until(&format!("{text:?}"), |screen| screen.contains(text));
    }

    /// Wait for the end of the process, which succeeded and left `text` in the terminal.
    fn ends_well(&mut self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.exit.is_none() {
            assert!(Instant::now() < deadline, "still open:\n{}", self.text());
            self.read(Duration::from_millis(50));
        }
        assert!(
            self.exit.is_some_and(bmux_pty::PtyExit::success),
            "{}",
            self.text()
        );
        self.see(text);
    }

    fn keys(&self, keys: &str) {
        self.process.writer().unwrap().write(keys).unwrap();
    }
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Choose the fake provider and its method up to the question for the token.
fn begin_sign_in(screen: &mut Screen) {
    screen.see("Choose a provider");
    screen.keys(ENTER);
    screen.see("Fake token");
    screen.keys(ENTER);
    screen.see("Ready to sign in");
    screen.keys(ENTER);
    screen.see("Paste a fake token");
}

/// Sign in with a refused token first, and then with an accepted one.
fn sign_in(screen: &mut Screen) {
    begin_sign_in(screen);
    screen.keys(REFUSED_TOKEN);
    screen.keys(ENTER);
    // The reason is shown, and trying again keeps the provider, the method and the account.
    screen.see("The fake provider refused this token.");
    screen.keys(ENTER);
    screen.see("Paste a fake token");
    screen.keys(ACCEPTED_TOKEN);
    screen.keys(ENTER);
    screen.see("is connected");
}

/// Send `prompt` and wait for the answer, which repeats it.
fn converse(screen: &mut Screen, prompt: &str) {
    screen.see("Fake Echo");
    screen.keys(prompt);
    screen.see(prompt);
    screen.keys(ENTER);
    screen.until("the answer", |text| text.matches(prompt).count() >= 2);
}

/// The next start asks nothing and continues with the same account and model.
fn assert_second_start(home: &Home, size: PtySize) {
    let mut screen = home.start(size, &[]);
    converse(&mut screen, "hello again");
    assert_no_secret(&screen.output, "the terminal");
}

/// The short way: connect an account, confirm its model, and talk.
fn short_way(size: PtySize) {
    let home = Home::new();
    let mut screen = home.start(size, &[]);
    screen.see("Connect an account");
    screen.keys(ENTER);
    sign_in(&mut screen);
    screen.see("Fake provider — fake-echo");
    screen.keys(ENTER);
    converse(&mut screen, "hello from a new user");

    screen.keys("/rescan-imports");
    screen.see("/rescan-imports");
    screen.keys(ENTER);
    screen.see("No sessions to import were found");
    assert_no_secret(&screen.output, "the terminal");
    drop(screen);

    assert_second_start(&home, size);
    home.assert_no_secret_in_files();
}

/// The whole setup: every step does its work where it is chosen.
fn whole_setup(size: PtySize) {
    let home = Home::new();
    let mut screen = home.start(size, &[]);
    screen.see("Connect an account");
    screen.keys(ADVANCED);
    screen.see("> Account");
    screen.keys("l");
    screen.see("Connect an account and choose a model before the start.");
    screen.keys("p");
    sign_in(&mut screen);

    screen.see("> Model");
    screen.keys(ENTER);
    // The account that was just connected is selected as soon as its models are listed.
    screen.see("Fake Echo Fake provider");
    screen.keys(ENTER);
    screen.see("is your model now");
    screen.see("Account: fake");

    screen.keys("r");
    screen.see("1 of 3");
    screen.keys(DOWN);
    // Only a choice that was shown can be confirmed.
    screen.see("2 of 3");
    screen.keys(ENTER);
    screen.see("Permissions: Ask before every action");

    screen.keys("t");
    screen.see("(current)");
    screen.keys(DOWN);
    screen.see("2 of ");
    screen.keys(ENTER);
    screen.see("> Theme: amber");

    screen.keys("i");
    screen.see("Search again");
    screen.see("No sessions to import were found");
    screen.keys(ESCAPE);
    screen.see("> Import sessions");

    screen.keys("l");
    for shown in [
        "Provider: Fake provider",
        "Account: fake",
        "Model: fake-echo",
        "Permissions: Ask before every action",
    ] {
        screen.see(shown);
    }
    screen.keys(ENTER);
    screen.until("the conversation", |text| {
        !text.contains("Model: fake-echo")
    });
    converse(&mut screen, "hello from a new user");
    assert_no_secret(&screen.output, "the terminal");
    drop(screen);

    assert_second_start(&home, size);
    home.assert_no_secret_in_files();
}

#[test]
fn a_new_user_connects_an_account_and_gets_an_answer() {
    short_way(NORMAL);
}

#[test]
fn a_new_user_connects_an_account_and_gets_an_answer_in_a_small_window() {
    short_way(SMALL);
}

#[test]
fn every_step_of_the_setup_does_its_work() {
    whole_setup(NORMAL);
}

#[test]
fn every_step_of_the_setup_does_its_work_in_a_small_window() {
    whole_setup(SMALL);
}

#[test]
fn a_cancelled_setup_leaves_bcode_usable_and_opens_again() {
    let home = Home::new();
    let mut screen = home.start(NORMAL, &["onboard"]);
    screen.see("> Account");
    // Cancel the sign-in, then the choice of a method and a provider, then the setup.
    screen.keys(ENTER);
    begin_sign_in(&mut screen);
    screen.keys(REFUSED_TOKEN);
    screen.keys(ESCAPE);
    screen.see("Sign-in cancelled");
    screen.keys(ESCAPE);
    screen.see("Fake token");
    screen.keys(ESCAPE);
    screen.see("Choose a provider");
    screen.keys(ESCAPE);
    screen.see("> Account");
    screen.keys(ESCAPE);
    screen.ends_well("bcode onboard");
    assert_no_secret(&screen.output, "the terminal");

    // The next start offers the same again, and the setup still works.
    let mut screen = home.start(NORMAL, &[]);
    screen.see("Connect an account");
    screen.keys(ESCAPE);
    screen.ends_well("bcode onboard");
    let mut screen = home.start(NORMAL, &[]);
    screen.see("Connect an account");
    screen.keys(ENTER);
    sign_in(&mut screen);
    screen.see("Fake provider — fake-echo");
    screen.keys(ENTER);
    converse(&mut screen, "hello after all");
    assert_no_secret(&screen.output, "the terminal");
    drop(screen);
    home.assert_no_secret_in_files();
}

/// The setup shows the permission mode that the conversation really gets. Opened again inside
/// that conversation, it offers no second start.
#[test]
fn the_setup_keeps_the_permission_mode_of_the_launch() {
    let home = Home::new();
    let mut screen = home.start(NORMAL, &["--yolo"]);
    screen.see("Connect an account");
    screen.keys(ADVANCED);
    screen.see("Permissions: Skip the questions");
    screen.keys("p");
    sign_in(&mut screen);
    screen.see("> Model");
    screen.keys(ENTER);
    screen.see("Fake Echo Fake provider");
    screen.keys(ENTER);
    screen.see("is your model now");
    screen.keys("l");
    screen.see("Start the first conversation");
    screen.see("Permissions: Skip the questions");
    screen.keys(ENTER);
    converse(&mut screen, "hello from a new user");

    // The list of models opens only between turns. The turn may still be ending when its answer
    // is complete, and then Bcode asks to wait.
    let deadline = Instant::now() + PATIENCE;
    while !screen.text().contains("Switch model") {
        assert!(Instant::now() < deadline, "no list:\n{}", screen.text());
        screen.keys("/models");
        screen.see("Open model picker");
        screen.keys(ENTER);
        screen.until("the list or a refusal", |text| {
            text.contains("Switch model") || !text.contains("/models")
        });
        screen.read(Duration::from_secs(1));
    }
    screen.keys(SETUP);
    screen.see("> Account");
    let shown = words(&screen.text());
    assert!(shown.contains("Import sessions"), "{shown}");
    assert!(!shown.contains("Permissions"), "{shown}");
    assert!(!shown.contains("Start"), "{shown}");
    assert_no_secret(&screen.output, "the terminal");
}

/// A start that failed may have created a session. Its failure is shown once, and going back
/// ends the setup: offering the choices again would be an indirect retry.
#[cfg(feature = "static-bundled-harness-plugin")]
#[test]
fn going_back_from_a_failed_start_starts_nothing_again() {
    let config = CONFIG.replace(
        "\"bcode.default-agents\"",
        "\"bcode.default-agents\", \"bcode.harness\"",
    );
    let home = Home::with_config(&config);
    let mut screen = home.start(NORMAL, &[]);
    // Without other coding agents the setup opens at once.
    screen.see("> Account");
    screen.keys("p");
    sign_in(&mut screen);
    screen.see("> Model");
    screen.keys(ENTER);
    screen.see("Fake Echo Fake provider");
    screen.keys(ENTER);
    screen.see("is your model now");
    screen.keys("l");
    screen.see("Start the first conversation");
    // No session can be stored from here on.
    let sessions = home.path("state/sessions");
    let _ = std::fs::remove_dir_all(&sessions);
    std::fs::write(&sessions, "").unwrap();
    screen.keys(ENTER);
    screen.see("Inspect Sessions before starting another session");
    screen.keys(ESCAPE);
    let deadline = Instant::now() + PATIENCE;
    while screen.exit.is_none() {
        let shown = screen.text();
        assert!(
            Instant::now() < deadline && !shown.contains("Set up Bcode"),
            "still open:\n{shown}"
        );
        screen.read(Duration::from_millis(50));
    }
    assert_no_secret(&screen.output, "the terminal");
}
