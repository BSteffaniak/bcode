//! `fs.change`: files matching globs in a worktree were added, changed or removed.
//!
//! The cursor holds each matching file's content hash as of the last admitted event, plus the
//! number of events admitted. All changes found by one poll become one event, so a burst of
//! saves starts one run.

use std::collections::BTreeMap;

use bcode_git::{GitInvocation, Repository};
use bcode_workflow_models::TriggerEvent;
use bcode_workflow_models::contract::{TriggerPollRequest, TriggerPollResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{PollError, globs};

/// The kind's identifier.
pub const KIND: &str = "fs.change";

/// Most files one binding may watch.
const MAX_FILES: usize = 2_000;

#[derive(Debug, Deserialize)]
pub struct Config {
    paths: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    files: BTreeMap<String, String>,
}

/// Every matching file that is tracked or untracked but not ignored, with its content hash.
fn snapshot(repo: &Repository, config: &Config) -> Result<BTreeMap<String, String>, PollError> {
    let matcher = globs(&config.paths)?;
    let listing = repo.runner().read([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ])?;
    let mut paths: Vec<String> = listing
        .split('\0')
        .filter(|path| !path.is_empty() && matcher.is_match(path))
        .filter(|path| repo.root().join(path).is_file())
        .map(str::to_owned)
        .collect();
    paths.sort();
    paths.dedup();
    if paths.len() > MAX_FILES {
        // The repository's state may pass, such as files not ignored yet.
        return Err(PollError::Failed(format!(
            "more than {MAX_FILES} files match {:?}; narrow the globs",
            config.paths
        )));
    }
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let hashes = repo
        .runner()
        .run(&GitInvocation::read(["hash-object", "--stdin-paths"]).stdin(paths.join("\n")))?
        .stdout_lossy();
    Ok(paths
        .into_iter()
        .zip(hashes.lines().map(str::to_owned))
        .collect())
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
            files: current,
        };
        return Ok(TriggerPollResponse {
            cursor: Some(json!(cursor)),
            ..TriggerPollResponse::default()
        });
    };
    let previous: Cursor = serde_json::from_value(stored.clone()).unwrap_or_default();
    let added: Vec<&String> = current
        .keys()
        .filter(|path| !previous.files.contains_key(*path))
        .collect();
    let removed: Vec<&String> = previous
        .files
        .keys()
        .filter(|path| !current.contains_key(*path))
        .collect();
    let modified: Vec<&String> = current
        .iter()
        .filter(|(path, hash)| previous.files.get(*path).is_some_and(|old| old != *hash))
        .map(|(path, _)| path)
        .collect();
    if added.is_empty() && removed.is_empty() && modified.is_empty() {
        return Ok(TriggerPollResponse::default());
    }
    let seq = previous.seq + 1;
    let payload = json!({
        "repo": repo.root(),
        "added": added,
        "modified": modified,
        "removed": removed,
    });
    let cursor = Cursor {
        seq,
        files: current,
    };
    Ok(TriggerPollResponse {
        events: vec![TriggerEvent::new(
            format!("change-{seq}"),
            json!(cursor),
            payload,
        )],
        ..TriggerPollResponse::default()
    })
}
