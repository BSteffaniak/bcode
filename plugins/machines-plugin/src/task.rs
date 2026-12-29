//! Work for the agents of a machine: tasks that are given to them from here.
use crate::{
    config::AgentConfig,
    install::{TooOld, for_tasks},
    providers::Provider,
    put::Put,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;

/// Why no session is known to have a task.
#[derive(Debug, Eq, PartialEq)]
pub enum NotGiven {
    /// No agent has it, so it can be given again.
    Certainly(String),
    /// No agent has it, as Bcode there cannot be given any.
    TooOld(TooOld),
    /// An agent may have it.
    Perhaps(String),
}

/// Start a session with the task as its first message. Returns once its agent has the task, which
/// it then works on without this computer. A turn that fails at once is a task that was not given.
///
/// The Bcode there tries for minutes where that cannot give the task twice. Nothing is tried again
/// from here: a connection that ends does not tell how far it came.
pub async fn give(
    provider: &Provider<'_>,
    machine: &Machine,
    agent: &AgentConfig,
    task: &str,
) -> Result<SessionId, NotGiven> {
    let put = Put::on(provider, machine).map_err(NotGiven::Certainly)?;
    let command = login(&start_command(agent, put.as_ref()));
    let output = remote(provider, machine, &command, task.as_bytes())
        .await
        .map_err(NotGiven::Perhaps)?;
    started(&output)
}

/// The command that starts the session, with the task on its standard input. With `put`, the computer
/// notes that the session was started from here.
fn start_command(agent: &AgentConfig, put: Option<&Put>) -> String {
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
    // What it prints when it fails tells whether an agent may have the task.
    let Some(put) = put else {
        return for_tasks(&format!("{command} || :"));
    };
    // The record is not held while Bcode tries.
    let told = for_tasks(&format!("said=$({command} || :)"));
    format!(
        "{}\napart open_record\n[ $failed = 0 ] || exit 1\nsaid=\n{told}\nprintf '%s\\n' \"$said\"\n( open_record; note_session \"$said\" )",
        put.library()
    )
}

/// The session among what the command printed. A login shell may print more.
fn started(output: &str) -> Result<SessionId, NotGiven> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Answer {
        Started {
            session_id: SessionId,
        },
        Failed {
            error: String,
            message_may_have_arrived: bool,
        },
    }
    let answer = output
        .lines()
        .find_map(|line| serde_json::from_str(line).ok());
    match answer {
        Some(Answer::Started { session_id }) => Ok(session_id),
        Some(Answer::Failed {
            error,
            message_may_have_arrived: false,
        }) => Err(NotGiven::Certainly(error)),
        Some(Answer::Failed { error, .. }) => Err(NotGiven::Perhaps(error)),
        // Some versions that can start one only say it for people.
        None => Err(TooOld::told(output).map_or_else(
            || {
                let nothing = "the machine did not say which session has the task";
                NotGiven::Perhaps(nothing.to_owned())
            },
            NotGiven::TooOld,
        )),
    }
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
                .args(["-c", &start_command(agent, None)])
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
                Ok(id)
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
    }

    #[test]
    fn a_failure_tells_whether_an_agent_may_have_the_task() {
        let failed = |perhaps| {
            started(&format!(
                "welcome\n{{\"error\":\"too slow\",\"message_may_have_arrived\":{perhaps}}}\n"
            ))
        };
        let reason = || "too slow".to_owned();
        assert_eq!(failed(false), Err(NotGiven::Certainly(reason())));
        assert_eq!(failed(true), Err(NotGiven::Perhaps(reason())));
        assert!(matches!(
            started("welcome\n{}\n"),
            Err(NotGiven::Perhaps(_))
        ));
        // It is certain where the task was not even sent.
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &start_command(&AgentConfig::default(), None)])
            .env("PATH", "/nowhere")
            .output()
            .expect("shell");
        let output = String::from_utf8(output.stdout).expect("text");
        assert!(matches!(started(&output), Err(NotGiven::TooOld(_))));
        // The command itself succeeds, so that the answer is read.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &start_command(&AgentConfig::default(), None)])
            .env("PATH", "/nowhere")
            .stderr(Stdio::null())
            .status();
        assert!(status.is_ok_and(|status| status.success()));
    }
}
