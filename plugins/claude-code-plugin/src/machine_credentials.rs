//! The token with which Claude Code signs in on machines.
use crate::ClaudeCodePlugin;
use bcode_claude_code::{bounded_output, parse_setup_token};
use bcode_machine_models::credential::{
    self, CredentialCheck, CredentialCheckRequest, CredentialCreateRequest, CredentialEnd,
    CredentialKind, CredentialProgram, CredentialRevokeRequest, CredentialRevoked,
    CredentialStanding, CredentialSteps,
};
use bmux_plugin_sdk::author::{self, Call};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    future::{Future, ready},
    time::Duration,
};
use tokio::process::Command;

/// `claude setup-token` makes tokens for one year.
const LASTS: u64 = 365 * 86_400;
/// How long one short question may take.
const LIMIT: Duration = Duration::from_mins(2);
/// How much of an answer is read.
const MOST: usize = 1 << 20;
/// What outranks the token.
const OTHERS: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_VERTEX",
];

impl credential::v1::MachineCredential for ClaudeCodePlugin {
    fn describe(&self, _cx: &Call) -> impl Future<Output = author::Result<CredentialKind>> + Send {
        ready(Ok(CredentialKind {
            kind: "claude".to_owned(),
            title: "Claude subscription token".to_owned(),
            used_by: "Claude Code".to_owned(),
            lasts_seconds: Some(LASTS),
            ending: Some(
                "No program can end it: you do that on https://claude.ai/settings/claude-code"
                    .to_owned(),
            ),
            by_hand: true,
            // Nothing else asks the service, so it uses a little of the plan.
            try_there: Some(
                "command -v claude >/dev/null || exit 3; \
                 claude -p --model haiku --max-turns 1 'Answer with OK.' </dev/null >/dev/null"
                    .to_owned(),
            ),
        }))
    }

    fn create(
        &self,
        _cx: &Call,
        _request: CredentialCreateRequest,
    ) -> impl Future<Output = author::Result<CredentialSteps>> + Send {
        ready(Ok(CredentialSteps {
            sign_in: CredentialProgram {
                program: "claude".to_owned(),
                args: vec!["setup-token".to_owned()],
                environment: BTreeMap::new(),
            },
            // It shows the token. This never reads what it prints.
            secret: None,
            note: None,
        }))
    }

    async fn check(
        &self,
        _cx: &Call,
        request: CredentialCheckRequest,
    ) -> author::Result<CredentialCheck> {
        check(&request.file, "claude".as_ref()).await
    }

    fn revoke(
        &self,
        _cx: &Call,
        _request: CredentialRevokeRequest,
    ) -> impl Future<Output = author::Result<CredentialRevoked>> + Send {
        ready(Ok(CredentialRevoked {
            end: CredentialEnd::ByHand,
            page: Some("https://claude.ai/settings/claude-code".to_owned()),
            look_for: Some(
                "the token of the day on which it was made. If it is not there, look at Settings > \
                 Account, “Where you're logged in”"
                    .to_owned(),
            ),
        }))
    }
}

/// Whether a short question is answered with this token and nothing else.
async fn check(file: &str, claude: &std::ffi::OsStr) -> author::Result<CredentialCheck> {
    let failed =
        |error: std::io::Error| author::Error::service("credential_failed", error.to_string());
    let told = |standing, reason: Option<String>| CredentialCheck {
        standing,
        reason,
        // A token of `claude setup-token` tells nobody whose it is.
        account: None,
        ends_at: None,
        used_up: false,
        usable_at: None,
    };
    let text = std::fs::read_to_string(file).map_err(failed)?;
    let token = match parse_setup_token(&text) {
        Ok(token) => token,
        Err(reason) => return Ok(told(CredentialStanding::Refused, Some(reason))),
    };
    // Neither the user's own sign-in nor their settings count.
    let directory = tempfile::tempdir().map_err(failed)?;
    let mut command = Command::new(claude);
    command
        .args(["-p", "--model", "haiku", "--max-turns", "1"])
        // Only this format tells when a usage limit ends.
        .args(["--output-format", "stream-json", "--verbose"])
        .arg("Answer with OK.")
        .env("CLAUDE_CONFIG_DIR", directory.path())
        .env("CLAUDE_CODE_OAUTH_TOKEN", token)
        .current_dir(directory.path())
        .kill_on_drop(true);
    for name in OTHERS {
        command.env_remove(name);
    }
    let unknown = |reason: &str| told(CredentialStanding::Unknown, Some(reason.to_owned()));
    let Ok((status, answer)) = bounded_output(command, LIMIT, MOST).await else {
        return Ok(unknown(
            "Claude Code did not run here or did not answer; is it installed?",
        ));
    };
    if status.success() {
        return Ok(told(CredentialStanding::Works, None));
    }
    let answer = messages(&answer);
    Ok(if is_refusal(&answer) {
        told(
            CredentialStanding::Refused,
            Some("Claude refuses it".to_owned()),
        )
    } else if let Some(usable_at) = used_up(&answer) {
        CredentialCheck {
            used_up: true,
            usable_at,
            ..told(CredentialStanding::Works, None)
        }
    } else {
        unknown("Claude Code did not answer the question")
    })
}

