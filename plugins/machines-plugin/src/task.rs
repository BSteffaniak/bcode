//! Work for the agents of a machine: tasks that are given to them from here.
use crate::{
    config::AgentConfig,
    providers::Provider,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;

/// Start a session with the task as its first message. Returns once its agent has the task, which
/// it then works on without this computer.
pub async fn give(
    provider: &Provider<'_>,
    machine: &Machine,
    agent: &AgentConfig,
    task: &str,
) -> Result<SessionId, String> {
    let output = remote(
        provider,
        machine,
        &login(&start_command(agent)),
        task.as_bytes(),
    )
    .await?;
    started(&output).ok_or_else(|| {
        format!(
            "{} did not say which session has the task; see `bcode machine sessions`",
            machine.name
        )
    })
}

/// The command that starts the session, with the task on its standard input.
fn start_command(agent: &AgentConfig) -> String {
    let mut command = "bcode session start --stdin --json".to_owned();
    // The command runs in the home directory.
    let directory = agent.directory.as_deref().map(|directory| {
        let directory = directory.strip_prefix("~/").unwrap_or(directory);
        if directory == "~" { "." } else { directory }
    });
    for (option, value) in [
        ("--cwd", directory),
        ("--harness", agent.harness()),
        ("--model", agent.model.as_deref()),
        ("--provider", agent.provider.as_deref()),
    ] {
        if let Some(value) = value {
            command = format!("{command} {option}={}", quote(value));
        }
    }
    command
}

/// The session among what the command printed. A login shell may print more.
fn started(output: &str) -> Option<SessionId> {
    #[derive(serde::Deserialize)]
    struct Started {
        session_id: SessionId,
    }
    output
        .lines()
        .find_map(|line| serde_json::from_str::<Started>(line).ok())
        .map(|started| started.session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write as _, os::unix::fs::PermissionsExt as _, process::Stdio};

    #[test]
    fn a_task_starts_the_agent_that_was_chosen_where_it_was_told_to() {
        let home = tempfile::tempdir().expect("directory");
        let program = home.path().join("bcode");
        let id = SessionId::new();
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho welcome\nprintf '%s\\n' \"$@\" >\"$HOME/asked\"\n\
                 cat >\"$HOME/task\"\necho '{{\"session_id\":\"{id}\"}}'\n"
            ),
        )
        .expect("written");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let give = |agent: &AgentConfig, task: &str| {
            let mut child = std::process::Command::new("sh")
                .args(["-c", &start_command(agent)])
                .env("HOME", home.path())
                .env("PATH", format!("{}:/usr/bin:/bin", home.path().display()))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("shell");
            let mut stdin = child.stdin.take().expect("input");
            stdin.write_all(task.as_bytes()).expect("written");
            drop(stdin);
            let output = child.wait_with_output().expect("output");
            assert!(output.status.success());
            assert_eq!(
                started(&String::from_utf8(output.stdout).expect("text")),
                Some(id)
            );
            let read = |name| std::fs::read_to_string(home.path().join(name)).expect("read");
            assert_eq!(read("task"), task);
            read("asked")
        };
        let usual = "session\nstart\n--stdin\n--json\n";
        assert_eq!(give(&AgentConfig::default(), "Do it."), usual);
        let agent = AgentConfig {
            harness: Some("some-tool".to_owned()),
            model: Some("it's large".to_owned()),
            directory: Some("~/work/a b".to_owned()),
            provider: None,
        };
        assert_eq!(
            give(&agent, "Say \"$HOME\"\nand 'that'"),
            format!("{usual}--cwd=work/a b\n--harness=some-tool\n--model=it's large\n")
        );
        assert_eq!(started("welcome\n{}\n"), None);
    }
}
