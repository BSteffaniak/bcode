//! Machines for tests: directories of this computer, each with a `bcode` that answers from files.
use crate::{
    find::tests::{Fake, Fakes, machine},
    look::SILENT_AFTER,
};
use bcode_session_models::{
    SESSION_STATUS_VERSION, SessionActivity, SessionActivityCoverage, SessionActivityState,
    SessionAsk, SessionAskKind, SessionGlance, SessionGlanceChildren, SessionGlanceModel,
    SessionGlanceOutcome, SessionGlanceWork, SessionId, SessionStatus, SessionStatusReport,
    current_unix_timestamp_ms,
};
use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

/// Notes what it is asked in `~/asked`, with its input.
const BCODE: &str = r#"#!/bin/sh
case "$*" in
"session status --json") cat "$HOME/status" && echo >>"$HOME/looks" ;;
"session list --all-directories --json") cat "$HOME/sessions" ;;
"permission list --json") cat "$HOME/permissions" ;;
"interaction list --json") cat "$HOME/interactions" ;;
"session go-on "*)
    echo "$*" >>"$HOME/asked"
    case "$*" in *--stdin*) cat >>"$HOME/asked"; echo >>"$HOME/asked" ;; esac
    cat "$HOME/goes-on"
    ! grep -q '"problem":"' "$HOME/goes-on" ;;
"session-bridge --stdio")
    echo started >>"$HOME/bridges"
    [ -e "$HOME/bin/bridge" ] || { echo "error: unrecognized subcommand" >&2; exit 2; }
    exec "$HOME/bin/bridge" ;;
"session history "*) echo "$*" >>"$HOME/read"; cat "$HOME/history" ;;
*)
    echo "$*" >>"$HOME/asked"
    case "$*" in *--stdin*|*"--payload -"*) cat >>"$HOME/asked"; echo >>"$HOME/asked" ;; esac
    if [ -e "$HOME/refuses" ]; then echo "Error: $(cat "$HOME/refuses")" >&2; exit 1; fi
    echo '{'
    echo '  "session_id": "x", "queued": false'
    echo '}'
    ;;
esac
"#;

/// A `ps` that answers with a script, except to those who ask when a process began: that it has from this
/// computer, as systems without `/proc` tell processes apart by it.
pub fn ps(answers: &str) -> String {
    format!("#!/bin/sh\ncase \"$*\" in *lstart=*) exec /bin/ps \"$@\" ;; esac\n{answers}\n")
}

pub struct Fleet {
    directory: Homes,
    pub fake: Fake,
}

/// The machines, each of which is a directory. What still runs on them ends with them.
struct Homes(tempfile::TempDir);

