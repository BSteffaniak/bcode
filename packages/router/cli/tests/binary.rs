#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Tests of the `brouter` binary. They use no network beyond the local host.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// A home directory with a configuration.
struct Home {
    directory: tempfile::TempDir,
}

impl Home {
    fn new(config: &str) -> Self {
        let home = Self {
            directory: tempfile::tempdir().expect("a temporary directory should be available"),
        };
        std::fs::write(home.path("brouter.toml"), config).expect("config should be written");
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// Returns a command that sees nothing of the environment of the test.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_brouter"));
        command
            .env_clear()
            .env("HOME", self.directory.path())
            .env("BROUTER_LOG_FILE", self.path("brouter.log"))
            .current_dir(self.directory.path())
            .args(arguments);
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments)
            .output()
            .expect("brouter should run")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

const CONFIG: &str = r#"
    [telemetry]
    database_path = "~/telemetry.db"
    [router]
    default_judge = false
    [router.metadata]
    refresh_on_startup = false
    [providers.box]
    base_url = "http://127.0.0.1:1/v1"
    [models.good]
    provider = "box"
    model = "good-1"
    context_window = 100000
    quality = 90
    capabilities = ["chat"]
    [models.fair]
    provider = "box"
    model = "fair-1"
    context_window = 100000
    quality = 50
    input_cost_per_million = 0.0
    output_cost_per_million = 0.0
    capabilities = ["chat"]
    [router.profiles.fair_only]
    allow = [{ models = ["fair"] }]
"#;

#[test]
fn validate_and_serve_report_the_same_mistakes() {
    let home = Home::new(
        "[router]\ndefault_objective = \"best\"\n\
         [[router.profiles.p.deny]]\ncapabilities = [\"visoin\"]",
    );

    let validated = home.run(&["validate"]);
    let served = home.run(&["serve"]);
    let json = home.run(&["check-config", "--json"]);

    assert!(!validated.status.success() && !served.status.success() && !json.status.success());
    let mistakes = text(&validated.stderr);
    assert!(mistakes.contains("router.default_objective") && mistakes.contains("visoin"));
    assert_eq!(text(&served.stderr), mistakes);
    let report: Value = serde_json::from_slice(&json.stdout).expect("output should be JSON");
    assert_eq!(report["ok"], false);
    assert_eq!(report["errors"].as_array().map(Vec::len), Some(2));
}

#[test]
fn validate_reports_unknown_keys_and_unused_settings() {
    let unknown = Home::new("[router]\ndefault_objektive = \"cheapest\"").run(&["validate"]);
    assert!(!unknown.status.success());
    assert!(text(&unknown.stderr).contains("default_objektive"));

    let unused = Home::new("[router]\ndebug_headers = true");
    let validated = unused.run(&["validate"]);
    assert!(validated.status.success());
    assert!(text(&validated.stderr).contains("warning: router.debug_headers"));
    assert!(!unused.run(&["validate", "--strict"]).status.success());
}

#[test]
fn route_follows_its_options() {
    let home = Home::new(CONFIG);
    let route = |arguments: &[&str]| -> Value {
        let output = home.run(&[&["route", "hello"], arguments].concat());
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice(&output.stdout).expect("output should be JSON")
    };

    let default = route(&[]);
    assert_eq!(default["selected_model"], "good");
    assert_eq!(default["features"]["is_first_message"], true);
    let later = route(&["--first-message=false"]);
    assert_eq!(later["features"]["is_first_message"], false);
    let profile = route(&["--profile", "fair_only"]);
    assert_eq!(profile["selected_model"], "fair");
    let unknown = home.run(&["route", "hello", "--profile", "fair_onyl"]);
    assert!(!unknown.status.success());
}

#[test]
fn a_named_config_that_does_not_exist_is_an_error() {
    // There is a usable ./brouter.toml, which must not be taken instead.
    let home = Home::new(CONFIG);
    for command in ["serve", "validate", "doctor"] {
        let named = home.run(&[command, "--config", "typo.toml"]);
        let from_environment = home
            .command(&[command])
            .env("BROUTER_CONFIG", "typo.toml")
            .output()
            .expect("brouter should run");
        for (output, named_by) in [(named, "--config"), (from_environment, "BROUTER_CONFIG")] {
            assert!(!output.status.success(), "{command}");
            let error = text(&output.stderr);
            assert!(
                error.contains("typo.toml") && error.contains(named_by),
                "{command}: {error}"
            );
        }
    }
    let unset = home
        .command(&["validate"])
        .env("BROUTER_CONFIG", "")
        .output()
        .expect("brouter should run");
    assert!(unset.status.success(), "{}", text(&unset.stderr));
}

#[cfg(unix)]
mod unix {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use bmux_pty::{PtyCommand, PtyEvent, PtySize};

    use super::*;

    /// Ends the server even if the test fails.
    struct Server(Child);

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn connect(port: u16) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => return stream,
                Err(error) if Instant::now() > deadline => panic!("no server: {error}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn sessions_and_logs_of_a_stopped_server_are_complete() {
        let home = Home::new(CONFIG);
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a port should be free")
            .port();
        let mut server = Server(
            home.command(&["serve", "--port", &port.to_string()])
                .stderr(Stdio::null())
                .spawn()
                .expect("brouter should start"),
        );
        let body = r#"{"model":"brouter/auto","messages":[{"role":"user","content":"hello"}]}"#;
        let mut stream = connect(port);
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
             x-brouter-session: my-session\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .expect("request should be sent");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("the server should answer");
        // Nothing listens at the provider, which does not matter here.
        assert!(response.starts_with("HTTP/1.1 5"), "{response}");

        let killed = Command::new("kill")
            .arg(server.0.id().to_string())
            .status()
            .expect("kill should run");
        assert!(killed.success());
        let status = server.0.wait().expect("the server should stop");

        assert!(status.success(), "{status}");
        let log = std::fs::read_to_string(home.path("brouter.log")).expect("there is a log");
        let last = log.lines().last().unwrap_or_default();
        assert!(last.contains("stopping brouter server"), "{log}");
        assert!(home.path("telemetry.db").exists());
        let sessions = home.run(&["sessions", "list"]);
        assert!(text(&sessions.stdout).contains("my-session"));
    }

    #[test]
    fn a_typed_key_is_not_shown() {
        let home = Home::new("");
        let mut terminal = PtyCommand::new(env!("CARGO_BIN_EXE_brouter"))
            .args(["auth", "openrouter", "login", "--recipient-key", "missing"])
            .arg("--vault")
            .arg(home.path("vault"))
            .env("HOME", home.directory.path())
            .env("BROUTER_LOG_FILE", "off")
            .env_remove("OPENROUTER_API_KEY")
            .current_dir(home.directory.path())
            .spawn(PtySize::new(200, 24))
            .expect("brouter should start");
        let mut shown = Vec::new();
        let mut is_typed = false;
        let mut has_exited = false;
        while let Some(event) = terminal.next_event_timeout(Duration::from_secs(30)) {
            match event {
                PtyEvent::Output(bytes) => shown.extend(bytes),
                PtyEvent::Exited(_) => has_exited = true,
                PtyEvent::Stdout(_) => {}
            }
            if !is_typed && text(&shown).contains("API key: ") {
                is_typed = true;
                terminal
                    .writer()
                    .and_then(|writer| writer.write("sk-very-secret\n"))
                    .expect("the key should be typed");
            }
        }

        assert!(is_typed && has_exited, "{}", text(&shown));
        assert!(!text(&shown).contains("very-secret"), "{}", text(&shown));
    }
}
