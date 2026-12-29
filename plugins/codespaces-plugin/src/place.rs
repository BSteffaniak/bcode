//! Which repository a codespace is of, and which image it gets. GitHub makes none without a
//! repository, and commands only reach one whose image has an SSH server.
use crate::{
    codespaces::{Codespaces, Kind},
    gh::{Failure, LIMIT, NOT_FOUND, NOT_SIGNED_IN, UNSUPPORTED},
};
use serde::Deserialize;

/// GitHub's own template for beginning with nothing. It is public, and has GitHub's usual image.
pub const BLANK: &str = "github/codespaces-blank";

/// Where a codespace is made.
#[derive(Debug)]
pub struct Place {
    /// As OWNER/REPOSITORY.
    pub repository: String,
    /// Its own dev container, when it has one.
    pub devcontainer: Option<String>,
    /// Who pays, when GitHub says so.
    pub payer: Option<String>,
}

impl Place {
    fn blank() -> Self {
        Self {
            repository: BLANK.to_owned(),
            devcontainer: None,
            payer: None,
        }
    }
}

/// What a dev container is known to have.
fn has_ssh_server(devcontainer: &str) -> bool {
    let told = without_comments(devcontainer);
    // GitHub's usual image, and the feature that adds one to any other.
    ["devcontainers/universal", "/sshd:", "/sshd\"", "/sshd@"]
        .iter()
        .any(|sign| told.contains(sign))
}

/// JSON may have comments there, which may name a feature that is turned off.
fn without_comments(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text.chars().peekable();
    let mut in_text = false;
    while let Some(next) = rest.next() {
        match (next, rest.peek()) {
            ('\\', Some(_)) if in_text => {
                kept.push(next);
                kept.extend(rest.next());
            }
            ('/', Some('/')) if !in_text => while rest.next_if(|next| *next != '\n').is_some() {},
            ('/', Some('*')) if !in_text => {
                // The star that begins it does not end it.
                rest.next();
                let mut before = ' ';
                for next in rest.by_ref() {
                    if (before, next) == ('*', '/') {
                        break;
                    }
                    before = next;
                }
            }
            _ => {
                in_text ^= next == '"';
                kept.push(next);
            }
        }
    }
    kept
}

