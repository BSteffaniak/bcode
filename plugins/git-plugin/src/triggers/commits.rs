//! `git.commit`: new commits reached a branch, one event per commit, oldest first.
//!
//! The cursor is the last commit admitted. A commit's event identity is its object name, so a
//! commit is admitted once per binding however often it is seen.

use bcode_git::Repository;
use bcode_workflow_models::TriggerEvent;
use bcode_workflow_models::contract::{TriggerPollRequest, TriggerPollResponse};
use serde::Deserialize;
use serde_json::{Value, json};

use super::PollError;

/// The kind's identifier.
pub const KIND: &str = "git.commit";

/// Field separator in the log format.
const SEPARATOR: char = '\u{1f}';

#[derive(Debug, Deserialize)]
pub struct Config {
    branch: String,
    #[serde(default)]
    first_parent: bool,
}

/// The branch's full ref name.
fn full_ref(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    }
}

/// The commit the branch points at, `None` while it does not exist. A name that is no ref but
/// has refs beneath it (`foo` with `foo/bar`) yields the first of those instead.
fn tip(repo: &Repository, branch: &str) -> Result<Option<String>, PollError> {
    let listing =
        repo.runner()
            .read(["for-each-ref", "--format=%(objectname)", &full_ref(branch)])?;
    Ok(listing.lines().next().map(str::to_owned))
}

fn exists(repo: &Repository, commit: &str) -> bool {
    repo.runner()
        .read(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .is_ok()
}

fn cursor_commit(cursor: &Value) -> Option<&str> {
    cursor.get("commit").and_then(Value::as_str)
}

pub fn poll(
    request: &TriggerPollRequest,
    repo: &Repository,
    config: &Config,
) -> Result<TriggerPollResponse, PollError> {
    let tip = tip(repo, &config.branch)?;
    let start = request.cursor.as_ref().and_then(cursor_commit);
    let (Some(tip), Some(start)) = (tip.clone(), start) else {
        // A first poll starts at the tip; a branch that does not exist yet waits.
        let cursor = match (&request.cursor, tip) {
            (None, tip) => Some(json!({ "commit": tip })),
            (Some(stored), Some(tip)) if cursor_commit(stored).is_none() => {
                // The branch appeared: its commits so far are where the binding starts.
                Some(json!({ "commit": tip }))
            }
            _ => None,
        };
        return Ok(TriggerPollResponse {
            cursor,
            ..TriggerPollResponse::default()
        });
    };
    if tip == start {
        return Ok(TriggerPollResponse::default());
    }
    if !exists(repo, start) {
        // The admitted commit is gone, as after a history rewrite and garbage collection.
        return Ok(TriggerPollResponse {
            cursor: Some(json!({ "commit": tip })),
            ..TriggerPollResponse::default()
        });
    }
    let mut args = vec![
        "log".to_owned(),
        "--reverse".to_owned(),
        "--topo-order".to_owned(),
        format!("--format=%H{SEPARATOR}%P{SEPARATOR}%an{SEPARATOR}%ae{SEPARATOR}%ct{SEPARATOR}%s"),
    ];
    if config.first_parent {
        args.push("--first-parent".to_owned());
    }
    args.push(format!("{start}..{tip}"));
    let log = repo.runner().read(&args)?;
    let events = log
        .lines()
        .take(request.max_events as usize)
        .filter_map(|line| {
            let mut fields = line.split(SEPARATOR);
            let commit = fields.next()?.to_owned();
            let parents: Vec<&str> = fields.next()?.split_whitespace().collect();
            let author_name = fields.next()?;
            let author_email = fields.next()?;
            let time: i64 = fields.next()?.parse().ok()?;
            let subject = fields.next().unwrap_or_default();
            Some(TriggerEvent::new(
                commit.clone(),
                json!({ "commit": commit }),
                json!({
                    "repo": repo.root(),
                    "branch": config.branch,
                    "commit": commit,
                    "parents": parents,
                    "author": { "name": author_name, "email": author_email },
                    "time": time,
                    "subject": subject,
                }),
            ))
        })
        .collect();
    Ok(TriggerPollResponse {
        events,
        ..TriggerPollResponse::default()
    })
}