/// What Claude Code printed, one message on each line.
fn messages(output: &[u8]) -> Vec<Value> {
    let lines = output.split(|byte| *byte == b'\n');
    lines
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// How it ended, in small letters.
fn result(messages: &[Value]) -> String {
    let mut results = messages.iter().filter_map(|one| one["result"].as_str());
    results.next_back().unwrap_or_default().to_lowercase()
}

/// Whether the token has reached a usage limit, with when that ends, where this is told.
#[allow(clippy::option_option)] // Whether there is a limit, and whether its end is known.
fn used_up(messages: &[Value]) -> Option<Option<u64>> {
    let mut limits = messages.iter().map(|one| &one["rate_limit_info"]);
    let reached = limits.rfind(|limit| limit["status"] == "rejected");
    if let Some(limit) = reached {
        return Some(limit["resetsAt"].as_u64());
    }
    let text = result(messages);
    let says = text.contains("hit your") && text.contains("limit");
    (says || text.contains("usage limit reached")).then_some(None)
}

/// Whether Claude Code says that the token itself is the problem.
fn is_refusal(messages: &[Value]) -> bool {
    let text = result(messages);
    messages.iter().any(|one| one["api_error_status"] == 401)
        || [
            "401",
            "authentication_error",
            "invalid bearer token",
            "token has expired",
            "token has been revoked",
            "token revoked",
        ]
        .iter()
        .any(|part| text.contains(part))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn only_a_refusal_of_the_token_is_one() {
        let directory = tempfile::tempdir().expect("directory");
        let path = |name: &str| directory.path().join(name);
        let claude = path("claude");
        let token = format!("sk-ant-oat01-{}", "a".repeat(95));
        std::fs::write(path("token"), &token).expect("token");
        let ask = async |script: &str| {
            let new = path("new");
            std::fs::write(&new, format!("#!/bin/sh\n{script}\n")).expect("program");
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).expect("mode");
            std::fs::rename(&new, &claude).expect("program");
            let file = path("token").display().to_string();
            check(&file, claude.as_os_str()).await.expect("check")
        };
        let log = path("log").display().to_string();
        let works = ask(&format!(
            "echo \"$* $CLAUDE_CODE_OAUTH_TOKEN $ANTHROPIC_API_KEY\" >'{log}'; pwd >>'{log}'"
        ))
        .await;
        assert_eq!(works.standing, CredentialStanding::Works);
        let log = std::fs::read_to_string(path("log")).expect("log");
        assert!(
            log.contains(&format!("Answer with OK. {token} \n")),
            "{log}"
        );
        for (script, standing) in [
            (
                r#"echo '{"is_error":true,"api_error_status":401}'; exit 1"#,
                CredentialStanding::Refused,
            ),
            (
                r#"echo '{"result":"API Error: 401 OAuth token revoked"}'; exit 1"#,
                CredentialStanding::Refused,
            ),
            (
                r#"echo '{"result":"API Error: 500 try later"}'; exit 1"#,
                CredentialStanding::Unknown,
            ),
            ("exit 1", CredentialStanding::Unknown),
        ] {
            let told = ask(script).await;
            assert_eq!(told.standing, standing, "{script}");
            assert!(!format!("{told:?}").contains("sk-ant"));
            assert!(!told.used_up);
        }
        // A limit that was reached does not make the token a wrong one.
        let limit = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1790000000}}"#;
        let hit =
            r#"{"type":"result","is_error":true,"result":"You\u0027ve hit your weekly limit"}"#;
        for (lines, status, used_up, usable_at) in [
            (vec![limit, hit], 1, true, Some(1_790_000_000)),
            (vec![hit], 1, true, None),
            // It goes on beyond the limit, for money.
            (vec![limit], 0, false, None),
        ] {
            let script = format!("echo '{}'; exit {status}", lines.join("\n"));
            let told = ask(&script).await;
            assert_eq!(told.standing, CredentialStanding::Works, "{script}");
            assert_eq!((told.used_up, told.usable_at), (used_up, usable_at));
        }
        std::fs::remove_file(&claude).expect("removed");
        let file = path("token").display().to_string();
        let missing = check(&file, claude.as_os_str()).await;
        assert_eq!(
            missing.expect("check").standing,
            CredentialStanding::Unknown
        );
        std::fs::write(path("token"), "sk-ant-api03-x").expect("token");
        let other = check(&file, claude.as_os_str()).await;
        assert_eq!(other.expect("check").standing, CredentialStanding::Refused);
    }
}
