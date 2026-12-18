//! Workflow trigger kinds: `git.ref`, `git.commit` and `fs.change`, through
//! `workflow-trigger/v1`.
//!
//! The plugin keeps nothing durable. Every poll reads the repository's current state, compares
//! it with the binding's cursor (which the engine stores and advances atomically with each
//! admitted run) and returns the events in between, each carrying the cursor after it. Event
//! identities derive from the cursor position and the change, so a poll repeated from the same
//! cursor produces the same events.
//!
//! When nothing changed, a poll waits for live change detection on the repository (the same
//! watcher that keeps `bcode git` current) up to the wait the engine grants, then looks again.

mod commits;
mod files;
mod refs;
mod watch;

use std::path::PathBuf;
use std::time::Duration;

use bcode_git::{CommandLog, Repository};
use bcode_plugin_sdk::prelude::*;
use bcode_workflow_models::contract::trigger::client::{DescribeEndpoint, PollEndpoint};
use bcode_workflow_models::contract::{
    CONTRACT_VERSION, INVALID_CONFIG_CODE, TriggerKindDescriptor, TriggerKindsDescription,
    TriggerPollRequest, TriggerPollResponse, TypedServiceEndpoint as _,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub use self::watch::Watchers;

/// Longest a poll waits for a change, whatever the engine grants.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Why a poll produced no answer.
#[derive(Debug)]
pub enum PollError {
    /// The binding's configuration is unusable; the engine stops the binding.
    Config(String),
    /// Reading the repository failed; the engine retries with backoff.
    Failed(String),
}

impl PollError {
    fn into_response(self) -> ServiceResponse {
        match self {
            Self::Config(message) => ServiceResponse::error(INVALID_CONFIG_CODE, message),
            Self::Failed(message) => ServiceResponse::error("trigger_failed", message),
        }
    }
}

impl From<bcode_git::GitError> for PollError {
    fn from(value: bcode_git::GitError) -> Self {
        Self::Failed(value.to_string())
    }
}

fn describe() -> TriggerKindsDescription {
    let repo = json!({
        "type": "string",
        "minLength": 1,
        "description": "Absolute path of the repository, or of a directory inside it"
    });
    TriggerKindsDescription {
        contract_version: CONTRACT_VERSION,
        kinds: vec![
            TriggerKindDescriptor {
                kind: refs::KIND.into(),
                version: 1,
                description: Some(
                    "A ref was created, moved or deleted: a branch commit, a push or fetch \
                     updating a remote-tracking ref, a new tag"
                        .into(),
                ),
                config: Some(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["repo"],
                    "properties": {
                        "repo": repo,
                        "refs": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string", "minLength": 1},
                            "description": "Ref globs such as refs/heads/main or \
                                            refs/remotes/origin/*; default refs/heads/*"
                        }
                    }
                })),
            },
            TriggerKindDescriptor {
                kind: commits::KIND.into(),
                version: 1,
                description: Some("A new commit reached a branch; one event per commit".into()),
                config: Some(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["repo", "branch"],
                    "properties": {
                        "repo": repo,
                        "branch": {
                            "type": "string",
                            "minLength": 1,
                            "description": "A branch name or full ref, such as main or \
                                            refs/remotes/origin/main"
                        },
                        "first_parent": {
                            "type": "boolean",
                            "description": "Only commits on the branch's first-parent line"
                        }
                    }
                })),
            },
            TriggerKindDescriptor {
                kind: files::KIND.into(),
                version: 1,
                description: Some(
                    "Files matching globs in a worktree were added, changed or removed; one \
                     event per batch of changes"
                        .into(),
                ),
                config: Some(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["repo", "paths"],
                    "properties": {
                        "repo": repo,
                        "paths": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string", "minLength": 1},
                            "description": "Globs relative to the worktree root, such as \
                                            src/**/*.rs; ignored files never match"
                        }
                    }
                })),
            },
        ],
    }
}