/// Whether an account can be called that.
pub fn is_owner(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

pub fn checked(repository: &str) -> Result<&str, Failure> {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
        .then_some(repository)
        .ok_or_else(|| Failure::new(UNSUPPORTED, "a repository is written as OWNER/REPOSITORY"))
}

/// The repository in the address of a Git remote on GitHub.
fn on_github(origin: &str) -> Option<&str> {
    let (before, rest) = origin.split_once("github.com")?;
    if !(before.is_empty() || before.ends_with(['/', '@'])) {
        return None;
    }
    let name = rest.strip_prefix([':', '/'])?.trim_end_matches('/');
    checked(name.strip_suffix(".git").unwrap_or(name)).ok()
}

impl Codespaces {
    /// Where a machine is made: in the named repository, else in the one that is worked on, else
    /// in GitHub's blank template. One that is worked on makes way for the template when it cannot
    /// have a codespace that is reached.
    pub async fn place(
        &self,
        project: Option<&str>,
        origin: Option<&str>,
    ) -> Result<Place, Failure> {
        if let Some(project) = project {
            if project.eq_ignore_ascii_case(BLANK) {
                return Ok(Place::blank());
            }
            return self.place_in(checked(project)?).await;
        }
        let Some(origin) = origin.and_then(on_github) else {
            return Ok(Place::blank());
        };
        match self.place_in(origin).await {
            // There is no such repository, or none that this account may use for it.
            Err(failure) if failure.code == NOT_SIGNED_IN => Err(failure),
            Err(failure)
                if failure.code == UNSUPPORTED || matches!(failure.status, Some(403 | 404)) =>
            {
                Ok(Place::blank())
            }
            place => place,
        }
    }

    async fn place_in(&self, repository: &str) -> Result<Place, Failure> {
        #[derive(Deserialize)]
        struct New {
            #[serde(default)]
            billable_owner: Option<Owner>,
            defaults: Defaults,
        }
        #[derive(Deserialize)]
        struct Owner {
            login: String,
        }
        #[derive(Deserialize)]
        struct Defaults {
            #[serde(default)]
            devcontainer_path: Option<String>,
        }
        let new = format!("repos/{repository}/codespaces/new");
        let new: New = self.gh.get(&new).await.map_err(|failure| {
            if failure.code != NOT_FOUND {
                return failure;
            }
            Failure {
                message: format!(
                    "GitHub offers this account no codespaces of {repository}; check its name"
                ),
                code: UNSUPPORTED,
                ..failure
            }
        })?;
        if let Some(path) = &new.defaults.devcontainer_path {
            let args = [
                "api",
                "--hostname",
                "github.com",
                "--header",
                "Accept: application/vnd.github.raw+json",
                &format!("repos/{repository}/contents/{path}"),
            ];
            let text = self.gh.run(&args, None, LIMIT).await?;
            if !has_ssh_server(&text) {
                return Err(Failure::new(
                    UNSUPPORTED,
                    format!(
                        "{path} of {repository} names no SSH server, without which nothing reaches \
                         the machine; add the feature `ghcr.io/devcontainers/features/sshd:1` to \
                         it, or use `--project {BLANK}`"
                    ),
                ));
            }
        }
        Ok(Place {
            repository: repository.to_owned(),
            devcontainer: new.defaults.devcontainer_path,
            payer: new.billable_owner.map(|owner| owner.login),
        })
    }

    /// The sizes that a repository's codespaces can have, the smallest first, one for each number
    /// of processors.
    pub async fn kinds(&self, repository: &str) -> Result<Vec<Kind>, Failure> {
        self.kinds_at(&format!("repos/{repository}/codespaces/machines"))
            .await
    }

    /// The same for one codespace, which can change to them.
    pub async fn kinds_for(&self, id: &str) -> Result<Vec<Kind>, Failure> {
        self.kinds_at(&format!("user/codespaces/{id}/machines"))
            .await
    }

    async fn kinds_at(&self, path: &str) -> Result<Vec<Kind>, Failure> {
        #[derive(Deserialize)]
        struct Kinds {
            machines: Vec<Kind>,
        }
        let Kinds { mut machines } = self.gh.get(path).await?;
        machines.sort_by_key(|kind| (kind.cpus, kind.storage_in_bytes));
        machines.dedup_by_key(|kind| kind.cpus);
        Ok(machines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ssh_server_is_only_seen_where_there_is_one() {
        for with in [
            r#"{"image":"mcr.microsoft.com/devcontainers/universal:linux"}"#,
            r#"{"image":"debian", /* one */ "features":{"ghcr.io/devcontainers/features/sshd:1":{}}}"#,
            r#"{"name":"a // b \" /*", "features":{"ghcr.io/devcontainers/features/sshd":{}}}"#,
        ] {
            assert!(has_ssh_server(with), "{with}");
        }
        for without in [
            "{}",
            r#"{"build":{"dockerfile":"Dockerfile"}}"#,
            "{\"features\":{\n// \"ghcr.io/devcontainers/features/sshd:1\": {}\n}}",
            "{/*/ \"ghcr.io/devcontainers/features/sshd:1\": {} */}",
        ] {
            assert!(!has_ssh_server(without), "{without}");
        }
    }

    #[test]
    fn only_remotes_on_github_name_a_repository() {
        for origin in [
            "git@github.com:me/web.git",
            "https://github.com/me/web",
            "ssh://git@github.com/me/web.git/",
        ] {
            assert_eq!(on_github(origin), Some("me/web"), "{origin}");
        }
        for origin in [
            "https://gitlab.com/me/web",
            "https://notgithub.com/me/web",
            "https://github.com/me",
            "/srv/web.git",
        ] {
            assert_eq!(on_github(origin), None, "{origin}");
        }
    }
}
