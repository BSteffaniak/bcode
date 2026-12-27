//! One agent: Claude Code without a terminal, which can read and, where it may, edit files and
//! nothing else.
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// What the environment calls the sign-ins that Claude Code uses.
pub const SIGN_INS: [&str; 3] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

/// How an agent's work ended.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It finished. This is its last message, and what its use would cost as an API.
    Done { message: String, cost: f64 },
    /// It could not finish, but others may.
    Failed(String),
    /// Its time is over. What it changed until then may still be good.
    OutOfTime,
    /// No other agent can work now either: the sign-in is refused, or its limit is reached.
    Stopped(String),
}

/// Starts agents.
pub struct Agents {
    /// Claude Code's program.
    pub program: PathBuf,
    /// Model to use instead of Claude Code's usual one.
    pub model: Option<String>,
    /// How long one may take.
    pub time: Duration,
    /// Whether it may change files, or only read them.
    pub writes: bool,
}

impl Agents {
    /// Has an agent do this in the directory.
    pub fn run(&self, directory: &Path, prompt: &str) -> Outcome {
        self.start(directory, prompt)
            .unwrap_or_else(|error| Outcome::Failed(format!("Claude Code: {error}")))
    }

    fn start(&self, directory: &Path, prompt: &str) -> std::io::Result<Outcome> {
        use std::io::{Seek as _, Write as _};
        let mut input = tempfile::tempfile()?;
        input.write_all(prompt.as_bytes())?;
        input.rewind()?;
        let output = tempfile::NamedTempFile::new()?;
        let errors = tempfile::NamedTempFile::new()?;
        let mut command = Command::new(&self.program);
        command
            .args(["--print", "--output-format", "json"])
            .args([
                "--tools",
                if self.writes {
                    "Read,Grep,Glob,Edit,Write"
                } else {
                    "Read,Grep,Glob"
                },
            ])
            .args(["--permission-mode", "acceptEdits"])
            // Settings, hooks and servers of the checkout are not for this.
            .args([
                "--safe-mode",
                "--strict-mcp-config",
                "--no-session-persistence",
            ])
            .current_dir(directory)
            .stdin(Stdio::from(input))
            .stdout(output.reopen()?)
            .stderr(errors.reopen()?);
        if let Some(model) = &self.model {
            command.args(["--model", model]);
        }
        let mut child = command.spawn()?;
        let begin = Instant::now();
        while child.try_wait()?.is_none() {
            if begin.elapsed() > self.time {
                child.kill()?;
                child.wait()?;
                return Ok(Outcome::OutOfTime);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(outcome(
            &std::fs::read_to_string(output.path())?,
            &std::fs::read_to_string(errors.path())?,
        ))
    }
}

fn outcome(output: &str, errors: &str) -> Outcome {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        is_error: bool,
        result: Option<String>,
        #[serde(default)]
        total_cost_usd: f64,
    }
    let answer = serde_json::from_str::<Answer>(output.trim());
    let message = match answer {
        Ok(Answer {
            is_error: false,
            result: Some(message),
            total_cost_usd: cost,
        }) => return Outcome::Done { message, cost },
        Ok(answer) => answer
            .result
            .unwrap_or_else(|| "ended without an answer".to_owned()),
        Err(_) => [output, errors]
            .into_iter()
            .map(str::trim)
            .find(|text| !text.is_empty())
            .unwrap_or("ended without an answer")
            .chars()
            .take(500)
            .collect(),
    };
    let text = message.to_lowercase();
    let stopped = [
        "usage limit",
        "hit your",
        "limit reached",
        "credit balance",
        "invalid api key",
        "invalid bearer",
        "authentication",
        "oauth token",
        "/login",
    ];
    if stopped.iter().any(|sign| text.contains(sign)) {
        Outcome::Stopped(message)
    } else {
        Outcome::Failed(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_stops_all_but_a_failure_only_one() {
        assert_eq!(
            outcome(
                r#"{"is_error":false,"result":"Done.","total_cost_usd":0.5}"#,
                ""
            ),
            Outcome::Done {
                message: "Done.".to_owned(),
                cost: 0.5
            }
        );
        assert!(matches!(
            outcome(
                r#"{"is_error":true,"result":"You've hit your session limit · resets 3pm"}"#,
                ""
            ),
            Outcome::Stopped(_)
        ));
        assert!(matches!(
            outcome("", "Invalid API key · Please run /login"),
            Outcome::Stopped(_)
        ));
        assert!(matches!(
            outcome(
                r#"{"is_error":true,"result":"API Error: 529 overloaded"}"#,
                ""
            ),
            Outcome::Failed(_)
        ));
        assert!(matches!(outcome("", ""), Outcome::Failed(_)));
    }
}
