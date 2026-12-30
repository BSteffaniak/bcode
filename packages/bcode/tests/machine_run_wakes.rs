#![cfg(all(
    unix,
    feature = "app",
    feature = "daemon-client",
    feature = "static-bundled-fake-provider-plugin",
    feature = "static-bundled-default-agents-plugin",
    feature = "static-bundled-machines-plugin",
    feature = "static-bundled-shell-plugin",
    feature = "static-bundled-ssh-plugin"
))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! An agent runs a command on a machine in the background and ends its turn. It is woken once when the
//! command ends, also when the daemon was killed meanwhile. The machine is this computer, over an SSH
//! server of its own; where none is installed, nothing is tested, except in CI, where that fails.

#[path = "support/private_directory.rs"]
mod private_directory;

use bcode_client::BcodeClient;
use bcode_daemon_lifecycle::{DaemonTarget, executable_sha256, read_records};
use bcode_session_models::{
    CreateSessionRequest, SessionApplication, SessionEventKind, SessionId, SessionTracePhase,
    TurnAdmission, TurnAdmissionMetadata,
};
use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const CHILD: &str = "BCODE_MACHINE_RUN_WAKES_CHILD";
const PROFILE: &str = "machine-run-wakes";
const PLUGINS: [&str; 5] = [
    "bcode.fake-provider",
    "bcode.default-agents",
    "bcode.machines",
    "bcode.shell",
    "bcode.ssh",
];
const BCODE: &str = env!("CARGO_BIN_EXE_bcode");

fn sshd() -> Option<PathBuf> {
    ["/usr/sbin/sshd", "/usr/bin/sshd", "/usr/local/sbin/sshd"]
        .map(PathBuf::from)
        .into_iter()
        .find(|path| path.exists())
}

/// Ends a process, and what it was the leader of.
struct Ends(Child);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run the calling test again in a process whose environment has a home of its own.
fn isolated(test: &str, body: impl Future<Output = ()>) {
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new().unwrap().block_on(body);
        return;
    }
    let Some(sshd) = sshd() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI needs an SSH server to test this"
        );
        eprintln!("no SSH server is installed here, so this is not tested");
        return;
    };
    let root = private_directory::private_directory();
    let _sshd = Ends(machine(&sshd, root.path()));
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(root.path().join("bin")).chain(std::env::split_paths(&paths));
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env(CHILD, "1")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("HOME", root.path().join("home"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_RUNTIME_DIR", root.path().join("home"))
        .current_dir(root.path())
        .spawn()
        .unwrap();
    let mut child = Ends(child);
    let deadline = Instant::now() + Duration::from_secs(170);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(child);
    kill_daemons(&root.path().join("state/bcode"));
    assert!(
        status.is_some_and(|status| status.success()),
        "it ended with {status:?}"
    );
}

/// An SSH server on this computer whose users have another home, and what it takes to reach it as `box`.
fn machine(sshd: &Path, root: &Path) -> Child {
    let at = |path: &str| root.join(path).display().to_string();
    for directory in ["home", "there", "bin", "config", "data/ssh-machines"] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    for key in ["key", "host"] {
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f", &at(key)])
            .status();
        assert!(made.unwrap().success());
    }
    // Nobody else takes it between this and the start of the server, as a rule.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = port.local_addr().unwrap().port();
    let served = format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\n\
         StrictModes no\nUsePAM no\nSetEnv HOME={}\n",
        at("host"),
        at("key.pub"),
        at("there"),
    );
    std::fs::write(root.join("sshd_config"), served).unwrap();
    let reached = format!(
        "Host box\n HostName 127.0.0.1\n Port {port}\n IdentityFile {}\n IdentitiesOnly yes\n \
         StrictHostKeyChecking accept-new\n UserKnownHostsFile {}\n",
        at("key"),
        at("known"),
    );
    std::fs::write(root.join("ssh_config"), reached).unwrap();
    let ssh = root.join("bin/ssh");
    let script = format!(
        "#!/bin/sh\nexec /usr/bin/ssh -F {} \"$@\"\n",
        at("ssh_config")
    );
    std::fs::write(&ssh, script).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        root.join("data/ssh-machines/computers.json"),
        r#"[{"name":"box","address":"box"}]"#,
    )
    .unwrap();
    let child = Command::new(sshd)
        .args(["-D", "-f", &at("sshd_config"), "-E", &at("sshd.log")])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the SSH server does not answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

/// Kill every daemon of this state, without any chance to clean up.
fn kill_daemons(state: &Path) {
    for pid in read_records(state)
        .iter()
        .filter_map(|(_, record)| record.pid)
    {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stderr(Stdio::null())
            .status();
    }
}

fn configuration() -> bcode_config::BcodeConfig {
    let ids = PLUGINS.map(str::to_owned);
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.model.profile = Some(PROFILE.into());
    config.model.profiles.insert(
        PROFILE.into(),
        bcode_config::ModelProfileConfig {
            provider_plugin_id: "bcode.fake-provider".into(),
            model_id: Some("fake-echo".into()),
            ..Default::default()
        },
    );
    config
        .model
        .settings
        .insert("fake_prompt_tool_directives".into(), "true".into());
    config.model.prompt_cache.mode = serde_json::from_value(serde_json::json!("off")).unwrap();
    let allow = serde_json::from_value(serde_json::json!("allow")).unwrap();
    let permission = &mut config.agent.entry("build".into()).or_default().permission;
    permission.command.insert("*".into(), allow);
    config.plugins.default = bcode_config::PluginDefaultMode::None;
    config.plugins.enabled = ids.iter().cloned().collect();
    config.plugins.disabled = bcode_config::plugin_selection_with_default_plugin_ids(&config, &ids)
        .enabled
        .difference(&config.plugins.enabled)
        .cloned()
        .collect();
    config
}

