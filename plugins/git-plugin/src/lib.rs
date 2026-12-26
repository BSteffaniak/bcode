//! The `bcode.git` plugin: Git clone tools, workflow triggers on repository changes and
//! disclosure of the user's Git hooks. The `tui` feature adds the clone cards, and `git-ui` the
//! interactive `bcode git` client.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(feature = "git-ui")]
mod cli;
#[cfg(feature = "tui")]
mod git_tui;
mod hook_disclosure;
mod triggers;

use bcode_forge_models::RepositoryRef;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::prompt_contribution;
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationRequest, ToolInvocationResponse,
    ToolInvocationResult, ToolList,
};
use bcode_workflow_models::contract::{
    TriggerKindsDescription, TriggerPollRequest, TriggerPollResponse, trigger,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

const GIT_PLUGIN_ID: &str = "bcode.git";
const GIT_CLONE_REQUEST_SCHEMA: &str = "bcode.git.clone_request";
const GIT_CLONE_RESULT_SCHEMA: &str = "bcode.git.clone_result";

/// Git access plugin: repository tools, and the `git.ref`, `git.commit` and `fs.change`
/// workflow trigger kinds.
///
/// It also contributes the disclosure of the user's configured Git hooks to the system prompt.
#[derive(Debug, Default)]
pub struct GitPlugin {
    watchers: triggers::Watchers,
}

impl Plugin for GitPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn trigger::v1::WorkflowTrigger>()
            .provide::<dyn prompt_contribution::contract::v1::PromptContribution>();
    }
}

/// The repository tools.
impl bcode_tool::contract::v2::Tool for GitPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(
                &request,
                [clone_tool_definition(), github_clone_alias_definition()],
                git_policy_preparation,
            )
            .map_err(author::Error::from),
        )
    }

    fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<ToolInvocationResponse>> + Send {
        std::future::ready(
            tool_service::invocation_context(
                cx,
                GIT_PLUGIN_ID,
                ServiceEventEmitter::from_tool_events(events),
            )
            .map(|context| invoke_tool(&context, &request)),
        )
    }
}

/// The `git.ref`, `git.commit` and `fs.change` workflow triggers.
impl trigger::v1::WorkflowTrigger for GitPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<TriggerKindsDescription>> + Send {
        std::future::ready(Ok(triggers::describe()))
    }

    fn poll(
        &self,
        _cx: &Call,
        request: TriggerPollRequest,
    ) -> impl Future<Output = author::Result<TriggerPollResponse>> + Send {
        std::future::ready(triggers::poll(&self.watchers, &request).map_err(author::Error::from))
    }
}

/// The disclosure of the user's configured Git hooks.
impl prompt_contribution::contract::v1::PromptContribution for GitPlugin {
    fn contribute(
        &self,
        _cx: &Call,
        request: prompt_contribution::PromptContributionRequest,
    ) -> impl Future<Output = author::Result<prompt_contribution::PromptContributionResponse>> + Send
    {
        std::future::ready(Ok(prompt_contribution::PromptContributionResponse {
            sections: hook_disclosure::sections(&request),
        }))
    }
}

fn git_policy_preparation(
    request: &bcode_tool::ToolPreparationRequest,
    _definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let descriptor = git_preparation_descriptor(request)?;
    let operation = bcode_plugin_sdk::ToolPolicyOperation::Write {
        paths: vec![descriptor.destination.display().to_string()],
        category: "write".to_owned(),
    };
    Ok(
        bcode_plugin_sdk::ToolPolicyPreparation::new(true, operation)
            .with_identity(bcode_plugin_sdk::ToolPolicyIdentity {
                aliases: Vec::new(),
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: Some("write".to_string()),
            })
            .with_descriptor(serde_json::to_value(descriptor).map_err(|error| error.to_string())?),
    )
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(
        vec![clone_tool_definition(), github_clone_alias_definition()],
        |_tool| bcode_tool::ToolDiscoveryPolicy::new(false),
    )
}

fn invoke_tool(
    context: &NativeServiceContext,
    invocation: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    if context.cancellation.is_cancelled() {
        return tool_error("git tool cancelled".to_string());
    }
    match invocation.name.as_str() {
        "git.clone" | "github.clone" => invoke_clone(context, invocation),
        _ => ToolInvocationResponse {
            output: format!("unsupported Git tool: {}", invocation.name),
            is_error: true,
            content: Vec::new(),
            full_output: None,
            result: None,
        },
    }
}

