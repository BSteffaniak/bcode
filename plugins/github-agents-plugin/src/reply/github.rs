//! What the stages ask of GitHub, by the paths of its REST API.
use crate::git;
use serde_json::Value;
use std::path::Path;

/// Why GitHub did not do something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The HTTP status, or 0 when there was no answer.
    pub status: u16,
    /// What was said about it.
    pub message: String,
}

impl Refusal {
    /// Whether it is not there, or not any more.
    pub const fn is_gone(&self) -> bool {
        matches!(self.status, 404 | 410)
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        refusal.message
    }
}

/// GitHub's REST API, as one account.
pub trait GitHub {
    /// Calls it and returns the answer, `null` for an empty one.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Refusal>;

    /// Gets one thing.
    fn get(&self, path: &str) -> Result<Value, Refusal> {
        self.call("GET", path, None)
    }

    /// Gets a list, at most this many pages of a hundred. Lists inside of an object are found by
    /// their name.
    fn list(&self, path: &str, name: Option<&str>, pages: usize) -> Result<Vec<Value>, Refusal> {
        let mut all = Vec::new();
        let sign = if path.contains('?') { '&' } else { '?' };
        for page in 1..=pages {
            let mut answer = self.get(&format!("{path}{sign}per_page=100&page={page}"))?;
            if let Some(name) = name {
                answer = answer[name].take();
            }
            let Value::Array(found) = answer else {
                return Err(Refusal {
                    status: 0,
                    message: format!("GitHub's answer to {path} is no list"),
                });
            };
            let last = found.len() < 100;
            all.extend(found);
            if last {
                break;
            }
        }
        Ok(all)
    }
}

/// GitHub through its command line, with the token in this variable.
pub struct Gh {
    /// The token. It is given to `gh` alone.
    pub token: String,
}

impl GitHub for Gh {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Refusal> {
        let mut arguments = vec!["api", "--method", method, path];
        let body = body.map(Value::to_string);
        if body.is_some() {
            arguments.extend(["--input", "-"]);
        }
        let answer = git::run_with(
            Path::new("."),
            "gh",
            &arguments,
            body.as_deref(),
            &[("GH_TOKEN", &self.token)],
        )
        .map_err(|message| Refusal {
            status: status(&message),
            message,
        })?;
        if answer.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&answer).map_err(|error| Refusal {
            status: 0,
            message: format!("GitHub's answer to {path}: {error}"),
        })
    }
}

/// The status that `gh` names at the end of its message, as in `gh: Not Found (HTTP 404)`.
fn status(message: &str) -> u16 {
    message
        .rsplit_once("(HTTP ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .and_then(|(status, _)| status.parse().ok())
        .unwrap_or_default()
}

/// What somebody may do in a repository.
#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sort issues and pull requests.
    Triage,
    /// Push.
    Write,
    /// Manage the repository without its dangerous parts.
    Maintain,
    /// Everything.
    Admin,
}

/// The role that GitHub reports for this account, if it has more than reading. A role of the
/// organization's own counts as what it is based on.
pub fn role(github: &dyn GitHub, repository: &str, login: &str) -> Result<Option<Role>, Refusal> {
    if !is_login(login) {
        return Ok(None);
    }
    let path = format!("repos/{repository}/collaborators/{login}/permission");
    let answer = match github.get(&path) {
        Ok(answer) => answer,
        Err(refusal) if refusal.is_gone() => return Ok(None),
        Err(refusal) => return Err(refusal),
    };
    let named = |name: &str| match name {
        "admin" => Some(Role::Admin),
        "maintain" => Some(Role::Maintain),
        "write" => Some(Role::Write),
        "triage" => Some(Role::Triage),
        _ => None,
    };
    Ok(named(text(&answer, "role_name")).or_else(|| named(text(&answer, "permission"))))
}

/// Whether this can stand for an account in a path.
fn is_login(login: &str) -> bool {
    !login.is_empty()
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_[]".contains(&byte))
}

/// The text of this field, or nothing.
pub fn text<'value>(value: &'value Value, field: &str) -> &'value str {
    value[field].as_str().unwrap_or_default()
}

/// The login of who made this.
pub fn author(value: &Value) -> &str {
    text(&value["user"], "login")
}

/// The number that GitHub gave this.
pub fn id(value: &Value) -> u64 {
    value["id"].as_u64().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_is_the_one_that_gh_names() {
        assert_eq!(status("gh api: gh: Not Found (HTTP 404)"), 404);
        assert_eq!(status("gh api: gh: a (HTTP 5) b (HTTP 422)"), 422);
        assert_eq!(status("could not run gh"), 0);
    }
}