fn config<T: DeserializeOwned>(request: &TriggerPollRequest) -> Result<T, PollError> {
    serde_json::from_value(request.config.clone())
        .map_err(|error| PollError::Config(format!("{} configuration: {error}", request.kind)))
}

/// The repository a binding names.
fn repository(path: &str) -> Result<Repository, PollError> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(PollError::Config(format!(
            "repo must be an absolute path, not {}",
            path.display()
        )));
    }
    Repository::discover(&path, CommandLog::default()).map_err(|error| match error {
        bcode_git::GitError::NotARepository(_) => {
            PollError::Config(format!("{} is not inside a git worktree", path.display()))
        }
        other => PollError::Failed(other.to_string()),
    })
}

/// The kinds' state readers: each turns the cursor and the repository into a response.
fn read(request: &TriggerPollRequest, repo: &Repository) -> Result<TriggerPollResponse, PollError> {
    match request.kind.as_str() {
        refs::KIND => refs::poll(request, repo, &self::config(request)?),
        commits::KIND => commits::poll(request, repo, &self::config(request)?),
        files::KIND => files::poll(request, repo, &self::config(request)?),
        other => Err(PollError::Config(format!("unknown trigger kind {other}"))),
    }
}

fn repo_of(request: &TriggerPollRequest) -> Result<String, PollError> {
    request
        .config
        .get("repo")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| PollError::Config(format!("{} needs a repo", request.kind)))
}

fn poll(
    watchers: &Watchers,
    request: &TriggerPollRequest,
) -> Result<TriggerPollResponse, PollError> {
    let repo = repository(&repo_of(request)?)?;
    let wait = Duration::from_millis(request.wait_ms).min(MAX_WAIT);
    let watch = (!wait.is_zero()).then(|| watchers.watch(&repo));
    let seen = watch.as_ref().map(|watch| watch.generation());
    let response = read(request, &repo)?;
    if !is_quiet(&response) {
        return Ok(response);
    }
    let (Some(watch), Some(seen)) = (watch, seen) else {
        return Ok(response);
    };
    watch.wait_past(seen, wait);
    read(request, &repo)
}

const fn is_quiet(response: &TriggerPollResponse) -> bool {
    response.events.is_empty() && response.cursor.is_none()
}

/// Answer a `workflow-trigger/v1` call: its checked request frame in, its checked response
/// frame (or a service error) out.
pub fn invoke(watchers: &Watchers, context: &NativeServiceContext) -> ServiceResponse {
    let request = &context.request;
    if request.operation == DescribeEndpoint::OPERATION.as_str() {
        bcode_plugin_sdk::decode_endpoint_request::<DescribeEndpoint>(request)
            .map_or_else(std::convert::identity, |()| {
                bcode_plugin_sdk::endpoint_response::<DescribeEndpoint>(&describe())
            })
    } else if request.operation == PollEndpoint::OPERATION.as_str() {
        match bcode_plugin_sdk::decode_endpoint_request::<PollEndpoint>(request) {
            Ok(call) => match poll(watchers, &call.request) {
                Ok(response) => bcode_plugin_sdk::endpoint_response::<PollEndpoint>(&response),
                Err(error) => error.into_response(),
            },
            Err(refused) => refused,
        }
    } else {
        ServiceResponse::error(
            "unsupported_operation",
            format!(
                "the git workflow triggers do not support {}",
                request.operation
            ),
        )
    }
}

/// Globs matching whole paths, where `*` stops at `/` and `**` crosses it.
fn globs(patterns: &[String]) -> Result<globset::GlobSet, PollError> {
    let mut set = globset::GlobSetBuilder::new();
    for pattern in patterns {
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|error| PollError::Config(format!("invalid glob {pattern:?}: {error}")))?;
        set.add(glob);
    }
    set.build()
        .map_err(|error| PollError::Config(format!("invalid globs: {error}")))
}