fn invoke_clone(
    context: &NativeServiceContext,
    invocation: &ToolInvocationRequest,
) -> ToolInvocationResponse {
    let request = match serde_json::from_value::<CloneRequest>(invocation.arguments.clone()) {
        Ok(request) => request,
        Err(error) => return tool_error(error.to_string()),
    };
    let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
        context.events.clone(),
        &invocation.tool_call_id,
        GIT_PLUGIN_ID,
        GIT_CLONE_REQUEST_SCHEMA,
        1,
        bcode_tool::ToolPresentationRetention::RetainLatest,
        context.transient_progress_limits,
        context.cancellation.clone(),
    );
    let _ = presentation.replace(&request);
    let descriptor = match serde_json::from_value::<GitPreparationDescriptor>(
        invocation.preparation_descriptor.clone(),
    ) {
        Ok(descriptor) => descriptor,
        Err(error) => return tool_error(format!("invalid Git preparation descriptor: {error}")),
    };
    match clone_repository(&request, &descriptor) {
        Ok(response) => json_tool_response_with_artifact(
            &response,
            &invocation.tool_call_id,
            "clone",
            GIT_CLONE_RESULT_SCHEMA,
            "Repository cloned",
        ),
        Err(error) => tool_error(error.to_string()),
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GitWorkspaceContext {
    working_directory: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
struct GitArtifactContext {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GitPreparationDescriptor {
    artifact_root: PathBuf,
    relative_destination: PathBuf,
    destination: PathBuf,
    artifact_scope: String,
}

fn git_preparation_descriptor(
    request: &bcode_tool::ToolPreparationRequest,
) -> Result<GitPreparationDescriptor, String> {
    let clone: CloneRequest = serde_json::from_value(request.invocation.arguments.clone())
        .map_err(|error| format!("invalid Git clone request: {error}"))?;
    let workspace = decode_owner_context::<GitWorkspaceContext>(
        &request.host_context,
        bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA,
        bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
        true,
    )?;
    if !workspace.working_directory.is_absolute() {
        return Err("workspace working directory must be absolute".to_owned());
    }
    let artifact = decode_optional_owner_context::<GitArtifactContext>(
        &request.host_context,
        bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA,
        bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
    )?;
    let (artifact_root, artifact_scope) = artifact.map_or_else(
        || (default_global_artifact_dir(), "global".to_owned()),
        |context| (context.root, "session".to_owned()),
    );
    let artifact_root = resolve_artifact_root(&artifact_root)?;
    let remote = parse_git_remote(&clone.url).map_err(|error| error.to_string())?;
    let relative_destination = clone.destination.as_ref().map_or_else(
        || Ok(default_destination(Path::new(""), &remote)),
        |destination| {
            validate_clone_destination(destination).map(|path| Path::new("git").join(path))
        },
    )?;
    let destination = confined_clone_destination(&artifact_root, &relative_destination)?;
    Ok(GitPreparationDescriptor {
        artifact_root,
        relative_destination,
        destination,
        artifact_scope,
    })
}

fn validate_clone_destination(destination: &Path) -> Result<PathBuf, String> {
    if destination.as_os_str().is_empty() || destination.is_absolute() {
        return Err("Git clone destination must be a non-empty artifact-relative path".to_owned());
    }
    if destination
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(
            "Git clone destination must not contain parent traversal or root components".to_owned(),
        );
    }
    Ok(destination.to_path_buf())
}

fn resolve_artifact_root(root: &Path) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err("artifact root must be absolute".to_owned());
    }
    let mut existing = root;
    let mut missing = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or_else(|| "artifact root has no existing ancestor".to_owned())?;
        missing.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or_else(|| "artifact root has no existing ancestor".to_owned())?;
    }
    let mut resolved = existing
        .canonicalize()
        .map_err(|error| format!("artifact root is unavailable: {error}"))?;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn confined_clone_destination(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let relative = validate_clone_destination(relative)?;
    let destination = root.join(&relative);
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            return Err("Git clone destination escapes artifact storage".to_owned());
        };
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("Git clone destination traverses a symbolic link".to_owned());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("Git clone destination is unavailable: {error}")),
        }
    }
    Ok(destination)
}

fn decode_owner_context<T: serde::de::DeserializeOwned>(
    entries: &[bcode_tool::ToolHostContextEntry],
    schema: &str,
    version: u32,
    required: bool,
) -> Result<T, String> {
    decode_optional_owner_context(entries, schema, version)?.ok_or_else(|| {
        if required {
            format!("required host context {schema}@{version} is missing")
        } else {
            format!("host context {schema}@{version} is missing")
        }
    })
}

