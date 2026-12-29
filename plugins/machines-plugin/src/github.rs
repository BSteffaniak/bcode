//! What Git and `gh` sign in to GitHub with on a machine.
use crate::{
    config::{GithubSignIn, MachinesConfig},
    credentials::{self, Slot},
    sign_ins::older::Copies,
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, process::Stdio};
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

/// How machines get a sign-in again after theirs was ended.
pub const WAYS: &str = "`bcode machine github-login` makes another one, and `github = \"host\"` in \
                        the settings of machines gives them this computer's own";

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

/// The sign-in that machines get, or what there is to say when they get none.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Chosen {
    pub github: Option<Github>,
    /// Why they get none, where the user may expect one.
    pub note: Option<String>,
    /// Whether it is this computer's own, which the user did not name.
    pub is_copy: bool,
}

impl From<Option<Github>> for Chosen {
    fn from(github: Option<Github>) -> Self {
        Self {
            github,
            ..Self::default()
        }
    }
}

/// Settle the sign-in. The broker, when there is one, is set up elsewhere.
pub async fn choose(config: &MachinesConfig, copies: Copies) -> Result<Chosen, String> {
    choose_with(config, copies, here()).await
}

/// The same, where `here` is this computer's sign-in and whether it is an ordinary one.
pub async fn choose_with(
    config: &MachinesConfig,
    copies: Copies,
    here: impl Future<Output = Result<Option<(Github, bool)>, String>>,
) -> Result<Chosen, String> {
    let none = |note: String| {
        Ok(Chosen {
            note: Some(format!("GitHub: {note}")),
            ..Chosen::default()
        })
    };
    let copy = |github| {
        Ok(Chosen {
            github: Some(github),
            note: None,
            is_copy: true,
        })
    };
    match config.github {
        Some(GithubSignIn::None) => Ok(None.into()),
        Some(GithubSignIn::Broker) if brokered(config) => Ok(None.into()),
        Some(GithubSignIn::Broker) => {
            Err("the broker settings name no credential for GitHub".to_owned())
        }
        Some(GithubSignIn::Machine) => usable()?.map(|it| Some(it).into()).ok_or_else(|| {
            "no GitHub sign-in for machines is saved; run `bcode machine github-login` first"
                .to_owned()
        }),
        Some(GithubSignIn::Host) if copies.by_rule => match here.await {
            Ok(Some((github, _))) => copy(github),
            Ok(None) => none("`gh` is not signed in here".to_owned()),
            Err(error) => none(format!("machines are not signed in: {error}")),
        },
        Some(GithubSignIn::Host) => here
            .await?
            .map(|(github, _)| Some(github).into())
            .ok_or_else(|| "`gh` is not signed in to GitHub here".to_owned()),
        None if !config.signs_in() || brokered(config) => Ok(None.into()),
        None => {
            if let Some(github) = usable()? {
                return Ok(Some(github).into());
            }
            // Whoever ended one that was exposed does not expect their own to go to machines.
            if credentials::any_ended(Slot::Github)? {
                return none(format!(
                    "machines get no sign-in, because the one that was made for them was ended. \
                     {WAYS}."
                ));
            }
            // Without one, machines work as before, so nothing here stops them.
            match here.await {
                Ok(Some((github, true))) if copies.allowed => copy(github),
                Ok(Some((_, true))) => none(
                    "this kind of machine gets no copy of your sign-in here. Run `bcode machine \
                     github-login` once for a sign-in that machines use."
                        .to_owned(),
                ),
                Ok(Some((_, false))) => none(
                    "your sign-in here may do more than work on code, such as administer your \
                     account, so machines do not get it. Run `bcode machine github-login` once for \
                     a sign-in that machines use."
                        .to_owned(),
                ),
                Ok(None) => Ok(None.into()),
                Err(error) => none(format!("machines are not signed in: {error}")),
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
            || config.signs_in(),
            |choice| choice == GithubSignIn::Broker,
        )
}

pub fn file() -> PathBuf {
    crate::claude::directory().join("github-machines-token.json")
}

pub fn saved() -> Result<Option<Github>, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            .map_err(|_| format!("{} is damaged; sign in again", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// The saved one, unless it has ended and could only not be deleted yet.
fn usable() -> Result<Option<Github>, String> {
    let Some(github) = saved()? else {
        return Ok(None);
    };
    let ended = credentials::has_ended(&github.token)?;
    Ok((!ended).then_some(github))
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
        assert_eq!(
            choose(&config(GithubSignIn::None), Copies::default()).await,
            Ok(None.into())
        );
        assert!(
            choose(&config(GithubSignIn::Broker), Copies::default())
                .await
                .is_err()
        );
        let untrusted = MachinesConfig {
            inherit: Some(false),
            ..MachinesConfig::default()
        };
        assert_eq!(choose(&untrusted, Copies::default()).await, Ok(None.into()));
    }
}
