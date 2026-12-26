//! `git.ref`: refs matching globs were created, moved or deleted.
//!
//! The cursor is the matching refs and the objects they point at (for an annotated tag, the tag
//! object) as of the last admitted event, plus the number of events admitted so far. Each changed ref is its own event, in ref-name order, and
//! carries the cursor with that one change applied.

use std::collections::BTreeMap;

use bcode_git::Repository;
use bcode_workflow_models::TriggerEvent;
use bcode_workflow_models::contract::{TriggerPollRequest, TriggerPollResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{PollError, globs};

/// The kind's identifier.
pub const KIND: &str = "git.ref";

/// Most refs one binding may watch.
const MAX_REFS: usize = 1_000;

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default = "default_refs")]
    refs: Vec<String>,
}

fn default_refs() -> Vec<String> {
    vec!["refs/heads/*".into()]
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    refs: BTreeMap<String, String>,
}

/// The matching refs and the objects they point at.
fn snapshot(repo: &Repository, config: &Config) -> Result<BTreeMap<String, String>, PollError> {
    let matcher = globs(&config.refs)?;
    let listing = repo
        .runner()
        .read(["for-each-ref", "--format=%(objectname) %(refname)"])?;
    let mut refs = BTreeMap::new();
    for line in listing.lines() {
        let Some((object, name)) = line.split_once(' ') else {
            continue;
        };
        if matcher.is_match(name) {
            if refs.len() == MAX_REFS {
                // The repository's state may pass, such as refs not pruned yet.
                return Err(PollError::Failed(format!(
                    "more than {MAX_REFS} refs match {:?}; narrow the globs",
                    config.refs
                )));
            }
            refs.insert(name.to_owned(), object.to_owned());
        }
    }
    Ok(refs)
}

pub fn poll(
    request: &TriggerPollRequest,
    repo: &Repository,
    config: &Config,
) -> Result<TriggerPollResponse, PollError> {
    let current = snapshot(repo, config)?;
    let Some(stored) = request.cursor.as_ref() else {
        let cursor = Cursor {
            seq: 0,
            refs: current,
        };
        return Ok(TriggerPollResponse {
            cursor: Some(json!(cursor)),
            ..TriggerPollResponse::default()
        });
    };
    let mut cursor: Cursor = serde_json::from_value(stored.clone()).unwrap_or_default();
    let mut names: Vec<String> = cursor.refs.keys().chain(current.keys()).cloned().collect();
    names.sort();
    names.dedup();
    let mut events = Vec::new();
    for name in names {
        if events.len() >= request.max_events as usize {
            break;
        }
        let before = cursor.refs.get(&name).cloned();
        let after = current.get(&name).cloned();
        if before == after {
            continue;
        }
        let change = match (&before, &after) {
            (None, _) => "created",
            (_, None) => "deleted",
            _ => "moved",
        };
        cursor.seq += 1;
        match &after {
            Some(object) => cursor.refs.insert(name.clone(), object.clone()),
            None => cursor.refs.remove(&name),
        };
        events.push(TriggerEvent::new(
            format!(
                "{}:{name}:{}",
                cursor.seq,
                after.as_deref().unwrap_or("deleted")
            ),
            json!(cursor),
            json!({
                "repo": repo.root(),
                "ref": name,
                "change": change,
                "before": before,
                "after": after,
            }),
        ));
    }
    Ok(TriggerPollResponse {
        events,
        ..TriggerPollResponse::default()
    })
}
