//! What Git and `gh` sign in to GitHub with on a machine.
use crate::config::{GithubSignIn, MachinesConfig};
use serde::{Deserialize, Serialize};
use std::{io::IsTerminal as _, path::PathBuf, process::Stdio};
use tokio::process::Command;

/// What a sign-in may do and still go to machines without being asked for: work on code. Others
/// delete repositories or administer accounts and organizations.
const ORDINARY: [&str; 13] = [
    "codespace",
    "gist",
    "notifications",
    "project",
    "public_repo",
    "repo",
    "repo:invite",
    "repo:status",
    "repo_deployment",
    "security_events",
    "user:email",
    "workflow",
    "write:packages",
];

/// A sign-in for a machine.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Github {
    pub token: String,
    /// The account's name, which `gh` keeps beside the token.
    #[serde(default)]
    pub login: Option<String>,
}

impl std::fmt::Debug for Github {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Github({:?})", self.login)
    }
}

/// Settle the sign-in. The broker, when there is one, is set up elsewhere.
pub async fn choose(config: &MachinesConfig) -> Result<Option<Github>, String> {
    match config.github {
        Some(GithubSignIn::None) => Ok(None),
        Some(GithubSignIn::Broker) if brokered(config) => Ok(None),
        Some(GithubSignIn::Broker) => {
            Err("the broker settings name no credential for GitHub".to_owned())
        }
        Some(GithubSignIn::Machine) => saved()?.map(Some).ok_or_else(|| {
            "no GitHub sign-in for machines is saved; run `bcode machine github-login` first"
                .to_owned()
        }),
        Some(GithubSignIn::Host) => here()
            .await?
            .map(|(github, _)| Some(github))
            .ok_or_else(|| "`gh` is not signed in to GitHub here".to_owned()),
        None if !config.inherits() || brokered(config) => Ok(None),
        None => {
            if let Some(github) = saved()? {
                return Ok(Some(github));
            }
            // Without one, machines work as before, so nothing here stops them.
            match here().await {
                Ok(Some((github, true))) => Ok(Some(github)),
                Ok(Some((_, false))) => {
                    eprintln!(
                        "GitHub: your sign-in here may do more than work on code, such as \
                         administer your account, so machines do not get it. Run `bcode machine \
                         github-login` once for a sign-in that machines use."
                    );
                    Ok(None)
                }
                Ok(None) => Ok(None),
                Err(error) => {
                    eprintln!("GitHub: machines are not signed in: {error}");
                    Ok(None)
                }
            }
        }
    }
}

/// Whether machines get GitHub from the broker.
pub fn brokered(config: &MachinesConfig) -> bool {
    let offered = config
        .broker
        .as_ref()
        .is_some_and(|broker| broker.github.is_some());
    offered
        && config.github.map_or_else(
            || config.inherits(),
            |choice| choice == GithubSignIn::Broker,
        )
}

fn file() -> PathBuf {
    bcode_config::default_config_dir().join("github-machines-token.json")
}