/// Connect to the daemon that commands use here, which starts when there is none.
async fn daemon() -> BcodeClient {
    let started = Command::new(BCODE)
        .args(["server", "start"])
        .stdin(Stdio::null())
        .status();
    assert!(started.unwrap().success());
    let config = configuration();
    let location = bcode_config::resolve_state_location_set(
        &config.state,
        &bcode_config::StateLocationSelection {
            root: None,
            profile: None,
        },
    )
    .unwrap()
    .primary()
    .clone();
    let target = DaemonTarget::verify(
        BCODE.into(),
        executable_sha256(Path::new(BCODE)).unwrap(),
        location,
        bcode_config::default_config_dir(),
    )
    .await
    .unwrap();
    let (loaded, launch) = bcode_config::recovery::load_config_with_recovery_context(
        &bcode_config::ProcessConfigEnvironment,
        &bcode_config::ConfigLoadOverrides::default(),
    )
    .unwrap();
    let directory = std::env::current_dir().unwrap();
    BcodeClient::for_daemon_with_launch(target, &loaded, launch, directory).unwrap()
}

/// What a session did so far.
#[derive(Debug, Default)]
struct Did {
    /// How often its model was asked.
    rounds: usize,
    /// Whether it sleeps until a command in the background ends.
    sleeps: bool,
    /// What it was woken with.
    wakes: Vec<String>,
}

async fn did(client: &BcodeClient, session: SessionId) -> Did {
    let mut did = Did::default();
    for event in client.session_history(session).await.unwrap() {
        match event.kind {
            SessionEventKind::TraceEvent { trace }
                if trace.phase == SessionTracePhase::ModelProviderRoundStarted =>
            {
                did.rounds += 1;
            }
            SessionEventKind::RuntimeWorkProgress { message, .. } => {
                did.sleeps = message.contains("background job");
            }
            SessionEventKind::SubmissionActivated {
                submission_id,
                text,
                ..
            } if submission_id.0.starts_with("notification:") => did.wakes.push(text),
            _ => {}
        }
    }
    did
}

async fn until(client: &BcodeClient, session: SessionId, is_so: impl Fn(&Did) -> bool) -> Did {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let did = did(client, session).await;
        if is_so(&did) {
            return did;
        }
        assert!(Instant::now() < deadline, "it only did {did:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn appears(file: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !Path::new("there").join(file).exists() {
        assert!(Instant::now() < deadline, "{file} does not appear");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wakes_once(is_killed: bool) {
    let config_directory = bcode_config::default_config_dir();
    std::fs::create_dir_all(&config_directory).unwrap();
    std::fs::write(
        config_directory.join("bcode.toml"),
        bcode_config::encode_effective_config(&configuration()).unwrap(),
    )
    .unwrap();
    let client = daemon().await;
    let session = SessionApplication::create_session(
        &client,
        CreateSessionRequest {
            origin: None,
            name: Some("machine run wakes".into()),
            working_directory: std::env::current_dir().unwrap(),
        },
    )
    .await
    .unwrap()
    .id;
    SessionApplication::set_session_agent(&client, session, "build".into())
        .await
        .unwrap();
    SessionApplication::set_session_model(
        &client,
        session,
        Some("bcode.fake-provider".into()),
        "fake-echo".into(),
        None,
    )
    .await
    .unwrap();

    let there =
        "echo ran >>runs; while [ ! -e go ]; do sleep 0.05; done; echo $((40 + 2)) answers; exit 3";
    let command = format!("{BCODE} machine run box '{there}'");
    let arguments = serde_json::json!({"command": command, "background": true});
    let admission = SessionApplication::submit_turn(
        &client,
        session,
        format!("tool-call shell.run {arguments}"),
        TurnAdmissionMetadata::default(),
    )
    .await
    .unwrap();
    assert!(
        matches!(admission, TurnAdmission::Accepted(_)),
        "{admission:?}"
    );
    let slept = until(&client, session, |did| did.sleeps).await;
    appears("runs").await;

    let client = if is_killed {
        drop(client);
        kill_daemons(&bcode_config::default_state_dir());
        daemon().await
    } else {
        client
    };
    // It costs nothing meanwhile.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let sleeps = did(&client, session).await;
    assert_eq!((sleeps.rounds, sleeps.wakes.len()), (slept.rounds, 0));
    std::fs::write("there/go", "").unwrap();
    until(&client, session, |did| did.rounds > slept.rounds).await;
    // What would wake it again comes soon.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let woken = did(&client, session).await;
    assert_eq!(woken.rounds, slept.rounds + 1, "{woken:?}");
    let [told] = &woken.wakes[..] else {
        panic!("it was not woken once: {woken:?}");
    };
    assert!(told.contains("42 answers"), "{told}");
    assert_eq!(std::fs::read_to_string("there/runs").unwrap(), "ran\n");
}

#[test]
fn an_agent_is_woken_once_when_its_command_on_a_machine_ends() {
    isolated(
        "an_agent_is_woken_once_when_its_command_on_a_machine_ends",
        wakes_once(false),
    );
}

#[test]
fn an_agent_is_woken_once_also_when_the_daemon_was_killed_meanwhile() {
    isolated(
        "an_agent_is_woken_once_also_when_the_daemon_was_killed_meanwhile",
        wakes_once(true),
    );
}