fn decode_optional_owner_context<T: serde::de::DeserializeOwned>(
    entries: &[bcode_tool::ToolHostContextEntry],
    schema: &str,
    version: u32,
) -> Result<Option<T>, String> {
    let mut matching = entries.iter().filter(|entry| entry.schema == schema);
    let Some(entry) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Err(format!("duplicate host context for {schema}"));
    }
    if entry.schema_version != version {
        return Err(format!(
            "unsupported host context version for {schema}: {}; expected {version}",
            entry.schema_version
        ));
    }
    serde_json::from_value(entry.payload.clone())
        .map(Some)
        .map_err(|error| format!("invalid host context {schema}@{version}: {error}"))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct CloneRequest {
    url: String,
    #[serde(default, rename = "ref", alias = "branch")]
    git_ref: Option<String>,
    #[serde(default)]
    destination: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct CloneResponse {
    url: String,
    clone_url: String,
    host: String,
    owner: Option<String>,
    repo: String,
    git_ref: Option<String>,
    artifact_kind: String,
    artifact_scope: String,
    path: PathBuf,
    already_exists: bool,
}

#[derive(Debug, Error)]
enum GitError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("git clone failed with status {status}: {stderr}")]
    CloneFailed { status: String, stderr: String },
    #[error("failed to run git: {0}")]
    GitIo(#[from] std::io::Error),
}

fn clone_repository(
    request: &CloneRequest,
    descriptor: &GitPreparationDescriptor,
) -> Result<CloneResponse, GitError> {
    let remote = parse_git_remote(&request.url)?;
    let artifact_root =
        resolve_artifact_root(&descriptor.artifact_root).map_err(GitError::InvalidRequest)?;
    if artifact_root != descriptor.artifact_root {
        return Err(GitError::InvalidRequest(
            "prepared Git artifact root changed before execution".to_owned(),
        ));
    }
    let base = confined_clone_destination(&artifact_root, &descriptor.relative_destination)
        .map_err(GitError::InvalidRequest)?;
    if base != descriptor.destination {
        return Err(GitError::InvalidRequest(
            "prepared Git clone destination does not match its artifact root".to_owned(),
        ));
    }
    if base.exists() {
        if !base.is_dir() {
            return Err(GitError::InvalidRequest(format!(
                "Git clone destination {} is not a directory",
                base.display()
            )));
        }
        return Ok(clone_response(
            request,
            remote,
            base,
            true,
            &descriptor.artifact_scope,
        ));
    }
    if let Some(parent) = base.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut command = Command::new("git");
    command.arg("clone").arg("--depth").arg("1");
    if let Some(git_ref) = request
        .git_ref
        .as_deref()
        .filter(|git_ref| !git_ref.trim().is_empty())
    {
        command.arg("--branch").arg(git_ref);
    }
    command.arg(&remote.clone_url).arg(&base);
    let output = command.output()?;
    if !output.status.success() {
        return Err(GitError::CloneFailed {
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        });
    }
    Ok(clone_response(
        request,
        remote,
        base,
        false,
        &descriptor.artifact_scope,
    ))
}