fn saved() -> Result<Option<Github>, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            .map_err(|_| format!("{} is damaged; sign in again", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Sign in once for all machines, or save a token that is piped in. This computer's own sign-in
/// stays as it is.
pub async fn sign_in() -> Result<(), String> {
    let token = if std::io::stdin().is_terminal() {
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let gh = || {
            let mut command = Command::new("gh");
            command
                .env("GH_CONFIG_DIR", directory.path())
                .env_remove("GH_TOKEN")
                .env_remove("GITHUB_TOKEN");
            command
        };
        eprintln!("Signing in to GitHub for your machines. Your own sign-in stays as it is.");
        // With `https` it would offer to change this computer's Git settings.
        let status = gh()
            .args(["auth", "login", "--hostname", "github.com", "--web"])
            .args(["--git-protocol", "ssh", "--skip-ssh-key"])
            .args(["--insecure-storage", "--scopes", "workflow"])
            .status()
            .await
            .map_err(|error| format!("could not run gh: {error}"))?;
        if !status.success() {
            return Err("the GitHub sign-in did not finish".to_owned());
        }
        let output = gh()
            .args(["auth", "token", "--hostname", "github.com"])
            .output()
            .await
            .map_err(|error| error.to_string())?;
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        std::io::read_to_string(std::io::stdin()).map_err(|error| error.to_string())?
    };
    let token = parse(&token)?;
    let login = match account(&token).await {
        Ok((login, _)) => login,
        Err(Problem::Missing) => None,
        Err(Problem::Failed(error)) => return Err(error),
    };
    let account = login.clone().unwrap_or_else(|| "GitHub".to_owned());
    let text =
        serde_json::to_string(&Github { token, login }).map_err(|error| error.to_string())?;
    let path = file();
    crate::claude::write_private(&path, &text)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    println!("Machines sign in to GitHub as {account}.");
    Ok(())
}

/// Forget the saved sign-in. Machines keep it until what they get is sent to them again, or they
/// are deleted.
pub fn forget() -> Result<(), String> {
    match std::fs::remove_file(file()) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

fn parse(text: &str) -> Result<String, String> {
    let token = text.trim();
    let whole = token.len() >= 20
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    whole
        .then(|| token.to_owned())
        .ok_or_else(|| "this is not a GitHub token".to_owned())
}

/// This computer's sign-in, and whether it is an ordinary one.
async fn here() -> Result<Option<(Github, bool)>, String> {
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .output()
        .await;
    let Ok(output) = output else {
        return Ok(None);
    };
    if !output.status.success() {
        return Ok(None);
    }
    let token = parse(&String::from_utf8_lossy(&output.stdout))?;
    match account(&token).await {
        Ok((login, ordinary)) => Ok(Some((Github { token, login }, ordinary))),
        Err(Problem::Missing) => Ok(None),
        Err(Problem::Failed(error)) => Err(error),
    }
}

enum Problem {
    /// There is no `gh` here.
    Missing,
    Failed(String),
}

/// Whose token it is, and whether it is an ordinary one.
async fn account(token: &str) -> Result<(Option<String>, bool), Problem> {
    let output = Command::new("gh")
        .args(["api", "--hostname", "github.com", "--include", "user"])
        .env("GH_TOKEN", token)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|_| Problem::Missing)?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(Problem::Failed(format!(
            "GitHub did not accept the sign-in: {}",
            error.trim()
        )));
    }
    let answer = String::from_utf8_lossy(&output.stdout).replace('\r', "");
    let (headers, body) = answer.split_once("\n\n").unwrap_or(("", &answer));
    let login = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|body| body.get("login")?.as_str().map(str::to_owned))
        // It becomes part of a settings file.
        .filter(|login| {
            login
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter))
        });
    Ok((login, ordinary(headers)))
}

/// Tokens limited to chosen repositories name no scopes: their owner has decided already.
fn ordinary(headers: &str) -> bool {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("x-oauth-scopes"))
        .flat_map(|(_, scopes)| scopes.split(','))
        .map(str::trim)
        .all(|scope| scope.is_empty() || scope.starts_with("read:") || ORDINARY.contains(&scope))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_that_administers_is_not_ordinary() {
        let scopes = |scopes: &str| format!("HTTP/2.0 200 OK\nX-Oauth-Scopes: {scopes}\nDate: x");
        for good in ["", "repo", "gist, read:org, repo, workflow"] {
            assert!(ordinary(&scopes(good)), "{good}");
        }
        for bad in ["admin:org", "repo, delete_repo", "gist, user", "write:org"] {
            assert!(!ordinary(&scopes(bad)), "{bad}");
        }
        assert!(ordinary(
            "HTTP/2.0 200 OK\nX-Accepted-Oauth-Scopes: admin:org"
        ));
    }

    #[test]
    fn only_whole_tokens_are_saved() {
        assert_eq!(
            parse(" gho_0123456789abcdefABCD\n").as_deref(),
            Ok("gho_0123456789abcdefABCD")
        );
        for text in ["", "gho_short", "gho_0123456789 abcdefABCD"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[tokio::test]
    async fn a_choice_needs_what_it_names() {
        let config = |github| MachinesConfig {
            github: Some(github),
            ..MachinesConfig::default()
        };
        assert_eq!(choose(&config(GithubSignIn::None)).await, Ok(None));
        assert!(choose(&config(GithubSignIn::Broker)).await.is_err());
        let untrusted = MachinesConfig {
            inherit: Some(false),
            ..MachinesConfig::default()
        };
        assert_eq!(choose(&untrusted).await, Ok(None));
    }
}