impl Drop for Homes {
    fn drop(&mut self) {
        // What repeats something is held first, as it could begin that once more meanwhile.
        let ends = "while all=$(pgrep -f \"$0/\"); do kill -STOP $all\n\
                    below=$(for its in $all; do pgrep -P \"$its\"; done)\n\
                    kill -KILL $all $below; done";
        let _ = std::process::Command::new("sh")
            .args(["-c", ends])
            .arg(self.0.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

impl Fleet {
    /// Running machines of these names, whose identifiers are their names too.
    pub fn new<'n>(names: impl IntoIterator<Item = &'n str>) -> Self {
        let directory = Homes(tempfile::tempdir().expect("directory"));
        let homes = directory.0.path().display();
        let reach = vec![
            "-c".to_owned(),
            format!(
                "HOME='{homes}'/MACHINE-ID SHELL=/bin/sh; export HOME SHELL; cd; \
                 unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN \
                 CLAUDE_CONFIG_DIR DEVELOPER_DIR SDKROOT BCODE_SESSION_STORE_DIR \
                 BCODE_STATE_DIR BCODE_SESSION_ID XDG_STATE_HOME XDG_CONFIG_HOME; \
                 [ ! -e unreachable ] || exit 255; [ ! -e slow ] || exec sleep 20; eval \"$0\""
            ),
        ];
        let mut fleet = Self {
            directory,
            fake: Fake {
                reach,
                ..Fake::default()
            },
        };
        for name in names {
            fleet.fake.machines.push(machine(name, name));
            std::fs::create_dir_all(fleet.home(name).join("bin")).expect("home");
            fleet.program(name, "bcode", BCODE);
            fleet.write(name, ".profile", "PATH=\"$HOME/bin:$PATH\"; export PATH\n");
            fleet.agents(name, &[]);
        }
        fleet
    }

    pub fn home(&self, name: &str) -> PathBuf {
        self.directory.0.path().join(name)
    }

    pub fn write(&self, name: &str, file: &str, text: &str) {
        // A look at the same time must not see half of it.
        let path = self.home(name).join(file);
        let new = self.home(name).join(format!("{file}.new"));
        std::fs::write(&new, text).expect("written");
        std::fs::rename(new, path).expect("written");
    }

    /// Put a program on a machine.
    pub fn program(&self, name: &str, program: &str, text: &str) {
        let path = self.home(name).join("bin").join(program);
        // Another test that starts a program meanwhile would keep it open for writing.
        let new = path.with_extension("new");
        std::fs::write(&new, text).expect("program");
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).expect("mode");
        std::fs::rename(new, path).expect("program");
    }

    /// How often the Bcode of a machine told what its agents do. What they do later was not in it.
    pub fn looks(&self, name: &str) -> usize {
        std::fs::read(self.home(name).join("looks")).map_or(0, |looks| looks.len())
    }

    /// What the Bcode of a machine was asked to do.
    pub fn asked(&self, name: &str) -> String {
        std::fs::read_to_string(self.home(name).join("asked")).unwrap_or_default()
    }

    /// Say what the agents of a machine do.
    pub fn agents(&self, name: &str, agents: &[SessionStatus]) {
        let report = SessionStatusReport {
            version: SESSION_STATUS_VERSION,
            observed_at_ms: current_unix_timestamp_ms(),
            sessions: agents.to_vec(),
            issues: Vec::new(),
        };
        let sessions = agents.iter().map(|agent| {
            let glance = &agent.glance;
            let session = serde_json::json!({
                "id": glance.session_id, "name": glance.title, "client_count": 0,
                "created_at_ms": 1, "updated_at_ms": glance.updated_at_ms,
            });
            format!("{session}\n")
        });
        self.write(name, "sessions", &sessions.collect::<String>());
        let report = serde_json::to_string(&report).expect("report");
        self.write(name, "status", &report);
    }

    pub fn fakes(&self) -> Fakes {
        Fakes::new([("one", self.fake.clone())])
    }
}

/// A session that did all it did half a minute before it began to be quiet, so many minutes ago.
pub fn session(
    title: &str,
    states: &[SessionActivityState],
    outcome: Option<SessionGlanceOutcome>,
    quiet: u64,
) -> SessionStatus {
    let session_id = SessionId::new();
    let at = current_unix_timestamp_ms() - quiet * 60_000;
    SessionStatus {
        glance: SessionGlance {
            session_id,
            parent_id: None,
            title: Some(title.to_owned()),
            updated_at_ms: at,
            activity: SessionActivity {
                session_id,
                parent_id: None,
                states: states.to_vec(),
                evidence: None,
            },
            model: Some(SessionGlanceModel {
                provider_plugin_id: None,
                model_id: "large".to_owned(),
                display_name: None,
            }),
            usage: None,
            preview: None,
            children: SessionGlanceChildren::default(),
            pending_interactions: 0,
            work: SessionGlanceWork {
                harness: Some("some-harness".to_owned()),
                last_activity_ms: Some(at),
                last_text: Some(format!("Said last in {title}\u{1b}[2J")),
                tool_wait: None,
                outcome,
            },
            coverage: SessionActivityCoverage::Complete,
            issues: Vec::new(),
        },
        working_directory: None,
        created_at_ms: Some(at - 30_000),
        asks: Vec::new(),
    }
}

pub fn working(title: &str) -> SessionStatus {
    session(title, &[SessionActivityState::Running], None, 1)
}

pub fn silent(title: &str) -> SessionStatus {
    let quiet = SILENT_AFTER / 60_000 + 35;
    session(title, &[SessionActivityState::Running], None, quiet)
}

pub fn finished(title: &str) -> SessionStatus {
    let outcome = Some(SessionGlanceOutcome::Completed);
    session(title, &[SessionActivityState::Idle], outcome, 2)
}

pub fn failed(title: &str, reason: &str) -> SessionStatus {
    let reason = Some(reason.to_owned());
    let outcome = Some(SessionGlanceOutcome::Failed { reason });
    session(title, &[SessionActivityState::Idle], outcome, 3)
}

/// One that met a usage limit, and goes on by itself or not.
pub fn limited(title: &str, goes_on: bool) -> SessionStatus {
    let outcome = Some(SessionGlanceOutcome::UsageLimit {
        reason: Some("weekly limit".to_owned()),
        until_ms: Some(current_unix_timestamp_ms() + 90 * 60_000 + 30_000),
        goes_on,
    });
    session(title, &[SessionActivityState::Idle], outcome, 5)
}

pub fn asking(title: &str, id: &str, text: &str) -> SessionStatus {
    let mut session = session(title, &[SessionActivityState::PermissionWait], None, 4);
    session.asks.push(SessionAsk {
        id: id.to_owned(),
        kind: SessionAskKind::Permission,
        text: text.to_owned(),
    });
    session
}

/// Run Git in a checkout, without the user's own settings.
pub fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(["-c", "user.name=a", "-c", "user.email=a@example.com"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git");
    assert!(output.status.success(), "{output:?}");
}