fn clone_response(
    request: &CloneRequest,
    remote: GitRemote,
    path: PathBuf,
    already_exists: bool,
    artifact_scope: &str,
) -> CloneResponse {
    CloneResponse {
        url: request.url.clone(),
        clone_url: remote.clone_url,
        host: remote.host,
        owner: remote.owner,
        repo: remote.repo,
        git_ref: request.git_ref.clone(),
        artifact_kind: "git_repo_clone".to_string(),
        artifact_scope: artifact_scope.to_owned(),
        path,
        already_exists,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitRemote {
    clone_url: String,
    host: String,
    owner: Option<String>,
    repo: String,
}

/// A clonable remote: the shared remote URL parsing, plus cloning's own rules (allowed schemes,
/// `.git` for unknown hosts, the URL to clone from).
fn parse_git_remote(url: &str) -> Result<GitRemote, GitError> {
    let scheme = url
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if let Some(scheme) = &scheme
        && !matches!(scheme.as_str(), "http" | "https" | "ssh" | "git")
    {
        return Err(GitError::InvalidRequest(format!(
            "unsupported Git URL scheme: {scheme}"
        )));
    }
    let repository = RepositoryRef::from_remote_url(url)
        .filter(|repository| {
            !repository
                .owner
                .split('/')
                .next()
                .is_some_and(is_known_non_repo_path)
        })
        .ok_or_else(|| {
            GitError::InvalidRequest(if scheme.is_some() {
                "Git URL must name a repository by host, owner or group path, and repository, \
                 without the path of a page in it (such as /tree/main)"
                    .to_string()
            } else {
                "url must be an http(s), ssh, git, or scp-like Git remote URL".to_string()
            })
        })?;
    let RepositoryRef { host, owner, name } = repository;
    let Some(scheme) = scheme else {
        return Ok(GitRemote {
            clone_url: url.to_string(),
            host,
            owner: Some(owner),
            repo: name,
        });
    };
    let original_is_git_remote = has_git_suffix(url);
    if matches!(scheme.as_str(), "http" | "https")
        && !is_known_git_host(&host)
        && !original_is_git_remote
    {
        return Err(GitError::InvalidRequest(
            "generic http(s) Git URLs must end with .git unless the host is a known Git forge"
                .to_string(),
        ));
    }
    let clone_url = if original_is_git_remote {
        url.to_string()
    } else {
        format!("https://{host}/{owner}/{name}.git")
    };
    Ok(GitRemote {
        clone_url,
        host,
        owner: Some(owner),
        repo: name,
    })
}

fn has_git_suffix(value: &str) -> bool {
    std::path::Path::new(value)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("git"))
}

fn is_known_git_host(host: &str) -> bool {
    matches!(
        host,
        "github.com" | "gitlab.com" | "codeberg.org" | "bitbucket.org"
    )
}

fn is_known_non_repo_path(segment: &str) -> bool {
    matches!(
        segment,
        "features" | "topics" | "trending" | "marketplace" | "explore"
    )
}

fn default_destination(root: &Path, remote: &GitRemote) -> PathBuf {
    let mut path = root.join("git").join(sanitize_path_component(&remote.host));
    // A directory per group: `group/sub` and `group_sub` are different owners.
    for group in remote.owner.iter().flat_map(|owner| owner.split('/')) {
        path = path.join(sanitize_path_component(group));
    }
    path.join(sanitize_path_component(&remote.repo))
}

fn sanitize_path_component(component: &str) -> String {
    component
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => character,
            _ => '_',
        })
        .collect()
}

fn default_global_artifact_dir() -> PathBuf {
    bcode_config::default_state_dir().join("artifacts")
}

fn clone_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "git.clone".to_string(),
        description: "Shallow-clone a Git repository into Bcode-managed artifact state so agents can inspect real files instead of rendered HTML.".to_string(),
        input_schema: json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": { "type": "string" },
                "ref": { "type": "string", "description": "Optional branch or tag to clone" },
                "branch": { "type": "string", "description": "Deprecated alias for ref" },
                "destination": { "type": "string", "description": "Optional path relative to Bcode-managed artifact storage; absolute paths and parent traversal are rejected" }
            }
        }),
    }
}

fn github_clone_alias_definition() -> ToolDefinition {
    let mut definition = clone_tool_definition();
    definition.name = "github.clone".to_string();
    definition.description =
        "Compatibility alias for git.clone; prefer git.clone for all Git hosts.".to_string();
    definition
}

