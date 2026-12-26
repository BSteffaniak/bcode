#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Tests of the `brouter` binary. They use no network beyond the local host.

use std::path::PathBuf;
use std::process::Command;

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
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(unix)]
mod unix {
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
    fn the_log_of_a_stopped_server_is_complete() {
        let home = Home::new("[telemetry]\ndisabled = true");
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
        drop(connect(port));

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