fn json_tool_response_with_artifact<T: Serialize>(
    value: &T,
    tool_call_id: &str,
    artifact_suffix: &str,
    schema: &str,
    title: &str,
) -> ToolInvocationResponse {
    match serde_json::to_string_pretty(value).and_then(|output| {
        let payload = serde_json::to_value(value)?;
        Ok((output, payload))
    }) {
        Ok((output, payload)) => ToolInvocationResponse {
            output,
            is_error: false,
            content: Vec::new(),
            full_output: None,
            result: Some(ToolInvocationResult::Artifact {
                artifact: ToolArtifact {
                    artifact_id: format!("{tool_call_id}-git-{artifact_suffix}"),
                    producer_plugin_id: GIT_PLUGIN_ID.to_string(),
                    schema: schema.to_string(),
                    schema_version: 1,
                    tool_call_id: Some(tool_call_id.to_string()),
                    title: Some(title.to_string()),
                    metadata: payload,
                    refs: Vec::new(),
                },
            }),
        },
        Err(error) => tool_error(error.to_string()),
    }
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// Return the interactive `bcode git` CLI contribution for bundled hosts.
#[cfg(feature = "git-ui")]
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(git_tui_registry),
        ..registrations
    };
    // The interactive `bcode git` client is frontend-local CLI, never a model tool.
    #[cfg(feature = "git-ui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli::registration()),
        ..registrations
    };
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    GitPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            trigger::SERVICE_DESCRIPTOR,
            bcode_workflow_models::bpdl::SERVICE_PACKAGES
        ),
        (
            prompt_contribution::contract::SERVICE_DESCRIPTOR,
            prompt_contribution::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

/// Return the TUI visual adapters that draw the clone request and result cards, for bundled
/// hosts.
#[cfg(feature = "tui")]
#[must_use]
pub fn git_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(
        ["git-clone-request-card", "git-clone-result-card"],
        Box::new(git_tui::GitTuiVisualAdapter),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_request_uses_durable_generic_contribution_without_legacy_visual() {
        let request = CloneRequest {
            url: "https://github.com/bmorphism/bcode".to_owned(),
            git_ref: Some("main".to_owned()),
            destination: None,
        };
        let payload = serde_json::to_value(request).expect("clone request payload");
        assert_eq!(payload["url"], "https://github.com/bmorphism/bcode");
        assert_eq!(payload["ref"], "main");
    }

    fn host_context(
        workspace: &Path,
        artifact_root: Option<&Path>,
    ) -> Vec<bcode_tool::ToolHostContextEntry> {
        let mut entries = vec![bcode_tool::ToolHostContextEntry {
            schema: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA.to_owned(),
            schema_version: bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: serde_json::json!({"working_directory": workspace}),
        }];
        if let Some(root) = artifact_root {
            entries.push(bcode_tool::ToolHostContextEntry {
                schema: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA.to_owned(),
                schema_version: bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                payload: serde_json::json!({"root": root}),
            });
        }
        entries
    }

    #[test]
    fn git_owner_prepares_permission_required_clone_policy() {
        let root = tempfile::tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let artifact_root = root.path().join("artifacts");
        let definition = clone_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name.clone(),
                arguments: serde_json::json!({
                    "url": "https://github.com/bmorphism/bcode",
                    "destination": "repos/bcode"
                }),
            },
            host_context: host_context(&workspace, Some(&artifact_root)),
        };
        let policy = git_policy_preparation(&request, &definition).expect("Git preparation");
        let artifact_root = resolve_artifact_root(&artifact_root).expect("artifact root");
        let destination = artifact_root.join("git/repos/bcode");
        assert!(policy.requires_permission);
        assert_eq!(
            policy.operation,
            bcode_plugin_sdk::ToolPolicyOperation::Write {
                paths: vec![destination.display().to_string()],
                category: "write".to_owned(),
            }
        );
        assert_eq!(
            serde_json::from_value::<GitPreparationDescriptor>(policy.descriptor)
                .expect("Git descriptor"),
            GitPreparationDescriptor {
                artifact_root,
                relative_destination: PathBuf::from("git/repos/bcode"),
                destination,
                artifact_scope: "session".to_owned(),
            }
        );
    }

    #[test]
    fn parses_github_web_urls() {
        let remote = parse_git_remote("https://github.com/bmorphism/bcode").expect("repo");
        assert_eq!(remote.host, "github.com");
        assert_eq!(remote.owner.as_deref(), Some("bmorphism"));
        assert_eq!(remote.repo, "bcode");
        assert_eq!(remote.clone_url, "https://github.com/bmorphism/bcode.git");
    }

    #[test]
    fn parses_gitlab_web_urls() {
        let remote = parse_git_remote("https://gitlab.com/group/project").expect("repo");
        assert_eq!(remote.host, "gitlab.com");
        assert_eq!(remote.owner.as_deref(), Some("group"));
        assert_eq!(remote.repo, "project");
        assert_eq!(remote.clone_url, "https://gitlab.com/group/project.git");
    }

    #[test]
    fn clones_repositories_in_nested_groups() {
        let remote = parse_git_remote("https://gitlab.com/group/sub/project").expect("repo");
        assert_eq!(remote.clone_url, "https://gitlab.com/group/sub/project.git");
        assert_eq!(remote.owner.as_deref(), Some("group/sub"));
        assert_eq!(remote.repo, "project");
    }

    #[test]
    fn preserves_scp_like_remotes() {
        let remote = parse_git_remote("git@gitlab.com:group/project.git").expect("repo");
        assert_eq!(remote.host, "gitlab.com");
        assert_eq!(remote.clone_url, "git@gitlab.com:group/project.git");
    }

    #[test]
    fn rejects_non_repo_urls() {
        assert!(parse_git_remote("https://example.com/repo").is_err());
        assert!(parse_git_remote("https://gitlab.com/explore/projects/topics").is_err());
        let error = parse_git_remote("https://github.com/owner/repo/tree/main").unwrap_err();
        assert!(error.to_string().contains("/tree/main"), "{error}");
        assert!(parse_git_remote("https://github.com/features/actions").is_err());
    }

    #[test]
    fn nested_groups_and_flat_ones_get_their_own_directories() {
        let destination = |url: &str| {
            default_destination(Path::new(""), &parse_git_remote(url).expect("repository"))
        };
        assert_eq!(
            destination("https://gitlab.com/group/sub/tool"),
            PathBuf::from("git/gitlab.com/group/sub/tool")
        );
        assert_eq!(
            destination("https://gitlab.com/group_sub/tool"),
            PathBuf::from("git/gitlab.com/group_sub/tool")
        );
    }

    #[test]
    fn default_destination_uses_owner_resolved_artifact_root() {
        let root = tempfile::tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let artifact_root = root.path().join("artifacts/session-1");
        let definition = clone_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({
                    "url": "https://gitlab.com/group/project"
                }),
            },
            host_context: host_context(&workspace, Some(&artifact_root)),
        };

        let descriptor = git_preparation_descriptor(&request).expect("Git descriptor");
        let artifact_root = resolve_artifact_root(&artifact_root).expect("artifact root");

        assert_eq!(
            descriptor,
            GitPreparationDescriptor {
                destination: artifact_root.join("git/gitlab.com/group/project"),
                relative_destination: PathBuf::from("git/gitlab.com/group/project"),
                artifact_root,
                artifact_scope: "session".to_owned(),
            }
        );
    }

    #[test]
    fn explicit_destination_is_confined_to_artifact_root() {
        let root = tempfile::tempdir().expect("root");
        let workspace = root.path().join("workspace");
        let artifact_root = root.path().join("artifacts");
        let definition = clone_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({
                    "url": "https://github.com/rust-lang/rustfmt",
                    "destination": "rustfmt-reference"
                }),
            },
            host_context: host_context(&workspace, Some(&artifact_root)),
        };

        let descriptor = git_preparation_descriptor(&request).expect("Git descriptor");
        let artifact_root = resolve_artifact_root(&artifact_root).expect("artifact root");
        assert_eq!(
            descriptor.destination,
            artifact_root.join("git/rustfmt-reference")
        );
        assert!(!descriptor.destination.starts_with(&workspace));
        assert_eq!(descriptor.artifact_scope, "session");
    }

    #[test]
    fn preparation_rejects_destinations_outside_artifact_storage() {
        for destination in ["/tmp/repository", "../repository", "repos/../../repository"] {
            let definition = clone_tool_definition();
            let request = bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "call".to_owned(),
                    tool_name: definition.name,
                    arguments: serde_json::json!({
                        "url": "https://github.com/bmorphism/bcode",
                        "destination": destination
                    }),
                },
                host_context: host_context(
                    Path::new("/tmp/workspace"),
                    Some(Path::new("/tmp/artifacts")),
                ),
            };

            assert!(
                git_preparation_descriptor(&request).is_err(),
                "{destination}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn preparation_rejects_symlink_escape_from_artifact_root() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("root");
        let artifact_root = root.path().join("artifacts");
        std::fs::create_dir(&artifact_root).expect("artifact root");
        symlink(root.path(), artifact_root.join("git")).expect("symlink");
        let definition = clone_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({
                    "url": "https://github.com/bmorphism/bcode",
                    "destination": "repository"
                }),
            },
            host_context: host_context(root.path(), Some(&artifact_root)),
        };

        let error = git_preparation_descriptor(&request).expect_err("symlink escape");
        assert!(error.contains("symbolic link"));
    }

    #[test]
    fn preparation_requires_valid_workspace_context() {
        let definition = clone_tool_definition();
        let request = bcode_tool::ToolPreparationRequest {
            invocation: bcode_tool::ToolInvocationDescriptor {
                invocation_id: "call".to_owned(),
                tool_name: definition.name,
                arguments: serde_json::json!({
                    "url": "https://gitlab.com/group/project"
                }),
            },
            host_context: Vec::new(),
        };

        let error = git_preparation_descriptor(&request).expect_err("missing workspace");

        assert!(error.contains("required host context"));
    }
}
